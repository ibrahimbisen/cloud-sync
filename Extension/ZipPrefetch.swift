import FileProvider
import Foundation

/// Folder downloads ("Always Keep on This Mac" on a folder, Finder's Download on a folder) as one zip per folder
/// instead of one GET per file: the server answers 4–5 logged-in requests a second, a zip streams at line speed.
///
/// macOS still asks for every file on its own (fetchContents). The first request in a folder download plans zips for
/// the folder (Shared/FolderZip.swift: ZipPlanner) and queues them; requests for files in a queued zip wait for it,
/// then get their file from the staging cache (ZipCache) by a rename. Anything that doesn't fit (fewer than
/// FolderZip.minFiles missing files, a broken zip, a file changed since, low disk space) is downloaded on its own.
///
/// Which folder: for a pinned item, the pinned folder above it. Otherwise a burst of requests (Finder's Download
/// button gives the extension 20 at a time): their deepest common folder, never the sync root.
final class ZipPrefetch {
    private unowned let engine: SyncEngine
    let cache = ZipCache.shared

    /// Requests in this window, at least `burst` of them, make a folder download.
    static let burstWindow = 10.0, burst = 10
    /// A folder is planned at most this often.
    static let replanAfter = 600.0
    /// A file waits this long at most for its zip, then downloads on its own.
    static let maxWait = 15 * 60.0
    /// A zip waits this long at most for uploads to pause.
    static let uploadsFirst = 90.0
    /// The cache holds at most this much before the next zip starts (macOS takes files out as it goes).
    static let maxCacheBytes: Int64 = 4_000_000_000

    enum State { case queued, running }

    private struct Job {
        let key: String
        let folderID: String
        let folderRel: String
        let name: String
        let files: [String]?
        let bytes: Int64
        let pinned: Bool
        let expected: [String: (id: String, entry: ZipCache.Entry)]    // path inside the folder (NFC) -> item
        var state = State.queued
    }

    private let lock = NSLock()
    private var jobs: [String: Job] = [:]
    private var queue: [String] = []
    private var byItem: [String: String] = [:]         // item id -> job key
    private var working = false
    private var planning = false
    private var recent: [(t: Double, folder: String)] = []
    private var planned: [String: Double] = [:]        // folder id -> when
    private var purgedAt = 0.0

    init(engine: SyncEngine) {
        self.engine = engine
        // A new extension process: zips the last one was unpacking can't be finished. Mark those folders failed
        // (no retry for an hour, so a process the system keeps stopping doesn't fetch the same zip again and again).
        let d = Config.defaults
        var failed = d.dictionary(forKey: Config.Key.zipFailed) as? [String: Double] ?? [:]
        for (id, _) in d.dictionary(forKey: Config.Key.zipRunning) as? [String: Double] ?? [:] {
            failed[id] = Date().timeIntervalSince1970
        }
        d.set(failed, forKey: Config.Key.zipFailed)
        d.removeObject(forKey: Config.Key.zipRunning)
        let n = cache.purge(partials: true)
        if n > 0 { log.info("folder zips: \(n) stale cache batch(es) removed") }
    }

    func state(of id: String) -> State? { lock.withLock { byItem[id].flatMap { jobs[$0]?.state } } }

    // MARK: - fetchContents

    /// The file for `id` from a folder zip, at a new URL in the system's temporary directory, or nil (then the caller
    /// downloads it on its own). May wait for a zip that holds it.
    /// Third value: the file's content hash, if the cache has it (taken while unpacking).
    func content(_ id: String, progress: Progress) async -> (URL, ItemRecord, String?)? {
        guard let m = engine.manager, let tmp = try? m.temporaryDirectoryURL() else { return nil }
        let dest = tmp.appendingPathComponent(UUID().uuidString)
        func take() -> (URL, ItemRecord, String?)? {
            // Asked for no more (macOS cancelled the call): the file stays in the cache for the next call. Taken now
            // it would go to a temporary file nobody picks up, and be downloaded again.
            guard !progress.isCancelled, cache.entry(id) != nil, let r = engine.store.item(id), !r.isDir,
                  let rel = engine.store.relPath(of: id), let e = cache.takeEntry(r, rel: rel, to: dest) else { return nil }
            return (dest, r, e.hash)
        }
        if let hit = take() { return hit }
        if let r = engine.store.item(id), !r.isDir, let rel = engine.store.relPath(of: id) { consider(r, rel: rel) }
        // Another request is planning (macOS asks for 20 files at once): its zips may hold this file too.
        for _ in 0..<150 where state(of: id) == nil && lock.withLock({ planning }) {
            if progress.isCancelled { return nil }
            try? await Task.sleep(nanoseconds: 200_000_000)
        }
        guard state(of: id) != nil else { return nil }
        lock.withLock {                                    // asked for now: its zip goes first
            if let k = byItem[id], jobs[k]?.state == .queued, let i = queue.firstIndex(of: k), i > 0 {
                queue.remove(at: i); queue.insert(k, at: 0)
            }
        }
        let deadline = Date().addingTimeInterval(Self.maxWait)
        while state(of: id) != nil {
            if progress.isCancelled || Date() > deadline { return nil }
            try? await Task.sleep(nanoseconds: 200_000_000)
        }
        return take()
    }

    // MARK: - Planning

    /// "Always Keep on This Mac" on a folder: plan its zips now, before macOS asks for the files.
    func pinned(_ ids: [String]) {
        Task.detached(priority: .utility) { [self] in
            for id in ids {
                guard let r = engine.store.item(id), r.isDir, id != Store.rootID else { continue }
                plan(r, pinned: true)
            }
        }
    }

    /// A request for `r`: is it part of a folder download?
    private func consider(_ r: ItemRecord, rel: String) {
        let now = Date().timeIntervalSince1970
        housekeeping(now)
        if let top = pinnedFolder(above: r) { plan(top, pinned: true); return }
        let folder = parentPath(rel)
        let common: String? = lock.withLock {
            recent.append((now, folder))
            recent.removeAll { now - $0.t > Self.burstWindow }
            guard recent.count >= Self.burst else { return nil }
            return FolderZip.commonFolder(recent.map(\.folder))
        }
        guard let common, !common.isEmpty, let id = engine.store.id(forRel: common), let top = engine.store.item(id) else { return }
        plan(top, pinned: false)
    }

    /// The pinned folder `r` is kept on the Mac through, if any ("Keep Only in Cloud" on the way up ends it).
    private func pinnedFolder(above r: ItemRecord) -> ItemRecord? {
        var cur = r.parent.flatMap { engine.store.item($0) }
        var n = 0
        while let c = cur, c.id != Store.rootID, n < 512 {
            if c.lazy { return nil }
            if c.pinned { return c }
            cur = c.parent.flatMap { engine.store.item($0) }
            n += 1
        }
        return nil
    }

    private func plan(_ top: ItemRecord, pinned: Bool) {
        let now = Date().timeIntervalSince1970
        let go: Bool = lock.withLock {
            if planning || (planned[top.id].map { now - $0 < Self.replanAfter } ?? false) { return false }
            planning = true
            planned[top.id] = now
            return true
        }
        guard go else { return }
        defer { lock.withLock { planning = false } }
        guard top.id != Store.rootID, let topRel = engine.store.relPath(of: top.id) else { return }
        let bl = BlocklistStore.shared.current
        if bl.isBlocked(topRel, isDirectory: true) { return }
        let failed = Config.defaults.dictionary(forKey: Config.Key.zipFailed) as? [String: Double] ?? [:]
        // Parents before children, so a folder's block-list answer is known when its children are checked.
        let tree = engine.store.tree(of: top.id).sorted { $0.rel.utf8.lazy.filter { $0 == 47 }.count < $1.rel.utf8.lazy.filter { $0 == 47 }.count }
        let cachedIDs = Set(cache.ids)
        let queuedIDs: Set<String> = lock.withLock { Set(byItem.keys) }
        var blockedDir: [String: Bool] = [top.id: false]
        var nodes: [ZipPlanner.Node] = []
        var info: [String: (r: ItemRecord, rel: String)] = [top.id: (top, topRel)]
        for (r, rel) in tree {
            let parentBlocked = blockedDir[r.parent ?? ""] ?? false
            let blocked = bl.isBlocked(rel, isDirectory: r.isDir, parentBlocked: parentBlocked)
            if r.isDir { blockedDir[r.id] = blocked }
            info[r.id] = (r, rel)
            let want = !r.isDir && !blocked && !r.materialized && !cachedIDs.contains(r.id) && !queuedIDs.contains(r.id)
                && !r.etag.isEmpty
            nodes.append(.init(id: r.id, parent: r.parent ?? "", name: r.name, isDir: r.isDir, size: r.size, want: want,
                               blocked: blocked))
        }
        nodes.append(.init(id: top.id, parent: top.parent ?? "", name: top.name, isDir: true, size: top.size, want: false,
                           blocked: false))
        var added = 0
        for j in ZipPlanner.plan(top: top.id, nodes: nodes) {
            guard let (f, fRel) = info[j.folderID], f.id != Store.rootID else { continue }
            if let t = failed[f.id], now - t < 3600 { continue }       // failed lately: per-file for now
            var expected: [String: (id: String, entry: ZipCache.Entry)] = [:]
            var clash = Set<String>()
            for id in j.ids {
                guard let (r, rel) = info[id], rel.hasPrefix(fRel + "/") else { continue }
                let inner = FolderZip.norm(String(rel.dropFirst(fRel.count + 1)))
                // Two files whose names differ only in Unicode form (é composed / decomposed) are one name in the
                // zip's lookup: either could get the other's bytes. Neither goes in; they download one by one.
                if expected[inner] != nil || clash.contains(inner) { expected[inner] = nil; clash.insert(inner); continue }
                expected[inner] = (id, ZipCache.Entry(rel: rel, size: r.size, etag: r.etag, mtime: r.mtime))
            }
            let key = f.id + (j.files.map { "|" + String($0.joined(separator: "/").hashValue) } ?? "")
            let job = Job(key: key, folderID: f.id, folderRel: fRel, name: f.name, files: j.files, bytes: j.bytes,
                          pinned: pinned, expected: expected)
            let ok: Bool = lock.withLock {
                guard jobs[key] == nil else { return false }
                jobs[key] = job
                queue.append(key)
                for x in expected.values where byItem[x.id] == nil { byItem[x.id] = key }
                return true
            }
            if ok { added += 1 }
        }
        if added > 0 {
            log.info("folder zips: \(added) planned for \(topRel, privacy: .public)\(pinned ? " (pinned)" : "")")
            startWorker()
        }
    }

    // MARK: - Running the zips (one at a time: one stream is the point)

    private func startWorker() {
        let go: Bool = lock.withLock {
            if working { return false }
            working = true
            return true
        }
        guard go else { return }
        Task.detached(priority: .utility) { [self] in
            while let job = next() {
                setRunning(job.folderID, true)
                let outcome = await run(job)
                setRunning(job.folderID, false)
                if outcome == .failed {
                    var failed = Config.defaults.dictionary(forKey: Config.Key.zipFailed) as? [String: Double] ?? [:]
                    let now = Date().timeIntervalSince1970
                    failed = failed.filter { now - $0.value < 3600 }
                    failed[job.folderID] = now
                    Config.defaults.set(failed, forKey: Config.Key.zipFailed)
                }
                lock.withLock {
                    jobs[job.key] = nil
                    for x in job.expected.values where byItem[x.id] == job.key { byItem[x.id] = nil }
                }
            }
        }
    }

    private func next() -> Job? {
        lock.withLock {
            guard !queue.isEmpty else { working = false; return nil }
            let k = queue.removeFirst()
            jobs[k]?.state = .running
            return jobs[k]
        }
    }

    private func setRunning(_ folderID: String, _ on: Bool) {
        var d = Config.defaults.dictionary(forKey: Config.Key.zipRunning) as? [String: Double] ?? [:]
        d[folderID] = on ? Date().timeIntervalSince1970 : nil
        Config.defaults.set(d, forKey: Config.Key.zipRunning)
    }

    private enum Outcome { case cached, skipped, failed }

    /// Downloads, checks and unpacks one zip into the cache. `skipped` (not now: disk, cache full, the listing is
    /// catching up) and `failed` (no zip for this folder for an hour) leave its files to per-file downloads.
    private func run(_ job: Job) async -> Outcome {
        let store = engine.store, dav = engine.dav
        // Uploads first: a zip is hundreds of MB to GBs from a home server that is busy taking the new files. Waits
        // for a pause in them, but at most `uploadsFirst`: then it goes anyway (one stream, through TransferGate like
        // any transfer). 4.5.3 waited without a limit: on a Mac that keeps sending files (a big backlog, apps that
        // save all day) no zip ever started, and every file asked for from such a folder, one the user opens
        // included, sat `maxWait` (15 minutes) before it downloaded on its own.
        if engine.uploads.busy {
            log.notice("folder zip waits while files upload: \(job.folderRel, privacy: .public)")
            let until = Date().addingTimeInterval(Self.uploadsFirst)
            while engine.uploads.busy, Date() < until { try? await Task.sleep(nanoseconds: 5_000_000_000) }
        }
        // Room in the cache: macOS takes files out as it goes; wait a little, else leave this one to per-file.
        for _ in 0..<30 where cache.bytes + job.bytes > Self.maxCacheBytes {
            try? await Task.sleep(nanoseconds: 2_000_000_000)
        }
        guard cache.bytes + job.bytes <= Self.maxCacheBytes else {
            log.info("folder zip skipped, cache full: \(job.folderRel, privacy: .public)")
            return .skipped
        }
        let free = FolderZip.freeSpace(at: Config.container)
        guard FolderZip.enoughSpace(for: job.bytes, free: free) else {
            log.error("folder zip skipped, not enough free disk space for \(job.bytes) bytes: \(job.folderRel, privacy: .public)")
            return .skipped
        }
        // What we know of the folder must be current: listed, and the same version the server has now.
        guard let f = store.item(job.folderID), store.relPath(of: job.folderID) == job.folderRel,
              store.staleFolders(under: job.folderID) == 0 else { return .skipped }
        let path = engine.full(job.folderRel)
        let key = "zip:\(job.key)"
        var dir: URL?
        let p = Progress(totalUnitCount: max(job.bytes, 1))
        let started = Date()
        engine.transfers.begin(key, kind: "download", name: "\(job.name) (\(job.expected.count) files in one zip)",
                               total: job.bytes, progress: p)
        do {
            try await engine.ensureReachable()
            let before = try await dav.stat(path)
            guard before.fileID == f.id, before.etag == f.etag else {
                engine.transfers.drop(key)
                log.info("folder zip skipped, the folder changed on the server: \(job.folderRel, privacy: .public)")
                return .skipped
            }
            let d = try cache.newBatch()
            dir = d
            let zip = d.appendingPathComponent(".archive.zip")
            _ = try await dav.downloadZip(path, files: job.files, to: zip, progress: p)
            let zipBytes = engine.fileInfo(zip).0
            // Changed while it streamed: some files may be newer or older than listed. Don't trust any of it.
            let after = try await dav.stat(path)
            guard after.etag == before.etag else { throw DAVError.preconditionFailed }
            let bl = BlocklistStore.shared.current
            let rel = job.folderRel
            let expected = job.expected
            let requested = Set((job.files ?? []).map(FolderZip.norm))
            let prefix = job.files == nil ? f.name + "/" : ""
            let ex: FolderZip.Extracted = try await withCheckedThrowingContinuation { cont in
                DispatchQueue.global(qos: .utility).async {
                    defer { try? FileManager.default.removeItem(at: zip) }       // the zip goes as soon as it's unpacked
                    cont.resume(with: Result {
                        try FolderZip.extract(zip: zip, into: d, prefix: prefix, requested: requested,
                                              blocked: { bl.isBlocked(joinPath(rel, $0), isDirectory: false) },
                                              want: { p, size in expected[p].flatMap { $0.entry.size == size ? $0.id : nil } })
                    })
                }
            }
            var entries: [String: ZipCache.Entry] = [:]
            for (id, inner) in ex.files {
                if let x = expected[inner], x.id == id { var e = x.entry; e.hash = ex.hashes[id]; entries[id] = e }
            }
            try cache.commit(d, folder: rel, entries: entries, pinned: job.pinned)
            dir = nil
            p.completedUnitCount = p.totalUnitCount
            engine.transfers.end(key, error: nil)
            let secs = max(Date().timeIntervalSince(started), 0.001)
            log.notice("""
                folder zip \(rel, privacy: .public): \(entries.count) of \(expected.count) files cached, \
                \(ex.skippedBlocked) blocked left out, \(ex.skippedOther) other left out, \(zipBytes) bytes in \
                \(String(format: "%.1f", secs), privacy: .public) s
                """)
            // macOS takes the files of a pinned folder a few at a time on its own; the app asks it for the cached
            // ones in chunks (App/DownloadPump.swift), so they leave the cache in minutes.
            if job.pinned { Notify.post(Notify.changed) }
            return .cached
        } catch {
            if let dir { cache.discard(dir) }
            engine.transfers.drop(key)
            log.error("folder zip failed for \(job.folderRel, privacy: .public): \(String(describing: error), privacy: .public); files download one by one")
            // Offline or busy for a moment: try a zip again at the next plan. A bad zip or a folder that keeps
            // changing: per-file for an hour.
            if engine.isOffline(error) || (error as? DAVError).map({ if case .cancelled = $0 { return true }; return false }) == true {
                return .skipped
            }
            return .failed
        }
    }

    /// Expired cache batches go (every 5 minutes at most).
    private func housekeeping(_ now: Double) {
        let go: Bool = lock.withLock {
            guard now - purgedAt > 300 else { return false }
            purgedAt = now
            planned = planned.filter { now - $0.value < Self.replanAfter }
            return true
        }
        if go { cache.purge(now: now) }
    }
}
