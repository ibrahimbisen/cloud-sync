import Foundation

/// Tests of what is between the shared page and the Mac app, without a web view: the messages, the State, the block
/// list rules and the panel's place. Run by tools/meter-tests. (The page itself: tools/window-page-test in WebKit and
/// tools/window-checks in a browser.)
enum WindowTests {
    static func run() -> Int32 {
        var bad: Int32 = 0
        func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }

        // 1. Messages: exactly the known ones.
        func cmd(_ s: String) -> FromPage? { FromPage.parse("{\"id\":7,\"cmd\":\(s)}") }
        let taken: [(String, WindowCommand)] = [
            ("{\"cmd\":\"signIn\"}", .signIn), ("{\"cmd\":\"signInAgain\"}", .signInAgain), ("{\"cmd\":\"syncNow\"}", .syncNow),
            ("{\"cmd\":\"openFolder\"}", .openFolder), ("{\"cmd\":\"openWeb\"}", .openWeb),
            ("{\"cmd\":\"openBlocklistFile\"}", .openBlocklistFile), ("{\"cmd\":\"checkUpdate\"}", .checkUpdate),
            ("{\"cmd\":\"openReleaseNotes\"}", .openReleaseNotes), ("{\"cmd\":\"quit\"}", .quit),
            ("{\"cmd\":\"showItem\",\"path\":\"a/b.txt\"}", .showItem(path: "a/b.txt")), ("{\"cmd\":\"retry\",\"id\":\"quota\"}", .retry(id: "quota")),
            ("{\"cmd\":\"setStartAtLogin\",\"on\":true}", .setStartAtLogin(true)), ("{\"cmd\":\"setOfflineNames\",\"on\":false}", .setOfflineNames(false)),
            ("{\"cmd\":\"addBlocked\",\"pattern\":\"*.raw\"}", .addBlocked("*.raw")), ("{\"cmd\":\"removeBlocked\",\"pattern\":\"*.raw\"}", .removeBlocked("*.raw")),
            ("{\"cmd\":\"setFilesAtOnce\",\"count\":5}", .setFilesAtOnce(5)), ("{\"cmd\":\"pause\",\"minutes\":60}", .missing("pause")),
            ("{\"cmd\":\"heldRemovals\"}", .heldRemovals), ("{\"cmd\":\"approveRemovals\",\"token\":\"t\"}", .approveRemovals(token: "t")),
        ]
        for (json, want) in taken { ok(cmd(json) == .command(id: 7, want), "taken: \(json)") }
        for json in ["{}", "\"quit\"", "{\"cmd\":\"Quit\"}", "{\"cmd\":\"run\",\"path\":\"x\"}", "{\"cmd\":\"quit\",\"x\":1}", "{\"cmd\":\"showItem\"}", "{\"cmd\":\"approveRemovals\"}",
                     "{\"cmd\":\"showItem\",\"path\":\"\"}", "{\"cmd\":\"showItem\",\"path\":3}", "{\"cmd\":\"setStartAtLogin\",\"on\":1}",
                     "{\"cmd\":\"setFilesAtOnce\",\"count\":0}", "{\"cmd\":\"setFilesAtOnce\",\"count\":21}", "{\"cmd\":\"setFilesAtOnce\",\"count\":true}",
                     "{\"cmd\":\"setFilesAtOnce\",\"count\":2.5}", "{\"cmd\":\"addBlocked\",\"pattern\":\"\(String(repeating: "x", count: 1001))\"}"] {
            ok(cmd(json) == nil, "refused: \(json.prefix(70))")
        }
        for json in ["", "null", "[]", "{", "{\"cmd\":{\"cmd\":\"quit\"}}", "{\"id\":-1,\"cmd\":{\"cmd\":\"quit\"}}", "{\"id\":1,\"cmd\":{\"cmd\":\"quit\"},\"ui\":\"close\"}",
                     "{\"ui\":\"navigate\"}", "{\"ui\":\"openSettings\",\"page\":\"../x\"}", "{\"ui\":\"close\",\"x\":1}"] {
            ok(FromPage.parse(json) == nil, "refused: \(json)")
        }
        ok(FromPage.parse("{\"ui\":\"ready\"}") == .ready && FromPage.parse("{\"ui\":\"menu\"}") == .menu, "messages about the windows")
        ok(FromPage.parse("{\"ui\":\"openSettings\",\"page\":null}") == .openSettings(nil)
            && FromPage.parse("{\"ui\":\"openSettings\",\"page\":\"attention\"}") == .openSettings("attention"), "…with a page")

        // 2. The State has every field of the contract, null where nothing is known.
        var f = WindowFacts()
        f.server = "cloud.example.com"; f.version = "1.2.3"
        var s = WindowState.make(f)
        ok(JSONSerialization.isValidJSONObject(s), "the state is JSON")
        for (k, fields) in [
            ("", ["phase", "status", "signingInAgain", "title", "subtitle", "account", "server", "folder", "version", "lastCheck", "pause", "progress",
                  "transfers", "waiting", "waitingCount", "recent", "problems", "settings", "update", "can"]),
            ("pause", ["on", "until"]), ("progress", ["filesLeft", "bytesDone", "bytesTotal", "upBps", "downBps", "secondsLeft"]),
            ("settings", ["startAtLogin", "uploadLimit", "downloadLimit", "blocked"]), ("update", ["state", "version", "checkedAt", "text"]),
        ] {
            let m = k.isEmpty ? s : s[k] as? [String: Any] ?? [:]
            ok(fields.allSatisfy { m[$0] != nil }, "fields of \(k.isEmpty ? "the state" : k)")
        }
        ok(s["phase"] as? String == "signedOut" && s["account"] is NSNull && s["lastCheck"] is NSNull, "nobody signed in")
        f.signingIn = true
        ok(WindowState.make(f)["phase"] as? String == "signingIn", "a first login is being checked")
        f.signingIn = false

        // 3. Status and problems.
        f.user = "ann"; f.reachable = true; f.title = "Up to date"
        func status() -> String { WindowState.make(f)["status"] as? String ?? "" }
        func problems() -> [String] { WindowState.problems(f).compactMap { $0["id"] as? String } }
        ok(status() == "upToDate", "up to date")
        f.tone = .busy; f.checking = true
        ok(status() == "checking", "Sync Now: checking")
        f.uploads = [OpRecord(id: "modify:7", name: "b.txt", kind: "upload", state: "active", done: 5, total: 0, error: nil, updated: 9)]
        ok(status() == "syncing", "…but files that move are syncing")
        f.uploads = []; f.checking = false; f.warns = true
        ok(status() == "attention", "no server check for a long time")
        f.warns = false; f.tone = .offline; f.reachable = false
        ok(status() == "offline", "offline")
        f.reachable = nil
        ok(status() == "checking", "connecting")
        ok(problems().isEmpty, "nothing to look at")
        f.signInNeeded = true; f.domainError = "locked"; f.signalError = "gone"; f.localNetworkBlocked = true; f.quotaFullAt = 5
        ok(problems() == ["signIn", "domain", "macOS", "localNetwork", "quota"] && status() == "attention", "every problem")
        ok(problems().dropFirst().allSatisfy { WindowState.Retry(rawValue: $0) != nil }, "…each with something to try")

        f.held = 1284
        let ask = WindowState.problems(f).last
        ok(ask?["action"] as? String == "reviewRemovals" && ask?["count"] as? Int == 1284 && (ask?["title"] as? String)?.hasSuffix("284 items are no longer online") == true, "removals that wait for the user")
        f.held = 0

        // 4. Lists.
        f.path = { $0 == "7" ? "docs/b.txt" : nil }
        f.uploads = [OpRecord(id: "modify:7", name: "b.txt", kind: "upload", state: "active", done: 5, total: 0, error: nil, updated: 9)]
        f.sending = (name: "film.mov", done: 1, total: 4)
        let t = WindowState.transfers(f)
        ok(t.count == 2 && t[0]["path"] is NSNull && t[1]["path"] as? String == "docs/b.txt" && t[1]["total"] is NSNull && t[1]["direction"] as? String == "up",
           "files that move, an unknown size is null")
        f.uploads = (0..<30).map { OpRecord(id: "create:\($0)", name: "n\($0)", kind: "upload", state: "active", done: 0, total: 1, error: nil, updated: 0) }
        ok(WindowState.transfers(f).count == 20, "at most 20")
        f.ops = [OpRecord(id: "delete:1", name: "a", kind: "change", state: "waiting", done: 0, total: 0, error: "x", updated: 3),
                 OpRecord(id: "modify:7", name: "b", kind: "upload", state: "waiting", done: 0, total: 0, error: "x", updated: 3),
                 OpRecord(id: "modify:8", name: "c", kind: "change", state: "active", done: 0, total: 0, error: nil, updated: 3)]
        f.pendingNames = ["b", "z"]
        let w = WindowState.waiting(f)
        ok(w.count == 3 && w.list.map { $0["kind"] as? String ?? "" } == ["delete", "upload", "pending"], "what waits, each name once")
        f.pendingNames = (0..<100).map { "p\($0)" }
        ok(WindowState.waiting(f).list.count == 20 && WindowState.waiting(f).count == 102, "…at most 20 of them, all counted")
        let kinds = ["create", "modify", "delete", "download", "zip", "keep", "expired"].map {
            WindowState.recent(.init(at: 1, kind: $0, name: "n", error: nil))["kind"] as? String ?? ""
        }
        ok(kinds == ["uploaded", "changed", "deleted", "downloaded", "downloaded", "kept", "cloudOnly"], "the history's kinds")
        let failed = WindowState.recent(.init(at: 1, kind: "modify", name: "n", error: "403"))
        ok(failed["kind"] as? String == "failed" && failed["text"] as? String == "403", "a change that the server refused says so")
        let now = 1000.0
        f.notices = [.init(at: 5, kind: "onlyHere", name: "a.tmp", error: "Only on this Mac"), .init(at: 4, kind: "deleteRefused", name: "Plans", error: "Not deleted: x.log"),
                     .init(at: 3, kind: "renameRefused", name: "b", error: "The old name is back.")]
        f.history = [.init(at: now, kind: "create", name: "n", error: nil)] + f.notices + [.init(at: 1, kind: "delete", name: "a.tmp", error: nil)]
        let r = WindowState.recent(f)
        ok(r.map { $0["name"] as? String ?? "" } == ["a.tmp", "Plans", "b", "n", "a.tmp"], "what the user has to know is first, and only once")
        ok(r.prefix(3).map { $0["kind"] as? String ?? "" } == ["changed", "failed", "failed"] && r[1]["text"] as? String == "Not deleted: x.log", "…each with its sentence")
        f.notices = []; f.history = (0..<80).map { .init(at: Double(80 - $0), kind: "create", name: "n", error: nil) }
        ok(WindowState.recent(f).count == 50, "at most 50")
        f.blocked = ["# mine", "*.tmp", "mine", "*.tmp"]
        let b = WindowState.settings(f)["blocked"] as? [[String: Any]] ?? []
        ok(b.count == 2 && b[0]["isDefault"] as? Bool == true && b[1]["isDefault"] as? Bool == false, "the block list: no comments, nothing twice")
        s = WindowState.make(f)
        ok(JSONSerialization.isValidJSONObject(s) && WindowPage.text(s) == WindowPage.text(WindowState.make(f)), "the same state is the same text")

        // 5. The block list's rules.
        let lines = ["# mine", "*.tmp"]
        ok(BlockedNames.adding(" *.raw ", to: lines) == .lines(["# mine", "*.tmp", "*.raw"]), "a name is added, comments stay")
        for p in ["", "  ", "*.tmp", "*", "**", "# x", "a\nb"] {
            if case .refused = BlockedNames.adding(p, to: lines) { ok(true, "not added: \(p.debugDescription)") } else { ok(false, "not added: \(p.debugDescription)") }
        }
        ok(BlockedNames.removing("*.tmp", from: lines) == .lines(["# mine"]), "a name is removed")
        if case .refused = BlockedNames.removing("x", from: lines) { ok(true, "one that is not there is not") } else { ok(false, "one that is not there is not") }

        // 6. Addresses.
        ok(WindowKind.allCases.allSatisfy { WindowPage.file(method: "GET", address: WindowPage.address($0))?.name == "index.html" }, "the page's addresses")
        for a in ["cloudsync-page://app/", "cloudsync-page://app/index.html", "cloudsync-page://app/index.html?view=panel&x=1", "cloudsync-page://app/app.js?x",
                  "cloudsync-page://app/../app.js", "cloudsync-page://other/app.js", "https://example.com/app.js", "file:///etc/hosts", ""] {
            ok(WindowPage.file(method: "GET", address: a) == nil, "no file for \(a)")
        }
        ok(WindowPage.file(method: "POST", address: "cloudsync-page://app/app.js") == nil, "only GET")

        // 7. The panel's place.
        let screen = NSRect(x: 0, y: 70, width: 1440, height: 805), size = NSSize(width: 360, height: 484)
        func at(_ x: CGFloat) -> NSRect { WindowPlace.panel(under: NSRect(x: x, y: 876, width: 28, height: 24), on: screen, size: size) }
        ok(at(700).midX == 714 && at(700).maxY == 869, "below the icon, centered")
        ok(at(1420).maxX == 1432 && at(2).minX == 8, "inside of the screen at both edges")
        let low = WindowPlace.panel(under: NSRect(x: 700, y: 400, width: 28, height: 24), on: NSRect(x: 0, y: 0, width: 800, height: 400), size: size)
        ok(low.minY >= 0 && low.maxY <= 400, "on a low screen it is lower")
        return bad
    }
}
