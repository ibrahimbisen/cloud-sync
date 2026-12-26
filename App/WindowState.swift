import Foundation

/// What the Mac app knows when a window is drawn. AppDelegate fills it from the same numbers as the menu; everything
/// below only turns it into the page's State, so tools/meter-tests can check it.
struct WindowFacts {
    enum Tone { case ok, busy, offline, error }

    // The menu's header (AppDelegate.snapshot).
    var title = "", subtitle = ""
    var tone = Tone.ok
    var warns = false                          // the icon with the exclamation mark ("Not checking the server")
    var checking = false                       // Sync Now asked for a server check that has not ended
    var reachable: Bool?

    var user = "", server = "", version = ""
    var folder: String?                        // nil: macOS has not said where it is
    var signInNeeded = false                   // no password here, or the server refused it
    var signingIn = false
    var domainError: String?, signalError: String?
    var localNetworkBlocked = false
    var quotaFullAt = 0.0
    var lastPoll = 0.0
    var held = 0                               // items the server no longer has, here until the user agrees (Store.heldRemovals)

    var uploads: [OpRecord] = [], downloads: [OpRecord] = []     // running, in the menu's order
    var ops: [OpRecord] = []                                     // all
    var pendingNames: [String] = []                              // macOS's own list of waiting items
    var transfers = TransferSummary()
    var speedUp = 0.0, speedDown = 0.0
    var sending: (name: String, done: Int64, total: Int64)?      // "Upload to Cloud…"
    var notice: String?                                          // its result
    var history: [Store.HistoryRecord] = []
    var notices: [Store.HistoryRecord] = []                      // what the menu tells of the last day (Store.notices)

    var openAtLogin = false, offlineNames = true, filesAtOnce = 20
    var blocked: [String] = []
    var connection = ""

    /// Path in the sync folder of an item ("a/b.txt"); nil when the database does not have it.
    var path: (_ id: String) -> String? = { _ in nil }
}

/// The page's State (ui-contract), as a value for JSONSerialization. Never a password or a sign-in address in here.
///
/// Fields that only the Mac sends: `can`, `notice`, `progress.filesDone/filesTotal/part`, `recent[].text`,
/// `settings.offlineNames/filesAtOnce/connection`. `path` and `since` may be null.
enum WindowState {
    /// What the page must not offer here, and the "More" button that the Mac adds.
    static let can: [String: Bool] = [
        "pause": false, "limits": false, "signOut": false, "browserSignIn": false, "log": false, "menu": true,
    ]

    static func make(_ f: WindowFacts) -> [String: Any] {
        let signedOut = f.user.isEmpty
        let problems = self.problems(f)
        let waiting = self.waiting(f)
        var s: [String: Any] = [:]
        s["phase"] = !signedOut ? "running" : f.signingIn ? "signingIn" : "signedOut"
        s["status"] = status(f, problems: problems.count)
        s["signingInAgain"] = false
        s["title"] = !signedOut ? f.title : f.signingIn ? "Signing in…" : "Signed out"
        s["subtitle"] = !signedOut ? f.subtitle : f.signingIn ? "Asking the server" : "Sign in to see your files in Finder."
        s["account"] = NSNull()
        if !signedOut { s["account"] = ["user": f.user, "displayName": NSNull(), "server": f.server] as [String: Any] }
        s["server"] = f.server
        s["folder"] = f.folder ?? ""
        s["version"] = f.version
        s["lastCheck"] = orNull(f.lastPoll > 0 ? Int(f.lastPoll) : nil)
        s["pause"] = ["on": false, "until": NSNull()] as [String: Any]
        s["progress"] = progress(f)
        s["transfers"] = transfers(f)
        s["waiting"] = waiting.list
        s["waitingCount"] = waiting.count
        s["recent"] = recent(f)
        s["problems"] = problems
        s["settings"] = settings(f)
        // The updater keeps what it finds to itself and shows the answer to "Check now" in a box of its own.
        let update = "Version \(f.version). Cloud Sync looks for a new one every 30 minutes and installs it by itself"
        s["update"] = ["state": "idle", "version": NSNull(), "checkedAt": NSNull(), "text": update] as [String: Any]
        s["notice"] = orNull(f.notice)
        s["can"] = can
        return s
    }

    private static func orNull(_ v: Any?) -> Any { v ?? NSNull() }

    static func status(_ f: WindowFacts, problems: Int) -> String {
        if f.user.isEmpty { return f.signingIn ? "checking" : "attention" }
        if problems > 0 { return "attention" }
        switch f.tone {
        case .error: return "attention"
        case .offline: return f.reachable == nil ? "checking" : "offline"
        case .ok: return "upToDate"
        case .busy:
            if f.warns { return "attention" }
            let moving = !f.uploads.isEmpty || !f.downloads.isEmpty || f.sending != nil
            return f.checking && !moving ? "checking" : "syncing"
        }
    }

    // MARK: Problems

    /// The ids that `retry` takes.
    enum Retry: String { case domain, macOS, localNetwork, quota }

    static func problems(_ f: WindowFacts) -> [[String: Any]] {
        var out: [[String: Any]] = []
        func add(_ id: String, _ kind: String, _ title: String, _ text: String, _ action: String, at: Double = 0) {
            out.append(["id": id, "kind": kind, "title": title, "text": text, "at": orNull(at > 0 ? Int(at) : nil),
                        "path": NSNull(), "count": NSNull(), "action": action, "canDismiss": false])
        }
        if f.signInNeeded, !f.user.isEmpty {
            add("signIn", "signIn", "Sign in needed", "Syncing has stopped until you sign in. Your files on this Mac are safe.", "signInAgain")
        }
        if let e = f.domainError { add(Retry.domain.rawValue, "error", "The Cloud Sync folder is not ready", e, "retry") }
        if let e = f.signalError { add(Retry.macOS.rawValue, "error", "macOS does not answer Cloud Sync", e, "retry") }
        if f.localNetworkBlocked {
            add(Retry.localNetwork.rawValue, "error", "Local Network blocked",
                "Turn on Cloud Sync in System Settings, Privacy & Security, Local Network. Then try again.", "retry")
        }
        if f.quotaFullAt > 0 {
            add(Retry.quota.rawValue, "uploadFailed", "Your online storage is full",
                "Files are waiting on this Mac. Make some space on the server, then try again.", "retry", at: f.quotaFullAt)
        }
        if f.held > 0 {
            out.append(["id": "removals", "kind": "heldRemovals", "title": "\(TransferSummary.n(f.held)) item\(f.held == 1 ? " is" : "s are") no longer online",
                        "text": "Nothing is removed from this Mac until you decide. What is deleted online later waits too.", "at": NSNull(), "path": NSNull(),
                        "count": f.held, "action": "reviewRemovals", "canDismiss": false])
        }
        return out
    }

    // MARK: Lists

    /// "upload:<id>" and the like → the item's id.
    private static func item(_ op: OpRecord) -> String { op.id.split(separator: ":", maxSplits: 1).last.map(String.init) ?? "" }

    static func transfers(_ f: WindowFacts) -> [[String: Any]] {
        var out: [[String: Any]] = []
        if let s = f.sending {
            out.append(["id": "sending", "name": s.name, "path": NSNull(), "direction": "up",
                        "done": max(0, s.done), "total": orNull(s.total > 0 ? s.total : nil)])
        }
        for (ops, way) in [(f.uploads, "up"), (f.downloads, "down")] {
            for o in ops {
                out.append(["id": o.id, "name": o.name, "path": orNull(f.path(item(o))), "direction": way,
                            "done": max(0, o.done), "total": orNull(o.total > 0 ? o.total : nil)])
                if out.count == 20 { return out }
            }
        }
        return out
    }

    /// Sums of bytes are not known: macOS hands over at most 20 files at a time. So the page gets the menu's count.
    static func progress(_ f: WindowFacts) -> [String: Any] {
        let t = f.transfers
        let running = f.uploads.count + f.downloads.count + (f.sending == nil ? 0 : 1)
        return ["filesLeft": max(t.total - t.done, running), "bytesDone": 0, "bytesTotal": 0,
                "upBps": Int(max(0, f.speedUp)), "downBps": Int(max(0, f.speedDown)), "secondsLeft": NSNull(),
                "filesDone": t.done, "filesTotal": t.total, "part": t.fraction]
    }

    /// The first 20 (a path is looked up for each), and how many there are.
    static func waiting(_ f: WindowFacts) -> (list: [[String: Any]], count: Int) {
        let ops = f.ops.filter { $0.state == "waiting" }
        let known = Set(f.ops.map(\.name))
        let pending = f.pendingNames.filter { !known.contains($0) }
        var out: [[String: Any]] = ops.prefix(20).map { o in
            let kind = o.id.hasPrefix("delete:") ? "delete" : o.kind == "upload" ? "upload" : "change"
            return ["name": o.name, "path": orNull(f.path(item(o))), "kind": kind, "since": Int(o.updated)]
        }
        out += pending.prefix(20 - out.count).map {
            ["name": $0, "path": NSNull(), "kind": "pending", "since": NSNull()] as [String: Any]
        }
        return (out, ops.count + pending.count)
    }

    /// The history, newest first. What the user has to know (a refused deletion or rename, an item that is only on this
    /// Mac now) comes before it for a day, as in the menu: a busy sync would push it out of sight in a minute.
    static func recent(_ f: WindowFacts) -> [[String: Any]] {
        let rest = f.history.filter { r in !f.notices.contains { $0.at == r.at && $0.kind == r.kind && $0.name == r.name } }
        return (f.notices + rest).prefix(50).map { recent($0) }
    }

    /// The history has names, no paths: the page shows these rows without a click.
    static func recent(_ r: Store.HistoryRecord) -> [String: Any] {
        let kind: String
        switch r.kind {
        case "onlyHere": kind = "changed"       // renamed to a blocked name; the text says what that means
        case _ where r.error != nil: kind = "failed"
        case "create", "upload": kind = "uploaded"
        case "download", "zip": kind = "downloaded"
        case "delete": kind = "deleted"
        case "keep": kind = "kept"
        case "expired", "cloudonlyPartial": kind = "cloudOnly"
        default: kind = "changed"               // "modify": a new version, a new name or a new place
        }
        return ["name": r.name, "path": NSNull(), "kind": kind, "at": Int(r.at), "text": orNull(r.error)]
    }

    static func settings(_ f: WindowFacts) -> [String: Any] {
        var seen = Set<String>()
        let blocked = f.blocked.filter { !$0.hasPrefix("#") && seen.insert($0).inserted }
        return ["startAtLogin": f.openAtLogin, "uploadLimit": 0, "downloadLimit": 0,
                "blocked": blocked.map { ["pattern": $0, "isDefault": Blocklist.defaults.contains($0)] as [String: Any] },
                "offlineNames": f.offlineNames, "filesAtOnce": f.filesAtOnce, "connection": f.connection]
    }
}

/// Changes to the block list, with the rules of "Blocked Files…" (BlocklistView). Lines that are comments stay.
enum BlockedNames {
    enum Change: Equatable { case lines([String]), refused(String) }

    static func adding(_ raw: String, to lines: [String]) -> Change {
        let p = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if p.isEmpty || p.contains(where: \.isNewline) { return .refused("Type a file or folder name first.") }
        if p.hasPrefix("#") { return .refused("A line that starts with # is a comment in the list.") }
        if lines.contains(p) { return .refused("“\(p)” is on the list already.") }
        if Blocklist.blocksEverything(p) { return .refused("“\(p)” would block every file. Use a more specific name.") }
        return .lines(lines + [p])
    }

    static func removing(_ p: String, from lines: [String]) -> Change {
        lines.contains(p) ? .lines(lines.filter { $0 != p }) : .refused("“\(p)” is not on the list any more.")
    }
}
