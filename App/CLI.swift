import WebKit
import AppKit
import FileProvider
import ServiceManagement
import SwiftUI

/// Command-line helpers (run the app binary directly):
///   --set-password          read the app password of the signed-in account from stdin into the Keychain
///   --status                print sync state
///   --whoami                check the stored login with the server
///   --set-root <path>       sync another server folder ("/" = whole account); resets the domain
///   --delete <path>         delete a server file or folder (it goes to the Nextcloud trash bin)
///   --upload-to <folder>    the next folders/files opened with Cloud Sync (`open -a`) upload there without asking
///   --signin-preview [user] [--error]   render the sign-in window to signin-preview.png (design check)
///   --parallel [N]          show, or set (1…20), how many files download/upload at once (applies to the next file)
///   --pending               list the system's pending set (what the menu counts as "items waiting")
///   --frozen-cleanup [--dry-run]   forget block-listed items gone from this Mac and the server (FrozenCleanup, 2 runs)
///   --test <cmd> <path>     WebDAV test helpers, only while the test folder is the root
///   --live-merge-test / --live-app-get <path> / --live-app-set <path> <key> <value> / --open-live <path> [convert]
///   --live-test             Live Docs server check in the test folder: create, save, stale save → 412, search, delete
///   --zip-unit-test         folder zips without a server: zip reading, block list, cache matching and cleanup, planning
///   --zip-test <folder> [--per-file]   read-only: a server folder as one zip vs its listing (and vs one GET per file)
///   --update-check [--dry-run] [--folder <server folder>] [--busy]   list the release folder, download and verify a newer
///                           version, and say what the app would do (never installs; --dry-run is implied)
///   --update-unit-test      version compare, file names, manifest signatures, busy/snooze rules (no server)
///   --update-helper         ask the updater helper (CloudSyncUpdater, launchd agent) who it is
///   --update-install <version> < file.dmg   test (CI): hand a disk image to the helper exactly like "Update" does; the
///                           helper checks it, waits for this process to exit, replaces this app and opens it
enum CLI {
    static func run(_ args: [String]) -> Int32? {
        guard args.count >= 2 else { return nil }
        if args[1] != "--test-no-dns" { WebDAV.routeAroundBrokenDNS() }
        switch args[1] {
        case "--upload-to":
            guard args.count >= 3 else { fputs("usage: --upload-to <server folder, / = top>\n", stderr); return 1 }
            Config.defaults.set(["dest": String(Config.normalizeRoot(args[2]).dropFirst()), "at": Date().timeIntervalSince1970],
                                forKey: Config.Key.uploadRequest)
            Config.defaults.synchronize()
            print("now, within 5 minutes:  open -a /Applications/CloudSync.app <folders or files>")
            return 0
        case "--whoami":
            return wait {
                guard !Config.user.isEmpty, let pw = Keychain.password() else { print("not signed in"); return 1 }
                do { print("login: \(Config.user)  user id: \(try await WebDAV.whoami(user: Config.user, password: pw))"); return 0 }
                catch { print("error: \(error)"); return 1 }
            }
        case "--delete":
            guard args.count >= 3, !Config.normalizeRoot(args[2]).isEmpty else { fputs("usage: --delete /path (not /)\n", stderr); return 1 }
            return wait {
                do { try await WebDAV.shared.delete(args[2]); print("deleted \(args[2])"); return 0 }
                catch { print("error: \(error)"); return 1 }
            }
        case "--signin-preview":
            let out = Config.container.appendingPathComponent("signin-preview.png")
            let user = args.count >= 3 && !args[2].hasPrefix("--") ? args[2] : ""
            MainActor.assumeIsolated {
                let (alert, _, _) = AppDelegate.makeSignInAlert(
                    user: user, message: args.contains("--error") ? "The server rejected that username or app password." : nil)
                alert.window.appearance = NSAppearance(named: args.contains("--light") ? .aqua : .darkAqua)
                alert.layout()
                RunLoop.main.run(until: Date().addingTimeInterval(0.3))
                if let v = alert.window.contentView, let rep = v.bitmapImageRepForCachingDisplay(in: v.bounds) {
                    v.cacheDisplay(in: v.bounds, to: rep)
                    try? rep.representation(using: .png, properties: [:])?.write(to: out)
                    print(out.path)
                }
            }
            return 0
        case "--set-password":
            guard !Config.user.isEmpty else { fputs("not signed in: sign in from the app first\n", stderr); return 1 }
            guard let pw = readLine(strippingNewline: true)?.trimmingCharacters(in: .whitespaces), !pw.isEmpty else {
                fputs("no password on stdin\n", stderr)
                return 1
            }
            let st = Keychain.setPassword(pw)
            Config.defaults.set(false, forKey: Config.Key.authFailed)
            print(st == errSecSuccess ? "saved" : "keychain error \(st)")
            return st == errSecSuccess ? 0 : 1
        case "--parallel":
            if args.count < 3 { print(Config.maxTransfers); return 0 }
            guard let n = Int(args[2]), TransferGate.range.contains(n) else {
                fputs("usage: --parallel <1…20>\n", stderr); return 1
            }
            Config.maxTransfers = n
            Config.defaults.synchronize()
            print("files at once: \(Config.maxTransfers)")
            return 0
        case "--status":
            status(verbose: args.contains("-v"))
            return 0
        case "--set-root":
            guard args.count >= 3 else { fputs("usage: --set-root /path\n", stderr); return 1 }
            return wait { await resetDomain(root: args[2]) }
        case "--shares":                                // list shares of a server path; --link-test only in the test folder
            guard args.count >= 3 else { return 1 }
            let path = args[2]
            return wait {
                do {
                    for sh in try await ShareAPI.list(path: path) { print("share \(sh.id) type=\(sh.type) \(sh.label) perms=\(sh.permissions) \(sh.url ?? "")") }
                    if args.contains("--link-test"), path.hasPrefix(Config.testRoot + "/") {
                        let l = try await ShareAPI.create(path: path, type: 3, with: nil, permissions: 1)
                        print("created link \(l.id) \(l.url ?? "")")
                        try await ShareAPI.setPermissions(l.id, ShareAPI.permissions(edit: true, isDir: false))
                        print("now: \(try await ShareAPI.list(path: path).first { $0.id == l.id }?.permissions ?? -1)")
                        try await ShareAPI.delete(l.id)
                        print("deleted link; remaining shares: \(try await ShareAPI.list(path: path).count)")
                    }
                    if args.count >= 5, args[3] == "--search" {
                        for r in try await ShareAPI.search(args[4], isDir: false) { print("sharee type=\(r.type) \(r.label)") }
                    }
                    return 0
                } catch { print("error: \(error.localizedDescription)"); return 1 }
            }
        case "--menu-preview":                          // renders the menu header states (design check)
            let out = Config.container.appendingPathComponent("menu-preview.png")
            MainActor.assumeIsolated {
                var views: [NSView] = []
                for (t, title, sub) in [(MenuHeader.Tone.ok, "Up to date", "Checked 1:52 AM · 3 skipped by block list"),
                                        (.busy, "Syncing 2 items", "↑ 1.2 MB/s   ↓ 0 KB/s"),
                                        (.offline, "Offline", "3 changes will upload when the server is back"),
                                        (.error, "Sign in needed", "Choose Sign In…")] {
                    let m = MenuHeader.Model(); m.title = title; m.subtitle = sub; m.tone = t
                    let h = NSHostingView(rootView: MenuHeader(model: m))
                    h.frame = NSRect(x: 0, y: 0, width: 320, height: 58)
                    views.append(h)
                }
                views.append(ListRow(text: "Report.pdf", detail: "", badge: "Badge-partial"))
                views.append(ListRow(text: "Notes.txt", detail: "waiting", badge: "Badge-cloud"))
                var t = TransferSummary()
                t.up = .init(done: 8, active: 3, total: 30, progress: 9.2)
                t.down = .init(done: 12_812, active: 20, total: 68_088, progress: 12_822)   // pinned folders: long lines
                let o = OverallRow(lines: t.lines.count); o.update(t)
                views.append(o)
                let dis = DisclosureRow {}; dis.update(open: args.contains("--files"), count: 5)
                views.append(dis)
                let r = ProgressRow(small: false); r.update(title: "Uploading 2 files", detail: "45 MB of 120 MB · 1.2 MB/s", fraction: 0.37)
                views.append(r)
                let f = ProgressRow(small: true); f.update(title: "IMG_2041.mov", detail: "37%", fraction: 0.37)
                views.append(f)
                let height = views.reduce(0) { $0 + $1.frame.height }
                let box = NSView(frame: NSRect(x: 0, y: 0, width: 320, height: height))
                box.wantsLayer = true
                box.layer?.backgroundColor = NSColor(white: args.contains("--light") ? 0.93 : 0.18, alpha: 1).cgColor
                box.appearance = NSAppearance(named: args.contains("--light") ? .aqua : .darkAqua)
                var y = height
                for v in views { y -= v.frame.height; v.setFrameOrigin(NSPoint(x: 0, y: y)); box.addSubview(v) }
                box.layoutSubtreeIfNeeded()
                RunLoop.main.run(until: Date().addingTimeInterval(0.5))
                if let rep = box.bitmapImageRepForCachingDisplay(in: box.bounds) {
                    box.cacheDisplay(in: box.bounds, to: rep)
                    try? rep.representation(using: .png, properties: [:])?.write(to: out)
                    print(out.path)
                }
            }
            return 0
        case "--share-preview":                         // renders the share window with sample data (design check)
            let out = Config.container.appendingPathComponent("share-preview.png")
            MainActor.assumeIsolated {
                let model = ShareModel(path: "/Team", name: "Team", isDir: true, fileID: "15252", preview: [
                    ShareInfo(id: "1", type: 0, with: "alex", label: "Alex", permissions: 15, url: nil, expiration: nil),
                    ShareInfo(id: "2", type: 1, with: "team", label: "Team (group)", permissions: 1, url: nil, expiration: nil),
                    ShareInfo(id: "3", type: 3, with: "", label: "Public link", permissions: 1,
                              url: "https://cloud.bisencloud.com/s/AbCdEf123", expiration: "2026-11-12 00:00:00"),
                ])
                let w = AppDelegate.shareWindow(model)
                w.appearance = NSAppearance(named: args.contains("--light") ? .aqua : .darkAqua)
                w.contentView?.layoutSubtreeIfNeeded()
                RunLoop.main.run(until: Date().addingTimeInterval(1))
                if let v = w.contentView?.superview, let rep = v.bitmapImageRepForCachingDisplay(in: v.bounds) {
                    v.cacheDisplay(in: v.bounds, to: rep)
                    try? rep.representation(using: .png, properties: [:])?.write(to: out)
                    print(out.path)
                }
                w.close()
            }
            return 0
        case "--ls":                                    // read-only server listing (any folder)
            let path = args.count >= 3 ? args[2] : "/"
            let raw = args.contains("--raw")
            return wait {
                do {
                    if raw {
                        let req = try WebDAV.shared.makeRequest("PROPFIND", WebDAV.shared.url(path), headers: ["Depth": "1"], timeout: 300)
                        let (d, h) = try await WebDAV.shared.send(req)
                        print("HTTP \(h.statusCode)")
                        print(String(data: d, encoding: .utf8) ?? "")
                    } else {
                        for e in try await WebDAV.shared.propfind(path, depth: 1) {
                            print("\(e.isDirectory ? "d" : "-") \(e.permissions)\t\(e.fileID)\t\(e.path)")
                        }
                    }
                    return 0
                } catch { print("error: \(error)"); return 1 }
            }
        case "--update-unit-test":
            return UpdateTests.run()
        case "--update-check":
            let folder = args.firstIndex(of: "--folder").flatMap { $0 + 1 < args.count ? args[$0 + 1] : nil } ?? Updater.folder
            return wait {
                let snoozed = Config.defaults.dictionary(forKey: Updater.Key.snoozed) as? [String: Double] ?? [:]
                let busy = args.contains("--busy") || ((try? Store())?.ops() ?? []).contains { $0.state == "active" || $0.state == "waiting" }
                let r = await Updater.find(current: Updater.current, snoozed: snoozed, busy: busy, manual: false, folder: folder)
                for n in r.notes { print(n) }
                if let e = r.error { print("error: \(e)"); return 1 }
                switch r.decision {
                case .upToDate: print("would do: nothing, \(Updater.current) is up to date")
                case .snoozed(let f, let until):
                    print("would do: nothing yet, \(f.versionText) was put off with Later until \(Date(timeIntervalSince1970: until))")
                case .waitUntilIdle(let f):
                    print("would do: wait until no files transfer, then ask \"Cloud Sync \(f.versionText) is available. Update now?\"")
                case .ask(let f):
                    print("would do: ask \"Cloud Sync \(f.versionText) is available. Update now?\" [Update] [Later]")
                    print("on Update: CloudSyncUpdater checks \(r.dmg?.lastPathComponent ?? "?") again, replaces this app and opens it")
                }
                print("dry run: nothing installed")
                return 0
            }
        case "--update-install":
            guard args.count >= 3 else { fputs("usage: --update-install <version> < CloudSync-<version>-mac.dmg\n", stderr); return 1 }
            let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("update-test-\(UUID().uuidString).dmg")
            do { try FileHandle.standardInput.readDataToEndOfFile().write(to: tmp) } catch { print("error: \(error)"); return 1 }
            defer { try? FileManager.default.removeItem(at: tmp) }
            let agent = SMAppService.agent(plistName: UpdateSigning.helperPlist)
            if agent.status != .enabled {
                do { try agent.register() } catch {
                    let e = error as NSError
                    print("register: \(e.localizedDescription) (\(e.domain) \(e.code))")
                }
            }
            print("helper agent: status \(agent.status.rawValue) (0 not registered, 1 enabled, 2 needs approval, 3 not found)")
            guard let handle = try? FileHandle(forReadingFrom: tmp) else { return 1 }
            let c = NSXPCConnection(machServiceName: UpdateSigning.helperService, options: [])
            c.remoteObjectInterface = NSXPCInterface(with: UpdaterHelperProtocol.self)
            c.setCodeSigningRequirement(UpdateSigning.requirement(identifier: "com.ibrahimbisen.cloudsync.updater"))
            c.resume()
            let sem = DispatchSemaphore(value: 0)
            var code: Int32 = 1
            let proxy = c.remoteObjectProxyWithErrorHandler { e in print("error: \(e.localizedDescription)"); sem.signal() } as? UpdaterHelperProtocol
            proxy?.install(dmg: handle, version: args[2]) { ok, msg in
                print(ok ? "helper: ready; this process exits now and the helper replaces the app" : "helper refused: \(msg)")
                code = ok ? 0 : 1
                sem.signal()
            }
            if sem.wait(timeout: .now() + 120) == .timedOut { print("error: no answer from the helper") }
            return code
        case "--update-helper":
            let c = NSXPCConnection(machServiceName: UpdateSigning.helperService, options: [])
            c.remoteObjectInterface = NSXPCInterface(with: UpdaterHelperProtocol.self)
            c.setCodeSigningRequirement(UpdateSigning.requirement(identifier: "com.ibrahimbisen.cloudsync.updater"))
            c.resume()
            let agent = SMAppService.agent(plistName: UpdateSigning.helperPlist)
            print("helper agent: status \(agent.status.rawValue) (0 not registered, 1 enabled, 2 needs approval, 3 not found)")
            let sem = DispatchSemaphore(value: 0)
            var code: Int32 = 1
            let proxy = c.remoteObjectProxyWithErrorHandler { e in print("error: \(e.localizedDescription)"); sem.signal() } as? UpdaterHelperProtocol
            proxy?.ping { s in print(s); code = 0; sem.signal() }
            _ = sem.wait(timeout: .now() + 10)
            c.invalidate()
            return code
        case "--zip-unit-test":
            return ZipTests.unit()
        case "--zip-test":
            guard args.count >= 3, !args[2].hasPrefix("--") else { fputs("usage: --zip-test <server folder> [--per-file]\n", stderr); return 1 }
            return wait { await ZipTests.server(folder: args[2], perFile: args.contains("--per-file"), blocklist: BlocklistStore.shared.current) }
        case "--test-no-dns":
            // Test the DNS fallback without touching /etc/hosts: act as if the server name doesn't resolve.
            guard args.count >= 3, ["on", "off"].contains(args[2]) else { fputs("usage: --test-no-dns on|off\n", stderr); return 1 }
            Config.defaults.set(args[2] == "on", forKey: Config.Key.testNoDNS)
            Config.defaults.synchronize()
            Notify.post(Notify.recheck)
            print("name lookup failure simulation: \(args[2])")
            return 0
        case "--live-merge-test":
            typealias S = LiveAppFile.Storage
            func j(_ s: String) -> Any? { try? JSONSerialization.jsonObject(with: Data(s.utf8), options: [.fragmentsAllowed]) }
            func same(_ a: String?, _ b: String) -> Bool { a.flatMap(j).map { LiveAppFile.deepEqual($0, j(b)) } ?? false }
            var good = true
            func ok(_ b: Bool, _ what: String) { print((b ? "PASS " : "FAIL ") + what); good = good && b }
            let base: S = ["k": #"{"a":{"dec":"Bid"},"b":{"rate":"Good"}}"#, "plain": "x", "gone": "1"]
            var m = LiveAppFile.merge(base: base, local: base.merging(["k": #"{"a":{"dec":"Skip"},"b":{"rate":"Good"}}"#]) { $1 },
                                      remote: base.merging(["k": #"{"a":{"dec":"Bid"},"b":{"rate":"Hard"}}"#]) { $1 })
            ok(same(m["k"], #"{"a":{"dec":"Skip"},"b":{"rate":"Hard"}}"#), "different rows edited by two people: both kept")
            m = LiveAppFile.merge(base: base, local: base.merging(["k": #"{"a":{"dec":"Bid","note":"mine"},"b":{"rate":"Good"}}"#]) { $1 },
                                  remote: base.merging(["k": #"{"a":{"dec":"Maybe"},"b":{"rate":"Good"}}"#]) { $1 })
            ok(same(m["k"], #"{"a":{"dec":"Maybe","note":"mine"},"b":{"rate":"Good"}}"#), "different fields of the same row: both kept")
            m = LiveAppFile.merge(base: base, local: base.merging(["plain": "L"]) { $1 }, remote: base.merging(["plain": "R"]) { $1 })
            ok(m["plain"] == "L", "same plain value edited on both: local wins")
            var l = base; l["gone"] = nil
            m = LiveAppFile.merge(base: base, local: l, remote: base.merging(["gone": "2"]) { $1 })
            ok(m["gone"] == "2", "deleted here, edited there: edit kept")
            m = LiveAppFile.merge(base: base, local: l, remote: base)
            ok(m["gone"] == nil, "deleted here only: stays deleted")
            // Stale page: the page still has the old base, the server has someone's change, nothing local → take server.
            let srv = base.merging(["k": #"{"a":{"dec":"Bid"},"b":{"rate":"Hard"}}"#]) { $1 }
            ok(LiveAppFile.merge(base: base, local: base, remote: srv) == srv, "page with no edits never reverts someone's change")
            let html = "<html><body><script>var s='</script>'</script></body></html>"
            let enc = LiveAppFile.encode(html: html, storage: ["x": "</script><b>"])
            let dec = LiveAppFile.decode(enc)
            ok(dec.html == html && dec.storage == ["x": "</script><b>"] && LiveAppFile.isApp(enc), "file round trip, html kept byte for byte")
            ok(LiveAppFile.decode(LiveAppFile.encode(html: enc, storage: ["y": "2"])).storage == ["y": "2"], "last data block wins")
            m = LiveAppFile.merge(base: ["k": #"{"a":1}"#], local: ["k": #"{"b":2,"a":2}"#], remote: ["k": #"{"a":2,"b":2}"#])
            ok(m["k"] == #"{"b":2,"a":2}"#, "same data in a different key order keeps my exact text")
            ok(LiveAppFile.hasScripts("<p><script>1</script>") && !LiveAppFile.hasScripts("<script type=\"application/json\">{}</script><p>"),
               "detects pages that run code")
            // Files edited by hand (Claude Code via Finder): never read a block as empty, never lose page text.
            func unreadable(_ t: String) -> Bool { if case .unreadable = LiveAppFile.parse(t) { return true }; return false }
            func block(_ json: String) -> String { html + LiveAppFile.marker + json + "</script>\n" }
            let tail = "<script>document.title='edited'</script>\n<p>added</p>\n"
            let tailed = LiveAppFile.decode(enc + tail)
            ok(tailed.html == html + tail && tailed.storage == ["x": "</script><b>"], "text added after the data block stays in the page")
            let resaved = LiveAppFile.encode(html: tailed.html, storage: tailed.storage)
            ok(LiveAppFile.decode(resaved).html == html + tail && resaved.components(separatedBy: "CloudSync Live App 1").count == 2,
               "…and moves above the block on save, nothing lost")
            ok(LiveAppFile.decode(enc + "\n\n").html == html, "blank lines after the block aren't page text")
            let crlf = enc.replacingOccurrences(of: "\n", with: "\r\n")
            ok(LiveAppFile.isApp(crlf) && LiveAppFile.decode(crlf).html == html && LiveAppFile.decode(crlf).storage == ["x": "</script><b>"],
               "Windows line endings: block still found")
            ok(LiveAppFile.encode(html: LiveAppFile.decode(crlf).html, storage: [:]).components(separatedBy: "CloudSync Live App 1").count == 2,
               "…and saving doesn't add a second block")
            let bad = block(#"{"storage":{"x":"#)
            ok(unreadable(bad) && LiveAppFile.isApp(bad), "invalid JSON: unreadable (still an app), not empty")
            ok(LiveAppFile.decode(bad).html == bad && LiveAppFile.decode(bad).storage.isEmpty, "…and decode keeps its bytes as page text")
            ok(unreadable(block(#"{"storage":{},"v":2}"#)) && unreadable(block(#"{"v":1}"#)) && unreadable(block("")),
               "newer format, no storage, empty block: unreadable")
            ok(unreadable(block(#"{"storage":{"x":"</script>"},"v":1}"#)), "JSON ends at the first </script>: a raw one inside is unreadable")
            let typed = LiveAppFile.decode(block(#"{"storage":{"n":3,"t":true,"z":null,"o":{"a":[1,"b"]},"s":"x"},"v":1}"#)).storage
            ok(typed["n"] == "3" && typed["t"] == "true" && typed["z"] == "null" && typed["s"] == "x" && same(typed["o"], #"{"a":[1,"b"]}"#),
               "non-string values kept as their JSON text (\(typed.sorted { $0.key < $1.key }))")
            if case .page = LiveAppFile.parse(html) { ok(!LiveAppFile.isApp(html), "plain page: not an app") } else { ok(false, "plain page: not an app") }
            let loose = html + "\n<!-- CloudSync Live App 1 -->\n  <script id='cloudsync-live-app' type='application/json'>{\"storage\":{\"q\":\"1\"}}</script>"
            ok(LiveAppFile.decode(loose).html == html && LiveAppFile.decode(loose).storage == ["q": "1"], "re-quoted, reordered tag still found")
            // Arrays changed on both sides (#5): nothing one side did is lost, deletions stay deleted.
            func m1(_ b: String, _ l: String, _ r: String) -> String? { LiveAppFile.merge(base: ["k": b], local: ["k": l], remote: ["k": r])["k"] }
            var a = m1(#"["a","b","c"]"#, #"["a","c","x"]"#, #"["a","b","c","y"]"#)
            ok(a.flatMap(j).map { LiveAppFile.deepEqual($0, ["a", "c", "y", "x"]) } ?? false, "array of values: my add + delete and their add all kept (\(a ?? "nil"))")
            a = m1("[1,2,3]", "[1,2,3,4]", "[1,3]")
            ok(same(a, "[1,3,4]"), "array: their delete stays deleted, my add kept (\(a ?? "nil"))")
            a = m1("[1,2]", "[1,2,3]", "[0,1,2]")
            ok(same(a, "[0,1,2,3]"), "array: their insert at the front keeps its place (\(a ?? "nil"))")
            let rb = #"{"rows":[{"id":1,"v":"a"},{"id":2,"v":"b"}],"t":1}"#
            let rl = #"{"rows":[{"id":1,"v":"A"},{"id":2,"v":"b"},{"id":3,"v":"c"}],"t":1}"#
            let rr = #"{"rows":[{"v":"B","id":2},{"id":4,"v":"d"}],"t":1}"#      // reordered, row 1 deleted, row 2 edited, row 4 added
            a = m1(rb, rl, rr)
            ok(same(a, #"{"rows":[{"id":1,"v":"A"},{"id":2,"v":"B"},{"id":4,"v":"d"},{"id":3,"v":"c"}],"t":1}"#),
               "rows with ids inside an object: edits to different rows, adds on both, edit beats delete (\(a ?? "nil"))")
            a = m1(#"[{"id":1,"v":"a","n":0}]"#, #"[{"id":1,"v":"A","n":0}]"#, #"[{"id":1,"v":"a","n":5}]"#)
            ok(same(a, #"[{"id":1,"v":"A","n":5}]"#), "same row, different fields: both kept (\(a ?? "nil"))")
            a = m1("[1,1]", "[1,1,2]", "[1,1,3]")
            ok(same(a, "[1,1,2]"), "array with duplicates: local wins (\(a ?? "nil"))")
            let mb: S = ["k": "[1,2,3]", "o": rb], ml: S = ["k": "[1,2,3,4]", "o": rl], mr: S = ["k": "[1,3]", "o": rr]
            let mm = LiveAppFile.merge(base: mb, local: ml, remote: mr)
            ok(LiveAppFile.same(LiveAppFile.merge(base: mb, local: ml, remote: mm), mm) && LiveAppFile.same(LiveAppFile.merge(base: mb, local: mm, remote: mr), mm),
               "merging the merge again changes nothing")
            // true is not 1 (#6).
            ok(!LiveAppFile.jsonEqual("true", "1") && !LiveAppFile.jsonEqual(#"{"a":true}"#, #"{"a":1}"#) && !LiveAppFile.jsonEqual("[0]", "[false]")
               && LiveAppFile.jsonEqual(#"{"a":true,"b":1}"#, #"{"b":1.0,"a":true}"#), "true ≠ 1, false ≠ 0; same data still equal")
            a = m1(#"{"x":1}"#, #"{"x":true}"#, #"{"x":1,"z":0}"#)
            ok(same(a, #"{"x":true,"z":0}"#), "my change 1 → true isn't taken for no change (\(a ?? "nil"))")
            ok(!LiveAppFile.same(["k": "1"], ["k": "true"]), "storages with 1 and true differ")
            // Page bytes in other encodings (#15a): never mangled.
            func bytes(_ parts: [UInt8]...) -> Data { Data(parts.joined()) }
            let ascii = { (t: String) in Array(t.utf8) }
            ok(LiveAppFile.decodeText(bytes(ascii("<meta charset=\"iso-8859-1\">caf"), [0xE9])).hasSuffix("café"), "Latin 1 page with <meta charset>")
            ok(LiveAppFile.decodeText(bytes(ascii("<meta http-equiv=Content-Type content='text/html; charset=windows-1252'>"), [0x93, 0x68, 0x94]))
                .hasSuffix("\u{201C}h\u{201D}"), "Windows 1252 page via http-equiv")
            ok(LiveAppFile.decodeText(Data("<meta charset=iso-8859-1>café".utf8)).hasSuffix("café"), "valid UTF-8 wins over a wrong <meta charset>")
            ok(LiveAppFile.decodeText(bytes(ascii("no meta "), [0xE9])) == "no meta é", "no charset, not UTF-8: Latin 1, not replacement characters")
            ok(LiveAppFile.decodeText(bytes([0xFF, 0xFE], [0x68, 0, 0xE9, 0])) == "hé" && LiveAppFile.decodeText(bytes([0xEF, 0xBB, 0xBF], ascii("x"))) == "x",
               "byte-order marks (UTF-16, UTF-8)")
            return good ? 0 : 1
        case "--live-app-set":
            guard args.count >= 5 else { fputs("usage: --live-app-set <server path> <key> <value>\n", stderr); return 1 }
            return wait {
                do {
                    let (d, tag) = try await LiveAPI.get(args[2])
                    let text = LiveAppFile.decodeText(d)
                    var (html, st) = (text, LiveAppFile.Storage())
                    switch LiveAppFile.parse(text) {
                    case .app(let h, let s): (html, st) = (h, s)
                    case .page: break
                    case .unreadable(_, let why):       // saving would append a second block after the damaged one
                        print("error: can't read the file's data (\(why)); not saved"); return 1
                    }
                    st[args[3]] = args[4]
                    _ = try await LiveAPI.put(args[2], Data(LiveAppFile.encode(html: html, storage: st).utf8), ifMatch: tag)
                    print("set \(args[3])"); return 0
                } catch { print("error: \(error)"); return 1 }
            }
        case "--live-app-get":
            guard args.count >= 3 else { fputs("usage: --live-app-get <server path>\n", stderr); return 1 }
            return wait {
                do {
                    let (d, _) = try await LiveAPI.get(args[2])
                    for (k, v) in LiveAppFile.decode(LiveAppFile.decodeText(d)).storage.sorted(by: { $0.key < $1.key }) { print("\(k) = \(v)") }
                    return 0
                } catch { print("error: \(error)"); return 1 }
            }
        case "--cat":
            // Prints a server file as it is on the server (for checking what an upload left there).
            guard args.count >= 3 else { fputs("usage: --cat <server path>\n", stderr); return 1 }
            Task { @MainActor in
                guard let (d, _) = try? await LiveAPI.get(args[2]) else { fputs("not found\n", stderr); exit(1) }
                FileHandle.standardOutput.write(d); exit(0)
            }
            RunLoop.main.run()
            return 0
        case "--open-live":
            guard args.count >= 3 else { fputs("usage: --open-live <server path> [convert]\n", stderr); return 1 }
            Config.defaults.set(["path": args[2], "mode": args.count >= 4 && args[3] == "convert" ? "convert" : "open"],
                                forKey: Config.Key.liveRequest)
            Config.defaults.synchronize()
            Notify.post(Notify.live)
            return 0
        case "--live-app-e2e":
            // End to end in a real window: page ↔ server both ways, a clash, and waiting while a field has focus.
            let path = Config.testRoot + "/e2e-\(Int(Date().timeIntervalSince1970)).live"
            let html = "<html><body><div id=out></div><input id=f><select id=filt><option>All</option><option>Bid</option></select><p id=shown></p><input id=t><input id=a><script>window.__m=Math.random();document.getElementById('filt').onchange=e=>{document.getElementById('shown').textContent='filter '+e.target.value;localStorage.setItem('shared',localStorage.getItem('shared'))};document.getElementById('out').textContent=localStorage.getItem('shared');const t=document.getElementById('t');t.value=localStorage.getItem('t')||'';t.oninput=()=>localStorage.setItem('t',t.value);const a=document.getElementById('a');setTimeout(()=>{a.value=localStorage.getItem('a')||''},150);a.oninput=()=>localStorage.setItem('a',a.value)</script></body></html>"
            Task { @MainActor in
                var good = true
                func ok(_ b: Bool, _ what: String) { print((b ? "PASS " : "FAIL ") + what); good = good && b }
                func pause(_ s: Double) async { try? await Task.sleep(nanoseconds: UInt64(s * 1e9)) }
                func server() async -> LiveAppFile.Storage {
                    guard let (d, _) = try? await LiveAPI.get(path) else { return [:] }
                    return LiveAppFile.decode(String(decoding: d, as: UTF8.self)).storage
                }
                func remoteSet(_ k: String, _ v: String, at other: String? = nil) async {
                    let target = other ?? path   // a second client: retries on 412 like CloudSync does
                    for _ in 0..<5 {
                        guard let (d, tag) = try? await LiveAPI.get(target) else { return }
                        let text = String(decoding: d, as: UTF8.self)
                        var (h, st) = (text, LiveAppFile.Storage())
                        switch LiveAppFile.parse(text) {
                        case .app(let ph, let ps): (h, st) = (ph, ps)
                        case .page: break
                        case .unreadable(_, let why): print("  (remote set refused: \(why))"); return
                        }
                        st[k] = v
                        do { _ = try await LiveAPI.put(target, Data(LiveAppFile.encode(html: h, storage: st).utf8), ifMatch: tag); return }
                        catch DAVError.preconditionFailed { print("  (second client got 412, retrying)") }
                        catch { print("  (remote set failed: \(error))"); return }
                    }
                }
                if (try? await WebDAV.shared.stat(Config.testRoot)) == nil { try? await WebDAV.shared.mkcol(Config.testRoot) }
                let text = LiveAppFile.encode(html: html, storage: ["shared": "0"])
                guard let tag = try? await LiveAPI.put(path, Data(text.utf8), ifMatch: nil, createOnly: true) else { print("create failed"); exit(1) }
                let w = LiveAppWindow(path: path, text: text, etag: tag)
                w.show()
                await pause(2)
                func out() async -> String { await w.testEval("return document.getElementById('out').textContent") as? String ?? "?" }
                ok(await out() == "0", "page reads its data from the file")
                print("window \(w.window.windowNumber)"); fflush(stdout)
                var opened: [URL] = []
                LiveAppWindow.openExternal = { opened.append($0) }                // never launch the browser from a test
                // ⌘A / ⌘C / ⌘V / ⌘Z reach a field in the page (Edit menu), through the real key event path.
                AppDelegate.installMainMenu()
                @MainActor func key(_ ch: String, _ code: UInt16) async {
                    w.window.makeKeyAndOrderFront(nil)
                    w.window.makeFirstResponder(w.window.contentView)
                    for t in [NSEvent.EventType.keyDown, .keyUp] {
                        if let e = NSEvent.keyEvent(with: t, location: .zero, modifierFlags: .command, timestamp: ProcessInfo.processInfo.systemUptime,
                                                    windowNumber: w.window.windowNumber, context: nil, characters: ch,
                                                    charactersIgnoringModifiers: ch, isARepeat: false, keyCode: code) { NSApp.sendEvent(e) }
                    }
                    await pause(0.4)
                }
                let pb = NSPasteboard.general
                let saved = (pb.pasteboardItems ?? []).map { i in i.types.compactMap { t in i.data(forType: t).map { (t, $0) } } }
                _ = await w.testEval("const f=document.getElementById('f'); f.focus(); f.value='hello'; return 1")
                await key("a", 0)
                let sel = await w.testEval("const f=document.getElementById('f'); return f.selectionStart + ',' + f.selectionEnd") as? String
                ok(sel == "0,5", "⌘A selects all in a page field (\(sel ?? "nil"))")
                pb.clearContents()
                await key("c", 8)
                ok(pb.string(forType: .string) == "hello", "⌘C copies (\(pb.string(forType: .string) ?? "nil"))")
                _ = await w.testEval("const f=document.getElementById('f'); f.value=''; f.focus(); return 1")
                await key("v", 9)
                let pasted = await w.testEval("return document.getElementById('f').value") as? String
                ok(pasted == "hello", "⌘V pastes (\(pasted ?? "nil"))")
                await key("z", 6)
                let undone = await w.testEval("return document.getElementById('f').value") as? String
                ok(undone == "", "⌘Z undoes the paste (\(undone ?? "nil"))")
                pb.clearContents()                                                  // put the clipboard back
                if !saved.isEmpty {
                    pb.writeObjects(saved.map { pairs in let i = NSPasteboardItem(); for (t, d) in pairs { i.setData(d, forType: t) }; return i })
                }
                _ = await w.testEval("document.getElementById('f').value=''; document.getElementById('f').blur(); return 1")
                await pause(1)
                // A script can't send you to a web site; only a click opens the browser.
                _ = await w.testEval("location.href='https://example.com/redirect'; return 1")
                await pause(1)
                let stayed = await out() == "0"
                ok(!opened.contains { $0.path == "/redirect" } && stayed, "script navigation is blocked, page stays")
                _ = await w.testEval("localStorage.setItem('mine','A'); return 1")
                await pause(3)
                ok(await server()["mine"] == "A", "edit in the page reaches the server")
                // Per-person keys (open tab etc.) stay on this Mac: never saved to the file, never sent to the other person.
                _ = await w.testEval("localStorage.setItem('list_tab','mine'); return 1")
                await pause(2)
                let srvTab = await server()["list_tab"]
                let myTab = await w.testEval("return localStorage.getItem('list_tab')") as? String
                ok(srvTab == nil && myTab == "mine", "a tab switch stays on this Mac (not synced)")
                await remoteSet("list_tab", "theirs")
                await pause(3)
                ok((await w.testEval("return localStorage.getItem('list_tab')") as? String) == "mine", "…and their tab switch doesn't change mine")
                // Zoom: ⌘+ / ⌘0 work on the page.
                w.liveZoomIn(nil); let zoomed = (w.window.contentView as? WKWebView)?.pageZoom ?? 1; w.liveActualSize(nil)
                ok(zoomed > 1 && (w.window.contentView as? WKWebView)?.pageZoom == 1, "zoom in / actual size")
                // Quick edits of one JSON value while a save is in flight must not reload my own page.
                let m0 = await w.testEval("return window.__m") as? Double
                for i in 1...4 {
                    _ = await w.testEval("localStorage.setItem('obj', JSON.stringify({b:\(i), a:{x:\(i), y:'z'}})); return 1")
                    await pause(0.45)
                }
                await pause(3)
                let m1 = await w.testEval("return window.__m") as? Double
                ok(m0 != nil && m0 == m1, "my own quick edits never reload my page")
                await remoteSet("mine", "A")                                    // someone saves a value I already have
                await pause(3)
                ok(await w.testEval("return window.__m") as? Double == m0, "a remote save that changes nothing I have doesn't reload")
                ok(LiveAppFile.jsonEqual(await server()["obj"] ?? "", #"{"b":4,"a":{"x":4,"y":"z"}}"#), "…and the last one is saved")
                _ = await w.testEval("const s=document.getElementById('filt'); window.__cloudsyncTrustAll=true; s.value='Bid'; s.dispatchEvent(new Event('change',{bubbles:true})); return 1")
                await remoteSet("shared", "1")
                await pause(3.5)
                ok(await out() == "1", "someone else's edit shows up in the page")
                let filt = await w.testEval("return document.getElementById('filt').value + '|' + document.getElementById('shown').textContent") as? String
                ok(filt == "Bid|filter Bid", "…and my filter stayed set and applied (\(filt ?? "nil"))")
                ok(await w.testEval("return localStorage.getItem('mine')") as? String == "A", "…and my edit is still there")
                await remoteSet("shared", "2")                               // lands first; the page saves on a stale ETag → 412 → merge
                _ = await w.testEval("localStorage.setItem('mine','B'); return 1")
                await pause(4)
                let s = await server()
                print("  server: \(s)  page out: \(await out())")
                ok(s["mine"] == "B" && s["shared"] == "2", "both saved at once: server keeps both")
                ok(await out() == "2", "…and the page shows both")
                _ = await w.testEval("document.getElementById('f').focus(); return 1")
                await remoteSet("shared", "3")
                await pause(3)
                ok(await out() == "2", "no reload while typing in a field")
                _ = await w.testEval("document.getElementById('f').blur(); return 1")
                await pause(3)
                ok(await out() == "3", "update arrives after leaving the field")
                // Page code edited elsewhere (e.g. by Claude Code), data block kept → page reloads with new code, same data
                func putRaw(_ t: String) async {
                    guard let (_, tag) = try? await LiveAPI.get(path) else { return }
                    _ = try? await LiveAPI.put(path, Data(t.utf8), ifMatch: tag)
                }
                let html2 = html.replacingOccurrences(of: "<div id=out>", with: "<h1 id=v>v2</h1><div id=out>")
                await putRaw(LiveAppFile.encode(html: html2, storage: await server()))
                await pause(3.5)
                let v2 = await w.testEval("return document.getElementById('v') ? document.getElementById('v').textContent : ''") as? String
                let o2 = await out()
                ok(v2 == "v2" && o2 == "3", "code change shows up live, data kept")
                // Code replaced with no data block at all → data is kept and written back
                let html3 = html.replacingOccurrences(of: "<div id=out>", with: "<h1 id=v>v3</h1><div id=out>")
                await putRaw(html3)
                await pause(3.5)
                let s3 = await server()
                let v3 = await w.testEval("return document.getElementById('v').textContent") as? String
                ok(v3 == "v3" && s3["shared"] == "3" && s3["mine"] == "B",
                   "file saved without its data: data put back, page updated")
                func rawText() async -> String {
                    guard let (d, _) = try? await LiveAPI.get(path) else { return "" }
                    return String(decoding: d, as: UTF8.self)
                }
                func get(_ k: String) async -> String? { await w.testEval("return localStorage.getItem('\(k)')") as? String }
                // The page reloading itself right after an edit must not drop that edit (base kept).
                _ = await w.testEval("localStorage.setItem('mine','R'); location.reload(); return 1")
                await pause(3.5)
                let mineR = await server()["mine"], pageR = await get("mine")
                ok(mineR == "R" && pageR == "R", "page reloads itself right after an edit: edit kept")
                // A field showing data that someone else changed: their value wins over my old on-screen value.
                _ = await w.testEval("const t=document.getElementById('t'); t.value='mine'; t.dispatchEvent(new Event('input',{bubbles:true})); return 1")
                await pause(3)
                await remoteSet("t", "theirs")
                await pause(3.5)
                let tv = await w.testEval("return document.getElementById('t').value") as? String
                let ts = await server()["t"]
                ok(tv == "theirs" && ts == "theirs", "after a reload, a data field keeps someone else's newer value (\(tv ?? "nil"), \(ts ?? "nil"))")
                // Undo while the save is in flight (timing: the race may not trigger; must pass either way).
                _ = await w.testEval("localStorage.setItem('mine','H'); return 1")
                await pause(0.45)
                _ = await w.testEval("localStorage.setItem('mine','R'); return 1")
                await pause(3.5)
                let mineU = await server()["mine"], pageU = await get("mine")
                ok(mineU == "R" && pageU == "R", "undo during a save sticks")
                // Quitting right after an edit (inside the 400 ms debounce): flush saves it.
                _ = await w.testEval("localStorage.setItem('mine','Q'); return 1")
                await w.flush()
                ok(await server()["mine"] == "Q", "quit/close right after an edit: flush saves it")
                // A field the page fills from storage after load, edited here, then changed by someone else: the reload
                // must not put my old value back (and save it over theirs).
                _ = await w.testEval("window.__cloudsyncTrustAll=true; const a=document.getElementById('a'); a.value='mine2'; a.dispatchEvent(new Event('input',{bubbles:true})); return 1")
                await pause(3)
                await remoteSet("a", "theirs2")
                await pause(4)
                let av = await w.testEval("return document.getElementById('a').value") as? String, asv = await server()["a"]
                ok(av == "theirs2" && asv == "theirs2", "field filled from storage later: their newer value survives the reload (\(av ?? "nil"), \(asv ?? "nil"))")
                // Claude Code appends code after the data block: it runs, data kept, and it survives the next save.
                let before = await server()
                await putRaw(await rawText() + "<script>document.body.insertAdjacentHTML('beforeend','<p id=cc>cc</p>')</script>\n")
                await pause(3.5)
                let cc = await w.testEval("return document.getElementById('cc') ? 'yes' : 'no'") as? String
                let afterTail = await server()
                ok(cc == "yes" && LiveAppFile.same(afterTail, before), "code added after the data block runs, data kept")
                _ = await w.testEval("localStorage.setItem('mine','D'); return 1")
                await pause(3)
                if case .app(let h, let st) = LiveAppFile.parse(await rawText()) {
                    ok(h.contains("id=cc") && st["mine"] == "D" && st["shared"] == before["shared"], "…and it stays in the page when the page saves")
                } else { ok(false, "…and it stays in the page when the page saves") }
                // Saved with Windows line endings: same data, still one block after the next save.
                await putRaw(await rawText().replacingOccurrences(of: "\n", with: "\r\n"))
                await pause(3.5)
                _ = await w.testEval("localStorage.setItem('mine','E'); return 1")
                await pause(3)
                let crlfText = await rawText()
                let mineE = await server()["mine"], outE = await out()
                ok(crlfText.components(separatedBy: "CloudSync Live App 1").count == 2 && mineE == "E" && outE == before["shared"],
                   "Windows line endings: one data block, edits still saved")
                // Damaged data block: read only, the file is never written; once fixed, the page restarts from it.
                if case .app(let h6, _) = LiveAppFile.parse(crlfText) {
                let broken = h6 + LiveAppFile.marker + #"{"storage":{"mine":"# + "</script>\n"
                await putRaw(broken)
                await pause(3)
                _ = await w.testEval("localStorage.setItem('mine','Z'); return 1")
                await pause(3)
                let untouched = await rawText() == broken
                ok(untouched && w.testStatus.lowercased().contains("read only"), "unreadable data: read only, file never overwritten (\(w.testStatus))")
                await putRaw(LiveAppFile.encode(html: h6, storage: ["shared": "7", "mine": "F"]))
                await pause(4)
                let mineF = await get("mine"), outF = await out()
                ok(outF == "7" && mineF == "F" && !w.testStatus.lowercased().contains("read only"),
                   "file fixed: page restarts with its data, edits made while read only dropped")
                _ = await w.testEval("localStorage.setItem('mine','G'); return 1")
                await pause(3)
                ok(await server() == ["shared": "7", "mine": "G"], "…and saving works again")
                } else { ok(false, "file readable before the damaged-block case") }
                // Viewer without write permission whose page writes its own data: never saves, still gets updates.
                w.testReadOnly = true
                await pause(2)
                _ = await w.testEval("localStorage.setItem('view','x'); return 1")
                await pause(2)
                ok(await server()["view"] == nil, "read only: the page's own writes are never saved")
                await remoteSet("shared", "9")
                await pause(4)
                ok(await out() == "9", "read only with local writes: someone else's change still arrives (\(await out()), \(w.testStatus))")
                w.window.close()
                await pause(1.5)
                // A page that listens for "storage" events is updated in place: no reload, its JS state (filters) kept.
                let path2 = Config.testRoot + "/e2e-ev-\(Int(Date().timeIntervalSince1970)).live"
                let evHTML = "<html><body><div id=out></div><script>window.__s=Math.random();const o=document.getElementById('out');o.textContent=localStorage.getItem('shared');addEventListener('storage',e=>{if(e.key==='shared')o.textContent=e.newValue})</script></body></html>"
                let text2 = LiveAppFile.encode(html: evHTML, storage: ["shared": "0"])
                if let tag2 = try? await LiveAPI.put(path2, Data(text2.utf8), ifMatch: nil, createOnly: true) {
                    let w2 = LiveAppWindow(path: path2, text: text2, etag: tag2)
                    w2.show()
                    await pause(2)
                    let s0 = await w2.testEval("return window.__s") as? Double
                    await remoteSet("shared", "5", at: path2)
                    await pause(4)
                    let o2 = await w2.testEval("return document.getElementById('out').textContent") as? String
                    let s1 = await w2.testEval("return window.__s") as? Double
                    ok(o2 == "5" && s0 != nil && s0 == s1, "page with a storage listener: updated in place, no reload (\(o2 ?? "nil"))")
                    w2.window.close()
                    await pause(1.5)
                    try? await WebDAV.shared.delete(path2)
                } else { ok(false, "create the storage-event page") }
                try? await WebDAV.shared.delete(path)
                try? await WebDAV.shared.delete(Config.testRoot)
                exit(good ? 0 : 1)
            }
            NSApplication.shared.setActivationPolicy(.accessory)
            NSApplication.shared.run()
            return 0
        case "--live-test":
            return wait {
                let path = Config.testRoot + "/live-test-\(Int(Date().timeIntervalSince1970)).live"
                func ok(_ b: Bool, _ what: String) -> Bool { print((b ? "PASS " : "FAIL ") + what); return b }
                var madeFolder = false
                if (try? await WebDAV.shared.stat(Config.testRoot)) == nil {
                    do { try await WebDAV.shared.mkcol(Config.testRoot); madeFolder = true } catch { print("error: \(error)"); return 1 }
                }
                do {
                    var good = true
                    let e1 = try await LiveAPI.put(path, Data("v1".utf8), ifMatch: nil, createOnly: true)
                    good = ok(!e1.isEmpty, "create returns an ETag") && good
                    do { _ = try await LiveAPI.put(path, Data("dup".utf8), ifMatch: nil, createOnly: true); good = ok(false, "create-only refuses an existing file") && good }
                    catch DAVError.preconditionFailed { good = ok(true, "create-only refuses an existing file") && good }
                    let e2 = try await LiveAPI.put(path, Data("v2".utf8), ifMatch: e1)
                    good = ok(e2 != e1, "save with current ETag works, new ETag") && good
                    do { _ = try await LiveAPI.put(path, Data("stale".utf8), ifMatch: e1); good = ok(false, "stale save gets 412") && good }
                    catch DAVError.preconditionFailed { good = ok(true, "stale save gets 412") && good }
                    let (d, tag) = try await LiveAPI.get(path)
                    good = ok(String(decoding: d, as: UTF8.self) == "v2" && tag == e2, "GET returns latest text and same ETag") && good
                    let h = try await LiveAPI.head(path)
                    good = ok(h.etag == e2 && h.canEdit, "ETag check matches, editable") && good
                    let found = try await LiveAPI.search()
                    print("search found \(found.count) .live file(s)")
                    good = ok(found.contains { $0.path == path && $0.isMine }, "search finds it under Mine") && good
                    try await WebDAV.shared.delete(path)
                    if madeFolder { try? await WebDAV.shared.delete(Config.testRoot); madeFolder = false }
                    return good ? 0 : 1
                } catch {
                    print("error: \(error)")
                    try? await WebDAV.shared.delete(path)
                    if madeFolder { try? await WebDAV.shared.delete(Config.testRoot); madeFolder = false }
                    return 1
                }
            }
        case "--menu-test":                             // the menu's rows while files transfer, and "Show files"
            return MainActor.assumeIsolated {
                let file = "ProgressRow ", top = "Header OverallRow DisclosureRow"
                let open = top + " " + String(repeating: file, count: 8).trimmingCharacters(in: .whitespaces)   // 1 + 5 uploads, 1 + 1 download
                let got = AppDelegate().testMenu(), want = [top, open, open, top, "Header"]
                for (g, w) in zip(got, want) { print((g == w ? "ok   " : "FAIL ") + g) }
                return got == want ? 0 : 1
            }
        case "--meter-test":                            // overall progress counting (no server)
            var bad = 0
            func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
            var m = TransferMeter()
            ok(m.update(counter: 100, active: 0, partial: 0, waiting: 0, system: nil, now: 0) == nil, "idle shows nothing")
            var r = m.update(counter: 102, active: 3, partial: 1.5, waiting: 0, system: nil, now: 1)
            ok(r?.done == 2 && r?.total == 5 && r?.progress == 3.5, "counts from the last idle counter")
            r = m.update(counter: 104, active: 3, partial: 0, waiting: 0, system: (1, 400), now: 2)
            ok(r?.done == 1 && r?.total == 400, "the system's total")
            r = m.update(counter: 110, active: 2, partial: 0, waiting: 1, system: (10, 60), now: 3)
            ok(r?.done == 10 && r?.total == 60, "follows the system's total down")
            r = m.update(counter: 159, active: 1, partial: 1, waiting: 0, system: (59, 60), now: 4)
            ok(r?.done == 59 && r?.active == 1 && r?.total == 60, "a running file is not done")
            r = m.update(counter: 160, active: 0, partial: 0, waiting: 0, system: nil, now: 5)
            ok(r?.done == 60 && r?.total == 60 && r?.progress == 60, "finished bar is full")
            ok(m.update(counter: 160, active: 0, partial: 0, waiting: 0, system: nil, now: 8) != nil, "full bar stays a moment")
            ok(m.update(counter: 160, active: 0, partial: 0, waiting: 0, system: nil, now: 11) == nil, "then goes away")
            r = m.update(counter: 160, active: 1, partial: 0, waiting: 0, system: nil, now: 20)
            ok(r?.done == 0 && r?.total == 1, "the next batch starts at zero")
            var t = TransferSummary(); t.up = .init(done: 199, active: 1, total: 200, progress: 199.99)
            ok(t.percent == 99, "no 100 % before the last file is done")

            // "Always Keep on This Mac": the system starts a few files at a time, the backlog has the rest.
            var p = TransferMeter()
            ok(p.update(counter: 5000, active: 0, partial: 0, waiting: 0, system: nil, backlog: 68_088, now: 0) == nil,
               "a backlog alone doesn't start the bar")
            r = p.update(counter: 5000, active: 6, partial: 0, waiting: 0, system: (0, 6), backlog: 68_088, now: 1)
            ok(r?.done == 0 && r?.active == 6 && r?.total == 68_088, "the backlog is the total, not the system's 6")
            r = p.update(counter: 5812, active: 6, partial: 3, waiting: 0, system: (798, 804), backlog: 67_276, now: 2)
            var d = TransferSummary(); d.down = r
            ok(r?.done == 812 && r?.total == 68_088 && d.percent == 1, "812 done of 68,088, 1 %")
            ok(d.lines == ["↓ 812 of 68,088 downloaded · 6 now · 67,270 to go"] && d.title == "812 of 68,088 files done",
               "line: " + (d.lines.first ?? "-"))
            r = p.update(counter: 5900, active: 0, partial: 0, waiting: 0, system: nil, backlog: 67_188, now: 3)
            d.down = r
            ok(r?.done == 900 && r?.total == 68_088 && d.percent < 100, "a pause between the system's rounds isn't 100 %")
            ok(p.update(counter: 5900, active: 0, partial: 0, waiting: 0, system: nil, backlog: 67_188, now: 60) != nil,
               "nor the end of the batch")
            r = p.update(counter: 6000, active: 4, partial: 0, waiting: 0, system: (2, 30), backlog: 67_088, now: 70)
            ok(r?.done == 1000 && r?.total == 68_088, "the next round keeps counting (the system's restart at 2 of 30 doesn't)")
            r = p.update(counter: 73_085, active: 3, partial: 0, waiting: 0, system: (40, 43), backlog: 3, now: 80)
            d.down = r
            ok(r?.done == 68_085 && r?.total == 68_088 && d.percent == 99, "the last files: 99 %")
            r = p.update(counter: 73_088, active: 0, partial: 0, waiting: 0, system: nil, backlog: 0, now: 81)
            d.down = r
            ok(r?.done == 68_088 && r?.total == 68_088 && d.percent == 100 && d.fraction == 1, "all done: full bar")
            ok(p.update(counter: 73_088, active: 0, partial: 0, waiting: 0, system: nil, backlog: 0, now: 87) == nil,
               "then goes away")
            var q = TransferMeter()
            _ = q.update(counter: 0, active: 2, partial: 0, waiting: 0, system: (0, 2), backlog: 500, now: 0)
            ok(q.update(counter: 2, active: 0, partial: 0, waiting: 0, system: nil, backlog: 498, now: 1) != nil
               && q.update(counter: 2, active: 0, partial: 0, waiting: 0, system: nil, backlog: 498, now: 200) == nil,
               "nothing moving for 2 minutes: the bar goes")

            // The work done doesn't move back; the percent follows done / total when files join.
            var a = TransferSummary(); a.down = .init(done: 500, active: 2, total: 1000, progress: 501)
            var dip = TransferSummary(); dip.down = .init(done: 495, active: 2, total: 1000, progress: 496)
            ok(dip.holding(a).fraction == a.fraction, "same total: the bar holds at \(Int(a.fraction * 100)) %")
            // A folder pinned mid-way adds files.
            var b = TransferSummary(); b.down = .init(done: 510, active: 2, total: 5000, progress: 511)
            let held = b.holding(a)
            ok(held.fraction * 5000 >= a.fraction * 1000 && held.done == 510 && held.total == 5000 && held.percent == 10,
               "files joined: 510 of 5,000 is \(held.percent) %, not \(Int(a.fraction * 100)) %")
            // 89 uploads near the end, then the pinned backlog joins (the menu showed "189 of 13,549 files done 88%").
            var ups = TransferSummary(); ups.up = .init(done: 78, active: 1, total: 89, progress: 78.5)
            var both = ups; both.down = .init(done: 111, active: 3, total: 13_460, progress: 111)
            let joined = both.holding(ups.holding(TransferSummary()))
            ok(ups.percent == 88 && joined.title == "189 of 13,549 files done" && joined.percent == 1,
               "\(joined.title) \(joined.percent) % (was \(ups.percent) %)")
            ok(joined.holding(joined).fraction == joined.fraction, "and holds there")
            var full = TransferSummary(); full.down = .init(done: 10, active: 0, total: 10, progress: 10)
            ok(b.holding(full).fraction < 0.2, "a finished bar starts over")
            var tail = TransferSummary(); tail.down = .init(done: 999, active: 1, total: 1000, progress: 999.9)
            var more = TransferSummary(); more.down = .init(done: 999, active: 1, total: 1001, progress: 999.9)
            let m2 = more.holding(tail.holding(TransferSummary()))
            ok(m2.fraction < 1 && m2.percent == 99, "never full before done")
            ok(d.lines(short: true) == ["↓ 68,088 of 68,088"], "short line: " + (d.lines(short: true).first ?? "-"))
            ok(b.holding(nil).fraction == b.fraction && TransferSummary().holding(a).isEmpty, "no previous / nothing: as is")

            // Store.pinnedBacklog and PinnedBacklog on a scratch database.
            let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cloudsync-meter-\(UUID().uuidString)")
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            defer { try? FileManager.default.removeItem(at: dir) }
            if let s = try? Store(url: dir.appendingPathComponent("t.sqlite")) {
                func put(_ id: String, _ parent: String, dir: Bool = false, pinned: Bool = false, lazy: Bool = false,
                         mat: Bool = false, missing: Bool = false) {
                    s.upsert(ItemRecord(id: id, parent: parent, name: id, isDir: dir, etag: "e", size: 1, mtime: 0, perms: "",
                                        listedEtag: nil, pinned: pinned, missing: missing, seq: 1, touched: 0,
                                        materialized: mat, lazy: lazy))
                }
                let root = Store.rootID
                put("P", root, dir: true, pinned: true, mat: true)            // pinned folder
                put("p1", "P"); put("p2", "P"); put("p3", "P", mat: true)     // 2 to go, 1 on disk
                put("S", "P", dir: true, mat: true)                           // sub-folder: inherits
                put("s1", "S"); put("s2", "S", missing: true)                 // 1 to go, 1 gone from the server
                put("L", "P", dir: true, lazy: true)                          // "Keep Only in Cloud" inside: not counted
                put("l1", "L")
                put("LP", "L", dir: true, pinned: true)                       // pinned again below that: counted
                put("lp1", "LP")
                put("N", "P", dir: true, pinned: true)                        // pinned inside pinned: counted once
                put("n1", "N")
                put("U", root, dir: true); put("u1", "U")                     // not pinned
                put("F", "U", pinned: true)                                   // a pinned file on its own
                ok(s.pinnedBacklog() == 6, "pinned backlog \(s.pinnedBacklog().map(String.init) ?? "nil") (want 6)")
                let pb = PinnedBacklog(open: { s })
                ok(pb.value(counter: 0) == nil, "unknown before the first count")
                pb.countNow()
                ok(pb.value(counter: 0) == 6 && pb.value(counter: 2) == 4 && pb.value(counter: 99) == 0,
                   "finished downloads come off the cached count")
                s.setMaterialized(["p1", "p2"], true)
                s.addFinishedFile(download: true); s.addFinishedFile(download: true)
                pb.refresh(maxAge: 0); pb.wait()
                ok(pb.value(counter: 2) == 4, "database unchanged: no count, finished files still come off")
                _ = s.nextSeq()
                pb.refresh(maxAge: 0); pb.wait()
                ok(pb.value(counter: 2) == 4 && pb.value(counter: 3) == 3, "database changed: counted again from that counter")
                s.setMaterialized(["s1"], true)
                pb.recount(); pb.refresh(maxAge: 60); pb.wait()
                ok(pb.value(counter: 2) == 3, "a pin from the app counts again at once")

                // 4.4.8: block-listed ("frozen") items gone from this Mac (FrozenCleanup), on a scratch folder.
                let fm = FileManager.default, local = dir.appendingPathComponent("local")
                for d in ["Code/repo/.git/objects", "Code/repo/src"] {
                    try? fm.createDirectory(at: local.appendingPathComponent(d), withIntermediateDirectories: true)
                }
                let onDisk = ["Code/repo/.git/HEAD", "Code/repo/src/main.c", "Code/repo/src/debug.log"]
                for f in onDisk { fm.createFile(atPath: local.appendingPathComponent(f).path, contents: Data("x".utf8)) }
                func node(_ id: String, _ parent: String, _ name: String, dir: Bool = false, pinned: Bool = false, mat: Bool = false) {
                    s.upsert(ItemRecord(id: id, parent: parent, name: name, isDir: dir, etag: "e", size: 1, mtime: 0, perms: "",
                                        listedEtag: nil, pinned: pinned, missing: false, seq: 1, touched: 0, materialized: mat))
                }
                let base = s.pinnedBacklog() ?? -1
                if s.item(root) == nil { node(root, "", "CloudSync", dir: true, mat: true) }
                node("C", root, "Code", dir: true, pinned: true, mat: true)
                node("R", "C", "repo", dir: true, mat: true)
                node("G", "R", ".git", dir: true, mat: true)                  // frozen, on this Mac
                node("gH", "G", "HEAD", mat: true); node("gO", "G", "objects", dir: true, mat: true)
                node("gW", "G", "worktrees", dir: true, mat: true)           // frozen, gone here, still on the server
                node("gW1", "gW", "gitdir")
                node("W", "C", "_wk", dir: true, mat: true)                   // frozen, gone here and from the server
                node("W1", "W", "a", dir: true, mat: true); node("W2", "W1", "b"); node("W3", "W", "c")
                node("D", "R", "src", dir: true, mat: true)
                node("D1", "D", "main.c", mat: true)
                node("D2", "D", "gone.c")                                     // not blocked: never touched here
                s.addSkipped(path: "Code/_wk/x.log", parent: "Code/_wk", origin: "local")       // gone: stale
                s.addSkipped(path: "Code/repo/src/debug.log", parent: "Code/repo/src", origin: "local")
                s.addSkipped(path: "Gone/.git", parent: "Gone", origin: "server")               // folder unknown: stale
                s.addSkipped(path: "Code/repo/.DS_Store", parent: "Code/repo", origin: "server")
                let bl = Blocklist(patterns: [".git", "Code/_wk", "*.log"])
                let wide = Blocklist(patterns: [".git", "Code/_wk", "*.log", "out/", "/Top/**/dist", "~$*"])
                let sample = ["Code", "Code/_wk", "Code/_wk/a/b.txt", "Code/repo/.git/HEAD", "x/y.log", "x/out", "x/out/z",
                              "Top/a/b/dist", "Top/dist", "Other/dist", "a/~$doc.docx", "Code/_wkx", "code/_WK/q"]
                ok(sample.allSatisfy { p in [false, true].allSatisfy { d in
                    wide.isBlocked(p, isDirectory: d, parentBlocked: wide.isBlocked(parentPath(p), isDirectory: true))
                        == wide.isBlocked(p, isDirectory: d) } }, "block list check from the parent's answer: same results")
                ok(s.pinnedBacklog() == base + 4, "stale frozen records counted before (\(s.pinnedBacklog() ?? -1), want \(base + 4))")
                let fc = FrozenCleanup(minAge: 60)
                var scan = fc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl)
                ok(Set(scan.goneTops.map(\.id)) == ["W", "gW"] && scan.frozen == 9,
                   "gone from this Mac: \(scan.goneTops.map(\.path)) of \(scan.frozen) frozen")
                let server = ["W": false, "gW": true]
                var rep = fc.apply(scan, store: s, serverHas: server, now: 1000)
                ok(rep.forgotten.isEmpty && rep.waiting == 1 && rep.onServer == 1 && s.item("W2") != nil,
                   "first run forgets nothing yet (\(rep))")
                ok(s.pinnedBacklog() == base + 1, "frozen items gone here left out of the backlog (\(s.pinnedBacklog() ?? -1))")
                ok(rep.skippedRemoved == 2 && Set(s.skipped().map(\.path)) == ["Code/repo/src/debug.log", "Code/repo/.DS_Store"],
                   "stale skipped entries removed: \(s.skipped().map(\.path))")
                scan = fc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl)
                let seqBefore = s.currentSeq
                rep = fc.apply(scan, store: s, serverHas: server, now: 1061)
                ok(rep.forgotten == ["Code/_wk"] && rep.forgottenRecords == 4
                   && ["W", "W1", "W2", "W3"].allSatisfy { s.item($0) == nil }
                   && s.tombstoneTime("W") != nil && ["W1", "W2", "W3"].allSatisfy { s.tombstoneTime($0) == nil },
                   "gone here and on the server: forgotten, only the top reported deleted (\(rep))")
                ok(s.changes(since: seqBefore, upTo: s.currentSeq, parent: nil).deleted == ["W"],
                   "the working set reports the one deletion")
                ok(["C", "R", "G", "gH", "gO", "gW", "gW1", "D", "D1", "D2"].allSatisfy { s.item($0) != nil }
                   && s.frozenGoneIDs() == ["gW"], "everything else kept (still on the server: kept, frozen)")
                ok(s.pinnedBacklog() == base + 1 && s.currentSeq > seqBefore && s.item("C")?.seq == s.currentSeq,
                   "backlog \(s.pinnedBacklog() ?? -1), folders above re-reported")
                ok(onDisk.allSatisfy { fm.fileExists(atPath: local.appendingPathComponent($0).path) }, "no file touched")
                rep = fc.apply(fc.scan(store: s, tree: FrozenCleanup.LocalTree(root: dir.appendingPathComponent("nope")),
                                       blocklist: bl), store: s, serverHas: [:], now: 2000)
                ok(rep.goneHere == 0 && s.item("gW") != nil && s.skippedCount() == 2, "folder not readable: nothing gone")

                // Forgotten by 4.4.8 without a tombstone, still in macOS's pending set ("ghosts").
                let pend: [FrozenCleanup.PendingItem] = [
                    .init(id: "777", parent: "C", name: "_old"),          // ghost top: unknown, parent known, gone here
                    .init(id: "778", parent: "777", name: "f.txt"),       // below it: goes with it
                    .init(id: "779", parent: "C", name: "repo"),          // unknown but on this Mac: not touched
                    .init(id: "W", parent: "C", name: "_wk"),             // not a server id
                    .init(id: "1", parent: "R", name: "src")]             // known (D is "src"; id differs): on disk
                let gc = FrozenCleanup(minAge: 60)
                var gs = gc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl, pending: pend)
                ok(gs.ghosts.map(\.id) == ["777"] && gs.ghosts.first?.path == "Code/_old", "ghosts: \(gs.ghosts.map(\.path))")
                ok(gc.apply(gs, store: s, serverHas: [:], now: 3000).ghostsReported.isEmpty
                   && gc.apply(gs, store: s, serverHas: ["777": true], now: 3100).ghostsReported.isEmpty,
                   "not checked or still on the server: nothing reported")
                rep = gc.apply(gs, store: s, serverHas: ["777": false], now: 3200)
                ok(rep.ghostsReported.isEmpty && s.tombstoneTime("777") == nil, "gone from both: waits for a second run")
                let seqGhost = s.currentSeq
                gs = gc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl, pending: pend)
                rep = gc.apply(gs, store: s, serverHas: ["777": false], now: 3261)
                ok(rep.ghostsReported == ["Code/_old"] && s.tombstoneTime("777") != nil && s.tombstoneTime("778") == nil
                   && s.changes(since: seqGhost, upTo: s.currentSeq, parent: nil).deleted == ["777"],
                   "then reported deleted, once (\(rep))")
                ok(gc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl, pending: pend).ghosts.isEmpty,
                   "a reported ghost is not one again")
                ok(onDisk.allSatisfy { fm.fileExists(atPath: local.appendingPathComponent($0).path) }, "still no file touched")
            } else { ok(false, "scratch database") }
            return bad == 0 ? 0 : 1
        case "--progress":                              // the system's overall transfer progress, once a second
            guard let manager = NSFileProviderManager(for: Config.makeDomain()) else { print("no domain"); return 1 }
            let up = manager.globalProgress(for: .uploading), down = manager.globalProgress(for: .downloading)
            let seconds = args.count >= 3 ? Int(args[2]) ?? 10 : 10
            func line(_ p: Progress) -> String {
                "\(p.fileCompletedCount.map(String.init) ?? "-")/\(p.fileTotalCount.map(String.init) ?? "-") files"
                    + " \(p.completedUnitCount)/\(p.totalUnitCount) bytes\(p.isFinished ? " finished" : "")"
            }
            var mu = TransferMeter(), md = TransferMeter()
            let backlog = PinnedBacklog()
            backlog.countNow()
            var last: TransferSummary?
            func sys(_ p: Progress) -> (done: Int, total: Int)? {
                guard !p.isFinished, let t = p.fileTotalCount, t > 0 else { return nil }
                return (p.fileCompletedCount ?? 0, t)
            }
            for _ in 0..<seconds {
                RunLoop.main.run(until: Date().addingTimeInterval(1))
                let ops = (try? Store())?.ops() ?? []
                func n(_ kind: String, _ st: String) -> Int { ops.filter { $0.kind == kind && $0.state == st }.count }
                print("up \(line(up)) | down \(line(down)) | active up \(n("upload", "active")) down \(n("download", "active")) change \(n("change", "active")) waiting \(ops.filter { $0.state == "waiting" }.count)")
                let c = (try? Store())?.fileCounters() ?? (up: 0, down: 0), now = Date().timeIntervalSince1970
                backlog.refresh(maxAge: 15)
                let left = backlog.value(counter: c.down)
                print("   pinned backlog: \(left.map(String.init) ?? "-") files (count took \(Int(backlog.lastDuration * 1000)) ms)")
                var t = TransferSummary()
                t.up = mu.update(counter: c.up, active: n("upload", "active"), partial: 0, waiting: 0, system: sys(up), now: now)
                t.down = md.update(counter: c.down, active: n("download", "active"), partial: 0, waiting: 0, system: sys(down),
                                   backlog: left ?? 0, now: now)
                t = t.holding(last); last = t
                if !t.isEmpty { print("   menu: \(t.title) \(t.percent)% | " + t.lines.joined(separator: " | ")) }
                fflush(stdout)
            }
            return 0
        case "--frozen-cleanup":                        // the app's FrozenCleanup now: two runs a minute apart
            guard let manager = NSFileProviderManager(for: Config.makeDomain()) else { print("no domain"); return 1 }
            let dry = args.contains("--dry-run")
            var rootURL: URL?
            var got = false
            manager.getUserVisibleURL(for: .rootContainer) { u, e in
                DispatchQueue.main.async { rootURL = u; got = true; if let e { print("root: \(e.localizedDescription)") } }
            }
            while !got { RunLoop.main.run(until: Date().addingTimeInterval(0.1)) }
            guard let root = rootURL else { print("no domain folder"); return 1 }
            let scoped = root.startAccessingSecurityScopedResource()
            defer { if scoped { root.stopAccessingSecurityScopedResource() } }
            let cleanup = FrozenCleanup()
            // The pending set, for items macOS still holds that the database forgot (FrozenCleanup.ghosts).
            let pe = manager.enumeratorForPendingItems()
            let dump = PendingDump(pe)
            pe.enumerateItems(for: dump, startingAt: NSFileProviderPage.initialPageSortedByName as NSFileProviderPage)
            let until = Date().addingTimeInterval(30)
            while !dump.done && Date() < until { RunLoop.main.run(until: Date().addingTimeInterval(0.1)) }
            pe.invalidate()
            let pending = dump.items.map { FrozenCleanup.PendingItem(id: $0.itemIdentifier.rawValue,
                                                                     parent: $0.parentItemIdentifier.rawValue, name: $0.filename) }
            return wait {
                guard let st = try? Store() else { print("db: cannot open"); return 1 }
                print("before: pinned backlog \(st.pinnedBacklog().map(String.init) ?? "-")  skipped \(st.skippedCount())"
                      + "  pending items \(pending.count)")
                for pass in 1...2 {
                    if pass == 2 {
                        print("waiting \(Int(cleanup.minAge)) s (gone in two runs)…"); fflush(stdout)
                        try? await Task.sleep(nanoseconds: UInt64(cleanup.minAge * 1e9) + 1_000_000_000)
                    }
                    let r = await cleanup.run(store: st, root: root, pending: pending, dryRun: dry)
                    print("run \(pass): \(r)")
                    for p in r.forgotten { print("   \(dry ? "would forget" : "forgot") \(p)") }
                    for p in r.ghostsReported { print("   \(dry ? "would report" : "reported") deleted \(p)") }
                    fflush(stdout)
                }
                print("after: pinned backlog \(st.pinnedBacklog().map(String.init) ?? "-")  skipped \(st.skippedCount())"
                      + "  frozen gone here \(st.frozenGoneIDs().count)")
                if !dry { manager.signalEnumerator(for: .workingSet) { _ in } }
                return 0
            }
        case "--pending":                               // the system's pending set (the menu's "N items waiting")
            guard let manager = NSFileProviderManager(for: Config.makeDomain()) else { print("no domain"); return 1 }
            let e = manager.enumeratorForPendingItems()
            let dump = PendingDump(e)
            e.enumerateItems(for: dump, startingAt: NSFileProviderPage.initialPageSortedByName as NSFileProviderPage)
            let deadline = Date().addingTimeInterval(30)
            while !dump.done && Date() < deadline { RunLoop.main.run(until: Date().addingTimeInterval(0.1)) }
            e.invalidate()
            if let err = dump.error { print("error: \(err)") }
            print("pending set: \(dump.items.count) item(s)\(dump.done ? "" : " (timed out)")  max size reached: \(e.isMaximumSizeReached)"
                  + "  refresh: \(e.refreshInterval) s  domain version: \(e.domainVersion.map { "\($0)" } ?? "none")")
            for it in dump.items {
                func flag(_ b: Bool?) -> String { b.map { $0 ? "yes" : "no" } ?? "-" }
                let upErr = (it.uploadingError ?? nil).map { "\($0)" } ?? "-"
                let downErr = (it.downloadingError ?? nil).map { "\($0)" } ?? "-"
                print("id \(it.itemIdentifier.rawValue)  parent \(it.parentItemIdentifier.rawValue)  name \"\(it.filename)\"  [\(type(of: it))]")
                print("    uploaded \(flag(it.isUploaded))  uploading \(flag(it.isUploading))  upload error \(upErr)")
                print("    downloaded \(flag(it.isDownloaded))  downloading \(flag(it.isDownloading))  download error \(downErr)")
            }
            return 0
        case "--test" where args.count >= 3 && args[2] == "open-folder":   // same code as the menu item
            var done = false
            AppDelegate.openFolder(NSFileProviderManager(for: Config.makeDomain())) { done = true }
            while !done { RunLoop.main.run(until: Date().addingTimeInterval(0.1)) }
            print("opened")
            return 0
        case "--test":
            return wait { await test(Array(args.dropFirst(2))) }
        default:
            return nil
        }
    }

    private final class Box { var code: Int32 = 0 }

    /// Collects the pending set for `--pending` (all pages, at most 5000 items).
    private final class PendingDump: NSObject, NSFileProviderEnumerationObserver {
        private(set) var items: [NSFileProviderItem] = []
        private(set) var done = false
        private(set) var error: Error?
        private let enumerator: NSFileProviderPendingSetEnumerator
        init(_ e: NSFileProviderPendingSetEnumerator) { enumerator = e }
        func didEnumerate(_ updatedItems: [NSFileProviderItem]) { DispatchQueue.main.async { self.items += updatedItems } }
        func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
            DispatchQueue.main.async {
                if let nextPage, self.items.count < 5000 { self.enumerator.enumerateItems(for: self, startingAt: nextPage) }
                else { self.done = true }
            }
        }
        func finishEnumeratingWithError(_ error: Error) { DispatchQueue.main.async { self.error = error; self.done = true } }
    }

    private static func wait(_ f: @escaping () async -> Int32) -> Int32 {
        let sem = DispatchSemaphore(value: 0)
        let box = Box()
        Task.detached {
            box.code = await f()
            sem.signal()
        }
        sem.wait()
        return box.code
    }

    private static func status(verbose: Bool) {
        print("server folder: \(Config.remoteRoot.isEmpty ? "/" : Config.remoteRoot)")
        print("app group container: \(Config.hasContainer ? Config.container.path : "MISSING")")
        print("account: \(Config.user.isEmpty ? "not signed in" : "\(Config.user) (user id \(Config.userID))")")
        print("password: \(Keychain.password() != nil ? "in keychain" : "missing")")
        let reachAt = Config.defaults.double(forKey: Config.Key.reachAt)
        print("reachable: \(Config.defaults.bool(forKey: Config.Key.reachOK)) (checked \(Int(Date().timeIntervalSince1970 - reachAt)) s ago)")
        print("auth failed: \(Config.defaults.bool(forKey: Config.Key.authFailed))")
        print("files at once: \(Config.maxTransfers) (change: --parallel N, 1…20)")
        let noName = ServerAddress.lookupFails
        print("name lookup: \(noName ? "FAILS here, using relay to \(ServerAddress.fallback)" : "ok")\(Config.defaults.bool(forKey: Config.Key.testNoDNS) ? " (simulated)" : "")")
        print("relay: \(Config.defaults.bool(forKey: Config.Key.relayActive) ? "in use by the extension" : "not in use")")
        let login = SMAppService.mainApp.status
        print("login item: \(login == .enabled ? "enabled" : login == .requiresApproval ? "needs approval (System Settings → Login Items)" : "not registered")")
        let lp = Config.defaults.double(forKey: Config.Key.lastPoll)
        print("last poll: \(lp > 0 ? "\(Int(Date().timeIntervalSince1970 - lp)) s ago" : "never")")
        guard let s = try? Store() else { print("db: cannot open"); return }
        let n = (try? s.db.rows("SELECT COUNT(*) FROM items"))?.first?.first as? Int64 ?? 0
        print("items: \(n)  seq: \(s.currentSeq)  skipped: \(s.skippedCount())  ops: \(s.ops().count)")
        print("pinned backlog: \(s.pinnedBacklog().map(String.init) ?? "-")  frozen items gone from this Mac: \(s.frozenGoneIDs().count)")
        for o in s.ops() { print("  op \(o.state) \(o.kind) \(o.name) \(o.done)/\(o.total) \(o.error ?? "")") }
        if verbose {
            for e in s.subtree(of: Store.rootID) {
                guard let r = s.item(e.id) else { continue }
                print("  \(r.isDir ? "d" : "-") \(r.pinned ? "P" : " ") \(r.missing ? "M" : " ") \(r.id)\t\(r.etag)\t\(e.path.isEmpty ? "/" : e.path)")
            }
            for k in s.skipped() { print("  skipped[\(k.origin)] \(k.path)") }
        }
        let sem = DispatchSemaphore(value: 0)
        NSFileProviderManager.getDomainsWithCompletionHandler { domains, _ in
            print("domain registered: \(domains.contains { $0.identifier.rawValue == Config.domainID })")
            sem.signal()
        }
        sem.wait()
    }

    private static func resetDomain(root: String) async -> Int32 {
        let domain = Config.makeDomain()
        do {
            if let preserved = try await NSFileProviderManager.remove(domain, mode: .preserveDirtyUserData) {
                print("unsynced local changes preserved at \(preserved.path)")
            }
        } catch {
            print("remove: \(error.localizedDescription)")
        }
        Store.wipe()
        Config.defaults.removeObject(forKey: Config.Key.debugHost)
        Config.remoteRoot = root
        do {
            try await NSFileProviderManager.add(domain)
        } catch {
            print("add: \(error.localizedDescription)")
            return 1
        }
        Notify.post(Notify.reset)
        print("domain reset; server folder = \(Config.remoteRoot.isEmpty ? "/" : Config.remoteRoot)")
        return 0
    }

    /// Builds a small folder tree (stands in for a USB drive) and uploads it with the real Uploader.
    private static func uploadDemo(destRel: String) async -> Int32 {
        let fm = FileManager.default
        let src = fm.temporaryDirectory.appendingPathComponent("usb-demo")
        try? fm.removeItem(at: src)
        do {
            for d in ["Album", "Album/2026", "Album/node_modules/x", "Album/build"] {
                try fm.createDirectory(at: src.appendingPathComponent(d), withIntermediateDirectories: true)
            }
            try Data("a".utf8).write(to: src.appendingPathComponent("Album/notes.txt"))
            try Data(repeating: 7, count: 2_000_000).write(to: src.appendingPathComponent("Album/2026/photo.jpg"))
            try Data(repeating: 1, count: 80_000_000).write(to: src.appendingPathComponent("Album/2026/video.mov"))
            try Data("x".utf8).write(to: src.appendingPathComponent("Album/node_modules/x/i.js"))
            try Data("x".utf8).write(to: src.appendingPathComponent("Album/build/out.o"))
            try Data("x".utf8).write(to: src.appendingPathComponent("Album/trace.log"))
        } catch { print("setup failed: \(error)"); return 1 }
        let up = Uploader()
        let sem = DispatchSemaphore(value: 0)
        up.onFinish = { sem.signal() }
        up.start(sources: [src.appendingPathComponent("Album")], destRel: destRel)
        while sem.wait(timeout: .now() + 2) == .timedOut {
            print("  \(up.finished)/\(up.total) files, \(up.bytesSent / 1_000_000) of \(up.bytesTotal / 1_000_000) MB")
        }
        print(up.summary ?? "?")
        try? fm.removeItem(at: src)
        return 0
    }

    /// Server-side test helpers. Refuse to work outside the test folder.
    private static func test(_ a: [String]) async -> Int32 {
        guard Config.remoteRoot == Config.testRoot else { print("only while syncing \(Config.testRoot)"); return 1 }
        if a.first == "offline" {                     // simulate "server unreachable" (unroutable address)
            let on = a.count > 1 && a[1] == "on"
            Config.defaults.set(on ? "10.255.255.1" : nil, forKey: Config.Key.debugHost)
            Notify.post(Notify.recheck)               // like a network change: the app re-checks the server now
            print(on ? "offline simulation ON (server = 10.255.255.1)" : "offline simulation OFF")
            return 0
        }
        if a.first == "block", a.count >= 3 {         // same as editing "Blocked Files…"
            var list = Blocklist.load()
            if a[1] == "add" { if !list.contains(a[2]) { list.append(a[2]) } } else { list.removeAll { $0 == a[2] } }
            do { try Blocklist.save(list) } catch { print("save failed"); return 1 }
            let m = NSFileProviderManager(for: Config.makeDomain())
            try? await m?.signalErrorResolved(NSFileProviderError(.excludedFromSync))
            try? await m?.signalEnumerator(for: .workingSet)
            print("block list: " + list.joined(separator: " "))
            return 0
        }
        if a.first == "upload-demo" {                 // exercise "Upload to Cloud…" without the file panels
            return await uploadDemo(destRel: a.count > 1 ? a[1] : "")
        }
        guard a.count >= 2 else { print("usage: --test ls|cat|put|rm|mkdir|mv <path> [dest]"); return 1 }
        func path(_ p: String) -> String? {
            let parts = p.split(separator: "/").map(String.init)
            if parts.contains("..") { return nil }
            return Config.testRoot + (parts.isEmpty ? "" : "/" + parts.joined(separator: "/"))
        }
        guard let p = path(a[1]) else { return 1 }
        let dav = WebDAV.shared
        do {
            switch a[0] {
            case "ls":
                for e in try await dav.propfind(p, depth: 1) {
                    print("\(e.isDirectory ? "d" : "-") \(e.size)\t\(e.fileID)\t\(e.etag)\t\(e.path)")
                }
            case "cat":
                let tmp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
                _ = try await dav.download(p, to: tmp, progress: nil)
                FileHandle.standardOutput.write(try Data(contentsOf: tmp))
                try? FileManager.default.removeItem(at: tmp)
            case "put":                                   // content from stdin
                let data = FileHandle.standardInput.readDataToEndOfFile()
                let tmp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
                try data.write(to: tmp)
                defer { try? FileManager.default.removeItem(at: tmp) }
                try await dav.upload(file: tmp, to: p, size: Int64(data.count), mtime: Date(), ifMatch: nil,
                                     createOnly: false, progress: nil)
                print("ok")
            case "rm":
                try await dav.delete(p)
                print("ok")
            case "mkdir":
                try await dav.mkcol(p)
                print("ok")
            case "pin", "unpin", "evict", "url":       // same effect as the Finder actions
                let rel = a[1].split(separator: "/").joined(separator: "/")
                guard let st = try? Store(), let id = st.id(forRel: rel), var r = st.item(id) else { print("not known locally"); return 1 }
                let manager = NSFileProviderManager(for: Config.makeDomain())
                switch a[0] {
                case "url":
                    print(Config.server.appendingPathComponent("f/\(id)").absoluteString)
                case "evict":
                    try await manager?.evictItem(identifier: NSFileProviderItemIdentifier(id))
                    print("evicted")
                default:
                    try st.db.tx { r.pinned = a[0] == "pin"; r.seq = st.nextSeq(); st.upsert(r) }
                    try await manager?.signalEnumerator(for: .workingSet)
                    print(a[0] == "pin" ? "pinned" : "unpinned")
                }
            case "mv":
                guard a.count >= 3, let d = path(a[2]) else { return 1 }
                try await dav.move(p, to: d)
                print("ok")
            default:
                print("unknown command")
                return 1
            }
        } catch {
            print("error: \(error)")
            return 1
        }
        return 0
    }
}
