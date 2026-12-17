import Foundation

/// Tests of an open live doc (App/LiveSession.swift) against a server and an editor page made of plain values: no
/// network, no web view, no Keychain. Run by tools/meter-tests.
///
/// The server stand-in answers as Nextcloud does for the calls a doc makes: 404 for a missing file, 412 for a save
/// whose If-Match is not the file's ETag (a missing file too) or a create of a name that exists, 403 where it is
/// told to refuse, 409 for a save into a folder that is not there. The page stand-in takes typing only while it is
/// editable, as the real editor does (`live.load(text, false, …)`).
enum LiveTests {
    final class Server: LiveServer {
        struct File { var text: String; var etag: String }
        var files: [String: File] = [:]
        var folders: Set<String> = [""]                 // "" = the top of the account
        var offline = false
        var fail: Error?                                // every call ends with this error
        var refuse: (String) -> Bool = { _ in false }   // paths a PUT is answered 403 for
        var puts: [String] = []                         // every PUT the server took, in order
        var gets = 0
        private var n = 0

        private func tag() -> String { n += 1; return "e\(n)" }
        /// Another device writes the file (or replaces it by another kind of file).
        func other(_ path: String, _ text: String) { files[path] = File(text: text, etag: tag()) }

        func get(_ path: String) async throws -> (Data, String) {
            if let fail { throw fail }
            if offline { throw URLError(.notConnectedToInternet) }
            gets += 1
            guard let f = files[path] else { throw DAVError.notFound }
            return (Data(f.text.utf8), f.etag)
        }

        func put(_ path: String, _ data: Data, ifMatch: String?, createOnly: Bool) async throws -> String {
            if let fail { throw fail }
            if offline { throw URLError(.notConnectedToInternet) }
            guard folders.contains(parentPath(path)) else { throw DAVError.conflict }
            if refuse(path) { throw DAVError.forbidden }
            if createOnly || (ifMatch ?? "").isEmpty {
                guard files[path] == nil else { throw DAVError.preconditionFailed }
            } else {
                guard let f = files[path], f.etag == ifMatch else { throw DAVError.preconditionFailed }
            }
            let t = tag()
            files[path] = File(text: String(decoding: data, as: UTF8.self), etag: t)
            puts.append(path)
            return t
        }

        func head(_ path: String) async throws -> (etag: String, canEdit: Bool) {
            if let fail { throw fail }
            if offline { throw URLError(.notConnectedToInternet) }
            guard let f = files[path] else { throw DAVError.notFound }
            return (f.etag, true)
        }

        func freePath(folder: String, base: String) async throws -> String {
            if let fail { throw fail }
            if offline { throw URLError(.notConnectedToInternet) }
            guard folders.contains(folder) else { throw DAVError.notFound }
            let taken = Set(files.keys.filter { parentPath($0) == folder }.map { ($0 as NSString).lastPathComponent.lowercased() })
            return LiveAPI.freePath(folder: folder, base: base, taken: taken)
        }
    }

    /// A doc is its lines; merging another copy adds the lines this one does not have (what Yjs does, in small).
    @MainActor
    final class Page: LivePage {
        static let mark = "<div id=\"cloudsync-live-state\"></div>"
        static func doc(_ lines: String...) -> String { ([mark] + lines).joined(separator: "\n") }
        var text = ""
        var editable = false
        var status = ""

        func load(_ text: String, editable: Bool, title: String) async throws { self.text = text; self.editable = editable }
        func remote(_ other: String) async throws -> String? {
            let mine = Set(text.components(separatedBy: "\n"))
            for l in other.components(separatedBy: "\n") where !mine.contains(l) { text += "\n" + l }
            return text
        }
        func serialize() async throws -> String? { text }
        func setStatus(_ s: String) { status = s }
        /// A keystroke. A page that is not editable does not take it.
        @discardableResult func type(_ line: String) -> Bool {
            guard editable else { return false }
            text += "\n" + line
            return true
        }
        func has(_ line: String) -> Bool { text.components(separatedBy: "\n").contains(line) }
    }

    private final class Flag { var done = false }

    /// Runs main-actor code to its end from the tests' plain code: the main thread serves its queue meanwhile.
    private static func wait(_ op: @escaping @MainActor () async -> Void) {
        let f = Flag()
        Task { @MainActor in await op(); f.done = true }
        while !f.done { RunLoop.main.run(mode: .default, before: Date(timeIntervalSinceNow: 0.005)) }
    }

    static func run() -> Int32 {
        var bad: Int32 = 0
        func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
        func lines(_ s: Server, _ path: String) -> [String] { s.files[path]?.text.components(separatedBy: "\n") ?? [] }
        let p = "/Notes/Plan.live"

        /// An open doc "/Notes/Plan.live" with one line.
        @MainActor func opened() async -> (Server, Page, LiveSession) {
            let s = Server(), pg = Page()
            s.folders.insert("/Notes")
            s.other(p, Page.doc("first"))
            let d = LiveSession(path: p, server: s, page: pg)
            await d.open()
            return (s, pg, d)
        }
        /// The page's own "the doc changed" 300 ms after a keystroke, and the save it starts.
        @MainActor func settle(_ d: LiveSession) async { d.edited(); for _ in 0..<20 { await Task.yield() }; await d.flush() }

        wait {
            // 1. The plain life of a doc: open, type, save, someone else's change.
            let (s, pg, d) = await opened()
            ok(pg.editable && pg.status == "Live" && pg.has("first"), "open: the doc is shown and takes typing")
            pg.type("mine"); await settle(d)
            ok(lines(s, p).contains("mine") && !d.unsaved, "typing is saved to the doc's file")
            s.other(p, s.files[p]!.text + "\ntheirs")
            let before = s.puts.count
            await d.check()
            ok(pg.has("theirs") && pg.has("mine"), "someone else's change is merged into the page")
            await d.flush()
            ok(s.puts.count == before && !d.unsaved, "a merged change is not an edit of ours: closing saves nothing")
            // Both typed: the save meets 412, merges and saves both.
            pg.type("mine2")
            s.other(p, s.files[p]!.text + "\ntheirs2")
            await settle(d)
            ok(lines(s, p).contains("mine2") && lines(s, p).contains("theirs2") && pg.has("theirs2"), "a save that meets someone else's merges and keeps both")
        }

        wait {
            // 2. Another kind of file takes the doc's place (4.5.17 saved the doc over it at the next keystroke).
            let (s, pg, d) = await opened()
            let page = "<html><body>a page, no live doc</body></html>"
            s.other(p, page)
            await d.check()
            ok(s.files[p]?.text == page && s.puts.isEmpty, "replaced by another kind of file: nothing is written over it")
            ok(!pg.editable && !pg.type("lost?") && pg.has("first"), "…and the page stops taking typing, the doc stays on screen")
            ok(pg.status.lowercased().contains("read only"), "…and says it is read only")
            await settle(d); await d.check()
            ok(s.files[p]?.text == page && s.puts.isEmpty && !d.unsaved, "…and stays so: no save, nothing unsaved")
        }

        wait {
            // 3. The same with edits the server does not have yet: they are kept as a new doc next to it.
            let (s, pg, d) = await opened()
            s.offline = true
            pg.type("typed offline"); await settle(d)
            ok(d.unsaved && pg.status.hasPrefix("Offline"), "offline: the edit is not saved, and the doc says so")
            let page = "<html><body>a page</body></html>"
            s.other(p, page)
            s.offline = false
            var moved = ""
            d.onPath = { moved = $0 }
            await d.check()
            ok(s.files[p]?.text == page, "replaced while we held edits: the other file is not touched")
            ok(d.path == "/Notes/Plan 2.live" && moved == d.path && lines(s, d.path).contains("typed offline") && lines(s, d.path).contains("first"),
               "…the doc with our edits is saved as a new doc next to it")
            ok(pg.editable && !d.unsaved && pg.status.contains("Plan 2"), "…and the window goes on as that doc")
            pg.type("more"); await settle(d)
            ok(lines(s, "/Notes/Plan 2.live").contains("more") && s.files[p]?.text == page, "…typing goes to the new doc")
        }

        wait {
            // 4. Deleted (or moved) on the server. Until 4.5.18 the window said so and went on taking typing that
            // was saved nowhere.
            let (s, pg, d) = await opened()
            s.files[p] = nil
            await d.check()
            ok(!pg.editable && !pg.type("into nothing") && pg.has("first"), "deleted on the server: the page stops taking typing")
            ok(pg.status.contains("moved or deleted") && s.puts.isEmpty && !d.unsaved, "…says why, and nothing is unsaved")
        }

        wait {
            // 5. Deleted while the page holds an edit: the edit wins, the doc is there again.
            let (s, pg, d) = await opened()
            pg.type("just typed")
            s.files[p] = nil
            await settle(d); await d.check()
            ok(d.path == p && lines(s, p).contains("just typed") && lines(s, p).contains("first") && pg.editable && !d.unsaved,
               "deleted while we typed: the doc is saved again with the edit")
        }

        wait {
            // 6. Its folder went too: the doc goes to the top of the account.
            let (s, pg, d) = await opened()
            pg.type("kept")
            s.files[p] = nil; s.folders.remove("/Notes")
            await settle(d); await d.check()
            ok(d.path == "/Plan.live" && lines(s, "/Plan.live").contains("kept") && pg.editable && !d.unsaved,
               "deleted with its folder: the doc with the edit is saved at the top")
        }

        wait {
            // 7. The server refuses the save (a share turned read only). Until 4.5.18: "Read only" in the status
            // line, the edit dropped, and the page went on taking typing.
            let (s, pg, d) = await opened()
            let shared = s.files[p]!.text
            s.refuse = { $0 == p }
            pg.type("my note"); await settle(d)
            ok(s.files[p]?.text == shared, "save refused: the shared doc is as it was")
            ok(d.path == "/Notes/Plan 2.live" && lines(s, d.path).contains("my note") && !d.unsaved && pg.editable,
               "…and the edit is kept as a new doc next to it")
            // The whole folder is read only: the copy goes to the top of the account.
            let (s2, pg2, d2) = await opened()
            s2.refuse = { $0.hasPrefix("/Notes/") }
            pg2.type("my note"); await settle(d2)
            ok(d2.path == "/Plan.live" && lines(s2, "/Plan.live").contains("my note") && !d2.unsaved, "folder read only: the new doc is at the top")
            // No place takes it: the page is read only, the edit is still on it, and the window knows it is unsaved.
            let (s3, pg3, d3) = await opened()
            s3.refuse = { _ in true }
            pg3.type("my note"); await settle(d3)
            ok(s3.puts.isEmpty && !pg3.editable && pg3.has("my note") && !pg3.type("x"), "refused everywhere: read only, the edit stays on screen")
            ok(d3.unsaved && pg3.status.lowercased().contains("fail"), "…and the window knows it holds unsaved text (it asks before it closes)")
        }

        wait {
            // 8. No connection when the window closes: the edit is not on the server, and the window knows.
            let (s, pg, d) = await opened()
            s.offline = true
            pg.type("on the train")
            await d.flush()
            ok(d.unsaved && s.puts.isEmpty, "closing offline: the edit is unsaved (the window asks before it closes)")
            s.offline = false
            await d.check()
            ok(!d.unsaved && lines(s, p).contains("on the train"), "…and is saved when the server answers again")
        }

        wait {
            // 9. A new doc at the top of the account has a path like every other ("/name.live").
            let s = Server(), pg = Page()
            let d = LiveSession(path: "", server: s, page: pg)
            await d.convert(html: Page.doc("from html"), folder: "", base: "New")
            ok(d.path == "/New.live" && s.files["/New.live"] != nil && pg.editable, "a converted doc at the top is \"/New.live\"")
            await d.convert(html: Page.doc("again"), folder: "", base: "New")
            ok(d.path == "/New 2.live", "…and the next one of that name \"/New 2.live\"")
        }

        // 10. The list of live docs: every page of the search, not the first 500 results.
        func docs(_ r: Range<Int>) -> [LiveDocInfo] {
            r.map { LiveDocInfo(path: "/d/\($0).live", fileID: "\($0)", ownerID: "", ownerName: "", canEdit: true, mtime: 0) }
        }
        func hrefs(_ d: [LiveDocInfo]) -> [String] { d.map { "/remote.php/dav/files/ann" + $0.path } }
        wait {
            let all = docs(0..<1200)
            var asked: [Int] = []
            let got = try? await LiveAPI.collect(size: 500) { first in
                asked.append(first)
                let page = Array(all.dropFirst(first).prefix(500))
                return (page, hrefs(page))
            }
            ok(got?.count == 1200 && asked == [0, 500, 1000], "1200 live docs: all listed, in three pages (4.5.17: the first 500)")
            asked = []
            let exact = try? await LiveAPI.collect(size: 500) { first in
                asked.append(first)
                let page = Array(all.prefix(1000).dropFirst(first).prefix(500))
                return (page, hrefs(page))
            }
            ok(exact?.count == 1000 && asked == [0, 500, 1000], "a last page that is full is followed by an empty one")
            // A server that ignores the offset sends the same page every time: taken once, and the asking ends.
            asked = []
            let same = try? await LiveAPI.collect(size: 500) { first in asked.append(first); return (docs(0..<500), hrefs(docs(0..<500))) }
            ok(same?.count == 500 && asked == [0, 500], "a server that ignores the offset: its page counts once")
            // A page of folders named like docs has no doc in it and is no reason to stop.
            asked = []
            let mixed = try? await LiveAPI.collect(size: 2) { first in
                asked.append(first)
                switch first {
                case 0: return ([], ["/x/a.live/", "/x/b.live/"])
                case 2: return (docs(0..<2), hrefs(docs(0..<2)))
                default: return (docs(2..<3), hrefs(docs(2..<3)))
                }
            }
            ok(mixed?.count == 3 && asked == [0, 2, 4], "a page with folders only does not end the list")
            // A page that fails fails the whole search: half a list is not shown as the list.
            struct Down: Error {}
            var threw = false
            do { _ = try await LiveAPI.collect(size: 500) { first in if first > 0 { throw Down() }; return (docs(0..<500), hrefs(docs(0..<500))) } }
            catch { threw = true }
            ok(threw, "a page that fails fails the search")
        }
        let body = LiveAPI.searchBody(user: "ann b@x.org", first: 1000, paged: true)
        ok(body.contains("xmlns:s=\"https://github.com/icewind1991/SearchDAV/ns\"") && body.contains("<d:limit><d:nresults>500</d:nresults><s:firstresult>1000</s:firstresult></d:limit>"),
           "the request asks for 500 results from result 1000 on (SearchDAV's firstresult)")
        ok(body.contains("<d:orderby><d:order><d:prop><d:displayname/></d:prop><d:ascending/></d:order></d:orderby>") && body.contains("<d:href>/files/ann%20b%40x.org</d:href>"),
           "…in one order (by name), in the account's folder")
        let plain = LiveAPI.searchBody(user: "ann", first: 0, paged: false)
        ok(plain.contains("<d:orderby/><d:limit><d:nresults>500</d:nresults></d:limit>") && !plain.contains("firstresult"),
           "the request without paging is the one 4.5.17 sent")
        let answer = """
        <?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
        <d:response><d:href>/remote.php/dav/files/ann/Notes/Plan%20A.live</d:href><d:propstat><d:prop><oc:fileid>7</oc:fileid>
        <oc:permissions>RGDNVW</oc:permissions><d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
        <d:response><d:href>/remote.php/dav/files/ann/Old.live/</d:href><d:propstat><d:prop><oc:fileid>8</oc:fileid>
        <d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
        <d:response><d:href>/remote.php/dav/files/ann/x.live.bak</d:href><d:propstat><d:prop><oc:fileid>9</oc:fileid>
        <d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>
        """
        let parsed = LiveAPI.parseSearch(Data(answer.utf8), prefix: "/remote.php/dav/files/ann")
        ok(parsed.docs.map(\.path) == ["/Notes/Plan A.live"] && parsed.docs.first?.fileID == "7" && parsed.hrefs.count == 3,
           "an answer: the .live files are docs, a folder and another name are not, every answer is counted")

        // 11. A page in app mode whose person could save and no longer can (the share became read only while the
        // window was open). 4.5.17 loaded the page again with the server's data at the next change of someone
        // else, and closed the window without a word: what the person had changed since was gone.
        typealias St = LiveAppFile.Storage
        let agreed: St = ["rows": #"{"a":1}"#], mine: St = ["rows": #"{"a":1}"#, "note": "mine"]
        let theirs: St = ["rows": #"{"a":2}"#], both: St = ["rows": #"{"a":2}"#, "note": "mine"]
        ok(LiveAppFile.stranded(wasEditor: true, canEdit: false, base: agreed, page: mine, server: agreed),
           "app page, write permission taken away: changes the server does not have are held")
        ok(LiveAppFile.stranded(wasEditor: true, canEdit: false, base: agreed, page: mine, server: theirs),
           "…also when someone else changed the file meanwhile (no reload over them)")
        ok(!LiveAppFile.stranded(wasEditor: true, canEdit: false, base: agreed, page: agreed, server: theirs)
           && !LiveAppFile.stranded(wasEditor: true, canEdit: false, base: agreed, page: both, server: both),
           "…a page with no change of its own, or whose changes the server has, takes the server's data as before")
        ok(!LiveAppFile.stranded(wasEditor: false, canEdit: false, base: agreed, page: mine, server: agreed)
           && !LiveAppFile.unsaved(wasEditor: false, canEdit: false, base: agreed, page: mine, server: theirs),
           "…a viewer from the start is never asked: what its page writes is not saved, by design")
        ok(LiveAppFile.unsaved(wasEditor: true, canEdit: false, base: agreed, page: mine, server: theirs)
           && LiveAppFile.unsaved(wasEditor: true, canEdit: true, base: agreed, page: mine, server: agreed)
           && !LiveAppFile.unsaved(wasEditor: true, canEdit: true, base: agreed, page: both, server: both)
           && !LiveAppFile.unsaved(wasEditor: true, canEdit: false, base: agreed, page: theirs, server: theirs),
           "the window asks before it closes on held or unsaved changes, and only then")
        wait {
            // The server calls of a window are the work of the account that opened it. Until 4.5.18 a window that
            // stayed open over "Change Account…" saved its doc into the new account.
            let signedIn = WebDAV.currentAccount
            defer { WebDAV.currentAccount = signedIn }
            func refused(_ call: () async throws -> Void) async -> Bool {
                do { try await call(); return false }
                catch DAVError.unreachable(let why) { return why == "signed in to another account" } catch { return false }
            }
            WebDAV.currentAccount = { "ann" }
            var seen: String?
            try? await WebDAV.asAccount("Ann") { seen = WebDAV.workAccount }
            ok(seen == "Ann", "account: work runs for the account that is signed in, and carries its name")
            WebDAV.currentAccount = { "bob" }
            var ran = false
            let stopped = await refused { try await WebDAV.asAccount("ann") { ran = true } }
            ok(stopped && !ran, "account: work of the account before is refused and does not start")
            // Only when the refusal holds: with a broken one these calls would be real requests.
            if stopped && !ran {
                let api = LiveAPI.Server(account: "ann")
                let get = await refused { _ = try await api.get(p) }
                let put = await refused { _ = try await api.put(p, Data("x".utf8), ifMatch: "e", createOnly: false) }
                let head = await refused { _ = try await api.head(p) }
                let free = await refused { _ = try await api.freePath(folder: "/Notes", base: "Plan") }
                ok(get && put && head && free, "live: a window of the account before reads, saves, checks and names nothing (was \(get) \(put) \(head) \(free))")
            } else {
                ok(false, "live: the server calls of a window were not tried")
            }
            // A window opened inside the work of an account (LiveDocsModel.open) is that account's.
            WebDAV.currentAccount = { "ann" }
            var made: String?
            try? await WebDAV.asAccount("ann") { made = LiveAPI.Server().account }
            ok(made == "ann", "live: a window opened for an account makes its calls for that account")
        }

        wait {
            // A doc window that stays open over "Change Account…": every call is refused for good. It says so (not
            // "will sync"), the edit stays on screen, and the window knows that it is not saved.
            let (s, pg, d) = await opened()
            s.fail = WebDAV.otherAccount
            pg.type("for the old account"); await settle(d)
            ok(s.puts.isEmpty && d.unsaved && pg.has("for the old account"),
               "another account signed in: the edit is not saved and stays on screen (the window asks before it closes)")
            ok(pg.status.contains("another account") && pg.status.contains("Copy") && !pg.status.contains("will sync"),
               "…and the status line says why, not \"will sync\" (was \(pg.status))")
            await d.check()
            ok(pg.status.contains("another account") && d.unsaved, "…and so at every check")
            ok(WebDAV.isOtherAccount(WebDAV.otherAccount) && !WebDAV.isOtherAccount(DAVError.unreachable("offline"))
               && !WebDAV.isOtherAccount(URLError(.notConnectedToInternet)), "account: only that refusal reads as \"another account\"")
        }

        return bad
    }
}
