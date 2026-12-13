import FileProvider
import Foundation
import os

private let pumpLog = Logger(subsystem: "com.ibrahimbisen.cloudsync", category: "pump")

/// Asks macOS for the files of "Always Keep on This Mac" folders that are not on the Mac yet.
///
/// macOS downloads such folders on its own only a few files at a time, in rounds a minute or more apart, and may stop
/// for a long time (2026-12-05: 520 of 13,706 files in 25 minutes, then nothing while 13,122 of the rest sat
/// unpacked in the folder-zip cache). `requestDownloadForItem` makes it call fetchContents "at the earliest convenient
/// time"; for a file in the cache that is a rename, so they go as fast as macOS takes them.
///
/// Every `interval` seconds while pinned files are missing: files waiting in the zip cache first (up to
/// `maxCached` asked and not yet arrived), then the others (up to `maxOther`, or `maxOtherBusy` while files upload:
/// each one is a server download or waits for its folder's zip). A file asked for and not on the Mac `retryAfter` seconds later is asked for again. A file
/// macOS doesn't know yet (its folder was never listed: noSuchItem) gets its folder asked for instead, which makes
/// macOS list it. Also sweeps the zip cache (files of items on the Mac, emptied and expired batches).
final class DownloadPump {
    static let interval = 10.0, retryAfter = 600.0
    static let maxCached = 400, maxOther = 40, maxOtherBusy = 8, parallel = 16
    static let maxBackoff = 6.0
    static let uploadsFirst = 120.0

    struct Report: CustomStringConvertible {
        var missing = 0, cached = 0, inFlight = 0, asked = 0, failed = 0, folders = 0
        var swept = (files: 0, batches: 0)
        var firstError: String?
        var description: String {
            "missing \(missing), in the cache \(cached), asked before \(inFlight), asked now \(asked) (\(failed) failed"
                + (firstError.map { ": \($0)" } ?? "") + "), folders listed \(folders), swept \(swept.files) file(s) "
                + "\(swept.batches) batch(es)"
        }
    }

    private let queue = DispatchQueue(label: "com.ibrahimbisen.cloudsync.pump", qos: .utility)
    private let open: () -> Store?
    private let cacheRoot: URL
    private var store: Store?                       // `queue` only
    private var asked: [String: Double] = [:]       // `queue` only: item id -> when asked
    private var askedFolders: [String: Double] = [:]
    private var backoff = 1.0                       // `queue` only: see `round`
    private var lastRun = 0.0
    private var lastSweep = 0.0
    private let lock = NSLock()
    private var busy = false
    private var waiting = 0                         // files in the cache for pinned folders (the menu's "ready")
    private var pinnedCacheFiles = 0                // files in pinned batches that are not expired

    init(open: @escaping () -> Store? = { try? Store() },
         cacheRoot: URL = Config.container.appendingPathComponent("ZipCache", isDirectory: true)) {
        self.open = open
        self.cacheRoot = cacheRoot
    }

    /// Files of pinned folders unpacked in the cache, waiting for macOS (last look).
    var ready: Int { lock.withLock { waiting } }
    /// Files still in pinned cache batches (not expired), on the Mac or not: the menu says "done" only at 0.
    var cacheLeft: Int { lock.withLock { pinnedCacheFiles } }

    /// Runs a round in the background if the last one is `interval` old (`force`: now, e.g. the backlog just
    /// reached 0 and the cache should be swept).
    func tick(_ manager: NSFileProviderManager?, force: Bool = false, now: Double = Date().timeIntervalSince1970) {
        let go: Bool = lock.withLock {
            guard !busy, force || now - lastRun >= Self.interval else { return false }
            busy = true
            lastRun = now
            return true
        }
        guard go else { return }
        queue.async {
            let r = self.round(manager)
            if r.asked > 0 || r.failed > 0 || r.swept.files > 0 || r.swept.batches > 0 || r.folders > 0 {
                pumpLog.notice("download pump: \(r.description, privacy: .public)")
            }
            self.lock.withLock { self.busy = false }
        }
    }

    /// One round, on the calling thread (`queue`, or the CLI). Waits for the requests' answers.
    func round(_ manager: NSFileProviderManager?, now: Double = Date().timeIntervalSince1970, dryRun: Bool = false) -> Report {
        var r = Report()
        if store == nil || store?.isReplaced == true { store = open() }
        let limit = 1_000_000
        guard let st = store, let list = st.pinnedMissing(limit: limit) else { return r }   // no answer: no sweep
        let missing = Set(list), complete = list.count < limit
        r.missing = missing.count
        let batches = ZipCache.scan(root: cacheRoot, now: now)
        var cached = Set<String>(), pinnedFiles = 0
        for b in batches where !b.partial && !b.expired {
            cached.formUnion(b.files.keys)
            if b.pinned { pinnedFiles += b.files.count }
        }
        let waitingNow = cached.intersection(missing).count
        r.cached = waitingNow

        // Sweep: right away when nothing is missing, else once a minute.
        if !dryRun && complete && (missing.isEmpty || now - lastSweep >= 60) {
            lastSweep = now
            r.swept = ZipCache.sweep(root: cacheRoot, unwanted: { id, pinned in
                if missing.contains(id) { return false }
                if pinned { return true }                                    // on the Mac, gone, or not kept any more
                guard let it = st.item(id) else { return true }              // gone from the server
                return it.materialized
            }, now: now)
            if r.swept.files > 0 || r.swept.batches > 0 {
                pinnedFiles = ZipCache.scan(root: cacheRoot, now: now).filter { !$0.partial && !$0.expired && $0.pinned }
                    .reduce(0) { $0 + $1.files.count }
            }
        }
        lock.withLock { waiting = waitingNow; pinnedCacheFiles = pinnedFiles }
        if missing.isEmpty {
            asked = [:]; askedFolders = [:]
            return r
        }

        // Asked and still not here after `retryAfter`: asked again, but if not one of the files asked for arrived
        // meanwhile (macOS downloads nothing during a re-import, for days), twice as long each time, up to an hour.
        // 4.5.5 asked for the same 400 cached files every 10 minutes for as long as that lasted.
        let retry = Self.retryAfter * backoff
        let arrived = asked.keys.contains { !missing.contains($0) }
        let expired = asked.contains { missing.contains($0.key) && now - $0.value >= retry }
        if arrived { backoff = 1 } else if expired { backoff = min(backoff * 2, Self.maxBackoff) }
        asked = asked.filter { missing.contains($0.key) && now - $0.value < retry }
        askedFolders = askedFolders.filter { now - $0.value < Self.retryAfter }
        r.inFlight = asked.count
        let inFlightCached = asked.keys.filter { cached.contains($0) }.count
        let inFlightOther = asked.count - inFlightCached
        let fresh = missing.filter { asked[$0] == nil }
        let fromCache = Array(fresh.filter { cached.contains($0) }.prefix(max(0, Self.maxCached - inFlightCached)))
        // Uploads first: while the extension is sending files (its stamp in the shared defaults is fresh), ask for
        // only a few files that need the server (`maxOtherBusy`; 4.5.3 asked for none, so on a Mac that keeps sending
        // files the kept folders never moved). Files already in the cache are a rename and still go.
        let uploading = now - Config.defaults.double(forKey: Config.Key.uploadsBusyAt) < Self.uploadsFirst
        let room = (uploading ? Self.maxOtherBusy : Self.maxOther) - inFlightOther
        let other = Array(fresh.filter { !cached.contains($0) }.prefix(max(0, room)))
        let ids = fromCache + other
        guard !ids.isEmpty, let manager, !dryRun else { return r }
        let results = Self.request(ids, manager)
        var unknownParents = Set<String>()
        for (id, error) in results {
            if let error {
                r.failed += 1
                if r.firstError == nil { r.firstError = "\(error.domain) \(error.code)" }
                // Its folder was never listed by macOS: list it (one level), then the file can be asked for.
                if error.domain == NSFileProviderErrorDomain, error.code == NSFileProviderError.Code.noSuchItem.rawValue,
                   let p = st.item(id)?.parent, p != Store.rootID, askedFolders[p] == nil {
                    unknownParents.insert(p)
                }
                asked[id] = now - retry + 60                     // try again in a minute
            } else {
                r.asked += 1
                asked[id] = now
            }
        }
        if !unknownParents.isEmpty {
            // Folders above too: a folder macOS doesn't know can't be listed either.
            var folders = unknownParents
            for p in unknownParents { folders.formUnion(st.ancestors(of: p).filter { askedFolders[$0] == nil }) }
            let done = Self.request(Array(folders), manager)
            r.folders = done.filter { $0.1 == nil }.count
            for f in folders { askedFolders[f] = now }
        }
        return r
    }

    /// Asks for the downloads, `parallel` at a time; waits for every answer (each one is quick: the system only
    /// acknowledges). Returns each id with its error (nil = acknowledged).
    static func request(_ ids: [String], _ manager: NSFileProviderManager) -> [(String, NSError?)] {
        let sem = DispatchSemaphore(value: 0)
        let box = ResultBox()
        Task.detached(priority: .utility) {
            for chunk in stride(from: 0, to: ids.count, by: parallel).map({ Array(ids[$0..<min($0 + parallel, ids.count)]) }) {
                await withTaskGroup(of: (String, NSError?).self) { g in
                    for id in chunk {
                        g.addTask {
                            do {
                                try await manager.requestDownloadForItem(withIdentifier: NSFileProviderItemIdentifier(id))
                                return (id, nil)
                            } catch { return (id, error as NSError) }
                        }
                    }
                    for await x in g { box.add(x) }
                }
            }
            sem.signal()
        }
        sem.wait()
        return box.all
    }

    private final class ResultBox: @unchecked Sendable {
        private let lock = NSLock()
        private var items: [(String, NSError?)] = []
        func add(_ x: (String, NSError?)) { lock.withLock { items.append(x) } }
        var all: [(String, NSError?)] { lock.withLock { items } }
    }
}

/// `--zip-cache [-v]`: the folder-zip cache as the app sees it (read-only): size, batches, and how the files of
/// "Always Keep on This Mac" folders stand (on the Mac, missing, missing but waiting in the cache).
enum ZipCacheReport {
    static func run(verbose: Bool, root: URL = Config.container.appendingPathComponent("ZipCache", isDirectory: true)) -> Int32 {
        let now = Date().timeIntervalSince1970
        let batches = ZipCache.scan(root: root, now: now)
        let files = batches.reduce(0) { $0 + $1.files.count }, bytes = batches.reduce(Int64(0)) { $0 + $1.bytes }
        func size(_ b: Int64) -> String { ByteCountFormatter.string(fromByteCount: b, countStyle: .file) }
        func age(_ t: Double) -> String {
            let s = Int(max(0, now - t))
            return s >= 3600 ? "\(s / 3600) h \(s % 3600 / 60) min" : "\(s / 60) min \(s % 60) s"
        }
        print("zip cache: \(root.path)")
        print("size: \(size(bytes)) in \(TransferSummary.n(files)) file(s), \(batches.count) batch(es)")
        for b in batches {
            let left = b.pinned ? ZipCache.pinnedMaxAge : ZipCache.maxAge
            let state = b.partial ? "unpacking" : b.expired ? "EXPIRED" : "expires in \(age(now - (left - (now - b.created))))"
            print("  \(b.name)  \(b.pinned ? "pinned" : "folder")  \(TransferSummary.n(b.files.count)) file(s)  \(size(b.bytes))"
                  + "  made \(age(b.created)) ago, \(state)  \(b.folder.isEmpty ? "-" : b.folder)")
            if verbose { for (id, n) in b.files.sorted(by: { $0.key < $1.key }) { print("      \(id)  \(n) bytes") } }
        }
        guard let st = try? Store(), let c = st.pinnedCounts() else { print("pinned folders: database not readable"); return 1 }
        let pump = DownloadPump(open: { st }, cacheRoot: root)
        let r = pump.round(nil, now: now, dryRun: true)
        print("pinned folders: \(TransferSummary.n(c.onMac)) of \(TransferSummary.n(c.onMac + c.left)) file(s) on the Mac, "
              + "\(TransferSummary.n(c.left)) missing, \(TransferSummary.n(r.cached)) of those waiting in the cache")
        print("download pump: would ask macOS for up to \(min(r.cached, DownloadPump.maxCached)) cached and "
              + "\(min(max(0, r.missing - r.cached), DownloadPump.maxOther)) other file(s) per round")
        return 0
    }
}
