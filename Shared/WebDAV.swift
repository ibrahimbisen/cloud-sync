import Foundation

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

    var isUnreachable: Bool {
        switch self { case .unreachable, .busy: return true; default: return false }
    }

    /// Worth asking again later as it is: the server busy or gone, the password, a cancel. Anything else (403, 423, a
    /// bad answer) comes back the same way next time.
    var isTransient: Bool {
        switch self { case .unreachable, .busy, .unauthorized, .cancelled: return true; default: return false }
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
    private let sessionLock = NSLock()

    var session: URLSession { sessionLock.withLock { _session } }

    init() { _session = Self.makeSession(proxyPort: nil) }

    private static func makeSession(proxyPort: Int?) -> URLSession {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 15
        c.timeoutIntervalForResource = 7 * 24 * 3600
        c.httpMaximumConnectionsPerHost = maxConnections
        c.urlCache = nil
        c.requestCachePolicy = .reloadIgnoringLocalCacheData
        c.httpCookieAcceptPolicy = .never
        c.httpShouldSetCookies = false
        c.waitsForConnectivity = false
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
            _session.finishTasksAndInvalidate()
            _session = Self.makeSession(proxyPort: port)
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
        guard let pw = password ?? Keychain.password() else { throw DAVError.unauthorized }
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
        // 408 and 520-524: a proxy in front of the server (Cloudflare and the like) saying the server did not answer in time.
        case 429, 502, 503, 504, 408, 520, 521, 522, 523, 524: throw DAVError.busy("HTTP \(status)")
        default: throw DAVError.http(status)
        }
    }

    /// An HTML page answered with 200 where Nextcloud answers 201/204 (a login page of a proxy, a captive portal): the
    /// request did not reach the server, whatever the status says.
    static func rejectPage(_ h: HTTPURLResponse) throws {
        if h.statusCode == 200, (h.value(forHTTPHeaderField: "Content-Type") ?? "").lowercased().contains("text/html") {
            throw DAVError.badResponse
        }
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
    func propfind(_ path: String, depth: Int, password: String? = nil, timeout: TimeInterval? = nil) async throws -> [DAVEntry] {
        let req = try makeRequest("PROPFIND", url(path),
                                  headers: ["Depth": depth < 0 ? "infinity" : String(depth), "Content-Type": "application/xml; charset=utf-8"],
                                  body: Self.propfindBody, password: password, timeout: timeout ?? (depth < 0 ? 300 : nil))
        var (d, h) = try await send(req)
        // A collection asked without its trailing slash may be answered with a redirect to the one with it. Followed
        // once, on the same server only (RedirectGuard does not follow a request with a body itself).
        if [301, 302, 307, 308].contains(h.statusCode),
           let loc = h.value(forHTTPHeaderField: "Location"), let to = URL(string: loc, relativeTo: req.url)?.absoluteURL,
           RedirectGuard.sameServer(req.url, to) {
            var again = req
            again.url = to
            (d, h) = try await send(again)
        }
        try Self.check(h.statusCode, [207])
        let entries = try PropfindParser.parse(d)
        // The answer must contain the asked folder itself. A 207 without it (an empty multistatus from a proxy or a server
        // in maintenance, the folder's own entry cut) would read as "this folder is empty" and the caller would mark
        // everything in it as deleted.
        guard entries.contains(where: { PropfindParser.samePath($0.path, path) }) else { throw DAVError.badResponse }
        return entries
    }

    func stat(_ path: String) async throws -> DAVEntry {
        guard let e = try await propfind(path, depth: 0).first else { throw DAVError.badResponse }
        return e
    }

    // MARK: - Content

    /// Streams a file from the server to `dest`. Holds a TransferGate slot; a GET is safe to repeat, so an
    /// overloaded server (busy) is retried up to 3 times with growing pauses.
    func download(_ path: String, to dest: URL, progress: Progress?) async throws -> HTTPURLResponse {
        try await withRetry(progress: progress, safe: { _ in true }) {
            try await TransferGate.shared.run(big: false, progress: progress) {
                try await self.downloadOnce(path, to: dest, progress: progress)
            }
        }
    }

    /// Runs `op` again after 2, 4, 8 s while it fails with "server busy" and `safe` says a retry can't do harm. A
    /// `Retry-After` of the server makes the pause longer; one over 2 minutes is not waited for here (the error goes on).
    private func withRetry<T>(progress: Progress?, safe: (DAVError) -> Bool, _ op: () async throws -> T) async throws -> T {
        var pause: Double = 2
        for attempt in 0... {
            do { return try await op() } catch let e as DAVError {
                guard case .busy = e, safe(e), attempt < 3, progress?.isCancelled != true else { throw e }
                let asked = Self.askedPause.withLock { $0 } - Self.clock()
                if asked > 120 { throw e }
                try? await Task.sleep(nanoseconds: UInt64(max(pause, asked) * 1_000_000_000))
                pause *= 2
                if progress?.isCancelled == true { throw DAVError.cancelled }
            }
        }
        throw DAVError.badResponse
    }

    private func downloadOnce(_ path: String, to dest: URL, progress: Progress?) async throws -> HTTPURLResponse {
        let req = try makeRequest("GET", url(path))
        return try await withCheckedThrowingContinuation { (cont: CheckedContinuation<HTTPURLResponse, Error>) in
            let task = session.downloadTask(with: req) { tmp, resp, err in
                if let err { cont.resume(throwing: Self.noted(Self.mapAny(err))); return }
                guard let h = resp as? HTTPURLResponse else { cont.resume(throwing: DAVError.badResponse); return }
                Self.monitor?(.http(h.statusCode))
                do {
                    Self.saw(req, h)
                    try Self.check(h.statusCode, [200])
                    guard let tmp else { throw DAVError.badResponse }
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
        if size >= Self.chunkThreshold {
            return try await uploadChunked(file: file, to: path, size: size, mtime: mtime, ifMatch: ifMatch,
                                           createOnly: createOnly, progress: progress, password: password)
        }
        var headers = ["Content-Type": "application/octet-stream", "OC-Total-Length": String(size)]
        if let mtime { headers["X-OC-Mtime"] = String(Int64(mtime.timeIntervalSince1970)) }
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

    /// Nextcloud chunked upload v2: MKCOL upload dir, PUT chunks, MOVE .file to the target.
    private func uploadChunked(file: URL, to path: String, size: Int64, mtime: Date?, ifMatch: String?,
                               createOnly: Bool, progress: Progress?, password: String?) async throws -> Sent {
        if let ifMatch, !ifMatch.isEmpty {
            let cur: DAVEntry
            do { cur = try await stat(path) } catch DAVError.notFound { throw DAVError.preconditionFailed }
            if cur.etag != ifMatch { throw DAVError.preconditionFailed }
        }
        if createOnly {
            do { _ = try await stat(path); throw DAVError.preconditionFailed } catch DAVError.notFound {}
        }
        let dest = url(path).absoluteString
        let dir = URL(string: Config.davUploads + "/cloudsync-" + UUID().uuidString)!
        let (_, h0) = try await send(makeRequest("MKCOL", dir, headers: ["Destination": dest], password: password))
        try Self.check(h0.statusCode, [201])
        do {
            let fh = try FileHandle(forReadingFrom: file)
            defer { try? fh.close() }
            let before = try? FileManager.default.attributesOfItem(atPath: file.path)
            var offset: Int64 = 0
            var index = 1
            while offset < size {
                if progress?.isCancelled == true { throw DAVError.cancelled }
                let want = Int(min(Int64(Self.chunkSize), size - offset))
                // The pool frees FileHandle's own copy of the 16 MB piece now, not when this thread's pool drains.
                guard let chunk = try autoreleasepool(invoking: { try fh.read(upToCount: want) }), !chunk.isEmpty else { throw DAVError.badResponse }
                let req = try makeRequest("PUT", dir.appendingPathComponent(String(format: "%05d", index)),
                                          headers: ["Destination": dest, "OC-Total-Length": String(size),
                                                    "Content-Type": "application/octet-stream"],
                                          password: password)
                // A chunk is its own file in the upload folder: sending it again replaces it, so a busy server (timeout,
                // dropped connection, 429/5xx) costs this chunk only, not the whole file from the start.
                var tries = 0
                while true {
                    do {
                        let h = try await uploadTask(req, file: nil, data: chunk, progress: progress, units: Int64(chunk.count))
                        try Self.check(h.statusCode, [201, 204])
                        break
                    } catch DAVError.busy where tries < 3 && progress?.isCancelled != true {
                        tries += 1
                        try? await Task.sleep(nanoseconds: UInt64(2 << tries) * 500_000_000)    // 2, 4, 8 s
                    }
                }
                offset += Int64(chunk.count)
                index += 1
            }
            // A file that grew or was written to while its chunks went up is a mix of two versions (or cut at the
            // old size): not joined. (The Uploader sends the user's own files; the extension gets a private copy.)
            let after = try? FileManager.default.attributesOfItem(atPath: file.path)
            if (after?[.size] as? NSNumber)?.int64Value != size
                || (before?[.modificationDate] as? Date) != (after?[.modificationDate] as? Date) {
                throw DAVError.http(409)
            }
            var headers = ["Destination": dest, "OC-Total-Length": String(size), "Overwrite": createOnly ? "F" : "T"]
            // The stat above was minutes ago for a big file: the MOVE itself carries the precondition, so a server
            // change in between is a 412 (conflict copy), not overwritten. If-Match would apply to the chunk folder;
            // the WebDAV If header names the target (as Nextcloud's desktop client does).
            if let ifMatch, !ifMatch.isEmpty { headers["If"] = Self.ifHeader(destination: url(path), etag: ifMatch) }
            if let mtime { headers["X-OC-Mtime"] = String(Int64(mtime.timeIntervalSince1970)) }
            // The server joins the chunks before it answers: minutes for a file of several GB. With the normal
            // 15 s timeout every file over ~2.5 GB failed (2026-11-05) and the DELETE below threw the chunks away.
            let (_, h) = try await send(makeRequest("MOVE", dir.appendingPathComponent(".file"), headers: headers,
                                                    password: password, timeout: 3600))
            try Self.check(h.statusCode, [201, 204])
            return Self.sent(h)
        } catch {
            if let r = try? makeRequest("DELETE", dir, password: password) { _ = try? await send(r) }
            throw error
        }
    }

    /// WebDAV `If` header (RFC 4918 10.4) with a tagged list: the resource at `destination` must have `etag`.
    /// `<path> (["etag"])`, the path percent-encoded as in the request URL.
    static func ifHeader(destination: URL, etag: String) -> String {
        let path = URLComponents(url: destination, resolvingAgainstBaseURL: false)?.percentEncodedPath ?? destination.path
        return "<\(path)> ([\"\(etag)\"])"
    }

    // MARK: - Namespace

    func mkcol(_ path: String, password: String? = nil) async throws {
        let (_, h) = try await send(makeRequest("MKCOL", url(path), password: password))
        try Self.check(h.statusCode, [201])
    }

    func move(_ from: String, to: String) async throws {
        let (_, h) = try await send(makeRequest("MOVE", url(from),
                                                headers: ["Destination": url(to).absoluteString, "Overwrite": "F"],
                                                timeout: 120))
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

    /// `prefix`: the account's WebDAV path (decoded), taken off every path.
    static func parse(_ data: Data, prefix: String = Config.davFilesPathPrefix) throws -> [DAVEntry] {
        let p = PropfindParser()
        p.prefix = prefix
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
            if let href, let fileID = props["fileid"] { entries.append(makeEntry(href, fileID)) }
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

    static func follow(original: URLRequest?, new: URLRequest, status: Int, isUpload: Bool) -> URLRequest? {
        guard sameServer(original?.url, new.url), let to = new.url else { return nil }
        let method = (original?.httpMethod ?? "GET").uppercased()
        if method == "GET" || method == "HEAD" { return new }
        // 301/302/307/308 keep the method; anything else would turn a MOVE/DELETE into a GET. Only requests without a
        // body are sent on here: whether the system keeps a body across a redirect is not certain (PROPFIND is sent
        // again by `propfind` itself).
        guard [301, 302, 307, 308].contains(status), !isUpload, ["MKCOL", "DELETE", "MOVE"].contains(method),
              var r = original else { return nil }
        r.url = to
        return r
    }
}
