import Foundation

/// What "Upload to Cloud…" needs of the server. The app gives it WebDAV; the tests give a stand-in.
protocol UploadServer {
    func mkcol(_ path: String) async throws
    /// The folder and what is directly in it (PROPFIND depth 1).
    func list(_ path: String) async throws -> [DAVEntry]
    func stat(_ path: String) async throws -> DAVEntry
    /// Sends the file; returns the ETag the server gave it ("" if none). `replacing` nil: as a new one, an item of that name
    /// on the server is never replaced. Else it replaces exactly the version with that ETag. `preconditionFailed` if not so.
    func put(file: URL, at path: String, size: Int64, mtime: Date?, replacing: String?, progress: Progress?) async throws -> String
    /// The server's file at `path` (of the same size) has the very bytes of `file`. Throws when that can't be found out.
    func holds(_ file: URL, at path: String, size: Int64) async throws -> Bool
}

struct WebDAVUploads: UploadServer {
    func mkcol(_ path: String) async throws { try await WebDAV.shared.mkcol(path) }
    func list(_ path: String) async throws -> [DAVEntry] { try await WebDAV.shared.propfind(path, depth: 1) }
    func stat(_ path: String) async throws -> DAVEntry { try await WebDAV.shared.stat(path) }
    func put(file: URL, at path: String, size: Int64, mtime: Date?, replacing: String?, progress: Progress?) async throws -> String {
        try await WebDAV.shared.upload(file: file, to: path, size: size, mtime: mtime, ifMatch: replacing, createOnly: replacing == nil,
                                       progress: progress)
    }
    func holds(_ file: URL, at path: String, size: Int64) async throws -> Bool {
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: tmp) }
        guard FolderZip.roomForFile(size, free: FolderZip.freeSpace(at: tmp.deletingLastPathComponent())) else {
            throw DAVError.local("A file of this name and size is on the server, and there is no room on this Mac to compare the two.")
        }
        _ = try await WebDAV.shared.download(path, to: tmp, progress: nil)
        return try Uploader.sameBytes(file, tmp)
    }
}

/// "Upload to Cloud…": streams files/folders (e.g. from a USB drive) straight to the server.
/// Nothing is copied to this Mac; the new items show up in Finder as cloud-only.
final class Uploader {
    private struct Job { let url: URL; let remote: String; let size: Int64; let mtime: Date? }

    private let server: UploadServer
    private let syncRoot: () -> String          // the server folder that is the top of the sync ("" = the account)
    private let patterns: () -> [String]        // the block list
    private let reportFile: () -> URL           // where the files that failed are listed
    private let account: () -> String?          // the user ID that is signed in (nil in tests: no account)
    private let pauses: [Double]                // seconds between the tries of a file while the server can't be reached

    init(server: UploadServer = WebDAVUploads(), root: @escaping () -> String = { Config.remoteRoot },
         patterns: @escaping () -> [String] = { Blocklist.load() },
         report: @escaping () -> URL = { Config.container.appendingPathComponent("upload-failures.txt") },
         account: @escaping () -> String? = { Config.userID },
         pauses: [Double] = [5, 15, 30] + Array(repeating: 60, count: 30)) {
        self.server = server
        syncRoot = root
        self.patterns = patterns
        reportFile = report
        self.account = account
        self.pauses = pauses
    }

    private let lock = NSLock()
    private var _running = false
    private var _total = 0, _done = 0, _existing = 0, _blocked = 0, _failed = 0
    private var _current = ""
    private var _summary: String?
    private var bytesDone: Int64 = 0
    private var _bytesTotal: Int64 = 0
    private var inflight: [ObjectIdentifier: Progress] = [:]
    private var known: [String: (size: Int64, mtime: Double)] = [:]   // files already on the server (resume), by key()
    private var failedJobs: [(job: Job, reason: String)] = []
    /// Folders (or items) of the source that could not be read: what is in them was not uploaded. Until 4.5.18 the
    /// walk passed over them without a word and the upload ended as "done" with nothing failed.
    private var unread: [(remote: String, reason: String)] = []
    /// What this run sent of a file that changed meanwhile: path on the server -> its ETag. The next try replaces it.
    private var outdated: [String: String] = [:]
    private var gaveUp = false                  // a file waited for the server in vain: the next ones don't wait too
    private var task: Task<Void, Never>?

    var onChange: (() -> Void)?
    var onFinish: (() -> Void)?

    private func locked<T>(_ f: () -> T) -> T { lock.lock(); defer { lock.unlock() }; return f() }

    var running: Bool { locked { _running } }
    var total: Int { locked { _total } }
    var finished: Int { locked { _done + _existing + _failed } }
    var current: String { locked { _current } }
    var summary: String? { locked { _summary } }
    var counts: (sent: Int, existing: Int, blocked: Int, failed: Int) { locked { (_done, _existing, _blocked, _failed) } }
    var remaining: Int { locked { max(0, _total - _done - _existing - _failed) } }
    /// Files being sent right now, and how much of them is done (1.0 = one whole file).
    var sending: (count: Int, partial: Double) { locked { (inflight.count, inflight.values.reduce(0) { $0 + $1.fractionCompleted }) } }
    var bytesTotal: Int64 { locked { _bytesTotal } }
    /// Monotonic byte counter (for the speed display).
    var bytesSent: Int64 {
        locked { bytesDone + inflight.values.reduce(0) { $0 + Int64($1.fractionCompleted * Double($1.totalUnitCount)) } }
    }

    func start(sources: [URL], destRel: String) {
        let ok: Bool = locked {
            if _running { return false }
            _running = true; _total = 0; _done = 0; _existing = 0; _blocked = 0; _failed = 0; _current = "Preparing…"; _summary = nil
            _bytesTotal = 0; bytesDone = 0; failedJobs = []; unread = []; outdated = [:]; gaveUp = false
            return true
        }
        guard ok else { return }
        onChange?()
        // The upload is the work of the account that is signed in now: after "Change Account…" no file of it goes
        // to the new account (WebDAV.makeRequest), also not in the moment before `cancel` reaches it.
        let mine = account()
        task = Task.detached(priority: .utility) { [weak self] in
            await WebDAV.$workAccount.withValue(mine) { await self?.run(sources: sources, destRel: destRel) }
        }
    }

    func cancel() { task?.cancel() }

    private func count(done: Int = 0, existing: Int = 0, blocked: Int = 0, failed: Int = 0, bytes: Int64 = 0) {
        locked { _done += done; _existing += existing; _blocked += blocked; _failed += failed; bytesDone += bytes }
        onChange?()
    }

    private func run(sources: [URL], destRel: String) async {
        let bl = Blocklist(patterns: patterns())
        let root = syncRoot()
        func full(_ rel: String) -> String { rel.isEmpty ? root : root + "/" + rel }
        let keys: [URLResourceKey] = [.isDirectoryKey, .isSymbolicLinkKey, .fileSizeKey, .contentModificationDateKey]
        var dirs: [String] = []
        var jobs: [Job] = []
        var scoped: [URL] = []

        // 1. Walk the sources. Blocked folders are skipped without looking inside.
        for src in sources {
            if src.startAccessingSecurityScopedResource() { scoped.append(src) }
            let v = try? src.resourceValues(forKeys: Set(keys))
            let isDir = v?.isDirectory ?? false
            // Names go to the server in NFC, as the extension sends them: a drive formatted as HFS+ gives "é" as
            // "e" + accent, which the block list did not match and other devices may show as another name.
            let baseRel = joinPath(destRel, src.lastPathComponent.precomposedStringWithCanonicalMapping)
            if v?.isSymbolicLink == true || bl.isBlocked(baseRel, isDirectory: isDir) || Blocklist.serverRefuses(src.lastPathComponent) {
                count(blocked: 1); continue
            }
            if !isDir {
                jobs.append(Job(url: src, remote: full(baseRel), size: Int64(v?.fileSize ?? 0), mtime: v?.contentModificationDate))
                continue
            }
            dirs.append(baseRel)
            let baseCount = src.standardizedFileURL.pathComponents.count
            // A folder that cannot be listed (no permission, a drive that gives read errors) is counted as failed
            // and named in the failure list; the walk goes on with the rest.
            let unreadable: (URL, Error) -> Bool = { [weak self] url, error in
                let below = url.standardizedFileURL.pathComponents.dropFirst(baseCount).joined(separator: "/")
                    .precomposedStringWithCanonicalMapping
                self?.failUnread(full(joinPath(baseRel, below)), "could not be read (\(error.localizedDescription)): what is in it was not uploaded")
                return true
            }
            guard let en = FileManager.default.enumerator(at: src, includingPropertiesForKeys: keys, options: [],
                                                          errorHandler: unreadable) else {
                failUnread(full(baseRel), "could not be read: what is in it was not uploaded")
                continue
            }
            while let u = en.nextObject() as? URL {
                if Task.isCancelled { break }
                let uv = try? u.resourceValues(forKeys: Set(keys))
                let rel = joinPath(baseRel, u.standardizedFileURL.pathComponents.dropFirst(baseCount).joined(separator: "/")
                    .precomposedStringWithCanonicalMapping)
                let dir = uv?.isDirectory ?? false
                if uv?.isSymbolicLink == true { count(blocked: 1); continue }
                if bl.isBlocked(rel, isDirectory: dir) || Blocklist.serverRefuses(u.lastPathComponent) {
                    count(blocked: 1)
                    if dir { en.skipDescendants() }
                    continue
                }
                if dir { dirs.append(rel) } else {
                    jobs.append(Job(url: u, remote: full(rel), size: Int64(uv?.fileSize ?? 0), mtime: uv?.contentModificationDate))
                }
            }
        }
        locked { _total = jobs.count + unread.count; _bytesTotal = jobs.reduce(0) { $0 + $1.size } }
        onChange?()

        // 2. Resuming an earlier upload? List our folders that already exist on the server, so files
        //    and folders that are already there cost no extra requests.
        locked { _current = "Checking the server…" }
        onChange?()
        let (serverFiles, serverDirs) = await serverState(dirs.map(full))
        locked { known = serverFiles }

        // 3. Missing folders, parents before children.
        // (All levels: `--upload-to /a/b/c` with a/b missing made every file fail with 409.)
        if !destRel.isEmpty { await ensureFolder(full(destRel), below: root) }
        let missing = dirs.filter { !serverDirs.contains(Self.key(full($0))) }
        for (i, d) in missing.enumerated() where !Task.isCancelled {
            locked { _current = "Creating folders (\(i + 1) of \(missing.count))" }
            onChange?()
            do { try await server.mkcol(full(d)) } catch DAVError.alreadyExists {} catch {}
        }

        // 4. Files, streamed from the source. Up to 20 run here; TransferGate (inside WebDAV.upload) lets only
        //    Config.maxTransfers send at once, so a change in Preferences applies mid-upload.
        await withTaskGroup(of: Void.self) { group in
            var it = jobs.makeIterator()
            for _ in 0..<TransferGate.range.upperBound { if let j = it.next() { group.addTask { await self.upload(j) } } }
            while await group.next() != nil {
                if Task.isCancelled { group.cancelAll(); break }
                if let j = it.next() { group.addTask { await self.upload(j) } }
            }
        }
        // 5. One more try for what failed (a request that timed out, a folder the server did not create),
        //    one file at a time, after making sure its folder exists.
        let retry: [Job] = locked { let r = failedJobs.map(\.job); failedJobs = []; _failed -= r.count; return r }
        if !retry.isEmpty { onChange?() }
        for j in retry {
            if Task.isCancelled { fail(j, "cancelled"); continue }
            await ensureFolder(parentPath(j.remote), below: root)
            await upload(j)
        }
        for s in scoped { s.stopAccessingSecurityScopedResource() }
        writeFailureReport()

        let cancelled = Task.isCancelled
        locked {
            _running = false
            _current = ""
            _summary = "\(cancelled ? "Upload cancelled" : "Upload done"): \(_done) sent"
                + (_existing > 0 ? ", \(_existing) already there" : "") + (_blocked > 0 ? ", \(_blocked) blocked" : "")
                + (_failed > 0 ? ", \(_failed) failed" : "")
        }
        onChange?()
        onFinish?()
    }

    private func fail(_ j: Job, _ reason: String) {
        locked { failedJobs.append((j, reason)) }
        count(failed: 1)
    }

    /// A part of the source that could not be read. Not tried again at the end (that try is for files).
    private func failUnread(_ remote: String, _ reason: String) {
        locked { unread.append((remote, reason)) }
        count(failed: 1)
    }

    /// Creates `path` and any missing folders above it (below the sync root). "Already exists" is fine.
    private func ensureFolder(_ path: String, below root: String) async {
        guard path.count > root.count else { return }
        var cur = root
        for part in path.dropFirst(root.count).split(separator: "/") {
            cur += "/" + part
            try? await server.mkcol(cur)
        }
    }

    /// Files that still failed, with the reason, in the App Group container (upload-failures.txt).
    private func writeFailureReport() {
        let url = reportFile()
        let lines = locked {
            failedJobs.map { "\($0.job.remote)\t\($0.job.size)\t\($0.reason)" } + unread.map { "\($0.remote)\t0\t\($0.reason)" }
        }
        if lines.isEmpty { try? FileManager.default.removeItem(at: url); return }
        try? (lines.joined(separator: "\n") + "\n").write(to: url, atomically: true, encoding: .utf8)
    }

    /// Unicode-normalized path, so names from the drive and from the server compare equal.
    private static func key(_ p: String) -> String { p.precomposedStringWithCanonicalMapping }

    /// Lists (PROPFIND depth 1, 4 at a time) each of our folders that exists on the server, top-down.
    /// Nothing below a missing folder is listed. Returns server file sizes and dates, and the existing folders.
    private func serverState(_ folders: [String]) async -> (files: [String: (size: Int64, mtime: Double)], dirs: Set<String>) {
        let all = Set(folders.map(Self.key))
        var children: [String: [String]] = [:], level: [String] = []
        for f in folders {
            let p = Self.key(parentPath(f))
            if all.contains(p) { children[p, default: []].append(f) } else { level.append(f) }
        }
        var files: [String: (size: Int64, mtime: Double)] = [:], have = Set<String>()
        while !level.isEmpty, !Task.isCancelled {
            let batch = level
            let listed: [(String, [DAVEntry]?)] = await withTaskGroup(of: (String, [DAVEntry]?).self) { group in
                var out: [(String, [DAVEntry]?)] = []
                var it = batch.makeIterator()
                for _ in 0..<4 { if let f = it.next() { group.addTask { (f, try? await self.server.list(f)) } } }
                while let r = await group.next() {
                    out.append(r)
                    if let f = it.next() { group.addTask { (f, try? await self.server.list(f)) } }
                }
                return out
            }
            var next: [String] = []
            for (f, entries) in listed {
                guard let entries else { continue }      // missing or unreadable: uploaded the normal way
                have.insert(Self.key(f))
                for e in entries where !e.isDirectory { files[Self.key(e.path)] = (e.size, e.mtime) }
                next += children[Self.key(f)] ?? []
            }
            level = next
        }
        return (files, have)
    }

    /// Size and date of a file as they are now. (Not from the URL: off the main thread it keeps the values of the walk.)
    private static func now(_ url: URL) -> (size: Int64, mtime: Date?)? {
        guard let a = try? FileManager.default.attributesOfItem(atPath: url.path), let n = a[.size] as? NSNumber else { return nil }
        return (n.int64Value, a[.modificationDate] as? Date)
    }

    /// Both files hold the same bytes.
    static func sameBytes(_ a: URL, _ b: URL) throws -> Bool {
        let x = try FileHandle(forReadingFrom: a), y = try FileHandle(forReadingFrom: b)
        defer { try? x.close(); try? y.close() }
        while true {
            let more: Bool? = try autoreleasepool {
                let p = try x.read(upToCount: 1 << 20) ?? Data(), q = try y.read(upToCount: 1 << 20) ?? Data()
                return p == q ? !p.isEmpty : nil
            }
            guard let more else { return false }
            if !more { return true }
        }
    }

    /// Sends one file and returns it as it was sent. "Cancel" stops it in the middle: before, a file of many GB went on to
    /// its end. While the server can't be reached the file waits: before, all files that were left failed within seconds.
    ///
    /// A file that is written to while it is sent arrives as half of each version. What this run just sent is then
    /// replaced, and only that (If-Match); before, it stayed under the file's name and the finished file became a conflict copy.
    private func send(_ job: Job, to path: String) async throws -> Job {
        var j = job
        for _ in 0..<3 {
            let before = Self.now(j.url)
            if let before { j = Job(url: job.url, remote: job.remote, size: before.size, mtime: before.mtime ?? job.mtime) }
            let etag = try await sendOnce(j, to: path)
            guard let before, let after = Self.now(j.url), after.size != before.size || after.mtime != before.mtime else {
                locked { outdated[path] = nil }
                return j
            }
            // Without an ETag nobody can tell our version from another's: sent again at the end, as a conflict copy.
            if etag.isEmpty { locked { outdated[path] = nil }; break }
            locked { outdated[path] = etag }
        }
        throw DAVError.local("The file changed while it was sent.")
    }

    private func sendOnce(_ j: Job, to path: String) async throws -> String {
        let p = Progress(totalUnitCount: max(j.size, 1))
        locked { inflight[ObjectIdentifier(p)] = p }
        defer { locked { _ = inflight.removeValue(forKey: ObjectIdentifier(p)) } }
        let mine = locked { outdated[path] }
        var tries = 0
        while true {
            do {
                let etag = try await withTaskCancellationHandler {
                    try await server.put(file: j.url, at: path, size: j.size, mtime: j.mtime, replacing: mine, progress: p)
                } onCancel: {
                    p.cancel()
                }
                locked { gaveUp = false }
                return etag
            } catch let e as DAVError {
                // Someone else saved in between (or our answer got lost): not ours to replace any more.
                if case .preconditionFailed = e { locked { outdated[path] = nil } }
                guard case .unreachable = e, !WebDAV.isOtherAccount(e) else { throw e }
                if tries >= pauses.count { locked { gaveUp = true } }
                if Task.isCancelled || locked({ gaveUp }) { throw e }
                locked { _current = "Waiting for the server…" }
                onChange?()
                try? await Task.sleep(nanoseconds: UInt64(pauses[tries] * 1_000_000_000))
                tries += 1
            }
        }
    }

    /// The server's item at `path` is this very file, from an earlier run: the same size and date. The date of a file from
    /// 1970 is not sent (WebDAV.takesTime), so the server has another one: then the bytes decide. Before, each run left
    /// one more conflict copy of such a file.
    private func isThere(_ j: Job, at path: String) async throws -> Bool {
        let e: DAVEntry
        do { e = try await server.stat(path) } catch DAVError.notFound { return false }
        if e.isDirectory || e.size != j.size { return false }
        if Store.alreadyUploaded(serverSize: e.size, serverMtime: e.mtime, size: j.size, mtime: j.mtime) { return true }
        if let m = j.mtime, WebDAV.takesTime(m) { return false }
        return try await server.holds(j.url, at: path, size: j.size)
    }

    private func upload(_ job: Job) async {
        if Task.isCancelled { return }
        // The size and date as they are now: the walk may be hours old (a big drive), and the file may have grown. A
        // stale size went out as OC-Total-Length (and, for a big file, cut the upload at the old size).
        func fresh() -> Job {
            guard let v = Self.now(job.url) else { return job }
            return Job(url: job.url, remote: job.remote, size: v.size, mtime: v.mtime ?? job.mtime)
        }
        var j = fresh()
        // Already on the server, the same size and date (seen in serverState): nothing to send.
        if let s = locked({ known[Self.key(j.remote)] }),
           Store.alreadyUploaded(serverSize: s.size, serverMtime: s.mtime, size: j.size, mtime: j.mtime) {
            count(existing: 1, bytes: j.size); return
        }
        // Deleted since the walk: without this check the PUT would go out with an empty body
        // and create an empty file on the server.
        guard FileManager.default.isReadableFile(atPath: j.url.path) else { fail(j, "source not readable (drive removed?)"); return }
        locked { _current = j.url.lastPathComponent }
        onChange?()
        do {
            // The file's own name, then the conflict names: a name that is taken by this very file ends it, too.
            for n in 0...20 {
                let target = n == 0 ? j.remote : parentPath(j.remote) + "/"
                    + conflictName(j.url.lastPathComponent.precomposedStringWithCanonicalMapping, n: n)
                do {
                    j = try await send(j, to: target)
                    count(done: 1, bytes: j.size)
                    return
                } catch DAVError.preconditionFailed {
                    j = fresh()
                    if try await isThere(j, at: target) { count(existing: 1, bytes: j.size); return }
                }
            }
            fail(j, "no free conflict name")
        } catch {
            if Task.isCancelled { return }          // stopped, not failed
            fail(j, "\(error)")
        }
    }
}
