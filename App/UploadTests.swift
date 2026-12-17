import Foundation

/// Tests of "Upload to Cloud…" (App/Uploader.swift) against a server made of plain values and a made-up folder in
/// the temporary directory: no network, no Keychain, no defaults. Run by tools/meter-tests.
///
/// The server stand-in answers as Nextcloud does for the calls the upload makes: 405 (already exists) for a folder
/// that is there, 409 for a folder or file whose parent is missing, 412 for a new file whose name is taken.
enum UploadTests {
    final class Server: UploadServer {
        struct File { var size: Int64; var mtime: Double }
        private let lock = NSLock()
        private var _files: [String: File] = [:]
        private var _folders: Set<String> = [""]            // "" = the top of the account
        private var _calls: [String] = []                   // "MKCOL /a", "LIST /a", "PUT /a/b", in order
        private var _once: [String: Error] = [:]            // path -> the error its next PUT gets
        private var _always: (String) -> Error? = { _ in nil }
        private var _accounts: [String?] = []               // WebDAV.workAccount at each call

        private func locked<T>(_ f: () throws -> T) rethrows -> T { lock.lock(); defer { lock.unlock() }; return try f() }
        var files: [String: File] { locked { _files } }
        var calls: [String] { locked { _calls } }
        var accounts: [String?] { locked { _accounts } }
        func forget() { locked { _calls = []; _accounts = [] } }
        func addFolder(_ p: String) { locked { _ = _folders.insert(p) } }
        func failOnce(_ path: String, _ e: Error) { locked { _once[path] = e } }
        func failAlways(_ f: @escaping (String) -> Error?) { locked { _always = f } }

        private func entry(_ path: String, dir: Bool, size: Int64 = 0, mtime: Double = 0) -> DAVEntry {
            DAVEntry(path: path, fileID: "1", etag: "e", isDirectory: dir, size: size, mtime: mtime, permissions: "RGDNVW")
        }

        func mkcol(_ path: String) async throws {
            try locked {
                _calls.append("MKCOL " + path)
                _accounts.append(WebDAV.workAccount)
                guard _folders.contains(parentPath(path)) else { throw DAVError.conflict }
                guard !_folders.contains(path), _files[path] == nil else { throw DAVError.alreadyExists }
                _folders.insert(path)
            }
        }

        func list(_ path: String) async throws -> [DAVEntry] {
            try locked {
                _calls.append("LIST " + path)
                _accounts.append(WebDAV.workAccount)
                guard _folders.contains(path) else { throw DAVError.notFound }
                var out = [entry(path, dir: true)]
                for f in _folders where f != path && parentPath(f) == path { out.append(entry(f, dir: true)) }
                for (p, f) in _files where parentPath(p) == path { out.append(entry(p, dir: false, size: f.size, mtime: f.mtime)) }
                return out
            }
        }

        func stat(_ path: String) async throws -> DAVEntry {
            try locked {
                if let f = _files[path] { return entry(path, dir: false, size: f.size, mtime: f.mtime) }
                guard _folders.contains(path) else { throw DAVError.notFound }
                return entry(path, dir: true)
            }
        }

        func create(file: URL, at path: String, size: Int64, mtime: Date?, progress: Progress?) async throws {
            try locked {
                _calls.append("PUT " + path)
                _accounts.append(WebDAV.workAccount)
                if let e = _once.removeValue(forKey: path) { throw e }
                if let e = _always(path) { throw e }
                guard _folders.contains(parentPath(path)) else { throw DAVError.conflict }
                guard _files[path] == nil, !_folders.contains(path) else { throw DAVError.preconditionFailed }
                let data = try Data(contentsOf: file)       // the bytes are read from the source, as the real upload does
                _files[path] = File(size: Int64(data.count), mtime: floor(mtime?.timeIntervalSince1970 ?? 0))
            }
        }
    }

    static func run() -> Int32 {
        var bad: Int32 = 0
        func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
        let fm = FileManager.default
        let top = fm.temporaryDirectory.appendingPathComponent("cs-upload-tests-\(getpid())")
        try? fm.removeItem(at: top)
        defer { try? fm.removeItem(at: top) }
        let drive = top.appendingPathComponent("drive")
        func write(_ rel: String, _ text: String) {
            let u = drive.appendingPathComponent(rel)
            try? fm.createDirectory(at: u.deletingLastPathComponent(), withIntermediateDirectories: true)
            try? Data(text.utf8).write(to: u)
        }
        // Swift's == takes "e" + accent and "é" for equal: the form of a name shows only in its bytes.
        func bytes(_ s: String) -> [UInt8] { Array(s.utf8) }
        func made(_ server: Server, _ call: String) -> Bool { server.calls.contains { bytes($0) == bytes(call) } }
        let report = top.appendingPathComponent("upload-failures.txt")
        func reportText() -> String { (try? String(contentsOf: report, encoding: .utf8)) ?? "" }
        func uploader(_ server: Server, root: String = "") -> Uploader {
            Uploader(server: server, root: { root }, patterns: { [".DS_Store", "node_modules", "*.log"] }, report: { report },
                     account: { "ann" })
        }
        /// Runs one upload to its end (at most 60 s).
        func upload(_ up: Uploader, _ sources: [String], to dest: String = "") -> Bool {
            let done = DispatchSemaphore(value: 0)
            up.onFinish = { done.signal() }
            up.start(sources: sources.map { drive.appendingPathComponent($0) }, destRel: dest)
            return done.wait(timeout: .now() + 60) == .success
        }

        // A drive as an old Mac or a camera writes it: names with "e" + accent (decomposed), not "é".
        let cafe = "Cafe\u{301}", ete = "Fotos e\u{301}te\u{301}"
        write("Trip/\(cafe).txt", "coffee")
        write("Trip/\(ete)/a.jpg", "jpg")
        write("Trip/.DS_Store", "x")
        write("Trip/node_modules/x/i.js", "x")
        write("Trip/trace.log", "x")
        write("single.txt", "one")
        try? fm.createSymbolicLink(at: drive.appendingPathComponent("Trip/link"), withDestinationURL: drive.appendingPathComponent("single.txt"))
        let onDisk = (try? fm.contentsOfDirectory(atPath: drive.appendingPathComponent("Trip").path)) ?? []
        ok(onDisk.contains { bytes($0) == bytes(cafe + ".txt") }, "upload: the made-up drive really holds a name in decomposed form")

        // 1. A folder and a file: names go up in the composed form (NFC), blocked names and links stay behind.
        let server = Server()
        var up = uploader(server)
        ok(upload(up, ["Trip", "single.txt"]), "upload: a folder and a file finish")
        ok(made(server, "MKCOL /Trip") && made(server, "MKCOL /Trip/Fotos \u{e9}t\u{e9}"), "upload: folders are made, names in NFC")
        ok(made(server, "PUT /Trip/Caf\u{e9}.txt") && made(server, "PUT /Trip/Fotos \u{e9}t\u{e9}/a.jpg") && made(server, "PUT /single.txt"),
           "upload: files are sent, names in NFC")
        ok(!server.calls.contains { bytes($0).contains(0xCC) }, "upload: no name reaches the server in decomposed form")
        ok(!server.calls.contains { $0.contains(".DS_Store") || $0.contains("node_modules") || $0.contains("trace.log") || $0.contains("link") },
           "upload: blocked names and links are not sent")
        ok(up.counts.sent == 3 && up.counts.blocked == 4 && up.counts.failed == 0 && up.counts.existing == 0,
           "upload: counts are 3 sent, 4 blocked (was \(up.counts))")
        ok(up.summary == "Upload done: 3 sent, 4 blocked", "upload: the summary says so (was \(up.summary ?? "nil"))")
        ok(server.files["/Trip/Caf\u{e9}.txt"]?.size == 6 && !fm.fileExists(atPath: report.path), "upload: the bytes arrived, no failure list")
        // Every call is marked as the work of the account that started the upload: after "Change Account…" the real
        // server calls refuse it (WebDAV.makeRequest). Until 4.5.18 the calls had no mark and went out under the new login.
        ok(server.accounts.count == server.calls.count && server.accounts.count >= 6 && server.accounts.allSatisfy { $0 == "ann" },
           "upload: every folder, listing and file is the work of the account that started it (was \(Set(server.accounts.map { $0 ?? "none" })))")

        // 2. The same again (an upload that was stopped and started again): nothing is sent twice.
        server.forget()
        up = uploader(server)
        ok(upload(up, ["Trip", "single.txt"]), "resume: finishes")
        // The files in the folder are known from its listing. The loose file is in no listed folder: its create-only
        // PUT is refused (412), and its size and date on the server say that it is this very file.
        ok(up.counts.existing == 3 && up.counts.sent == 0 && up.counts.failed == 0
           && server.calls.filter { !$0.hasPrefix("LIST ") } == ["PUT /single.txt"] && server.files.count == 3,
           "resume: files of the same size and date are not sent again (was \(up.counts), \(server.calls.filter { !$0.hasPrefix("LIST") }))")

        // 3. Another file of the same name: both are kept, the new one under a conflict name.
        write("single.txt", "one, changed on the drive")
        write("Trip/\(cafe).txt", "coffee, changed on the drive")
        server.forget()
        up = uploader(server)
        ok(upload(up, ["Trip", "single.txt"]), "conflict: finishes")
        let copy = "/" + conflictName("single.txt")
        ok(server.files["/single.txt"]?.size == 3 && server.files[copy]?.size == 25 && up.counts.sent == 2 && up.counts.failed == 0,
           "conflict: the server's file stays, the drive's file goes up as \(copy) (was \(up.counts))")
        ok(made(server, "PUT /Trip/" + conflictName("Caf\u{e9}.txt")) && server.files["/Trip/Caf\u{e9}.txt"]?.size == 6,
           "conflict: the copy of a name in decomposed form is named in NFC too")

        // 4. The conflict copy is refused for a reason of its own: the failure list gives that reason.
        write("single.txt", "one, changed once more")
        server.failAlways { $0.contains("(conflict") ? DAVError.insufficientStorage : nil }
        up = uploader(server)
        ok(upload(up, ["single.txt"]), "refused copy: finishes")
        ok(up.counts.failed == 1 && up.counts.sent == 0 && up.summary == "Upload done: 0 sent, 1 failed", "refused copy: counted as failed (was \(up.summary ?? "nil"))")
        ok(reportText().contains("/single.txt\t22\t\(DAVError.insufficientStorage)") && !reportText().contains("no free conflict name"),
           "refused copy: the list of failures gives the server's reason, not \"no free conflict name\" (was \(reportText()))")
        server.failAlways { _ in nil }

        // 5. A destination whose folders are missing, below a sync root that is not the top of the account.
        let deep = Server()
        deep.addFolder("/Sync")
        up = uploader(deep, root: "/Sync")
        ok(upload(up, ["single.txt"], to: "New/Deep"), "destination: finishes")
        ok(deep.calls.filter { $0.hasPrefix("MKCOL") } == ["MKCOL /Sync/New", "MKCOL /Sync/New/Deep"] && deep.files["/Sync/New/Deep/single.txt"] != nil,
           "destination: every missing folder is made, top down, and the file lands in it (was \(deep.calls))")
        ok(!fm.fileExists(atPath: report.path), "destination: a run without failures removes the old failure list")

        // 6. A file the server could not take at first is tried once more at the end.
        let busy = Server()
        busy.failOnce("/single.txt", DAVError.busy("HTTP 503"))
        up = uploader(busy)
        ok(upload(up, ["single.txt"]), "retry: finishes")
        ok(up.counts.sent == 1 && up.counts.failed == 0 && busy.calls.filter { $0 == "PUT /single.txt" }.count == 2,
           "retry: sent at the second try, not counted as failed (was \(up.counts), \(busy.calls))")

        // 7. A source that is gone (the drive was pulled): no empty file is made on the server.
        let gone = Server()
        up = uploader(gone)
        ok(upload(up, ["not-there.txt"]), "source gone: finishes")
        ok(up.counts.failed == 1 && gone.files.isEmpty && !gone.calls.contains { $0.hasPrefix("PUT ") } && reportText().contains("source not readable"),
           "source gone: failed with its reason, nothing sent (was \(up.counts), \(gone.calls))")

        // 8. A folder of the drive that cannot be listed: the upload does not end as "done" with nothing failed.
        write("Locked/ok.txt", "fine")
        write("Locked/secret/a.txt", "not sent")
        let secret = drive.appendingPathComponent("Locked/secret")
        chmod(secret.path, 0)
        defer { chmod(secret.path, 0o755) }                 // so that the made-up drive can be removed
        if (try? fm.contentsOfDirectory(atPath: secret.path)) != nil {
            print("ok   unreadable folder: not checked, this user (root) can read every folder")
        } else {
            let locked = Server()
            up = uploader(locked)
            ok(upload(up, ["Locked"]), "unreadable folder: finishes")
            ok(locked.files["/Locked/ok.txt"] != nil && locked.files["/Locked/secret/a.txt"] == nil,
               "unreadable folder: the rest of the drive is sent")
            ok(up.counts.sent == 1 && up.counts.failed == 1 && up.total == 2 && up.summary == "Upload done: 1 sent, 1 failed",
               "unreadable folder: counted as failed, not passed over (was \(up.summary ?? "nil"), \(up.counts))")
            ok(reportText().contains("/Locked/secret\t0\tcould not be read"),
               "unreadable folder: the list of failures names it (was \(reportText()))")
        }
        return bad
    }
}
