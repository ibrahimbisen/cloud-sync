import Foundation
import CryptoKit

/// One entry of a PROPFIND answer.
struct DAVEntry {
    var path: String          // absolute server path, decoded, no trailing slash ("" = account root)
    var fileID: String        // oc:fileid
    var etag: String          // without quotes
    var isDirectory: Bool
    var size: Int64
    var mtime: Double         // seconds since 1970
    var permissions: String   // oc:permissions, e.g. "RGDNVW"
    var name: String { path.split(separator: "/").last.map(String.init) ?? "" }
}

/// `LocalizedError`: without it `error.localizedDescription` (the share window, the history, alerts) said "The
/// operation couldn't be completed. (CloudSync.DAVError error 3.)" instead of the text below.
enum DAVError: Error, CustomStringConvertible, LocalizedError {
    var errorDescription: String? { description }

    case unreachable(String)
    case busy(String)          // server overloaded: 429/502/503/504, a timeout or a dropped connection
    case unauthorized
    case forbidden
    case notFound
    case preconditionFailed
    case alreadyExists
    case conflict
    case locked
    case insufficientStorage
    case cancelled
    case http(Int)
    case badResponse
    /// This Mac's own trouble (a file it can't read, a full disk, the Keychain locked), with the whole text. It says
    /// nothing about the server, and passes.
    case local(String)

    var isUnreachable: Bool {
        switch self { case .unreachable, .busy: return true; default: return false }
    }

    /// Worth asking again later as it is: the server busy or gone, the password, a cancel,
    /// trouble on this Mac. Anything else (403, 423, a bad answer) comes back the same way next time.
    var isTransient: Bool {
        switch self { case .unreachable, .busy, .unauthorized, .cancelled, .local: return true; default: return false }
    }

    /// An HTTP status (as `.http(code)`) that means the server will never accept this name or file: 400 (a name Nextcloud
    /// refuses, or too long), 413 (too big for the web server), 414 (path too long), 415, 422. Asking again gets the same
    /// answer.
    static func refusesForGood(_ code: Int) -> Bool { [400, 413, 414, 415, 422].contains(code) }

    var description: String {
        switch self {
        case .unreachable(let s): return "Server unreachable (\(s))"
        case .busy(let s): return "Server busy (\(s))"
        case .unauthorized: return "Wrong or missing app password"
        case .forbidden: return "Permission denied"
        case .notFound: return "Not found on server"
        case .preconditionFailed: return "Changed on server"
        case .alreadyExists: return "Already exists"
        case .conflict: return "Parent folder missing on server"
        case .locked: return "Locked on server"
        case .insufficientStorage: return "Server quota full"
        case .cancelled: return "Cancelled"
        case .http(let c) where (300..<400).contains(c): return "The server redirected the request (HTTP \(c))"
        case .http(let c): return "HTTP \(c)"
        case .badResponse: return "Bad server response"
        case .local(let s): return s
        }
    }
}

/// Minimal Nextcloud WebDAV client (URLSession, streaming, no third-party code).
final class WebDAV {
    static let shared = WebDAV()
    /// Connections per host: room for TransferGate.range.upperBound transfers plus 4 for listings and polls,
    /// so a full set of transfers never starves PROPFIND (15 s timeout -> app shows "Offline").
    static let maxConnections = TransferGate.range.upperBound + 4
    /// Files at or above this size use Nextcloud chunked upload v2.
    static let chunkThreshold: Int64 = 64 * 1024 * 1024
    static let chunkSize = 16 * 1024 * 1024

    private var _session: URLSession
    private var proxyPort: Int?
    private let protocolClasses: [AnyClass]?
    private let sessionLock = NSLock()

    var session: URLSession { sessionLock.withLock { _session } }

    /// `protocolClasses`: a stand-in for the server (tests only).
    init(protocolClasses: [AnyClass]? = nil) {
        self.protocolClasses = protocolClasses
        _session = Self.makeSession(proxyPort: nil, protocolClasses: protocolClasses)
    }

    private static func makeSession(proxyPort: Int?, protocolClasses: [AnyClass]?) -> URLSession {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 15
        c.timeoutIntervalForResource = 7 * 24 * 3600
        c.httpMaximumConnectionsPerHost = maxConnections
        c.urlCache = nil
        c.requestCachePolicy = .reloadIgnoringLocalCacheData
        c.httpCookieAcceptPolicy = .never
        c.httpShouldSetCookies = false
        c.waitsForConnectivity = false
        if let protocolClasses { c.protocolClasses = protocolClasses }
        if let proxyPort {
            // The menu bar app's loopback relay (see App/Relay.swift). TLS stays end to end.
            c.connectionProxyDictionary = [
                kCFNetworkProxiesHTTPSEnable as String: 1,
                kCFNetworkProxiesHTTPSProxy as String: "127.0.0.1",
                kCFNetworkProxiesHTTPSPort as String: proxyPort,
            ]
        }
        return URLSession(configuration: c, delegate: RedirectGuard(), delegateQueue: nil)
    }

    /// Extension only: send everything through the app's relay on `port`, or directly (nil).
    /// Running tasks finish on the old session.
    func setProxy(port: Int?) {
        sessionLock.withLock {
            guard port != proxyPort else { return }
            proxyPort = port
            // Not at once: a request that took this session a moment ago makes its task in the next one, and a task in
            // an invalidated session is an Objective-C exception, which ends the process.
            let old = _session
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 60) { old.finishTasksAndInvalidate() }
            _session = Self.makeSession(proxyPort: port, protocolClasses: protocolClasses)
        }
    }

    var usesRelay: Bool { sessionLock.withLock { proxyPort != nil } }

    /// Menu bar app and CLI: if the server name doesn't resolve here, go through the app's relay.
    static func routeAroundBrokenDNS() {
        let fails = ServerAddress.lookupFails
        shared.setProxy(port: fails ? LocalNetwork.relayPort : nil)
    }

    // MARK: - URLs

    static let unreserved = CharacterSet(charactersIn:
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~")

    static func encode(_ path: String) -> String {
        let segs = path.split(separator: "/").map {
            String($0).addingPercentEncoding(withAllowedCharacters: unreserved) ?? String($0)
        }
        return "/" + segs.joined(separator: "/")
    }

    func url(_ remotePath: String) -> URL { URL(string: Config.davFiles + Self.encode(remotePath))! }

    static func normalizeETag(_ s: String?) -> String {
        guard var t = s?.trimmingCharacters(in: .whitespaces), !t.isEmpty else { return "" }
        if t.hasPrefix("W/") { t.removeFirst(2) }
        t = t.trimmingCharacters(in: CharacterSet(charactersIn: "\""))
        // Apache's mod_deflate (and some proxies) add "-gzip" to the ETag of a compressed answer. Nextcloud's own ETags are
        // plain hex, so the suffix is never part of the real version: kept, it never equals the PROPFIND ETag.
        for suffix in ["-gzip", "-br"] where t.hasSuffix(suffix) && t.count > suffix.count { t.removeLast(suffix.count) }
        return t
    }

    /// The ETag a GET/PUT/MOVE answered with ("" if none): the version these very bytes are.
    static func etag(of h: HTTPURLResponse) -> String {
        normalizeETag(h.value(forHTTPHeaderField: "OC-ETag") ?? h.value(forHTTPHeaderField: "ETag"))
    }

    /// What a PUT (or the MOVE that ends a chunked upload) answered: the new version's ETag and the file's id
    /// ("" when the server sent none).
    struct Sent { var etag = "", fileID = "" }

    static func sent(_ h: HTTPURLResponse) -> Sent { Sent(etag: etag(of: h), fileID: fileID(of: h)) }

    /// The numeric file id (PROPFIND's oc:fileid) from the OC-FileId header: "00531962ocab12cd34ef" is the id, zero
    /// padded to 8 digits, followed by the server's instance id (which starts with a letter). "" if it doesn't read so.
    static func fileID(of h: HTTPURLResponse) -> String { fileID(header: h.value(forHTTPHeaderField: "OC-FileId")) }

    static func fileID(header: String?) -> String {
        guard let v = header?.trimmingCharacters(in: .whitespaces) else { return "" }
        let digits = v.prefix { $0.isASCII && $0.isNumber }
        guard digits.count >= 8, digits.count < v.count, let n = Int64(digits), n > 0 else { return "" }
        return String(n)
    }

    // MARK: - Plumbing

    /// The account a piece of work belongs to (a user ID): a Live Docs or share window, or an "Upload to Cloud", is
    /// the work of the account that was signed in when it began. nil: the work of whoever is signed in.
    @TaskLocal static var workAccount: String?
    /// The account all work of this process belongs to (the extension: the account of its database, SyncEngine.account).
    var boundAccount: (() -> String?)?
    /// The user ID that is signed in now (replaced in tests, which read no settings).
    static var currentAccount: () -> String = { Config.userID }

    /// Thrown for work of another account than the one signed in now (see `makeRequest`).
    static let otherAccount = DAVError.unreachable("signed in to another account")
    static func isOtherAccount(_ e: Error) -> Bool {
        if case DAVError.unreachable(let why) = e, case DAVError.unreachable(let mine) = otherAccount { return why == mine }
        return false
    }

    /// Work of one account never goes out under another login. Until 4.5.18 it did after "Change Account…": the
    /// login is read anew for every request, so uploads and deletions that waited their turn in the extension, and
    /// the saves of an open Live Docs window, went to the new account, under the paths of the old one.
    static func checkAccount(work: String?, bound: String?, current: String) throws {
        if let a = work ?? bound, !AccountChange.same(a, current) { throw otherAccount }
    }

    /// Runs `work` as the work of `account`. It is refused at once when another account is signed in now, and every
    /// request that it builds is checked again (`makeRequest`).
    static func asAccount<T>(_ account: String?, _ work: () async throws -> T) async throws -> T {
        try checkAccount(work: account, bound: nil, current: currentAccount())
        return try await $workAccount.withValue(account, operation: work)
    }

    private func checkAccount() throws {
        try Self.checkAccount(work: Self.workAccount, bound: boundAccount?(), current: Self.currentAccount())
    }

    func makeRequest(_ method: String, _ url: URL, headers: [String: String] = [:], body: Data? = nil,
                     password: String? = nil, timeout: TimeInterval? = nil) throws -> URLRequest {
        try checkAccount()                  // first: work that is refused reads no password
        guard let pw = password ?? Keychain.password() else {
            // Locked is not signed out: `unauthorized` puts "Sign in needed" in the menu and parks every item.
            if let status = Keychain.locked {
                throw DAVError.local("The Keychain can't be read right now (error \(status)). Cloud Sync tries again.")
            }
            throw DAVError.unauthorized
        }
        var r = URLRequest(url: url)
        r.httpMethod = method
        if let timeout { r.timeoutInterval = timeout }
        let auth = "Basic " + Data("\(Config.user):\(pw)".utf8).base64EncodedString()
        // Again, now that the login is read, and that order matters: a sign-in to another account saves the new
        // user ID before the new login name and password (AppDelegate.finishSignIn), so a request that carries
        // the new login sees the new ID here and is refused.
        try checkAccount()
        // The server just refused this very login: not again at once (see AuthBackoff).
        if Self.authState.withLock({ $0.blocked(auth, now: Self.clock()) }) { throw DAVError.unauthorized }
        r.setValue(auth, forHTTPHeaderField: "Authorization")
        r.setValue("CloudSync/1.0 (macOS)", forHTTPHeaderField: "User-Agent")
        for (k, v) in headers { r.setValue(v, forHTTPHeaderField: k) }
        r.httpBody = body
        return r
    }

    /// Checks a login name + app password; returns the Nextcloud user ID (used in WebDAV paths).
    static func whoami(user: String, password: String) async throws -> String {
        var r = URLRequest(url: URL(string: "https://\(Config.host)/ocs/v2.php/cloud/user?format=json")!)
        r.timeoutInterval = 15
        r.setValue("Basic " + Data("\(user):\(password)".utf8).base64EncodedString(), forHTTPHeaderField: "Authorization")
        r.setValue("true", forHTTPHeaderField: "OCS-APIRequest")
        r.setValue("application/json", forHTTPHeaderField: "Accept")
        r.setValue("CloudSync/1.0 (macOS)", forHTTPHeaderField: "User-Agent")
        let (d, h) = try await shared.send(r)
        try check(h.statusCode, [200])
        guard let j = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
              let data = (j["ocs"] as? [String: Any])?["data"] as? [String: Any],
              let id = data["id"] as? String, !id.isEmpty else { throw DAVError.badResponse }
        return id
    }

    func send(_ req: URLRequest) async throws -> (Data, HTTPURLResponse) {
        do {
            let (d, resp) = try await session.data(for: req)
            guard let h = resp as? HTTPURLResponse else { throw DAVError.badResponse }
            Self.saw(req, h)
            Self.monitor?(.http(h.statusCode))
            return (d, h)
        } catch let e as DAVError {
            throw e
        } catch {
            throw Self.noted(Self.mapAny(error))
        }
    }

    /// What a request to the server came to, for whoever keeps track of the server's health (the extension's
    /// ServerHealth). `http`: it answered (any status). `noConnect`: no connection (no network, refused, name not
    /// found). `noAnswer`: connected or tried to, then nothing (timeout, connection dropped).
    enum Outcome { case http(Int), noConnect, noAnswer }
    static var monitor: ((Outcome) -> Void)?

    /// Reports a failed request (an error from `map`/`mapAny`) to the monitor; returns the error.
    static func noted(_ e: Error) -> Error {
        if let d = e as? DAVError {
            switch d {
            case .unreachable: monitor?(.noConnect)
            case .busy: monitor?(.noAnswer)
            default: break
            }
        }
        return e
    }

    /// `unreachable` only when no connection could be made. A timeout or a dropped connection is what an overloaded
    /// server looks like: `busy` (before 4.5.3 both were "unreachable", and one slow answer stopped every upload).
    /// A server that is really gone also times out: ServerHealth says "unreachable" after several of those in a row.
    static func map(_ e: URLError) -> DAVError {
        switch e.code {
        case .cancelled: return .cancelled
        case .timedOut: return .busy("timed out")
        case .networkConnectionLost: return .busy("connection lost")
        // Connected, but what came back was not a usable answer (a broken HTTP/2 stream, a cut or empty answer, a loop of
        // redirects): what a struggling server or proxy does. Not "no connection": three of those in a row made the
        // extension declare the server gone, and a GET was not asked again.
        case .badServerResponse, .cannotParseResponse, .zeroByteResource, .httpTooManyRedirects, .resourceUnavailable,
             .cannotDecodeRawData, .cannotDecodeContentData, .dataLengthExceedsMaximum:
            return .busy("bad answer (\(e.code.rawValue))")
        // A file on this Mac, not the server. As "unreachable", three unreadable files in a row (or a full disk) made the
        // extension say "Offline" and held back everything.
        case .fileDoesNotExist, .fileIsDirectory, .noPermissionsToReadFile, .requestBodyStreamExhausted, .cannotCreateFile,
             .cannotOpenFile, .cannotCloseFile, .cannotWriteToFile, .cannotRemoveFile, .cannotMoveFile:
            return .local("This Mac could not read or write the file: \(e.localizedDescription)")
        // A certificate the system does not trust is reported, never bypassed (no delegate accepts one).
        case .serverCertificateUntrusted, .serverCertificateHasBadDate, .serverCertificateHasUnknownRoot,
             .serverCertificateNotYetValid, .secureConnectionFailed, .clientCertificateRejected, .clientCertificateRequired:
            return .unreachable("secure connection refused, certificate not trusted (check the Mac's date and time): \(e.localizedDescription)")
        default: return .unreachable(e.localizedDescription)
        }
    }
    static func mapAny(_ e: Error) -> Error {
        if let u = e as? URLError { return map(u) }
        // The relay (or the server behind it) dropped the tunnel: CFNetwork error 310 (HTTPS proxy CONNECT failed).
        // Seen in bursts of hundreds when the home server resets connections under load. Overload, not a real error:
        // TransferGate lowers the limit and the item is retried instead of failing with a raw CFNetwork message.
        if (e as NSError).domain == kCFErrorDomainCFNetwork as String { return DAVError.busy("relay \((e as NSError).code)") }
        // A connection that died (the Mac slept, the network changed) also comes as a bare POSIX error.
        if (e as NSError).domain == NSPOSIXErrorDomain {
            switch Int32((e as NSError).code) {
            case ECONNABORTED, ECONNRESET, ENOTCONN, EPIPE, ETIMEDOUT, EPROTO: return DAVError.busy("connection lost")
            case ENOSPC, EDQUOT: return DAVError.local("This Mac's disk is full.")
            default: break
            }
        }
        return e
    }

    static func check(_ status: Int, _ ok: Set<Int>) throws {
        if ok.contains(status) { return }
        switch status {
        case 401: throw DAVError.unauthorized
        case 403: throw DAVError.forbidden
        case 404: throw DAVError.notFound
        case 405: throw DAVError.alreadyExists
        case 409: throw DAVError.conflict
        case 412: throw DAVError.preconditionFailed
        case 423: throw DAVError.locked
        case 507: throw DAVError.insufficientStorage
        case _ where meansTrouble(status): throw DAVError.busy("HTTP \(status)")
        default: throw DAVError.http(status)
        }
    }

    /// Too many requests, or the server did not answer in time. 408 and 520-530: a proxy in front of the server
    /// (Cloudflare and the like) says so.
    static func meansTrouble(_ status: Int) -> Bool {
        [408, 429, 502, 503, 504].contains(status) || (520...530).contains(status)
    }

    /// An HTML page answered with 200 where Nextcloud answers 201/204 (a login page of a proxy, a captive portal): the
    /// request did not reach the server, whatever the status says.
    static func rejectPage(_ h: HTTPURLResponse) throws {
        if h.statusCode == 200, (h.value(forHTTPHeaderField: "Content-Type") ?? "").lowercased().contains("text/html") {
            throw DAVError.badResponse
        }
    }

    /// The answer to a GET is a page of something in front of the server (a sign-in page), not the file: HTML without
    /// the ETag that Nextcloud sends with every file.
    static func isPage(type: String?, etag: String) -> Bool {
        etag.isEmpty && (type ?? "").lowercased().contains("text/html")
    }

    /// A download of `got` bytes that is not the whole file: less (or more) than the answer said, or than the listing
    /// said of this very version (`known`; asked when the answer has no length). As many bytes as that version has are
    /// whole whatever the length says: it may be that of a compressed answer whose encoding is not named any more. A server process that dies halfway can end its answer like a finished one.
    static func isCut(got: Int64, length: String?, encoding: String?, etag: String, known: (etag: String, size: Int64)?) -> Bool {
        if let known, !etag.isEmpty, known.etag == etag, known.size == got { return false }
        let plain = ["", "identity"].contains((encoding ?? "").trimmingCharacters(in: .whitespaces).lowercased())
        if plain, let n = length.flatMap({ Int64($0.trimmingCharacters(in: .whitespaces)) }) { return n != got }
        if let known, !etag.isEmpty, known.etag == etag, known.size != got { return true }
        return false
    }

    /// Nextcloud refuses a time of the first day of 1970 or before, and does so when it has stored the file already: it
    /// answers 500. Each try then found "its" name taken and left one more conflict copy. Such a time is not sent.
    static func takesTime(_ d: Date) -> Bool { d.timeIntervalSince1970 >= 86_401 }

    /// After an upload: the server holds something else by now than what was sent (another device saved in between).
    /// `sent`: the ETag in the answer to the upload; without one, size and time tell.
    static func replacedMeanwhile(sent: String, nowETag: String, nowSize: Int64, nowMtime: Double, size: Int64, mtime: Date?) -> Bool {
        if !sent.isEmpty { return nowETag != sent }
        if nowSize != size { return true }
        guard let mtime, takesTime(mtime) else { return false }
        return Int64(nowMtime) != Int64(mtime.timeIntervalSince1970)
    }

    // MARK: - What an answer teaches (password refused, server asks for a pause)

    static let authState = Guarded(AuthBackoff())
    static let askedPause = Guarded(0.0)             // time (clock) before which the server asked for no new requests
    static var clock: () -> Double = { Date().timeIntervalSince1970 }

    /// Every answer to an authenticated request goes through here.
    static func saw(_ req: URLRequest, _ h: HTTPURLResponse) {
        let auth = req.value(forHTTPHeaderField: "Authorization") ?? ""
        let now = clock()
        if h.statusCode == 401 {
            Keychain.clearCache()
            authState.withLock { $0.rejected(auth, now: now) }
        } else {
            authState.withLock { $0.accepted(auth) }
        }
        if h.statusCode == 429 || h.statusCode == 503,
           let wait = parseRetryAfter(h.value(forHTTPHeaderField: "Retry-After"), now: Date(timeIntervalSince1970: now)) {
            askedPause.withLock { $0 = max($0, now + min(wait, 3600)) }
        }
    }

    /// `Retry-After`: seconds, or an HTTP date. nil when absent or not readable.
    static func parseRetryAfter(_ v: String?, now: Date) -> TimeInterval? {
        guard let t = v?.trimmingCharacters(in: .whitespaces), !t.isEmpty else { return nil }
        if let n = Double(t), n >= 0, n.isFinite { return n }
        if let d = PropfindParser.parseDate(t) { return max(0, d - now.timeIntervalSince1970) }
        return nil
    }

    private func attach(_ task: URLSessionTask, to progress: Progress?, units: Int64) {
        guard let progress else { return }
        progress.addChild(task.progress, withPendingUnitCount: max(units, 1))
        let previous = progress.cancellationHandler
        progress.cancellationHandler = { [weak task] in task?.cancel(); previous?() }
        if progress.isCancelled { task.cancel() }
    }

    // MARK: - Server status

    /// GET /status.php without auth. True when the server answers and is not in maintenance.
    static func serverStatus(timeout: TimeInterval = 4) async -> Bool {
        if case .ok = await probeStatus(timeout: timeout) { return true }
        return false
    }

    /// `busy`: the server (or the proxy in front of it) answered, but not with a healthy status.php.
    /// `noAnswer`: nothing came back; `connect` = no connection could be made at all.
    enum StatusProbe { case ok, busy, noAnswer(connect: Bool) }

    /// GET /status.php without auth, telling "answered badly" from "did not answer". Not reported to `monitor`.
    static func probeStatus(timeout: TimeInterval = 8) async -> StatusProbe {
        var r = URLRequest(url: Config.server.appendingPathComponent("status.php"))
        r.timeoutInterval = timeout
        do {
            let (d, resp) = try await shared.session.data(for: r)
            guard (resp as? HTTPURLResponse)?.statusCode == 200,
                  let j = try? JSONSerialization.jsonObject(with: d) as? [String: Any] else { return .busy }
            return (j["installed"] as? Bool ?? true) && !(j["maintenance"] as? Bool ?? false) ? .ok : .busy
        } catch {
            switch mapAny(error) as? DAVError {
            case .unreachable?: return .noAnswer(connect: true)
            case .cancelled?: return .busy
            default: return .noAnswer(connect: false)
            }
        }
    }

    // MARK: - Metadata

    private static let propfindBody = Data("""
    <?xml version="1.0" encoding="UTF-8"?>
    <d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><d:getlastmodified/><d:getetag/>\
    <d:getcontentlength/><d:resourcetype/><oc:fileid/><oc:permissions/><oc:size/></d:prop></d:propfind>
    """.utf8)

    /// `depth` -1 = infinity (one answer for a whole tree; up to 5 minutes). `timeout`: seconds to wait for the answer
    /// (default: the session's 15 s).
    /// `keepUnclear`: see PropfindParser.parse.
    func propfind(_ path: String, depth: Int, password: String? = nil, timeout: TimeInterval? = nil,
                  keepUnclear: Bool = false) async throws -> [DAVEntry] {
        let req = try makeRequest("PROPFIND", url(path),
                                  headers: ["Depth": depth < 0 ? "infinity" : String(depth), "Content-Type": "application/xml; charset=utf-8"],
                                  body: Self.propfindBody, password: password, timeout: timeout ?? (depth < 0 ? 300 : nil))
        var (d, h) = try await send(req)
        // A collection asked without its trailing slash may be answered with a redirect to the one with it. Followed
        // once, on the same server only (RedirectGuard does not follow a request with a body itself).
        if [301, 302, 307, 308].contains(h.statusCode),
           let loc = h.value(forHTTPHeaderField: "Location"), let to = URL(string: loc, relativeTo: req.url)?.absoluteURL,
           RedirectGuard.sameServer(req.url, to), RedirectGuard.samePart(req.url, to) {
            var again = req
            again.url = to
            (d, h) = try await send(again)
        }
        try Self.check(h.statusCode, [207])
        let entries = try PropfindParser.parse(d, keepUnclear: keepUnclear)
        // The answer must contain the asked folder itself. A 207 without it (an empty multistatus from a proxy or a server
        // in maintenance, the folder's own entry cut) would read as "this folder is empty" and the caller would mark
        // everything in it as deleted.
        guard entries.contains(where: { PropfindParser.samePath($0.path, path) }) else { throw DAVError.badResponse }
        return entries
    }

    func stat(_ path: String, password: String? = nil) async throws -> DAVEntry {
        guard let e = try await propfind(path, depth: 0, password: password).first else { throw DAVError.badResponse }
        return e
    }

    // MARK: - Content

    /// Streams a file from the server to `dest`. Holds a TransferGate slot; a GET is safe to repeat, so an
    /// overloaded server (busy) is retried up to 3 times with growing pauses. `known`: the version the listing gave;
    /// if the answer is that version, it must have that size. A big file goes on where a broken connection left it
    /// (PartialDownload).
    /// `ifMatch`: only this version, also when it goes on (412 when the server has another one there).
    func download(_ path: String, to dest: URL, progress: Progress?, known: (etag: String, size: Int64)? = nil,
                  ifMatch: String? = nil, password: String? = nil) async throws -> HTTPURLResponse {
        var asked = ["Accept-Encoding": "identity"]      // a compressed answer has no length to compare
        if let ifMatch, !ifMatch.isEmpty { asked["If-Match"] = "\"\(ifMatch)\"" }
        let base = asked
        if let known, known.size >= resumesFrom {
            let part = PartialDownload(dest, known: known)
            do {
                return try await withRetry(progress: progress, safe: { _ in true }, moved: { part.gained() }) {
                    try await TransferGate.shared.run(big: false, progress: progress) {
                        var headers = base
                        for (k, v) in part.headers { headers[k] = v }
                        let req = try self.makeRequest("GET", self.url(path), headers: headers, password: password, timeout: 60)
                        return try await part.run(req, in: self.session, progress: progress)
                    }
                }
            } catch {
                try? FileManager.default.removeItem(at: dest)
                throw error
            }
        }
        return try await withRetry(progress: progress, safe: { _ in true }) {
            try await TransferGate.shared.run(big: false, progress: progress) {
                try await self.downloadOnce(path, to: dest, progress: progress, known: known, headers: base, password: password)
            }
        }
    }

    /// Runs `op` again after 2, 4, 8 s while it fails with "server busy" and `safe` says a retry can't do harm. A
    /// `Retry-After` of the server makes the pause longer; one over 2 minutes is not waited for here (the error goes on).
    /// `moved`: the failed try got further than any before it, so the tries are counted from the start again.
    private func withRetry<T>(progress: Progress?, safe: (DAVError) -> Bool, moved: () -> Bool = { false },
                              _ op: () async throws -> T) async throws -> T {
        var pause = retryPause, attempt = 0
        while true {
            do { return try await op() } catch let e as DAVError {
                guard case .busy = e, safe(e) else { throw e }
                if moved() { attempt = 0; pause = retryPause }
                guard attempt < 3, progress?.isCancelled != true else { throw e }
                let asked = Self.askedPause.withLock { $0 } - Self.clock()
                if asked > 120 { throw e }
                try? await Task.sleep(nanoseconds: UInt64(max(pause, asked) * 1_000_000_000))
                pause *= 2
                attempt += 1
                if progress?.isCancelled == true { throw DAVError.cancelled }
            }
        }
    }

    private func downloadOnce(_ path: String, to dest: URL, progress: Progress?,
                              known: (etag: String, size: Int64)?, headers: [String: String], password: String?) async throws -> HTTPURLResponse {
        // 60 s without a byte: with the 15 s of the session a
        // file on a slow storage never came, and a short stall threw away gigabytes.
        let req = try makeRequest("GET", url(path), headers: headers, password: password, timeout: 60)
        return try await withCheckedThrowingContinuation { (cont: CheckedContinuation<HTTPURLResponse, Error>) in
            let task = session.downloadTask(with: req) { tmp, resp, err in
                if let err { cont.resume(throwing: Self.noted(Self.mapAny(err))); return }
                guard let h = resp as? HTTPURLResponse else { cont.resume(throwing: DAVError.badResponse); return }
                Self.saw(req, h)
                Self.monitor?(.http(h.statusCode))
                do {
                    try Self.check(h.statusCode, [200])
                    guard let tmp else { throw DAVError.badResponse }
                    let tag = Self.etag(of: h)
                    // Both are `busy`: tried again, and never taken for the file (nor for "another content").
                    if Self.isPage(type: h.value(forHTTPHeaderField: "Content-Type"), etag: tag) {
                        throw DAVError.busy("a web page came instead of the file")
                    }
                    let got = (try FileManager.default.attributesOfItem(atPath: tmp.path)[.size] as? NSNumber)?.int64Value ?? -1
                    if Self.isCut(got: got, length: h.value(forHTTPHeaderField: "Content-Length"),
                                  encoding: h.value(forHTTPHeaderField: "Content-Encoding"), etag: tag, known: known) {
                        throw DAVError.busy("the download ended early, at \(got) bytes")
                    }
                    try? FileManager.default.removeItem(at: dest)
                    try FileManager.default.moveItem(at: tmp, to: dest)
                    cont.resume(returning: h)
                } catch { cont.resume(throwing: error) }
            }
            attach(task, to: progress, units: progress?.totalUnitCount ?? 1)
            task.resume()
        }
    }

    /// Uploads a file, streaming from disk. `ifMatch` = expected server ETag; `createOnly` fails if it exists.
    /// Returns the ETag the server gave this upload ("" if it sent none).
    @discardableResult
    func upload(file: URL, to path: String, size: Int64, mtime: Date?, ifMatch: String?, createOnly: Bool,
                progress: Progress?, password: String? = nil) async throws -> String {
        try await uploadSent(file: file, to: path, size: size, mtime: mtime, ifMatch: ifMatch, createOnly: createOnly,
                             progress: progress, password: password).etag
    }

    /// `upload`, returning the file id too (so a new file needs no PROPFIND after its PUT).
    func uploadSent(file: URL, to path: String, size: Int64, mtime: Date?, ifMatch: String?, createOnly: Bool,
                    progress: Progress?, password: String? = nil) async throws -> Sent {
        // Retried only when the server refused before doing anything (429/503). After a 502/504 or a timeout the
        // upload may have landed; a repeat would hit If-None-Match/If-Match and make a needless conflict copy.
        try await withRetry(progress: progress, safe: { e in
            if case .busy(let s) = e { return s == "HTTP 429" || s == "HTTP 503" }
            return false
        }) {
            try await TransferGate.shared.run(big: size >= Self.chunkThreshold, progress: progress) {
                try await self.uploadOnce(file: file, to: path, size: size, mtime: mtime, ifMatch: ifMatch,
                                          createOnly: createOnly, progress: progress, password: password)
            }
        }
    }

    private func uploadOnce(file: URL, to path: String, size: Int64, mtime: Date?, ifMatch: String?, createOnly: Bool,
                            progress: Progress?, password: String?) async throws -> Sent {
        try Self.checkSource(file, size: size)
        if size >= Self.chunkThreshold {
            return try await uploadChunked(file: file, to: path, size: size, mtime: mtime, ifMatch: ifMatch,
                                           createOnly: createOnly, progress: progress, password: password)
        }
        var headers = ["Content-Type": "application/octet-stream", "OC-Total-Length": String(size)]
        if let mtime, Self.takesTime(mtime) { headers["X-OC-Mtime"] = String(Int64(mtime.timeIntervalSince1970)) }
        if let ifMatch, !ifMatch.isEmpty { headers["If-Match"] = "\"\(ifMatch)\"" }
        if createOnly { headers["If-None-Match"] = "*" }
        // The 15 s timeout also counts the wait for the answer after the last byte: the server moves and checks the file
        // first, which takes longer the bigger it is (a timeout here may hide an upload that landed).
        let req = try makeRequest("PUT", url(path), headers: headers, password: password, timeout: putTimeout(size))
        let h = try await uploadTask(req, file: file, data: nil, progress: progress, units: size)
        try Self.check(h.statusCode, [200, 201, 204])
        try Self.rejectPage(h)
        return Self.sent(h)
    }

    /// The file is there, readable and of the size that is announced. The system sends an empty body for a file that is
    /// gone, which would replace the server's version with nothing.
    static func checkSource(_ file: URL, size: Int64) throws {
        let now = ((try? FileManager.default.attributesOfItem(atPath: file.path))?[.size] as? NSNumber)?.int64Value
        guard let now, FileManager.default.isReadableFile(atPath: file.path) else {
            throw DAVError.local("This Mac can't read the file.")
        }
        guard now == size else { throw DAVError.local("The file changed while it was sent.") }
    }

    /// 15 s, plus 1 s per MB, at most 2 minutes.
    func putTimeout(_ size: Int64) -> TimeInterval { Self.putTimeout(size) }
    static func putTimeout(_ size: Int64) -> TimeInterval { 15 + min(105, Double(max(size, 0) / 1_048_576)) }

    private func uploadTask(_ req: URLRequest, file: URL?, data: Data?, progress: Progress?, units: Int64) async throws -> HTTPURLResponse {
        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<HTTPURLResponse, Error>) in
            let handler: (Data?, URLResponse?, Error?) -> Void = { _, resp, err in
                if let err { cont.resume(throwing: Self.noted(Self.mapAny(err))); return }
                guard let h = resp as? HTTPURLResponse else { cont.resume(throwing: DAVError.badResponse); return }
                Self.saw(req, h)
                Self.monitor?(.http(h.statusCode))
                cont.resume(returning: h)
            }
            let task: URLSessionUploadTask
            if let file {
                task = session.uploadTask(with: req, fromFile: file, completionHandler: handler)
            } else {
                task = session.uploadTask(with: req, from: data ?? Data(), completionHandler: handler)
            }
            attach(task, to: progress, units: units)
            task.resume()
        }
    }

    var partsStore = UploadPartsStore()
    /// Downloads of at least this size go on after a broken connection; seconds before the first retry. (Tests set both.)
    var resumesFrom = WebDAV.chunkThreshold, retryPause = 2.0

    /// Nextcloud chunked upload v2: MKCOL upload dir, PUT chunks, MOVE .file to the target.
    ///
    /// An upload that breaks off leaves its parts on the server, and the next try goes on after them if the file still
    /// begins with them (UploadParts). Before, one lost connection (the Mac slept), one 500, 423 or 401, or the end of the
    /// process threw all of them away: a file that takes longer than the Mac stays awake never arrived.
    private func uploadChunked(file: URL, to path: String, size: Int64, mtime: Date?, ifMatch: String?,
                               createOnly: Bool, progress: Progress?, password: String?) async throws -> Sent {
        // Two uploads to one path at once must not share their parts, nor remove the other's. The app ("Upload to Cloud")
        // and the extension share the notes, so the claim holds between them too.
        let claim = partsStore.claim(account: Self.currentAccount(), path: path)
        defer { claim?.release() }
        for _ in 0..<2 {
            do {
                return try await sendParts(file: file, to: path, size: size, mtime: mtime, ifMatch: ifMatch, createOnly: createOnly,
                                           progress: progress, password: password, keep: claim != nil)
            } catch is PartsLost {}              // once more, from the start
        }
        throw DAVError.busy("the server lost the parts of the upload")
    }

    /// One try. `keep`: goes on with the parts of an earlier one, and leaves its own to the next.
    private func sendParts(file: URL, to path: String, size: Int64, mtime: Date?, ifMatch: String?, createOnly: Bool,
                           progress: Progress?, password: String?, keep: Bool) async throws -> Sent {
        if let ifMatch, !ifMatch.isEmpty {
            let cur: DAVEntry
            do { cur = try await stat(path, password: password) } catch DAVError.notFound { throw DAVError.preconditionFailed }
            if cur.etag != ifMatch { throw DAVError.preconditionFailed }
        }
        if createOnly {
            do { _ = try await stat(path, password: password); throw DAVError.preconditionFailed } catch DAVError.notFound {}
        }
        let dest = url(path).absoluteString
        let account = Self.currentAccount(), now = Self.clock(), chunk = Self.partSize(for: size)
        let fh = try FileHandle(forReadingFrom: file)
        defer { try? fh.close() }
        let before = try? FileManager.default.attributesOfItem(atPath: file.path)
        var sha = SHA256()
        var parts = UploadParts(account: account, path: path, size: size, chunk: chunk,
                                folder: "cloudsync-" + UUID().uuidString, at: now)
        var goesOn = false
        if keep {
            partsStore.prune(now: now)
            if let old = partsStore.load(account: account, path: path) {
                if old.fits(account: account, path: path, size: size, chunk: chunk, now: now),
                   try old.isStart(of: fh, sha: &sha, progress: progress) {
                    parts = old
                    goesOn = true
                } else {
                    partsStore.remove(account: account, path: path)
                    await dropParts(old.folder, password: password)
                    sha = SHA256()
                }
            }
        }
        let dir = URL(string: Config.davUploads + "/" + parts.folder)!
        if !goesOn {
            try fh.seek(toOffset: 0)
            let (_, h0) = try await send(makeRequest("MKCOL", dir, headers: ["Destination": dest], password: password))
            try Self.check(h0.statusCode, [201])
        }
        progress?.completedUnitCount = parts.done
        var joining = false
        do {
            while parts.done < size {
                if progress?.isCancelled == true { throw DAVError.cancelled }
                let want = Int(min(chunk, size - parts.done))
                // The pool frees FileHandle's own copy of the piece now, not when this thread's pool drains.
                guard let piece = try autoreleasepool(invoking: { try fh.read(upToCount: want) }), piece.count == want else {
                    throw DAVError.local("The file changed while it was sent.")
                }
                // 2 minutes: the server may store the part somewhere slow before it answers.
                let req = try makeRequest("PUT", dir.appendingPathComponent(String(format: "%05d", Int(parts.done / chunk) + 1)),
                                          headers: ["Destination": dest, "OC-Total-Length": String(size),
                                                    "Content-Type": "application/octet-stream"],
                                          password: password, timeout: 120)
                // A chunk is its own file in the upload folder: sending it again replaces it, so a busy server (timeout,
                // dropped connection, 429/5xx) costs this chunk only, not the whole file from the start.
                var tries = 0
                while true {
                    do {
                        let h = try await uploadTask(req, file: nil, data: piece, progress: progress, units: Int64(want))
                        try Self.check(h.statusCode, [201, 204])
                        break
                    } catch DAVError.busy where tries < 3 && progress?.isCancelled != true {
                        tries += 1
                        try? await Task.sleep(nanoseconds: UInt64(2 << tries) * 500_000_000)    // 2, 4, 8 s
                    } catch DAVError.notFound {
                        throw PartsLost()
                    } catch DAVError.conflict {
                        throw PartsLost()
                    }
                }
                sha.update(data: piece)
                parts.done += Int64(want)
                parts.sum = UploadParts.hex(sha)
                parts.at = Self.clock()
                if keep { partsStore.save(parts) }
            }
            // A file that grew or was written to while its chunks went up is a mix of two versions (or cut at the
            // old size): not joined. (The Uploader sends the user's own files; the extension gets a private copy.)
            let after = try? FileManager.default.attributesOfItem(atPath: file.path)
            if (after?[.size] as? NSNumber)?.int64Value != size
                || (before?[.modificationDate] as? Date) != (after?[.modificationDate] as? Date) {
                throw DAVError.local("The file changed while it was sent.")
            }
            joining = true
            var headers = ["Destination": dest, "OC-Total-Length": String(size), "Overwrite": createOnly ? "F" : "T"]
            // The stat above was minutes ago for a big file: the MOVE itself carries the precondition, so a server
            // change in between is a 412 (conflict copy), not overwritten. If-Match would apply to the chunk folder;
            // the WebDAV If header names the target (as Nextcloud's desktop client does).
            if let ifMatch, !ifMatch.isEmpty { headers["If"] = Self.ifHeader(destination: url(path), etag: ifMatch) }
            if let mtime, Self.takesTime(mtime) { headers["X-OC-Mtime"] = String(Int64(mtime.timeIntervalSince1970)) }
            // The server joins the chunks before it answers: minutes for a file of several GB. With the normal
            // 15 s timeout every file over ~2.5 GB failed (2026-11-05) and the DELETE below threw the chunks away.
            let (_, h) = try await send(makeRequest("MOVE", dir.appendingPathComponent(".file"), headers: headers,
                                                    password: password, timeout: 3600))
            // 400 after going on: the parts there don't add up to the file. Sent anew, not refused for good.
            if h.statusCode == 404 || (goesOn && h.statusCode == 400) { throw PartsLost() }
            try Self.check(h.statusCode, [201, 204])
            if keep { partsStore.remove(account: account, path: path) }
            return Self.sent(h)
        } catch {
            if keep, parts.done > 0, Self.keepsParts(error, joining: joining) { throw error }
            if keep { partsStore.remove(account: account, path: path) }
            await dropParts(parts.folder, password: password)
            throw error
        }
    }

    private func dropParts(_ folder: String, password: String?) async {
        guard folder.hasPrefix("cloudsync-"), !folder.contains("/"), let dir = URL(string: Config.davUploads + "/" + folder),
              let r = try? makeRequest("DELETE", dir, password: password) else { return }
        _ = try? await send(r)
    }

    /// WebDAV `If` header (RFC 4918 10.4) with a tagged list: the resource at `destination` must have `etag`.
    /// `<path> (["etag"])`, the path percent-encoded as in the request URL.
    static func ifHeader(destination: URL, etag: String) -> String {
        let path = URLComponents(url: destination, resolvingAgainstBaseURL: false)?.percentEncodedPath ?? destination.path
        return "<\(path)> ([\"\(etag)\"])"
    }

    /// The size of the parts of a big file. Nextcloud takes parts with the numbers 1 to 10,000: with 16 MB each, a file of
    /// more than 156 GB was refused there and began anew, for ever.
    static func partSize(for size: Int64) -> Int64 {
        let mb: Int64 = 1 << 20
        let least = (max(size, 0) + 9_999) / 10_000
        return max(Int64(chunkSize), (least + mb - 1) / mb * mb)
    }

    /// The parts that are on the server stay good after this failure, and the next try goes on after them: no
    /// connection, no time, a new sign-in needed, the file locked, trouble on this Mac, the upload stopped; and while the parts go up any error
    /// of the server but "full". (Parts that can't be joined go.)
    static func keepsParts(_ e: Error, joining: Bool) -> Bool {
        if e is PartsLost { return false }
        guard let d = e as? DAVError else { return !joining }        // the file could not be read (its drive was pulled)
        switch d {
        case .busy, .unreachable, .unauthorized, .cancelled, .locked, .local: return true
        case .http(let c): return !joining && c >= 500
        default: return false
        }
    }

    // MARK: - Namespace

    func mkcol(_ path: String, password: String? = nil) async throws {
        let (_, h) = try await send(makeRequest("MKCOL", url(path), password: password))
        try Self.check(h.statusCode, [201])
    }

    /// `ifMatch`: the version that is to be moved; for files only (a folder with If-Match is always 412).
    func move(_ from: String, to: String, ifMatch: String? = nil) async throws {
        var headers = ["Destination": url(to).absoluteString, "Overwrite": "F"]
        if let ifMatch, !ifMatch.isEmpty { headers["If-Match"] = "\"\(ifMatch)\"" }
        let (_, h) = try await send(makeRequest("MOVE", url(from), headers: headers, timeout: 120))
        try Self.check(h.statusCode, [201, 204])
    }

    func delete(_ path: String, ifMatch: String? = nil) async throws {
        var headers: [String: String] = [:]
        if let ifMatch, !ifMatch.isEmpty { headers["If-Match"] = "\"\(ifMatch)\"" }
        // Deleting a big folder moves it to the trash bin first: more than 15 s is normal.
        let (_, h) = try await send(makeRequest("DELETE", url(path), headers: headers, timeout: 120))
        try Self.check(h.statusCode, [200, 204])
        try Self.rejectPage(h)
    }
}

/// A big download that goes on where it broke off (`Range`, `If-Range`), for as long as `WebDAV.download` tries. Before,
/// each broken connection threw away all that had come: a file that takes longer than the connection holds never arrived.
///
/// What is there is used only when the server says that the rest belongs to the very same version (its ETag); any other
/// answer starts again from zero.
final class PartialDownload: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    enum Answer: Equatable { case rest(total: Int64), whole, wrong }

    private let file: URL, known: (etag: String, size: Int64)
    private var have: Int64 = 0              // bytes in the file
    private var tag = ""                     // the version they are of; "" = can't be gone on with
    private var total: Int64?                // what the server says the whole file has
    private var best: Int64 = 0
    private var out: FileHandle?
    private var request: URLRequest?, response: HTTPURLResponse?, failure: Error?
    private var progress: Progress?, shown: Int64 = 0
    private var done: CheckedContinuation<HTTPURLResponse, Error>?

    init(_ file: URL, known: (etag: String, size: Int64)) { self.file = file; self.known = known }

    /// For the next request.
    var headers: [String: String] {
        have > 0 && !tag.isEmpty ? ["Range": "bytes=\(have)-", "If-Range": "\"\(tag)\""] : [:]
    }

    /// Got at least 16 MB further than ever before. (Further than ever: starting again from zero can't repeat for ever.)
    func gained(_ step: Int64 = 16 << 20) -> Bool {
        guard have >= best + step else { return false }
        best = have
        return true
    }

    /// What an answer is to a request for the rest after `have` bytes of the version `tag` (0: for the whole file).
    static func answer(status: Int, range: String?, etag: String, have: Int64, tag: String) -> Answer {
        if status == 200 { return .whole }
        // "bytes 100-199/200"
        guard status == 206, have > 0, !tag.isEmpty, etag == tag, let r = range?.trimmingCharacters(in: .whitespaces).lowercased(),
              r.hasPrefix("bytes ") else { return .wrong }
        let n = r.dropFirst(6).split(whereSeparator: { $0 == "-" || $0 == "/" }).map { Int64($0) }
        guard n.count == 3, let from = n[0], let to = n[1], let total = n[2], from == have, to == total - 1, from <= to else { return .wrong }
        return .rest(total: total)
    }

    /// One request. Throws `busy` when it is worth going on with the next.
    func run(_ req: URLRequest, in session: URLSession, progress: Progress?) async throws -> HTTPURLResponse {
        request = req; response = nil; failure = nil
        self.progress = progress
        if have == 0 { _ = FileManager.default.createFile(atPath: file.path, contents: nil) }
        out = try FileHandle(forWritingTo: file)
        defer { try? out?.close(); out = nil }
        try out?.seek(toOffset: UInt64(have))
        return try await withCheckedThrowingContinuation { c in
            done = c
            let task = session.dataTask(with: req)
            task.delegate = self
            if let progress {
                let previous = progress.cancellationHandler
                progress.cancellationHandler = { [weak task] in task?.cancel(); previous?() }
                if progress.isCancelled { task.cancel() }
            }
            task.resume()
        }
    }

    private func forget() { have = 0; tag = "" }

    private func begin(_ h: HTTPURLResponse) throws {
        if let request { WebDAV.saw(request, h) }
        WebDAV.monitor?(.http(h.statusCode))
        if h.statusCode == 416 { forget(); throw DAVError.busy("the server can't go on with the download") }
        try WebDAV.check(h.statusCode, [200, 206])
        let etag = WebDAV.etag(of: h)
        if WebDAV.isPage(type: h.value(forHTTPHeaderField: "Content-Type"), etag: etag) {
            throw DAVError.busy("a web page came instead of the file")
        }
        switch Self.answer(status: h.statusCode, range: h.value(forHTTPHeaderField: "Content-Range"), etag: etag, have: have, tag: tag) {
        case .rest(let n): total = n
        case .wrong:
            forget()
            throw DAVError.busy("the server sent another part of the file")
        case .whole:
            try out?.truncate(atOffset: 0)
            have = 0
            let coding = (h.value(forHTTPHeaderField: "Content-Encoding") ?? "").trimmingCharacters(in: .whitespaces).lowercased()
            let plain = coding.isEmpty || coding == "identity"
            // A weak ETag ("W/…") does not promise the same bytes.
            let weak = (h.value(forHTTPHeaderField: "ETag") ?? "").trimmingCharacters(in: .whitespaces).hasPrefix("W/")
            tag = plain && !weak ? etag : ""
            total = plain ? h.value(forHTTPHeaderField: "Content-Length").flatMap { Int64($0.trimmingCharacters(in: .whitespaces)) } : nil
            if total == nil, etag == known.etag, !etag.isEmpty { total = known.size }
        }
    }

    private func end(_ error: Error?) throws -> HTTPURLResponse {
        if let failure { throw failure }
        if let error { throw WebDAV.noted(WebDAV.mapAny(error)) }
        guard let response else { throw DAVError.badResponse }
        // (As in isCut: as many bytes as this very version has are whole, whatever length the answer named.)
        let etag = WebDAV.etag(of: response)
        if let total, have != total, etag.isEmpty || etag != known.etag || have != known.size {
            let got = have
            if have > total { forget() }
            throw DAVError.busy("the download ended early, at \(got) bytes")
        }
        return response
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(RedirectGuard.follow(original: task.originalRequest, new: request, status: response.statusCode, isUpload: false))
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping (URLSession.ResponseDisposition) -> Void) {
        do {
            guard let h = response as? HTTPURLResponse else { throw DAVError.badResponse }
            try begin(h)
            self.response = h
            completionHandler(.allow)
        } catch {
            failure = error
            completionHandler(.cancel)
        }
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        guard failure == nil, response != nil, let out else { return }
        do {
            try out.write(contentsOf: data)
        } catch {
            failure = DAVError.local("This Mac could not write the file: \(error.localizedDescription)")
            dataTask.cancel()
            return
        }
        have += Int64(data.count)
        if let progress, abs(have - shown) >= 1 << 20 {
            shown = have
            progress.completedUnitCount = min(progress.totalUnitCount, Int64(Double(progress.totalUnitCount) * Double(have) / Double(max(total ?? known.size, 1))))
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        let c = done
        done = nil
        c?.resume(with: Result { try end(error) })
    }
}

/// The upload folder is not on the server any more (it throws unfinished uploads away after a day).
struct PartsLost: Error {}

/// The parts of a big file that the server has already, from an upload that was broken off.
struct UploadParts: Codable, Equatable {
    var account: String
    var path: String
    var size: Int64
    var chunk: Int64
    var folder: String           // the name of the upload folder on the server
    var at: Double               // when the last part arrived
    var done: Int64 = 0          // so many bytes from the beginning are there
    var sum = ""                 // their SHA-256 (hex)

    /// The server keeps parts for a day after the last one.
    static let live: Double = 20 * 3600

    /// They are parts of an upload like this one. Whether they are parts of this very file, `isStart` tells.
    func fits(account: String, path: String, size: Int64, chunk: Int64, now: Double) -> Bool {
        self.account == account && self.path == path && self.size == size && self.chunk == chunk && chunk > 0
            && done > 0 && done <= size && (done % chunk == 0 || done == size) && now >= at && now - at < Self.live
            && folder.hasPrefix("cloudsync-") && !folder.contains("/")
    }

    /// Reads the first `done` bytes of `fh` (from its beginning) into `sha`. False: the file does not begin with what was
    /// sent. True: `fh` stands right after it, so what follows makes exactly the file as it is now.
    func isStart(of fh: FileHandle, sha: inout SHA256, progress: Progress? = nil) throws -> Bool {
        try fh.seek(toOffset: 0)
        var left = done
        while left > 0 {
            if progress?.isCancelled == true { throw DAVError.cancelled }
            let want = Int(min(left, 4 << 20))
            let piece = try autoreleasepool { try fh.read(upToCount: want) }
            guard let piece, piece.count == want else { return false }
            sha.update(data: piece)
            left -= Int64(want)
        }
        return Self.hex(sha) == sum
    }

    static func hex(_ sha: SHA256) -> String { sha.finalize().map { String(format: "%02x", $0) }.joined() }
}

/// What is known of broken-off uploads: a small file for each, in the app group container.
struct UploadPartsStore {
    var dir = Config.container.appendingPathComponent("UploadParts", isDirectory: true)

    private func file(_ account: String, _ path: String, _ ext: String = ".json") -> URL {
        var sha = SHA256()
        sha.update(data: Data((account + "\n" + path).utf8))
        return dir.appendingPathComponent(UploadParts.hex(sha) + ext)
    }

    /// The right to use the note of one path: held by one upload at a time, of any process. The system gives it back
    /// when the process ends, however it ends.
    final class Claim {
        private var fd: Int32
        fileprivate init(_ fd: Int32) { self.fd = fd }
        func release() { if fd >= 0 { close(fd); fd = -1 } }
        deinit { release() }
    }

    /// nil: another upload has it (or the folder can't be written). That upload then goes without a note.
    func claim(account: String, path: String) -> Claim? {
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return Self.claim(file(account, path, ".lock"))
    }

    private static func claim(_ lock: URL) -> Claim? {
        let fd = open(lock.path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
        guard fd >= 0 else { return nil }
        // The file may have been removed (`prune`) between the two calls: a lock on it would keep nobody out.
        var mine = stat(), there = stat()
        guard flock(fd, LOCK_EX | LOCK_NB) == 0, fstat(fd, &mine) == 0, stat(lock.path, &there) == 0,
              mine.st_ino == there.st_ino else { close(fd); return nil }
        return Claim(fd)
    }

    func load(account: String, path: String) -> UploadParts? {
        (try? Data(contentsOf: file(account, path))).flatMap { try? JSONDecoder().decode(UploadParts.self, from: $0) }
    }

    func save(_ p: UploadParts) {
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try? JSONEncoder().encode(p).write(to: file(p.account, p.path), options: .atomic)
    }

    func remove(account: String, path: String) { try? FileManager.default.removeItem(at: file(account, path)) }

    /// Forgets uploads whose parts the server has thrown away by now.
    func prune(now: Double) {
        for u in (try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)) ?? [] {
            let made = (try? FileManager.default.attributesOfItem(atPath: u.path))?[.modificationDate] as? Date
            guard let made, now - made.timeIntervalSince1970 > 2 * UploadParts.live else { continue }
            if u.pathExtension == "lock" {
                guard let c = Self.claim(u) else { continue }           // in use
                try? FileManager.default.removeItem(at: u)
                c.release()
            } else {
                try? FileManager.default.removeItem(at: u)
            }
        }
    }
}

/// Streaming PROPFIND (multistatus) parser.
final class PropfindParser: NSObject, XMLParserDelegate {
    private var entries: [DAVEntry] = []
    private var href: String?
    private var props: [String: String] = [:]
    private var isCollection = false
    private var psProps: [String: String] = [:]
    private var psCollection = false
    private var psStatus = ""
    private var text = ""

    /// The date formats a server may use for getlastmodified (RFC 9110: IMF-fixdate is the one Nextcloud sends; the
    /// obsolete RFC 850 and asctime forms and ISO 8601 are read too, a one-digit day too).
    private static let dateFormats = [
        "EEE, dd MMM yyyy HH:mm:ss zzz", "EEE, d MMM yyyy HH:mm:ss zzz", "EEE, dd MMM yyyy HH:mm:ss Z",
        "EEEE, dd-MMM-yy HH:mm:ss zzz", "EEE MMM d HH:mm:ss yyyy",
    ]
    private static let httpDates: [DateFormatter] = dateFormats.map {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.timeZone = TimeZone(secondsFromGMT: 0)
        f.dateFormat = $0
        return f
    }
    private static let isoDate = ISO8601DateFormatter()
    private static let isoDateFraction: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return f
    }()

    /// Seconds since 1970 of an HTTP or ISO 8601 date; nil if it reads as none.
    static func parseDate(_ s: String) -> Double? {
        let t = s.trimmingCharacters(in: .whitespacesAndNewlines)
        for f in httpDates { if let d = f.date(from: t) { return d.timeIntervalSince1970 } }
        if let d = isoDate.date(from: t) ?? isoDateFraction.date(from: t) { return d.timeIntervalSince1970 }
        return nil
    }

    /// The same server path, whatever the spelling: slashes at the ends and in a row, and Unicode form (macOS writes
    /// names decomposed, a server may answer composed).
    static func samePath(_ a: String, _ b: String) -> Bool {
        func norm(_ p: String) -> String {
            p.split(separator: "/").joined(separator: "/").precomposedStringWithCanonicalMapping
        }
        return norm(a) == norm(b)
    }

    private var prefix = ""
    private var keepUnclear = false

    /// `prefix`: the account's WebDAV path (decoded), taken off every path. `keepUnclear`: an item the server names
    /// without a file ID (it can't read it right now) is in the answer too, with an empty one; else it is left out. For
    /// the look into a folder that is to be deleted.
    static func parse(_ data: Data, prefix: String = Config.davFilesPathPrefix, keepUnclear: Bool = false) throws -> [DAVEntry] {
        let p = PropfindParser()
        p.prefix = prefix
        p.keepUnclear = keepUnclear
        let x = XMLParser(data: data)
        x.shouldProcessNamespaces = true
        x.delegate = p
        guard x.parse() else { throw DAVError.badResponse }
        return p.entries
    }

    func parser(_ parser: XMLParser, didStartElement elementName: String, namespaceURI: String?,
                qualifiedName qName: String?, attributes attributeDict: [String: String] = [:]) {
        text = ""
        switch elementName {
        case "response": href = nil; props = [:]; isCollection = false
        case "propstat": psProps = [:]; psCollection = false; psStatus = ""
        case "collection": psCollection = true
        default: break
        }
    }

    func parser(_ parser: XMLParser, foundCharacters string: String) { text += string }

    func parser(_ parser: XMLParser, didEndElement elementName: String, namespaceURI: String?, qualifiedName qName: String?) {
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        switch elementName {
        case "href": href = t
        case "status": psStatus = t
        case "getetag", "getlastmodified", "getcontentlength", "fileid", "permissions", "size":
            if !t.isEmpty { psProps[elementName] = t }
        case "propstat":
            if psStatus.isEmpty || psStatus.contains(" 200") {
                props.merge(psProps) { $1 }
                if psCollection { isCollection = true }
            }
        case "response":
            if let href, let fileID = props["fileid"] ?? (keepUnclear ? "" : nil) { entries.append(makeEntry(href, fileID)) }
        default: break
        }
        text = ""
    }

    /// Drops the account's WebDAV prefix, only as whole path segments ("/files/bob" is not the start of "/files/bobby/x").
    static func stripPrefix(_ path: String, _ prefix: String) -> String {
        guard path.hasPrefix(prefix) else { return path }
        let rest = path.dropFirst(prefix.count)
        return rest.isEmpty || rest.hasPrefix("/") ? String(rest) : path
    }

    private func makeEntry(_ href: String, _ fileID: String) -> DAVEntry {
        var path: String
        if href.hasPrefix("http"), let u = URL(string: href) { path = u.path } else { path = href.removingPercentEncoding ?? href }
        path = Self.stripPrefix(path, prefix)
        while path.hasSuffix("/") { path.removeLast() }
        let mtime = props["getlastmodified"].flatMap { Self.parseDate($0) } ?? 0
        // A folder has no getcontentlength; its oc:size can be -1 (not computed yet). A size is never negative.
        let size = max(0, isCollection ? Int64(props["size"] ?? "0") ?? 0 : Int64(props["getcontentlength"] ?? props["size"] ?? "0") ?? 0)
        return DAVEntry(path: path, fileID: fileID, etag: WebDAV.normalizeETag(props["getetag"]),
                        isDirectory: isCollection, size: size, mtime: mtime, permissions: props["permissions"] ?? "")
    }
}

/// A value behind a lock, for state shared by every request of the process.
final class Guarded<T>: @unchecked Sendable {
    private var value: T
    private let lock = NSLock()
    init(_ v: T) { value = v }
    func withLock<R>(_ f: (inout T) -> R) -> R { lock.lock(); defer { lock.unlock() }; return f(&value) }
}

/// After the server refused a login (401) the same login is not sent again for a while: 15, 30, 60, 120, then 300 s.
/// Every failed Basic login counts for Nextcloud's brute-force protection, which slows down every login from this
/// address (the browser too). Without this, a changed or revoked app password meant a refused request for every file, every
/// poll and a Live Doc check every second. A different login (the password was typed again) is let through at once,
/// and so is the same one after any answer that is not 401.
struct AuthBackoff {
    private var header: String?
    private var until = 0.0
    private var strikes = 0
    static let steps: [Double] = [15, 30, 60, 120, 300]

    func blocked(_ auth: String, now: Double) -> Bool { auth == header && now < until }

    /// Requests that were on their way when the first 401 came belong to the same round: one step per window.
    mutating func rejected(_ auth: String, now: Double) {
        if auth != header { header = auth; strikes = 0; until = 0 }
        guard now >= until else { return }
        until = now + Self.steps[min(strikes, Self.steps.count - 1)]
        strikes += 1
    }

    mutating func accepted(_ auth: String) {
        if auth == header { header = nil; until = 0; strikes = 0 }
    }
}

/// Redirects: credentials go to the server they were meant for, over https, and nowhere else. A redirect to another
/// host or to http is not followed (the 3xx answer comes back as an error).
final class RedirectGuard: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(Self.follow(original: task.originalRequest, new: request, status: response.statusCode,
                                      isUpload: task is URLSessionUploadTask))
    }

    /// Same https server (host and port) as `from`.
    static func sameServer(_ from: URL?, _ to: URL?) -> Bool {
        guard let from, let to, to.scheme?.lowercased() == "https", to.host?.lowercased() == from.host?.lowercased() else { return false }
        return (to.port ?? 443) == (from.port ?? 443)
    }

    /// A WebDAV address leads to another WebDAV address, never to a page of the same server (its sign-in page: with 200
    /// it was taken for the content of the file).
    static func samePart(_ from: URL?, _ to: URL?) -> Bool {
        guard let from, let to else { return false }
        return !from.path.hasPrefix("/remote.php/") || to.path.hasPrefix("/remote.php/")
    }

    static func follow(original: URLRequest?, new: URLRequest, status: Int, isUpload: Bool) -> URLRequest? {
        guard sameServer(original?.url, new.url), samePart(original?.url, new.url), let to = new.url else { return nil }
        let method = (original?.httpMethod ?? "GET").uppercased()
        if method == "GET" || method == "HEAD" {
            // The system may leave the login out of the new request; the 401 for that would read as "password refused".
            var r = new
            if let auth = original?.value(forHTTPHeaderField: "Authorization") { r.setValue(auth, forHTTPHeaderField: "Authorization") }
            return r
        }
        // 301/302/307/308 keep the method; anything else would turn a MOVE/DELETE into a GET. Only requests without a
        // body are sent on here: whether the system keeps a body across a redirect is not certain (PROPFIND is sent
        // again by `propfind` itself).
        guard [301, 302, 307, 308].contains(status), !isUpload, ["MKCOL", "DELETE", "MOVE"].contains(method),
              var r = original else { return nil }
        r.url = to
        return r
    }
}
