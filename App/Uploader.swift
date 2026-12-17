import Foundation

/// What "Upload to Cloud…" needs of the server. The app gives it WebDAV; the tests give a stand-in.
protocol UploadServer {
    func mkcol(_ path: String) async throws
    /// The folder and what is directly in it (PROPFIND depth 1).
    func list(_ path: String) async throws -> [DAVEntry]
    func stat(_ path: String) async throws -> DAVEntry
    /// Sends the file as a new one: an item of that name on the server is never replaced (`preconditionFailed`).
    func create(file: URL, at path: String, size: Int64, mtime: Date?, progress: Progress?) async throws
}

struct WebDAVUploads: UploadServer {
    func mkcol(_ path: String) async throws { try await WebDAV.shared.mkcol(path) }
    func list(_ path: String) async throws -> [DAVEntry] { try await WebDAV.shared.propfind(path, depth: 1) }
    func stat(_ path: String) async throws -> DAVEntry { try await WebDAV.shared.stat(path) }
    func create(file: URL, at path: String, size: Int64, mtime: Date?, progress: Progress?) async throws {
        _ = try await WebDAV.shared.upload(file: file, to: path, size: size, mtime: mtime, ifMatch: nil, createOnly: true,
                                           progress: progress)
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

    init(server: UploadServer = WebDAVUploads(), root: @escaping () -> String = { Config.remoteRoot },
         patterns: @escaping () -> [String] = { Blocklist.load() },
         report: @escaping () -> URL = { Config.container.appendingPathComponent("upload-failures.txt") },
         account: @escaping () -> String? = { Config.userID }) {
        self.server = server
        syncRoot = root
        self.patterns = patterns
        reportFile = report
        self.account = account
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
            _bytesTotal = 0; bytesDone = 0; failedJobs = []; unread = []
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

    private func upload(_ job: Job) async {
        if Task.isCancelled { return }
        // The size and date as they are now: the walk may be hours old (a big drive), and the file may have grown. A
        // stale size went out as OC-Total-Length (and, for a big file, cut the upload at the old size).
        var j = job
        if let v = try? job.url.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey]) {
            if let n = v.fileSize { j = Job(url: job.url, remote: job.remote, size: Int64(n), mtime: v.contentModificationDate ?? job.mtime) }
        }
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
        let p = Progress(totalUnitCount: max(j.size, 1))
        locked { inflight[ObjectIdentifier(p)] = p }
        defer { locked { _ = inflight.removeValue(forKey: ObjectIdentifier(p)) } }
        let dav = server
        do {
            try await dav.create(file: j.url, at: j.remote, size: j.size, mtime: j.mtime, progress: p)
            count(done: 1, bytes: j.size)
        } catch DAVError.preconditionFailed {
            // Already on the server: the same size and date = this file from an earlier run, skip. Otherwise keep both.
            if let e = try? await dav.stat(j.remote), !e.isDirectory,
               Store.alreadyUploaded(serverSize: e.size, serverMtime: e.mtime, size: j.size, mtime: j.mtime) {
                count(existing: 1, bytes: j.size); return
            }
            let parent = parentPath(j.remote)
            var why = "no free conflict name"
            for n in 1...20 {
                let target = parent + "/" + conflictName(j.url.lastPathComponent.precomposedStringWithCanonicalMapping, n: n)
                do {
                    try await dav.create(file: j.url, at: target, size: j.size, mtime: j.mtime, progress: nil)
                    count(done: 1, bytes: j.size)
                    return
                } catch DAVError.preconditionFailed {
                    continue
                } catch {
                    why = "\(error)"         // the real reason (server busy, no space…), not "no free name"
                    break
                }
            }
            fail(j, why)
        } catch {
            fail(j, "\(error)")
        }
    }
}
