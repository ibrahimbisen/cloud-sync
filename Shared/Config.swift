import Foundation
import FileProvider
import Network

/// App settings. The server is fixed; the account comes from the sign-in window.
enum Config {
    static let realHost = "cloud.bisencloud.com"
    /// Test mode only: `--test offline on` points the app at an unreachable address to simulate "away, VPN off".
    static var host: String {
        guard remoteRoot == testRoot, !CommandLine.arguments.contains("--test"),
              let h = defaults.string(forKey: Key.debugHost), !h.isEmpty else { return realHost }
        return h
    }
    static var server: URL { URL(string: "https://\(host)")! }
    /// Login name from the sign-in window (Basic auth). Empty = not signed in yet.
    /// Installs from before the sign-in window: the account name of the stored password.
    static var user: String {
        if let u = defaults.string(forKey: Key.user), !u.isEmpty { return u }
        return Keychain.legacyAccount ?? ""
    }
    /// Nextcloud user ID for WebDAV paths (the server reports it at sign-in; usually the login name).
    static var userID: String {
        if let u = defaults.string(forKey: Key.userID), !u.isEmpty { return u }
        return user
    }
    private static var encodedUserID: String { userID.addingPercentEncoding(withAllowedCharacters: WebDAV.unreserved) ?? userID }
    static var davFiles: String { "https://\(host)/remote.php/dav/files/\(encodedUserID)" }
    static var davUploads: String { "https://\(host)/remote.php/dav/uploads/\(encodedUserID)" }
    /// Decoded form: server hrefs are decoded before they are compared with it.
    static var davFilesPathPrefix: String { "/remote.php/dav/files/\(userID)" }
    static let appGroup = "PBF542K4U3.com.ibrahimbisen.cloudsync"
    static let domainID = "com.ibrahimbisen.cloudsync"
    static let domainName = "Cloud Sync"
    static let keychainService = "com.ibrahimbisen.cloudsync"
    static let extensionName = "CloudSyncFileProvider.appex"
    /// Test folder used until the full account is enabled.
    static let testRoot = "/cloudsync-test"

    static var container: URL {
        FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroup)
            ?? FileManager.default.temporaryDirectory
    }
    static var hasContainer: Bool {
        FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroup) != nil
    }
    static let defaults = UserDefaults(suiteName: appGroup) ?? .standard

    /// Server folder that is the root of the sync: "" = whole account, otherwise "/a/b".
    static var remoteRoot: String {
        get { normalizeRoot(defaults.string(forKey: Key.remoteRoot) ?? "") }
        set { defaults.set(normalizeRoot(newValue), forKey: Key.remoteRoot) }
    }
    static func normalizeRoot(_ s: String) -> String {
        let parts = s.split(separator: "/").map(String.init)
        return parts.isEmpty ? "" : "/" + parts.joined(separator: "/")
    }

    /// `CloudSync --delete <path>`: the normalized server path it may delete, or why not. Never the account's top
    /// (`/`) nor a top-level item (`/Photos`: one typo there takes everything in it), nor a path with `.` or `..`.
    static func deletablePath(_ s: String) -> (path: String?, refused: String?) {
        let parts = s.split(separator: "/").map(String.init)
        if parts.contains(where: { $0 == "." || $0 == ".." }) { return (nil, "no . or .. in the path") }
        if parts.isEmpty { return (nil, "not the top of the account (/)") }
        if parts.count == 1 { return (nil, "not a top-level item (/\(parts[0]), a folder or a file): delete it on the server's web page") }
        return (normalizeRoot(s), nil)
    }

    /// The one File Provider domain. Trash is not synced: deleting in Finder deletes on the server
    /// (Nextcloud keeps it in its own trash bin).
    static func makeDomain() -> NSFileProviderDomain {
        let d = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(domainID), displayName: domainName)
        d.supportsSyncingTrash = false
        return d
    }

    static var dbURL: URL { container.appendingPathComponent("cloudsync.sqlite") }
    static var blocklistURL: URL { container.appendingPathComponent("blocklist.txt") }

    /// Keys in the shared (App Group) user defaults.
    enum Key {
        static let remoteRoot = "remoteRoot"
        static let user = "user"
        static let userID = "userID"
        static let uploadRequest = "uploadRequest"
        static let reachOK = "reachOK"
        static let reachAt = "reachAt"
        static let authFailed = "authFailed"
        static let lastPoll = "lastPoll"
        static let syncNowAt = "syncNowAt"      // "Sync Now" pressed: the next server check ignores its gap
        static let extensionAlive = "extensionAlive"   // the extension opened its database or began a server check
        static let lastError = "lastError"
        static let openURL = "openURL"
        static let debugHost = "debugHost"
        static let shareRequest = "shareRequest"
        static let lanBlockedAt = "lanBlockedAt"   // last time macOS blocked the extension from the local network
        static let relayPort = "relayPort"         // loopback port of the app's relay (0 = not running)
        static let relayPID = "relayPID"
        static let relayActive = "relayActive"     // the extension currently goes through the relay
        static let offlineNames = "offlineNames"   // keep every file and folder name on the Mac (default on)
        static let openAtLogin = "openAtLogin"     // default on
        static let keepRequest = "keepRequest"     // Finder "Keep on This Mac for…": ids + names for the app
        static let liveRequest = "liveRequest"     // Finder "Make Live Doc" / "Open Live Doc": server path + mode
        static let serverIP = "serverIP"           // last address the server name resolved to (DNS fallback)
        static let testNoDNS = "testNoDNS"         // test: act as if the name lookup failed
        static let maxTransfers = "maxTransfers"   // files transferred at once, 1…20 (default 20)
        static let unreachableOpen = "unreachableOpen"     // extension returned "server unreachable", not resolved yet
        static let materializedPassAt = "materializedPassAt"   // last pass over the materialized set (MaterializedSync)
        static let materializedPassGap = "materializedPassGap" // seconds until the next one may start
        static let uploadsBusyAt = "uploadsBusyAt" // last time the extension had uploads going on (big downloads wait)
        static let resolvedFor = "resolvedFor"     // 4.5.3: items parked as "unreachable" by older versions were released once
        static let zipFailed = "zipFailed"         // folder id -> when its zip failed (per-file for an hour)
        static let quotaFullAt = "quotaFullAt"     // extension returned "quota full" (insufficientQuota) at this time, not resolved yet
        static let zipRunning = "zipRunning"       // folder id -> zip in progress (a new process finds it unfinished)
        /// A sign-in was saved while the server gave no answer, so nothing has checked the user ID since:
        /// "guess" = the ID is the typed login name (a first sign-in), "kept" = the ID from before. Removed once the
        /// server said who the login is (AppDelegate.confirmAccount).
        static let idUnconfirmed = "idUnconfirmed"
    }

    /// Preferences → General → "Keep all file and folder names on this Mac".
    static var offlineNames: Bool { defaults.object(forKey: Key.offlineNames) as? Bool ?? true }

    /// Preferences → General → "Files at once" (or `CloudSync --parallel N`): how many files download and upload
    /// at the same time. Clamped to 1…20; a missing or bad value means 20. Read for every transfer.
    static var maxTransfers: Int {
        get {
            guard let v = defaults.object(forKey: Key.maxTransfers) as? Int else { return TransferGate.defaultLimit }
            return min(max(v, TransferGate.range.lowerBound), TransferGate.range.upperBound)
        }
        set { defaults.set(min(max(newValue, TransferGate.range.lowerBound), TransferGate.range.upperBound), forKey: Key.maxTransfers) }
    }
}

/// The server's address when this network's DNS can't find it.
///
/// Some home routers (e.g. AT&T gateways) answer "nothing" for a public name that points at a home address
/// ("DNS rebinding protection"). The Mac then only works with a hand-made /etc/hosts line. Instead, when the
/// lookup fails, the app and the extension send their traffic through the app's loopback relay, and the relay
/// opens the TCP connection to the server's home address itself. TLS still runs end to end and still checks
/// the certificate against the real name.
enum ServerAddress {
    static let builtIn = "192.168.1.168"
    private static let lock = NSLock()
    private static var checkedAt = 0.0
    private static var failing = false
    private static var refreshing = false
    private static var generation = 0          // bumped by forget(): a lookup started before it is never stored

    /// True when the system can't turn the server name into an address. Fresh for 20 s; after that the last answer
    /// is served while a background lookup refreshes it, so callers (the relay) block only on the very first lookup
    /// or right after forget() (network changed).
    static var lookupFails: Bool {
        let now = Date().timeIntervalSince1970
        let (cached, refresh): (Bool?, Bool) = lock.withLock {
            guard checkedAt > 0 else { return (nil, false) }
            if now - checkedAt < 20 || refreshing { return (failing, false) }
            refreshing = true
            return (failing, true)
        }
        if refresh { DispatchQueue.global(qos: .utility).async { _ = lookup() } }
        return cached ?? lookup()
    }

    private static func lookup() -> Bool {
        let gen = lock.withLock { generation }
        let addrs = Config.defaults.bool(forKey: Config.Key.testNoDNS) ? [] : systemAddresses()
        if let ip = addrs.first { Config.defaults.set(ip, forKey: Config.Key.serverIP) }
        lock.withLock {
            if gen == generation { checkedAt = Date().timeIntervalSince1970; failing = addrs.isEmpty }
            refreshing = false
        }
        return addrs.isEmpty
    }

    /// Drops the cached answer (the network changed): the next caller looks it up again.
    static func forget() { lock.withLock { checkedAt = 0; generation += 1 } }

    /// Where the relay connects when the lookup fails: last good answer, else the built-in home address.
    static var fallback: String { Config.defaults.string(forKey: Config.Key.serverIP).flatMap { isIPv4($0) ? $0 : nil } ?? builtIn }

    /// IPv4 addresses from the system resolver (honours /etc/hosts).
    static func systemAddresses() -> [String] {
        var hints = addrinfo(ai_flags: 0, ai_family: AF_INET, ai_socktype: SOCK_STREAM, ai_protocol: 0,
                             ai_addrlen: 0, ai_canonname: nil, ai_addr: nil, ai_next: nil)
        var res: UnsafeMutablePointer<addrinfo>?
        guard getaddrinfo(Config.host, "443", &hints, &res) == 0, let first = res else { return [] }
        defer { freeaddrinfo(first) }
        var out: [String] = []
        var p: UnsafeMutablePointer<addrinfo>? = first
        while let a = p {
            if let sa = a.pointee.ai_addr, a.pointee.ai_family == AF_INET {
                var buf = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
                sa.withMemoryRebound(to: sockaddr_in.self, capacity: 1) { sin in
                    var addr = sin.pointee.sin_addr
                    _ = inet_ntop(AF_INET, &addr, &buf, socklen_t(INET_ADDRSTRLEN))
                }
                out.append(String(cString: buf))
            }
            p = a.pointee.ai_next
        }
        return out
    }

    /// Asks a public resolver (DNS over HTTPS to 1.1.1.1) and remembers the answer. App only.
    static func refreshFromPublicDNS() async {
        var c = URLComponents(string: "https://1.1.1.1/dns-query")!
        c.queryItems = [URLQueryItem(name: "name", value: Config.realHost), URLQueryItem(name: "type", value: "A")]
        var r = URLRequest(url: c.url!, timeoutInterval: 5)
        r.setValue("application/dns-json", forHTTPHeaderField: "Accept")
        guard let (d, _) = try? await URLSession.shared.data(for: r),
              let j = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
              let answers = j["Answer"] as? [[String: Any]],
              let ip = answers.first(where: { ($0["type"] as? Int) == 1 })?["data"] as? String, isIPv4(ip) else { return }
        Config.defaults.set(ip, forKey: Config.Key.serverIP)
    }

    static func isIPv4(_ s: String) -> Bool { var a = in_addr(); return inet_pton(AF_INET, s, &a) == 1 }
}

/// Darwin notifications between the app and the extension.
enum Notify {
    static let changed = "com.ibrahimbisen.cloudsync.changed"
    static let openURL = "com.ibrahimbisen.cloudsync.openurl"
    static let reset = "com.ibrahimbisen.cloudsync.reset"
    static let recheck = "com.ibrahimbisen.cloudsync.recheck"
    static let share = "com.ibrahimbisen.cloudsync.share"
    static let keep = "com.ibrahimbisen.cloudsync.keep"     // Finder asked for "Keep on This Mac for…"
    static let relay = "com.ibrahimbisen.cloudsync.relay"   // the app's relay started or stopped
    static let live = "com.ibrahimbisen.cloudsync.live"     // Finder asked to make or open a Live Doc

    static func post(_ name: String) {
        CFNotificationCenterPostNotification(CFNotificationCenterGetDarwinNotifyCenter(),
                                             CFNotificationName(name as CFString), nil, nil, true)
    }

    private static var handlers: [String: () -> Void] = [:]

    /// Handler runs on the main queue.
    static func observe(_ name: String, _ handler: @escaping () -> Void) {
        handlers[name] = handler
        CFNotificationCenterAddObserver(CFNotificationCenterGetDarwinNotifyCenter(), nil, { _, _, cfName, _, _ in
            guard let n = cfName?.rawValue as String? else { return }
            DispatchQueue.main.async { Notify.handlers[n]?() }
        }, name as CFString, nil, .deliverImmediately)
    }
}

/// Last known server reachability, shared by app and extension.
enum ReachCache {
    static func set(_ ok: Bool) {
        Config.defaults.set(ok, forKey: Config.Key.reachOK)
        Config.defaults.set(Date().timeIntervalSince1970, forKey: Config.Key.reachAt)
    }
    /// Returns the cached value if it is younger than the given age.
    static func get(okMaxAge: TimeInterval, failMaxAge: TimeInterval) -> Bool? {
        let at = Config.defaults.double(forKey: Config.Key.reachAt)
        guard at > 0 else { return nil }
        let ok = Config.defaults.bool(forKey: Config.Key.reachOK)
        let age = Date().timeIntervalSince1970 - at
        return age < (ok ? okMaxAge : failMaxAge) ? ok : nil
    }
}

/// macOS Local Network privacy: the server is on the home network, so a process without that
/// permission fails with "offline" (-1009) even though Wi-Fi is up.
enum LocalNetwork {
    /// True if macOS blocks this process from reaching the server's local address.
    static func isBlocked(timeout: TimeInterval = 3) async -> Bool {
        await withCheckedContinuation { (cont: CheckedContinuation<Bool, Never>) in
            let probe = Probe(NWConnection(host: NWEndpoint.Host(Config.host), port: 443, using: .tcp), cont)
            probe.c.pathUpdateHandler = { p in if p.unsatisfiedReason == .localNetworkDenied { probe.finish(true) } }
            probe.c.stateUpdateHandler = { s in
                switch s {
                case .ready: probe.finish(false)
                case .waiting(let e), .failed(let e): probe.finish(probe.denied(e))
                default: break
                }
            }
            probe.c.start(queue: .global(qos: .utility))
            DispatchQueue.global().asyncAfter(deadline: .now() + timeout) { probe.finish(false) }
        }
    }

    /// One test connection; resumes the caller exactly once.
    private final class Probe: @unchecked Sendable {
        let c: NWConnection
        private let cont: CheckedContinuation<Bool, Never>
        private let lock = NSLock()
        private var done = false

        init(_ c: NWConnection, _ cont: CheckedContinuation<Bool, Never>) { self.c = c; self.cont = cont }

        func finish(_ v: Bool) {
            lock.lock(); let go = !done; done = true; lock.unlock()
            guard go else { return }
            c.cancel()
            cont.resume(returning: v)
        }

        func denied(_ e: NWError) -> Bool {
            guard let p = c.currentPath else { return false }
            if p.unsatisfiedReason == .localNetworkDenied { return true }
            // Hostname connections report the child path's denial as "network down" on a satisfied path.
            if case .posix(.ENETDOWN) = e, p.status == .satisfied { return true }
            return false
        }
    }

    static func setBlocked(_ blocked: Bool) {
        Config.defaults.set(blocked ? Date().timeIntervalSince1970 : 0, forKey: Config.Key.lanBlockedAt)
    }

    /// The extension reported a block in the last 2 minutes.
    static var recentlyBlocked: Bool {
        let at = Config.defaults.double(forKey: Config.Key.lanBlockedAt)
        return at > 0 && Date().timeIntervalSince1970 - at < 120
    }

    /// Port of the menu bar app's loopback relay, if the app is running.
    static var relayPort: Int? {
        let port = Config.defaults.integer(forKey: Config.Key.relayPort)
        let pid = pid_t(Config.defaults.integer(forKey: Config.Key.relayPID))
        guard port > 0, pid > 0 else { return nil }
        // EPERM = alive but not ours to signal (sandbox); ESRCH = gone.
        return kill(pid, 0) == 0 || errno == EPERM ? port : nil
    }
}

func joinPath(_ a: String, _ b: String) -> String {
    a.isEmpty ? b : (b.isEmpty ? a : a + "/" + b)
}

func parentPath(_ p: String) -> String {
    guard let i = p.lastIndex(of: "/") else { return "" }
    return String(p[..<i])
}

/// "name (conflict 2026-11-04).ext", with a counter when n > 1. Nextcloud takes names up to 250 bytes (400 above): a long
/// name is cut before the "(conflict …)" so the copy still fits, else a copy of a 240-byte name could never be made.
func conflictName(_ name: String, n: Int = 1, date: Date = Date()) -> String {
    let f = DateFormatter()
    f.locale = Locale(identifier: "en_US_POSIX")
    f.dateFormat = "yyyy-MM-dd"
    let tag = "conflict " + f.string(from: date) + (n > 1 ? " \(n)" : "")
    let ns = name as NSString
    var ext = ns.pathExtension
    var stem = ns.deletingPathExtension
    // "a.tar.gz" is "a" + ".tar.gz" (any ".tar.x"): until 4.5.18 the copy was "a.tar (conflict …).gz", which the
    // programs that go by the name no longer take for a tar archive. The same rule is in linux/src/plan.rs and
    // windows/src/names.rs (split_ext).
    let inner = (stem as NSString).pathExtension
    if !ext.isEmpty, inner.lowercased() == "tar", !(stem as NSString).deletingPathExtension.isEmpty {
        ext = inner + "." + ext
        stem = (stem as NSString).deletingPathExtension
    }
    let plain = ext.isEmpty || stem.isEmpty
    var base = plain ? name : stem
    let tail = " (\(tag))" + (plain ? "" : "." + ext)
    while base.utf8.count + tail.utf8.count > 250, base.count > 1 { base.removeLast() }
    return base + tail
}

/// Sign-in window: which user ID the new login gets, and whether it is another account (that wipes the folder and the
/// database). Pure, so MeterTests can check it.
enum AccountChange {
    enum Verdict: Equatable { case use(id: String), refuse }

    /// `serverID`: what the server said at sign-in; nil when it could not be asked (offline, 5xx). Without an answer the typed
    /// login name is not a user ID (it may be an e-mail address), so it is never compared with the stored one: the same
    /// login keeps its ID, a different login name waits for the server.
    static func resolve(oldUser: String, oldID: String, typed: String, serverID: String?) -> Verdict {
        if let serverID { return .use(id: serverID) }
        if oldUser.isEmpty { return .use(id: typed) }
        return oldUser.lowercased() == typed.lowercased() ? .use(id: oldID) : .refuse
    }

    /// Another account than before: the old folder and database must go.
    static func isSwitch(oldUser: String, oldID: String, newID: String) -> Bool {
        !oldUser.isEmpty && oldID.lowercased() != newID.lowercased()
    }

    /// Is `current` (the user ID that is signed in now) the account that a database or an open window belongs to
    /// (`bound`)? Nothing written down yet: yes. Letter case makes no other account, as in `isSwitch`.
    static func same(_ bound: String?, _ current: String) -> Bool {
        guard let bound, !bound.isEmpty else { return true }
        return bound.lowercased() == current.lowercased()
    }

    /// A sign-in that was saved while the server gave no answer, once the server says who the login is (`serverID`).
    /// `guessed`: the stored ID is only the typed login name (a first sign-in); it can be an e-mail address or differ
    /// in letter case, and then every request went to a folder that does not exist, so there is nothing of another
    /// account here: the ID is put right. Not guessed: the stored ID is the one the server gave before; another ID
    /// now (more than letter case) is another account, handled like a sign-in to it.
    enum Confirmation: Equatable { case confirmed, correct(id: String), otherAccount(id: String) }
    static func confirm(storedID: String, guessed: Bool, serverID: String) -> Confirmation {
        if storedID == serverID { return .confirmed }
        if guessed || storedID.lowercased() == serverID.lowercased() { return .correct(id: serverID) }
        return .otherAccount(id: serverID)
    }
}

/// Nextcloud share permissions (bits: 1 read, 2 update, 4 create, 8 delete, 16 re-share). Pure, so MeterTests can check it.
enum SharePermission {
    /// View only = read. Can edit = read + update (+ create + delete for folders). For a new share.
    static func new(edit: Bool, isDir: Bool) -> Int { edit ? (isDir ? 15 : 3) : 1 }

    /// "Can view" / "Can edit" switched on a share that has `old`: only the edit bits change. What else was set for
    /// it in Nextcloud (re-share) stays. Until 4.5.17 the switch wrote 1, 3 or 15 and so took the re-share right
    /// away without a word.
    static func switched(edit: Bool, isDir: Bool, from old: Int) -> Int {
        let editBits = isDir ? 2 | 4 | 8 : 2
        return (old & ~(2 | 4 | 8)) | (edit ? editBits : 0) | 1
    }
}

/// May a server check start now (SyncEngine.pollSoon)? `last`: end of the last check; `gap`: the pause that applies
/// (10 s, 60 s while transfers run, 90 s while files upload); `minGap`: the shortest one. A check for more
/// never-listed folders (`more`) goes on at once, but not past a longer gap. "Sync Now" (`force`, or `asked` newer
/// than `last` and less than 2 minutes old) ignores the gap.
enum PollGate {
    static func mayPoll(now: Double, last: Double, gap: Double, minGap: Double, more: Bool, force: Bool, asked: Double) -> Bool {
        if force || (asked > last && now - asked < 120) { return true }
        if !more || gap > minGap, now - last < gap, now >= last { return false }
        return true
    }
}
