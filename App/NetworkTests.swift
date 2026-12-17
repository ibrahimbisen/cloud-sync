import Foundation

/// Tests of the pure parts of the network layer (Shared/WebDAV.swift): PROPFIND answers, paths, ETags, error mapping,
/// redirects, the pause after a refused login. No server, no Keychain, no defaults: run by tools/meter-tests.
enum NetworkTests {
    static func run() -> Int32 {
        var bad: Int32 = 0
        func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
        let prefix = "/remote.php/dav/files/ann@x.org"

        func parse(_ body: String, ns: String = "xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\"") -> [DAVEntry]? {
            let xml = "<?xml version=\"1.0\"?><d:multistatus \(ns)>\(body)</d:multistatus>"
            return try? PropfindParser.parse(Data(xml.utf8), prefix: prefix)
        }
        func file(_ href: String, id: String = "42", size: String = "<d:getcontentlength>12</d:getcontentlength>",
                  date: String = "Tue, 05 Jan 2021 10:00:00 GMT", etag: String = "&quot;abc&quot;") -> String {
            "<d:response><d:href>\(href)</d:href><d:propstat><d:prop><d:getlastmodified>\(date)</d:getlastmodified>"
            + "<d:getetag>\(etag)</d:getetag>\(size)<d:resourcetype/><oc:fileid>\(id)</oc:fileid>"
            + "<oc:permissions>RGDNVW</oc:permissions></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        }
        func dir(_ href: String, id: String, size: String = "<oc:size>100</oc:size>") -> String {
            "<d:response><d:href>\(href)</d:href><d:propstat><d:prop><d:getlastmodified>Tue, 05 Jan 2021 10:00:00 GMT</d:getlastmodified>"
            + "<d:getetag>&quot;dd&quot;</d:getetag><d:resourcetype><d:collection/></d:resourcetype><oc:fileid>\(id)</oc:fileid>"
            + "<oc:permissions>RGDNVCK</oc:permissions>\(size)</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>"
            + "<d:propstat><d:prop><d:getcontentlength/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>"
        }

        // 1. PROPFIND parsing
        let e1 = parse(dir("\(prefix)/Docs/", id: "7") + file("\(prefix)/Docs/a%20b%23%25%2B%3F%C3%A9.txt"))
        ok(e1?.count == 2, "parse: folder and file")
        ok(e1?[0].path == "/Docs" && e1?[0].isDirectory == true && e1?[0].size == 100, "parse: folder, no trailing slash, oc:size")
        ok(e1?[1].path == "/Docs/a b#%+?é.txt", "parse: path decoded (space # % + ? é)")
        ok(e1?[1].etag == "abc" && e1?[1].fileID == "42" && e1?[1].size == 12 && e1?[1].permissions == "RGDNVW", "parse: file props, ETag without quotes")
        ok(e1?[1].mtime == 1609840800, "parse: getlastmodified")
        ok(parse(dir("\(prefix)/", id: "1"))?.first?.path == "", "parse: the account root is the empty path")
        ok(parse(dir("https://cloud.example.org\(prefix)/A%20B/", id: "3"))?.first?.path == "/A B", "parse: absolute href")
        ok(parse(dir("\(prefix.replacingOccurrences(of: "@", with: "%40"))/x", id: "3"))?.first?.path == "/x", "parse: user id with @ encoded in the href")
        ok(parse(file("/remote.php/dav/files/ann@x.orgy/z"))?.first?.path == "/remote.php/dav/files/ann@x.orgy/z",
           "parse: another account's prefix is not cut")
        ok(parse(dir("\(prefix)/x", id: "9", size: "<oc:size>-1</oc:size>"))?.first?.size == 0, "parse: oc:size -1 is 0")
        ok(parse(dir("\(prefix)/x", id: "9", size: ""))?.first?.size == 0, "parse: folder without any size")
        ok(parse(file("\(prefix)/f", size: "<oc:size>77</oc:size>"))?.first?.size == 77, "parse: file without getcontentlength uses oc:size")
        ok(parse(file("\(prefix)/f", size: ""))?.first?.size == 0, "parse: file without any size")
        // default namespace instead of prefixes, other prefix letters
        let alt = "<multistatus xmlns=\"DAV:\" xmlns:x=\"http://owncloud.org/ns\"><response><href>\(prefix)/q</href><propstat><prop>"
            + "<getetag>W/\"w1\"</getetag><x:fileid>5</x:fileid><resourcetype/></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>"
        let ea = try? PropfindParser.parse(Data(alt.utf8), prefix: prefix)
        ok(ea?.first?.etag == "w1" && ea?.first?.fileID == "5" && ea?.first?.path == "/q", "parse: default namespace, weak ETag")
        // an item the server refuses (per-response 403/404) has no entry; the others stay
        let refused = "<d:response><d:href>\(prefix)/secret</d:href><d:status>HTTP/1.1 403 Forbidden</d:status></d:response>"
        let gone = "<d:response><d:href>\(prefix)/g</d:href><d:propstat><d:prop><oc:fileid/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>"
        ok(parse(refused + gone + file("\(prefix)/ok"))?.map(\.path) == ["/ok"], "parse: items answered 403/404 are skipped, the rest kept")
        ok(parse("")?.isEmpty == true, "parse: empty multistatus is no entries")
        ok((try? PropfindParser.parse(Data("<html><body>maintenance</body>".utf8), prefix: prefix)) == nil, "parse: broken HTML throws")
        ok((try? PropfindParser.parse(Data("<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/a".utf8), prefix: prefix)) == nil, "parse: a cut answer throws")
        ok(parse("<d:response><d:href>\(prefix)/e</d:href><d:propstat><d:prop><oc:fileid>8</oc:fileid></d:prop></d:propstat></d:response>")?.first?.fileID == "8",
           "parse: propstat without status counts as 200")
        // many entries
        var big = ""
        for i in 0..<5000 { big += file("\(prefix)/d/f\(i).txt", id: String(1000 + i)) }
        ok(parse(big)?.count == 5000, "parse: 5000 entries")

        // 2. dates
        ok(PropfindParser.parseDate("Tue, 05 Jan 2021 10:00:00 GMT") == 1609840800, "date: IMF-fixdate")
        ok(PropfindParser.parseDate("Tue, 5 Jan 2021 10:00:00 GMT") == 1609840800, "date: one-digit day")
        ok(PropfindParser.parseDate("Tue, 05 Jan 2021 11:00:00 +0100") == 1609840800, "date: numeric zone")
        ok(PropfindParser.parseDate("Tuesday, 05-Jan-21 10:00:00 GMT") == 1609840800, "date: RFC 850")
        ok(PropfindParser.parseDate("Tue Jan  5 10:00:00 2021") == 1609840800, "date: asctime")
        ok(PropfindParser.parseDate("2021-01-05T10:00:00Z") == 1609840800, "date: ISO 8601")
        ok(PropfindParser.parseDate("2021-01-05T10:00:00.250Z") != nil, "date: ISO 8601 with fraction")
        ok(PropfindParser.parseDate("yesterday") == nil && PropfindParser.parseDate("") == nil, "date: nonsense is nil")

        // 3. the asked folder must be in the answer
        ok(PropfindParser.samePath("/a/b/", "a/b") && PropfindParser.samePath("", "/") && PropfindParser.samePath("//a//b", "/a/b"),
           "samePath: slashes do not matter")
        ok(PropfindParser.samePath("/Caf\u{65}\u{301}", "/Caf\u{E9}"), "samePath: decomposed = composed")
        ok(!PropfindParser.samePath("/a/b", "/a/B") && !PropfindParser.samePath("/a", "/a/b"), "samePath: case and depth matter")

        // 4. URLs
        ok(WebDAV.encode("/a b/#?%+é&=;,@:!'()*[]$/x.txt") == "/a%20b/%23%3F%25%2B%C3%A9%26%3D%3B%2C%40%3A%21%27%28%29%2A%5B%5D%24/x.txt",
           "encode: every character but A-Za-z0-9-._~ is escaped")
        ok(WebDAV.encode("") == "/" && WebDAV.encode("/") == "/" && WebDAV.encode("a//b/") == "/a/b", "encode: root, doubled and trailing slashes")
        ok(WebDAV.encode("/Caf\u{65}\u{301}") == "/Cafe%CC%81", "encode: decomposed é stays as the Mac wrote it")
        ok(URL(string: "https://h" + WebDAV.encode("/日本語/😀 x")) != nil, "encode: CJK and emoji make a valid URL")
        let d = WebDAV.ifHeader(destination: URL(string: "https://h/remote.php/dav/files/u/a%20b.txt")!, etag: "e1")
        ok(d == "</remote.php/dav/files/u/a%20b.txt> ([\"e1\"])", "If header: encoded path, quoted ETag")

        // 5. ETags and ids
        ok(WebDAV.normalizeETag("\"abc\"") == "abc" && WebDAV.normalizeETag("W/\"abc\"") == "abc" && WebDAV.normalizeETag(" abc ") == "abc",
           "etag: quotes, weak mark, blanks")
        ok(WebDAV.normalizeETag("\"abc-gzip\"") == "abc" && WebDAV.normalizeETag("\"abc-br\"") == "abc", "etag: -gzip / -br suffix of a compressed answer")
        ok(WebDAV.normalizeETag(nil) == "" && WebDAV.normalizeETag("\"\"") == "" && WebDAV.normalizeETag("-gzip") == "-gzip", "etag: nothing stays nothing")
        ok(WebDAV.fileID(header: "00531962ocab12cd34ef") == "531962" && WebDAV.fileID(header: "123") == "" && WebDAV.fileID(header: nil) == "",
           "file id: OC-FileId header")

        // 6. statuses and transport errors
        func busy(_ e: Error) -> Bool { if case DAVError.busy = e { return true }; return false }
        func status(_ c: Int) -> Error? { do { try WebDAV.check(c, [200]); return nil } catch { return error } }
        ok(status(200) == nil && status(401) is DAVError && busy(status(429)!) && busy(status(503)!) && busy(status(504)!), "check: 401, 429, 503, 504")
        ok(busy(status(408)!) && busy(status(522)!) && busy(status(524)!), "check: 408 and proxy time-outs are busy")
        if case DAVError.http(500)? = status(500) as? DAVError { ok(true, "check: 500 stays a plain error") } else { ok(false, "check: 500 stays a plain error") }
        if case DAVError.locked? = status(423) as? DAVError, case DAVError.insufficientStorage? = status(507) as? DAVError { ok(true, "check: 423 locked, 507 quota") } else { ok(false, "check: 423 locked, 507 quota") }
        ok(DAVError.http(301).description.contains("redirected"), "redirect answer is described")
        func mapped(_ c: URLError.Code) -> DAVError { WebDAV.map(URLError(c)) }
        ok(busy(mapped(.timedOut)) && busy(mapped(.networkConnectionLost)) && busy(mapped(.badServerResponse)) && busy(mapped(.cannotParseResponse)),
           "map: time-out, dropped connection, unusable answer are busy")
        if case DAVError.unreachable = mapped(.cannotConnectToHost), case DAVError.unreachable = mapped(.notConnectedToInternet),
           case DAVError.unreachable = mapped(.dnsLookupFailed) { ok(true, "map: no connection is unreachable") } else { ok(false, "map: no connection is unreachable") }
        if case DAVError.unreachable(let t) = mapped(.serverCertificateUntrusted) { ok(t.contains("certificate"), "map: a bad certificate is reported as such") } else { ok(false, "map: bad certificate") }
        if case DAVError.cancelled = mapped(.cancelled) { ok(true, "map: cancelled") } else { ok(false, "map: cancelled") }

        // 7. Retry-After
        let now = Date(timeIntervalSince1970: 1_609_840_800)
        ok(WebDAV.parseRetryAfter("30", now: now) == 30 && WebDAV.parseRetryAfter(" 0 ", now: now) == 0, "Retry-After: seconds")
        ok(WebDAV.parseRetryAfter("Tue, 05 Jan 2021 10:01:30 GMT", now: now) == 90, "Retry-After: a date")
        ok(WebDAV.parseRetryAfter("Tue, 05 Jan 2021 09:00:00 GMT", now: now) == 0, "Retry-After: a date in the past is 0")
        ok(WebDAV.parseRetryAfter(nil, now: now) == nil && WebDAV.parseRetryAfter("soon", now: now) == nil && WebDAV.parseRetryAfter("-5", now: now) == nil,
           "Retry-After: absent or unreadable")

        // 8. HTML page answered 200
        func resp(_ code: Int, _ type: String?) -> HTTPURLResponse {
            HTTPURLResponse(url: URL(string: "https://h/x")!, statusCode: code, httpVersion: "HTTP/1.1",
                            headerFields: type.map { ["Content-Type": $0] } ?? [:])!
        }
        ok((try? WebDAV.rejectPage(resp(200, "text/html; charset=UTF-8"))) == nil, "HTML 200 is not an answer of the server")
        ok((try? WebDAV.rejectPage(resp(204, nil))) != nil && (try? WebDAV.rejectPage(resp(200, "application/xml"))) != nil, "204 and non-HTML 200 pass")
        ok(WebDAV.etag(of: resp(200, nil)) == "", "etag: none sent")

        // 9. timeouts
        ok(WebDAV.putTimeout(0) == 15 && WebDAV.putTimeout(10 << 20) == 25 && WebDAV.putTimeout(60 << 20) == 75 && WebDAV.putTimeout(5 << 30) == 120,
           "PUT timeout: 15 s + 1 s per MB, at most 120 s")

        // 10. redirects
        func req(_ url: String, _ method: String = "GET") -> URLRequest { var r = URLRequest(url: URL(string: url)!); r.httpMethod = method; return r }
        let orig = req("https://cloud.example.org/remote.php/dav/files/u/a", "PROPFIND")
        ok(RedirectGuard.follow(original: orig, new: req("https://cloud.example.org/remote.php/dav/files/u/a/", "GET"), status: 301, isUpload: false) == nil,
           "redirect: a PROPFIND (has a body) is sent again by propfind(), not by the system")
        let mk = req("https://cloud.example.org/remote.php/dav/files/u/a", "MKCOL")
        ok(RedirectGuard.follow(original: mk, new: req("https://cloud.example.org/remote.php/dav/files/u/a/", "GET"), status: 301, isUpload: false)?.httpMethod == "MKCOL",
           "redirect: same host, MKCOL keeps its method")
        ok(RedirectGuard.sameServer(URL(string: "https://H.example.org/a"), URL(string: "https://h.example.org:443/b")), "redirect: host case and default port")
        ok(RedirectGuard.follow(original: orig, new: req("https://other.example.org/x"), status: 301, isUpload: false) == nil, "redirect: other host not followed")
        ok(RedirectGuard.follow(original: orig, new: req("http://cloud.example.org/x"), status: 301, isUpload: false) == nil, "redirect: https to http not followed")
        ok(RedirectGuard.follow(original: orig, new: req("https://cloud.example.org:8443/x"), status: 301, isUpload: false) == nil, "redirect: other port not followed")
        ok(RedirectGuard.follow(original: req("https://cloud.example.org/f", "PUT"), new: req("https://cloud.example.org/g"), status: 307, isUpload: true) == nil,
           "redirect: an upload from a file is not sent again")
        ok(RedirectGuard.follow(original: orig, new: req("https://cloud.example.org/x"), status: 303, isUpload: false) == nil, "redirect: 303 would turn PROPFIND into GET")
        ok(RedirectGuard.follow(original: req("https://cloud.example.org/f"), new: req("https://cloud.example.org/g"), status: 302, isUpload: false)?.url?.path == "/g",
           "redirect: GET on the same host is followed")

        // 11. refused login
        var a = AuthBackoff()
        ok(!a.blocked("A", now: 100), "auth: not blocked at first")
        a.rejected("A", now: 100)
        ok(a.blocked("A", now: 110) && !a.blocked("A", now: 115) && !a.blocked("B", now: 110), "auth: blocked 15 s, only for that login")
        a.rejected("A", now: 105)
        ok(!a.blocked("A", now: 116), "auth: a 401 inside the window is the same round")
        a.rejected("A", now: 120)
        ok(a.blocked("A", now: 149) && !a.blocked("A", now: 150), "auth: second round 30 s")
        for t in [200.0, 300, 500, 900, 1500] { a.rejected("A", now: t) }
        ok(a.blocked("A", now: 1799) && !a.blocked("A", now: 1800), "auth: at most 300 s")
        a.accepted("B"); ok(a.blocked("A", now: 1600), "auth: another login's success changes nothing")
        a.accepted("A"); ok(!a.blocked("A", now: 1600), "auth: an answer that is not 401 lifts it")
        a.rejected("A", now: 2000); a.rejected("B", now: 2001)
        ok(!a.blocked("A", now: 2002) && a.blocked("B", now: 2002), "auth: a new login starts again")

        // 12. After a sign-in to another account, work of the old account is not sent under the new login. Until
        // 4.5.18 nothing looked: the login is read anew for every request, so uploads and deletions that waited in
        // the extension, and the saves of an open Live Docs window, went into the new account.
        ok(AccountChange.same(nil, "bob") && AccountChange.same("", "bob"), "account: no account written down yet is anybody's")
        ok(AccountChange.same("Ann", "ann") && !AccountChange.same("ann", "bob") && !AccountChange.same("ann", ""),
           "account: letter case is the same account, another ID or none is not")
        let other = "signed in to another account"
        func stops(_ work: String?, _ bound: String?, _ current: String) -> Bool {
            do { try WebDAV.checkAccount(work: work, bound: bound, current: current); return false }
            catch DAVError.unreachable(let why) { return why == other } catch { return false }
        }
        ok(!stops(nil, nil, "bob") && !stops("ann", nil, "Ann") && !stops(nil, "ann", "ann"), "account: own work, and work of no account, pass")
        ok(stops("ann", nil, "bob") && stops(nil, "ann", "bob"), "account: work of another account is refused")
        ok(stops("ann", "bob", "bob") && !stops("bob", "ann", "bob"), "account: the account of the work goes before the account of the process")
        // The request itself: refused before the password or the login name is read (so this reads no Keychain).
        let signedIn = WebDAV.currentAccount
        WebDAV.currentAccount = { "bob" }
        defer { WebDAV.currentAccount = signedIn }
        let target = URL(string: "https://cloud.example.org/remote.php/dav/files/ann/a.txt")!
        func built(_ dav: WebDAV) -> String {
            do { _ = try dav.makeRequest("PUT", target, password: "pw"); return "built" }
            catch DAVError.unreachable(let why) { return why } catch { return "\(error)" }
        }
        let ext = WebDAV()
        ext.boundAccount = { "ann" }
        ok(built(ext) == other, "account: the extension builds no request for the account it worked for before (was \(built(ext)))")
        let window = WebDAV.$workAccount.withValue("ann") { built(WebDAV()) }
        ok(window == other, "account: a window builds no request for the account that opened it (was \(window))")

        return bad
    }
}
