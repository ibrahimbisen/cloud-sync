import Foundation

/// Asks GitHub for the newest release and downloads files of it: public requests, without a login. What the answers
/// mean is in UpdateCore.swift (GitHubRelease, ReleaseCheck). The same is in windows/src/github.rs and linux/src/github.rs.
///
/// This has its own URLSession: no password, token or cookie is sent, and nothing of the Nextcloud account comes here.
/// GitHub sends a download on to another host (release-assets.githubusercontent.com today, others before); that is
/// followed here, to https only. WebDAV.swift keeps its own rule (RedirectGuard: the same server only), for the
/// requests that carry the login. A file is used only when the signed manifest lists its SHA-256.
final class ReleaseSource: @unchecked Sendable {
    static let shared = ReleaseSource()

    private let config: URLSessionConfiguration
    private let lock = NSLock()
    private var check = ReleaseCheck()

    /// `protocolClasses`: a stand-in for GitHub (tests only).
    init(protocolClasses: [AnyClass]? = nil) {
        config = .ephemeral
        config.timeoutIntervalForRequest = 30          // no data for so long
        config.timeoutIntervalForResource = 30 * 60    // a check must end before the next one
        config.urlCache = nil
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.httpCookieAcceptPolicy = .never
        config.httpShouldSetCookies = false
        config.httpCookieStorage = nil
        config.urlCredentialStorage = nil
        if let protocolClasses { config.protocolClasses = protocolClasses }
    }

    /// The newest finished release. `manual`: the user asked, so an answer from before is not used.
    func latest(manual: Bool, now: Double = Date().timeIntervalSince1970) async throws -> GitHubRelease {
        if let r = try lock.withLock({ try check.known(now: now, manual: manual) }) { return r }
        var req = URLRequest(url: GitHubRelease.latestURL)
        req.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        req.setValue("2022-11-28", forHTTPHeaderField: "X-GitHub-Api-Version")
        if let e = lock.withLock({ check.etag }) { req.setValue(e, forHTTPHeaderField: "If-None-Match") }
        var body = Data()
        let h: HTTPURLResponse
        do { (h, _) = try await Fetch.run(req, config, limit: 2_000_000) { body.append($0) } } catch is Fetch.Broken {
            throw ReleaseProblem.offline("the answer was cut off")
        }
        return try lock.withLock {
            try check.answer(status: h.statusCode, header: { h.value(forHTTPHeaderField: $0) }, body: body, now: now)
        }
    }

    /// Downloads a file of `release`. `size`: what it must have; a longer one is not read to the end.
    func download(_ name: String, of release: GitHubRelease, size: Int64, sink: @escaping (Data) throws -> Void) async throws {
        var req = URLRequest(url: release.downloadURL(name))
        req.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
        let h: HTTPURLResponse, got: Int64
        do { (h, got) = try await Fetch.run(req, config, limit: size, sink: sink) } catch let e as Fetch.Broken {
            throw ReleaseProblem.cut(name: name, got: e.got, want: size)
        }
        switch h.statusCode {
        case 200: break
        // Listed a moment ago: the release is being changed.
        case 404: throw ReleaseProblem.incomplete(version: release.versionText, missing: name)
        default: throw ReleaseProblem.http(h.statusCode)
        }
        guard got == size else { throw ReleaseProblem.cut(name: name, got: got, want: size) }
    }

    /// Where a redirect may go: https, any host (see above). Nothing that could be a login goes along.
    static func follow(_ new: URLRequest) -> URLRequest? {
        guard new.url?.scheme?.lowercased() == "https", new.url?.host?.isEmpty == false, new.url?.user == nil else { return nil }
        var r = new
        r.setValue(nil, forHTTPHeaderField: "Authorization")
        r.setValue(nil, forHTTPHeaderField: "Cookie")
        return r
    }

    /// One GET. The body of a 200 goes to `sink` piece by piece, never more than `limit` bytes.
    private final class Fetch: NSObject, URLSessionDataDelegate {
        struct Broken: Error { let got: Int64 }       // the connection broke while the body came
        struct TooLong: Error, CustomStringConvertible { let description: String }

        private let limit: Int64, sink: (Data) throws -> Void
        private var done: CheckedContinuation<(HTTPURLResponse, Int64), Error>?
        private var response: HTTPURLResponse?, failure: Error?, got: Int64 = 0

        private init(limit: Int64, sink: @escaping (Data) throws -> Void) { self.limit = limit; self.sink = sink }

        static func run(_ req: URLRequest, _ config: URLSessionConfiguration, limit: Int64,
                        sink: @escaping (Data) throws -> Void) async throws -> (HTTPURLResponse, Int64) {
            let f = Fetch(limit: limit, sink: sink)
            let session = URLSession(configuration: config, delegate: f, delegateQueue: nil)
            defer { session.finishTasksAndInvalidate() }
            return try await withCheckedThrowingContinuation { c in
                f.done = c
                session.dataTask(with: req).resume()
            }
        }

        func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                        newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
            completionHandler(ReleaseSource.follow(request))
        }

        func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                        completionHandler: @escaping (URLSession.ResponseDisposition) -> Void) {
            self.response = response as? HTTPURLResponse
            completionHandler(.allow)
        }

        func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
            guard failure == nil, response?.statusCode == 200 else { return }
            got += Int64(data.count)
            do {
                guard got <= limit else { throw TooLong(description: "the file is longer than the \(limit) bytes it should have") }
                try sink(data)
            } catch {
                failure = error
                dataTask.cancel()
            }
        }

        func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
            if let failure { done?.resume(throwing: failure) }
            else if error != nil, response?.statusCode == 200 { done?.resume(throwing: Broken(got: got)) }
            else if let error { done?.resume(throwing: ReleaseProblem.offline(error.localizedDescription)) }
            else if let response { done?.resume(returning: (response, got)) }
            else { done?.resume(throwing: ReleaseProblem.offline("no answer")) }
            done = nil
        }
    }
}
