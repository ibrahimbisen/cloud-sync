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
///
/// While macOS takes none of the files asked for (`reading`), the app reads the missing files itself (PinnedReader):
/// macOS downloads a file somebody opens at once, also when its own background downloads are switched off.
final class DownloadPump {
    static let interval = 10.0, retryAfter = 600.0
    static let maxCached = 400, maxOther = 40, maxOtherBusy = 8, parallel = 16
    static let maxBackoff = 6.0
    static let uploadsFirst = 120.0
    static let answerWait = 30.0
    /// Below this much free disk space nothing is asked for and nothing is opened: each file would fail at its end,
    /// after its download, and every round would start the next ones (macOS frees purgeable space itself first:
    /// the figure is what the system would make available for important data).
    static let minFree: Int64 = 1_000_000_000

    struct Report: CustomStringConvertible {
        var missing = 0, cached = 0, inFlight = 0, asked = 0, failed = 0, folders = 0
        var lowDisk = false
        var swept = (files: 0, batches: 0)
        var firstError: String?
        var read = PinnedReader.Counts()
        var description: String {
            "missing \(missing), in the cache \(cached), asked before \(inFlight), asked now \(asked) (\(failed) failed"
                + (firstError.map { ": \($0)" } ?? "") + "), folders listed \(folders), swept \(swept.files) file(s) "
                + "\(swept.batches) batch(es)" + (lowDisk ? ", disk nearly full: nothing asked for" : "")
                + (read.isEmpty ? "" : "; opened \(read.started) to make macOS download them, \(read.running) open now, "
                    + "\(read.done) arrived, \(read.failed) failed" + (read.firstError.map { ": \($0)" } ?? "")
                    + (read.pausedFor > 0 ? ", macOS is slow: none opened for \(Int(read.pausedFor)) s" : ""))
        }
    }

    private let queue = DispatchQueue(label: "com.ibrahimbisen.cloudsync.pump", qos: .utility)
    private let open: () -> Store?
    private let cacheRoot: URL
    private var store: Store?                       // `queue` only
    private var asked: [String: Double] = [:]       // `queue` only: item id -> when asked
    private var askedFolders: [String: Double] = [:]
    private var backoff = 1.0                       // `queue` only: see `round`
    /// `queue` only: macOS takes nothing asked for, the app opens the files. Kept across app starts.
    private var reading = Config.defaults.bool(forKey: DownloadPump.readingKey) {
        didSet { if reading != oldValue { Config.defaults.set(reading, forKey: Self.readingKey) } }
    }
    static let readingKey = "pumpReading"
    private var root: URL?                          // `queue` only: the folder in Finder, once `reading`
    private let reader = PinnedReader()
    private var lastRun = 0.0
    private var wasLowDisk = false                  // `queue` only: to write the change down once
    /// Free disk space for new files (replaced in tests).
    var freeSpace: () -> Int64?
    private var lastSweep = 0.0
    private let lock = NSLock()
    private var busy = false
    private var waiting = 0                         // files in the cache for pinned folders (the menu's "ready")
    private var pinnedCacheFiles = 0                // files in pinned batches that are not expired

    init(open: @escaping () -> Store? = { try? Store() },
         cacheRoot: URL = Config.container.appendingPathComponent("ZipCache", isDirectory: true)) {
        self.open = open
        self.cacheRoot = cacheRoot
        freeSpace = { FolderZip.freeSpace(at: Config.container) }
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
            if r.asked > 0 || r.failed > 0 || r.swept.files > 0 || r.swept.batches > 0 || r.folders > 0 || !r.read.isEmpty
                || r.lowDisk != self.wasLowDisk {
                self.wasLowDisk = r.lowDisk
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

        // Disk nearly full: ask for nothing (the files asked for earlier simply wait; no "macOS took none" verdict).
        if !dryRun, let free = freeSpace(), free < Self.minFree {
            r.lowDisk = true
            asked = [:]
            return r
        }

        // Asked and still not here after `retryAfter`: asked again, but if not one of the files asked for arrived
        // meanwhile (macOS downloads nothing during a re-import, for days), twice as long each time, up to an hour.
        // 4.5.5 asked for the same 400 cached files every 10 minutes for as long as that lasted.
        let retry = Self.retryAfter * backoff
        let arrived = asked.keys.contains { !missing.contains($0) }
        let expired = asked.contains { missing.contains($0.key) && now - $0.value >= retry }
        if arrived {
            backoff = 1
            if reading { pumpLog.notice("download pump: macOS downloads the files asked for again") }
            reading = false
        } else if expired {
            backoff = min(backoff * 2, Self.maxBackoff)
            if !reading { pumpLog.notice("download pump: macOS took none of the files asked for, opening them instead") }
            reading = true
        }
        asked = asked.filter { missing.contains($0.key) && now - $0.value < retry }
        let uploading = now - Config.defaults.double(forKey: Config.Key.uploadsBusyAt) < Self.uploadsFirst
        // macOS downloads nothing it is asked for while it imports the folder again (2026-12-09 to 12: three days and
        // 123,243 kept files waiting, 4,565 of them unpacked in the cache), but it does download a file that is
        // opened. So the app opens them: the files in the cache first, a few of the others at a time. A file opened
        // here is no longer "asked for": one of those arriving means macOS downloads on its own again.
        if reading, !dryRun, let manager {
            if root == nil, let u = Self.rootURL(manager) {
                _ = u.startAccessingSecurityScopedResource()         // kept for as long as the app runs
                root = u
            }
            if let root {
                let (started, here) = reader.feed(list, missing: missing, cached: cached, store: st, root: root,
                                                  uploading: uploading, now: now)
                for id in started { asked[id] = nil }
                // Read through and not cloud-only on disk a minute later, yet "missing" in the database: the
                // database is behind (the extension's pass over macOS's list of downloaded items failed or that
                // list is short). Set here, or the same files are opened every 10 minutes for nothing.
                if !here.isEmpty {
                    st.setMaterialized(here, true)
                    pumpLog.notice("download pump: \(here.count) file(s) were on the Mac already, marked")
                }
            }
        }
        r.read = reader.counts(reset: true, now: now)
        askedFolders = askedFolders.filter { now - $0.value < Self.retryAfter }
        // Opened and not in Finder: macOS never listed its folder. Asked for like a file macOS doesn't know (below).
        var unknownParents = Set<String>()
        for id in reader.takeNotThere() {
            if let p = st.item(id)?.parent, p != Store.rootID, askedFolders[p] == nil { unknownParents.insert(p) }
        }
        r.inFlight = asked.count
        let inFlightCached = asked.keys.filter { cached.contains($0) }.count
        let inFlightOther = asked.count - inFlightCached
        let fresh = missing.filter { asked[$0] == nil && !reader.has($0) }
        let fromCache = Array(fresh.filter { cached.contains($0) }.prefix(max(0, Self.maxCached - inFlightCached)))
        // Uploads first: while the extension is sending files (its stamp in the shared defaults is fresh), ask for
        // only a few files that need the server (`maxOtherBusy`; 4.5.3 asked for none, so on a Mac that keeps sending
        // files the kept folders never moved). Files already in the cache are a rename and still go.
        let room = (uploading ? Self.maxOtherBusy : Self.maxOther) - inFlightOther
        let other = Array(fresh.filter { !cached.contains($0) }.prefix(max(0, room)))
        // While the app opens the files itself, only a few are asked for: enough to notice macOS downloading again.
        let ids = reading ? Array((fromCache + other).prefix(max(0, Self.parallel - asked.count))) : fromCache + other
        guard let manager, !dryRun else { return r }
        let results = ids.isEmpty ? [] : Self.request(ids, manager)
        // No answer in time (macOS busy: 2026-12-12 a round waited minutes here): counts as asked.
        let answered = Set(results.map { $0.0 })
        for id in ids where !answered.contains(id) { asked[id] = now }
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

    /// Asks for the downloads, `parallel` at a time; waits for the answers (each one is quick as a rule: the system
    /// only acknowledges), at most `answerWait` seconds. Returns each id answered with its error (nil = acknowledged).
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
        _ = sem.wait(timeout: .now() + answerWait)
        return box.all
    }

    /// The synced folder in Finder (waits for the answer; nil if macOS gives none in 10 s).
    static func rootURL(_ manager: NSFileProviderManager) -> URL? {
        let sem = DispatchSemaphore(value: 0)
        let box = URLBox()
        manager.getUserVisibleURL(for: .rootContainer) { url, _ in
            box.set(url)
            sem.signal()
        }
        _ = sem.wait(timeout: .now() + 10)
        return box.url
    }

    private final class URLBox: @unchecked Sendable {
        private let lock = NSLock()
        private var value: URL?
        func set(_ u: URL?) { lock.withLock { value = u } }
        var url: URL? { lock.withLock { value } }
    }

    private final class ResultBox: @unchecked Sendable {
        private let lock = NSLock()
        private var items: [(String, NSError?)] = []
        func add(_ x: (String, NSError?)) { lock.withLock { items.append(x) } }
        var all: [(String, NSError?)] { lock.withLock { items } }
    }
}

/// Opens files of "Always Keep on This Mac" folders that are not on the Mac and reads their first byte, which makes
/// macOS download the whole file now (fetchContents in the extension: a rename for a file in the zip cache, else its
/// folder's zip or the file from the server). Tried 2026-12-12 during the three-day re-import: one read, file on the
/// Mac 17 s later, while 400 files asked for with requestDownloadForItem had not moved in hours.
///
/// Gently: macOS serves these reads with the same daemon that does its import and everybody's file opens. 4.5.8-11
/// kept 212 reads waiting, 12 then 32 at a time; when the daemon was busy they all timed out and were replaced by
/// the next 212 every 10 s, other apps' opens of cloud-only files timed out too, and the daemon got nothing else
/// done. So: `parallel` reads at a time (2), files of the cache only while files upload, and at the first read that
/// times out or takes longer than `slow` seconds everything queued is dropped and nothing is opened for `pause`
/// seconds (5 minutes, then 10 while it stays that way; a quick read sets it back; 4.5.12 doubled up to an hour and
/// sat 40 minutes with nothing downloading, 2026-12-13). Other failures
/// pause nothing (`pauses`): a file not in Finder yet (its folder never listed by macOS: the pump asks for the
/// folder, `takeNotThere`) said nothing about macOS being slow, yet stopped all reads for 5 to 60 minutes. Empty
/// files are opened like the others: 4.5.10-13 skipped them ("a read never downloads them"), but macOS takes none
/// of them asked for with requestDownloadForItem either, so kept folders with empty files (`__init__.py`,
/// `py.typed`, `.gitkeep`) never finished (2026-12-15: 764 files, all empty, stuck for a day); a read of one makes
/// macOS fetch it and drops its cloud-only flag within a second.
/// A file read (or failed) that is still missing is tried again `DownloadPump.retryAfter` later.
final class PinnedReader: @unchecked Sendable {
    static let parallel = 2, batch = 40, otherAtOnce = 2
    static let slow = 30.0, firstPause = 300.0, maxPause = 600.0
    /// A read is also given the time its file needs at this speed (bytes a second): a 3 GB file takes minutes to come
    /// and says nothing about macOS being slow (it paused every read for 5 to 10 minutes each time).
    static let slowestRate = 5_000_000.0

    struct Counts {
        var started = 0, running = 0, done = 0, failed = 0
        var firstError: String?
        var pausedFor = 0.0
        var isEmpty: Bool { started == 0 && done == 0 && failed == 0 }
    }

    private let lock = NSLock()
    private var running: [String: Bool] = [:]       // id -> is in the cache; queued or open
    private var finished: [String: Double] = [:]    // id -> when read or failed
    private var onDisk: [String: Double] = [:]      // id -> when read through and seen not cloud-only
    private var notThere: Set<String> = []          // not in Finder (no such file): the pump asks for the folder
    private var tally = Counts()
    private var pause = PinnedReader.firstPause
    private var pausedUntil = 0.0
    private let ops: OperationQueue = {
        let q = OperationQueue()
        q.name = "com.ibrahimbisen.cloudsync.pump.read"
        q.maxConcurrentOperationCount = PinnedReader.parallel
        q.qualityOfService = .utility
        return q
    }()

    /// Queued, open, or read less than `retryAfter` ago.
    func has(_ id: String) -> Bool { lock.withLock { running[id] != nil || finished[id] != nil } }

    /// What happened since the last call with `reset`.
    func counts(reset: Bool, now: Double = Date().timeIntervalSince1970) -> Counts {
        lock.withLock {
            var c = tally
            c.running = running.count
            c.pausedFor = max(0, pausedUntil - now)
            if reset { tally = Counts() }
            return c
        }
    }

    /// Queues reads for missing files, in the order of `list` (a folder's files together, so the extension's folder
    /// zip serves them). Returns the ids queued now, and those read a minute ago that are on disk but still
    /// missing in the database.
    func feed(_ list: [String], missing: Set<String>, cached: Set<String>, store: Store, root: URL, uploading: Bool,
              now: Double) -> (started: [String], onDisk: [String]) {
        var roomCached = 0, roomOther = 0
        var here: [String] = []
        lock.withLock {
            onDisk = onDisk.filter { missing.contains($0.key) }
            here = onDisk.filter { now - $0.value >= 60 }.map(\.key)
            for id in here { onDisk[id] = nil }
            finished = finished.filter { missing.contains($0.key) && now - $0.value < DownloadPump.retryAfter }
            guard now >= pausedUntil else { return }
            let c = running.values.filter { $0 }.count
            roomCached = Self.batch - c
            roomOther = uploading ? 0 : Self.otherAtOnce - (running.count - c)
        }
        var picked: [(id: String, cached: Bool)] = []
        for id in list {
            if roomCached <= 0 && roomOther <= 0 { break }
            let isCached = cached.contains(id)
            if isCached ? roomCached <= 0 : roomOther <= 0 { continue }
            if has(id) { continue }
            picked.append((id, isCached))
            if isCached { roomCached -= 1 } else { roomOther -= 1 }
        }
        var started: [String] = []
        for (id, isCached) in picked {
            guard let rel = store.relPath(of: id), !rel.isEmpty else {
                finish(id, .failed("no path", timeout: false), took: 0)
                continue
            }
            let path = root.appendingPathComponent(rel).path
            let size = store.item(id)?.size ?? 0
            lock.withLock { running[id] = isCached }
            started.append(id)
            ops.addOperation { [weak self] in
                guard let self else { return }
                // Paused since it was queued: not opened, free to be queued again later.
                let go: Bool = self.lock.withLock {
                    if Date().timeIntervalSince1970 < self.pausedUntil { self.running[id] = nil; return false }
                    self.tally.started += 1
                    return true
                }
                guard go else { return }
                let t = Date()
                let result = Self.readFirstByte(path)
                self.finish(id, result, took: Date().timeIntervalSince(t), size: size)
            }
        }
        return (started, here)
    }

    /// How a read went. `notThere`: no such file in Finder (its folder not listed by macOS yet). `empty`: a file of
    /// no bytes still cloud-only after the read (tried again later, pauses nothing). `failed`: anything else, with
    /// whether it was a timeout (macOS too busy to answer).
    enum ReadResult: Equatable { case ok, notThere, empty, failed(String, timeout: Bool) }

    /// Whether a read says macOS is too slow, so reads stop for a while: one that timed out or took over `slow`
    /// seconds. A missing or empty file, or another error of one file, doesn't.
    static func pauses(_ r: ReadResult, took: Double, size: Int64 = 0) -> Bool {
        if took > slow + Double(max(0, size)) / slowestRate { return true }
        if case .failed(_, let timeout) = r { return timeout }
        return false
    }

    /// Files found not there since the last call (the pump asks macOS for their folders).
    func takeNotThere() -> Set<String> {
        lock.withLock { defer { notThere = [] }; return notThere }
    }

    private func finish(_ id: String, _ result: ReadResult, took: Double, size: Int64 = 0) {
        lock.withLock {
            let now = Date().timeIntervalSince1970
            running[id] = nil
            finished[id] = now
            switch result {
            case .ok:
                onDisk[id] = now
                tally.done += 1
            case .notThere: notThere.insert(id)
            case .empty: break
            case .failed(let error, _):
                tally.failed += 1
                if tally.firstError == nil { tally.firstError = error }
            }
            if Self.pauses(result, took: took, size: size) {
                if now >= pausedUntil {             // one step per pause, however many reads were open
                    pausedUntil = now + pause
                    pause = min(pause * 2, Self.maxPause)
                }
            } else if result == .ok {
                pause = Self.firstPause
            }
        }
    }

    /// `.ok` when the read went through (the file is on the Mac now), else what happened.
    static func readFirstByte(_ path: String) -> ReadResult {
        let fd = Darwin.open(path, O_RDONLY)
        guard fd >= 0 else {
            let e = errno
            if e == ENOENT || e == ENOTDIR { return .notThere }
            return .failed("open: \(String(cString: strerror(e)))", timeout: e == ETIMEDOUT)
        }
        defer { close(fd) }
        var byte: UInt8 = 0
        if Darwin.read(fd, &byte, 1) < 0 {
            let e = errno
            return .failed("read: \(String(cString: strerror(e)))", timeout: e == ETIMEDOUT)
        }
        var st = stat()
        // SF_DATALESS: still cloud-only.
        if fstat(fd, &st) == 0, st.st_flags & 0x4000_0000 != 0 {
            return st.st_size == 0 ? .empty : .failed("still cloud-only after the read", timeout: false)
        }
        return .ok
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
