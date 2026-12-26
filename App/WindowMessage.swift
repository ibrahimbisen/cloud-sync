import Foundation

/// The three windows that are drawn by the shared page (windows/ui, the same files as on Windows).
enum WindowKind: String, CaseIterable {
    case panel, settings, signIn
}

/// Every command of the page (ui-contract: Command) that the Mac app has. The others of the contract are `missing`.
enum WindowCommand: Equatable {
    case signIn, signInAgain, syncNow, openFolder, openWeb, openBlocklistFile, checkUpdate, openReleaseNotes, quit
    case heldRemovals
    case approveRemovals(token: String)
    case showItem(path: String)
    case retry(id: String)
    case setStartAtLogin(Bool)
    case addBlocked(String)
    case removeBlocked(String)
    // Only the Mac has these.
    case setOfflineNames(Bool)
    case setFilesAtOnce(Int)
    /// A command of the contract with nothing behind it on the Mac. The page doesn't offer it (`can` in the state).
    case missing(String)
}

/// What the page may say to the app. A message is only taken when it is exactly one of these, with all of its fields
/// and no others (as windows/src/ui/message.rs does it).
enum FromPage: Equatable {
    case command(id: Int, WindowCommand)
    case ready                       // the page has started and wants the state
    case rendered                    // the page has drawn what it was told to show
    case close
    case menu                        // the "More" button: the app's own menu (Live Docs, uploads …)
    case openSettings(String?)
    case openSignIn

    static let pages = ["attention", "general", "blocked", "about"]
    /// In the contract, but the Mac has no such thing.
    static let missing = ["cancelSignIn", "signOut", "pause", "resume", "openLog", "dismiss", "setLimits"]

    /// nil: refused.
    static func parse(_ json: String) -> FromPage? {
        guard json.utf8.count <= 200_000,
              let m = (try? JSONSerialization.jsonObject(with: Data(json.utf8))) as? [String: Any] else { return nil }
        if let cmd = m["cmd"] {
            guard m.count == 2, let id = whole(m["id"], 0...Int(Int32.max)), let c = readCommand(cmd) else { return nil }
            return .command(id: id, c)
        }
        var page: String?
        if let p = m["page"], !(p is NSNull) {
            guard let s = p as? String, pages.contains(s) else { return nil }
            page = s
        }
        guard m.count == (m["page"] == nil ? 1 : 2) else { return nil }
        switch m["ui"] as? String {
        case "ready": return .ready
        case "rendered": return .rendered
        case "close": return .close
        case "menu": return .menu
        case "openSettings": return .openSettings(page)
        case "openSignIn": return .openSignIn
        default: return nil
        }
    }

    private static func readCommand(_ any: Any) -> WindowCommand? {
        guard let m = any as? [String: Any], let name = m["cmd"] as? String else { return nil }
        if missing.contains(name) { return .missing(name) }
        if m.count == 1 {
            switch name {
            case "signIn": return .signIn
            case "signInAgain": return .signInAgain
            case "syncNow": return .syncNow
            case "openFolder": return .openFolder
            case "openWeb": return .openWeb
            case "openBlocklistFile": return .openBlocklistFile
            case "checkUpdate": return .checkUpdate
            case "openReleaseNotes": return .openReleaseNotes
            case "quit": return .quit
            case "heldRemovals": return .heldRemovals
            default: return nil
            }
        }
        guard m.count == 2 else { return nil }
        switch name {
        case "showItem": return text(m["path"], 32_767).map { WindowCommand.showItem(path: $0) }
        case "retry": return text(m["id"], 1_000).map { WindowCommand.retry(id: $0) }
        case "approveRemovals": return text(m["token"], 1_000).map { WindowCommand.approveRemovals(token: $0) }
        case "setStartAtLogin": return flag(m["on"]).map { WindowCommand.setStartAtLogin($0) }
        case "addBlocked": return text(m["pattern"], 1_000).map { WindowCommand.addBlocked($0) }
        case "removeBlocked": return text(m["pattern"], 1_000).map { WindowCommand.removeBlocked($0) }
        case "setOfflineNames": return flag(m["on"]).map { WindowCommand.setOfflineNames($0) }
        case "setFilesAtOnce": return whole(m["count"], TransferGate.range).map { WindowCommand.setFilesAtOnce($0) }
        default: return nil
        }
    }

    private static func text(_ v: Any?, _ most: Int) -> String? {
        guard let s = v as? String, !s.isEmpty, s.count <= most else { return nil }
        return s
    }

    /// JSON's true and 1 are both NSNumber, and `as? Bool` takes either.
    private static func isFlag(_ n: NSNumber) -> Bool { CFGetTypeID(n) == CFBooleanGetTypeID() }

    private static func flag(_ v: Any?) -> Bool? {
        guard let n = v as? NSNumber, isFlag(n) else { return nil }
        return n.boolValue
    }

    private static func whole(_ v: Any?, _ range: ClosedRange<Int>) -> Int? {
        guard let n = v as? NSNumber, !isFlag(n), let i = Int(exactly: n.doubleValue), range.contains(i) else { return nil }
        return i
    }
}

/// The answer to a command. `done` may carry a notice to show.
enum WindowAnswer: Equatable {
    case done(String? = nil)
    case failed(String)

    func message(id: Int) -> [String: Any] {
        switch self {
        case .done(let text): return ["type": "reply", "id": id, "ok": true, "value": text.map { $0 as Any } ?? NSNull()]
        case .failed(let why): return ["type": "reply", "id": id, "ok": false, "error": why]
        }
    }
}
