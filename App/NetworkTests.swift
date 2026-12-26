import Foundation
import CryptoKit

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

        // 13. trouble on this Mac is not trouble of the server
        func onMac(_ e: Error?) -> Bool { if case .local? = e as? DAVError { return true }; return false }
        ok([URLError.Code.fileDoesNotExist, .noPermissionsToReadFile, .cannotCreateFile, .cannotWriteToFile, .cannotMoveFile]
            .allSatisfy { onMac(mapped($0)) }, "map: a file this Mac can't read or write is not \"unreachable\"")
        ok(DAVError.local("x").isTransient && !DAVError.local("x").isUnreachable, "local trouble: tried again, says nothing about the server")
        func posix(_ c: Int32) -> Error { WebDAV.mapAny(NSError(domain: NSPOSIXErrorDomain, code: Int(c))) }
        ok(busy(posix(ECONNABORTED)) && busy(posix(ENOTCONN)) && onMac(posix(ENOSPC)), "map: POSIX errors, a dead connection and a full disk")
        ok([520, 525, 526, 530].allSatisfy { busy(status($0)!) } && !busy(status(531)!) && !WebDAV.meansTrouble(500) && WebDAV.meansTrouble(429),
           "check: every answer of a proxy without its server is busy")
        func locked(_ s: OSStatus?, _ unlocked: Bool?, _ reads: Int = 1) -> Bool { Keychain.isLocked(s, unlocked: unlocked, reads: reads) }
        ok(locked(-25308, nil) && locked(-25308, true) && !locked(-25300, false) && !locked(-25293, false) && !locked(nil, false),
           "keychain: locked is not signed out; no password, or a refused one, is")
        ok(locked(-25308, false, 100_000), "keychain: locked for days is still only locked")
        ok(!locked(-25308, true, Keychain.lockedLimit) && !locked(-25308, nil, Keychain.lockedLimit), "keychain: unlocked, and the password can't be read for long: sign in")
        ok(SlowStart.hold(level: 1, asked: -5) == 2 && SlowStart.hold(level: 5, asked: 0) == 30 && SlowStart.hold(level: 1, asked: 45) == 45
           && SlowStart.hold(level: 5, asked: 4000) == 120, "hold: 2 to 30 s, or what Retry-After says, at most 2 minutes")

        // 14. what comes down is the file, all of it
        ok(RedirectGuard.follow(original: req("https://h.org/remote.php/dav/files/u/a"), new: req("https://h.org/login"), status: 302, isUpload: false) == nil,
           "redirect: a download is not sent on to the sign-in page")
        var login = req("https://h.org/remote.php/dav/files/u/a")
        login.setValue("Basic x", forHTTPHeaderField: "Authorization")
        ok(RedirectGuard.follow(original: login, new: req("https://h.org/remote.php/dav/files/u/b"), status: 302, isUpload: false)?
            .value(forHTTPHeaderField: "Authorization") == "Basic x", "redirect: a download on the same server keeps its login")
        ok(WebDAV.isPage(type: "text/html; charset=utf-8", etag: "") && !WebDAV.isPage(type: "text/html", etag: "e") && !WebDAV.isPage(type: nil, etag: ""),
           "page: HTML without an ETag is not the file, an HTML file of the server is")
        func cut(_ got: Int64, _ length: String?, _ encoding: String? = nil, etag: String = "e", known: (etag: String, size: Int64)? = nil) -> Bool {
            WebDAV.isCut(got: got, length: length, encoding: encoding, etag: etag, known: known)
        }
        ok(cut(5, "10") && !cut(10, "10") && !cut(0, "0") && !cut(5, nil), "cut: fewer bytes than the answer said")
        ok(!cut(50, "10", "gzip") && cut(50, "10", "identity"), "cut: the length of a compressed answer says nothing")
        ok(cut(5, nil, known: ("e", 10)) && !cut(10, nil, known: ("e", 10)) && !cut(5, nil, known: ("older", 10)) && !cut(5, nil, etag: "", known: ("", 10)),
           "cut: fewer bytes than the listing said of this version")
        ok(!cut(50, "10", known: ("e", 50)) && cut(50, "10", known: ("older", 50)),
           "cut: as many bytes as the version has are whole, also when a compressed answer lost its encoding")
        ok(!cut(10, "10", known: ("e", 12)), "cut: the length in the answer goes before the listing")

        // 15. what goes up
        ok(!WebDAV.takesTime(Date(timeIntervalSince1970: 0)) && !WebDAV.takesTime(Date(timeIntervalSince1970: -5))
           && !WebDAV.takesTime(Date(timeIntervalSince1970: 86_400)) && WebDAV.takesTime(Date(timeIntervalSince1970: 86_401)),
           "time: one that Nextcloud refuses after storing the file is not sent")
        func replaced(_ sent: String, _ etag: String, size: Int64 = 5, mtime: Double = 200_000) -> Bool {
            WebDAV.replacedMeanwhile(sent: sent, nowETag: etag, nowSize: size, nowMtime: mtime, size: 5, mtime: Date(timeIntervalSince1970: 200_000.7))
        }
        ok(!replaced("a", "a") && replaced("a", "b") && !replaced("", "b") && replaced("", "b", size: 6) && replaced("", "b", mtime: 200_009),
           "after an upload: another version on the server is seen, also without an ETag in the answer")
        let mb: Int64 = 1 << 20
        ok(WebDAV.partSize(for: 0) == 16 * mb && WebDAV.partSize(for: 160_000 * mb) == 16 * mb && WebDAV.partSize(for: 160_000 * mb + 1) == 17 * mb,
           "parts: 16 MB, more when there would be over 10,000")
        ok([200_000 * mb, 1_000_000 * mb + 7].allSatisfy { let c = WebDAV.partSize(for: $0); return ($0 + c - 1) / c <= 10_000 }, "parts: never over 10,000")
        ok([DAVError.busy("x"), .unreachable("x"), .unauthorized, .cancelled, .locked, .local("x"), .http(500)].allSatisfy { WebDAV.keepsParts($0, joining: false) },
           "parts: kept when the upload broke off")
        ok(![DAVError.http(500), .preconditionFailed, .conflict, .insufficientStorage, .http(413)].contains { WebDAV.keepsParts($0, joining: true) }
           && !WebDAV.keepsParts(PartsLost(), joining: false) && !WebDAV.keepsParts(DAVError.insufficientStorage, joining: false),
           "parts: removed when they are of no use")

        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("cs-net-tests-\(getpid())")
        try? fm.createDirectory(at: tmp, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: tmp) }
        let f = tmp.appendingPathComponent("f")
        try? Data("hello world".utf8).write(to: f)
        func refusedSource(_ u: URL, _ size: Int64) -> Bool { do { try WebDAV.checkSource(u, size: size); return false } catch { return onMac(error) } }
        ok(!refusedSource(f, 11) && refusedSource(f, 10) && refusedSource(tmp.appendingPathComponent("gone"), 0), "source: gone or of another size is not sent")

        // 16. going on after the parts that are there
        var whole = SHA256()
        whole.update(data: Data("hello ".utf8))
        let part = UploadParts(account: "ann", path: "/f", size: 11, chunk: 6, folder: "cloudsync-1", at: 1000, done: 6, sum: UploadParts.hex(whole))
        func fits(_ p: UploadParts, account: String = "ann", size: Int64 = 11, now: Double = 2000) -> Bool {
            p.fits(account: account, path: "/f", size: size, chunk: 6, now: now)
        }
        var none = part, outside = part
        none.done = 0
        outside.folder = "../files"
        ok(fits(part) && !fits(part, account: "bob") && !fits(part, size: 12) && !fits(part, now: 1000 + UploadParts.live) && !fits(part, now: 999)
           && !fits(none) && !fits(outside), "parts: only of the same account, path and size, less than 20 hours old")
        func begins(_ text: String) -> (Bool, String) {
            try? Data(text.utf8).write(to: f)
            guard let fh = try? FileHandle(forReadingFrom: f) else { return (false, "") }
            defer { try? fh.close() }
            var sha = SHA256()
            let yes = (try? part.isStart(of: fh, sha: &sha)) ?? false
            return (yes, String(decoding: (try? fh.readToEnd()) ?? Data(), as: UTF8.self))
        }
        ok(begins("hello again") == (true, "again"), "parts: the file begins with what was sent, the rest follows")
        ok(!begins("jello world").0 && !begins("hell").0, "parts: another beginning, or a shorter file, starts anew")
        let kept = UploadPartsStore(dir: tmp.appendingPathComponent("parts"))
        kept.save(part)
        ok(kept.load(account: "ann", path: "/f") == part && kept.load(account: "bob", path: "/f") == nil && kept.load(account: "ann", path: "/g") == nil,
           "parts: written down and read back, for this file only")
        kept.prune(now: Date().timeIntervalSince1970)
        let stays = kept.load(account: "ann", path: "/f") != nil
        kept.prune(now: Date().timeIntervalSince1970 + 3 * UploadParts.live)
        ok(stays && kept.load(account: "ann", path: "/f") == nil, "parts: old notes are forgotten")
        kept.save(part)
        kept.remove(account: "ann", path: "/f")
        ok(kept.load(account: "ann", path: "/f") == nil, "parts: the note goes when the file has arrived")

        // 17. the same with whole requests, against a stand-in: 70 MB go up in 5 parts
        let bigFile = tmp.appendingPathComponent("big")
        fm.createFile(atPath: bigFile.path, contents: nil)
        if let h = try? FileHandle(forWritingTo: bigFile) { try? h.truncate(atOffset: UInt64(70 * mb)); try? h.close() }
        let dav = WebDAV(protocolClasses: [FakeDAV.self])
        dav.partsStore = kept
        /// Sends it; the methods and part numbers that the server saw, and whether the upload worked.
        func sendBig(_ refuse: [String: Int]) -> (String, Bool) {
            FakeDAV.reset(refuse)
            let done = DispatchSemaphore(value: 0)
            let worked = Guarded(false)
            Task.detached {
                let r = try? await dav.uploadSent(file: bigFile, to: "/big", size: 70 * mb, mtime: nil, ifMatch: nil, createOnly: false,
                                                  progress: nil, password: "pw")
                worked.withLock { $0 = r != nil }
                done.signal()
            }
            _ = done.wait(timeout: .now() + 60)
            return (FakeDAV.seen, worked.withLock { $0 })
        }
        let first = sendBig(["00003": 500])
        ok(first == ("MKCOL 1 2 3", false), "big file: broken off at the third part, the parts stay (was \(first))")
        let second = sendBig([:])
        ok(second == ("3 4 5 MOVE", true), "big file: the next try sends only the rest (was \(second))")
        let third = sendBig(["00002": 500])
        ok(third == ("MKCOL 1 2", false), "big file: after it arrived, the next upload is a new one (was \(third))")
        let fourth = sendBig(["00002": 404])
        ok(fourth == ("2 DELETE MKCOL 1 2 3 4 5 MOVE", true), "big file: the server lost the parts, all are sent again (was \(fourth))")
        let fifth = sendBig(["00004": 500]), sixth = sendBig([".file": 400])
        ok(fifth.0 == "MKCOL 1 2 3 4" && sixth == ("4 5 MOVE DELETE MKCOL 1 2 3 4 5 MOVE", true),
           "big file: parts that don't add up are sent again, not refused for good (was \(sixth))")

        // 18. one upload at a time has the notes of a path, whichever process it is in
        let one = kept.claim(account: "ann", path: "/big")
        ok(one != nil && kept.claim(account: "ann", path: "/big") == nil && kept.claim(account: "ann", path: "/other") != nil, "parts: claimed by one upload at a time")
        kept.save(UploadParts(account: "ann", path: "/big", size: 1, chunk: 1, folder: "cloudsync-1", at: 1, done: 1, sum: "x"))
        kept.prune(now: Date().timeIntervalSince1970 + 3 * UploadParts.live)
        ok(kept.claim(account: "ann", path: "/big") == nil, "parts: a claim that is held stays when old notes are forgotten")
        one?.release()
        ok(kept.claim(account: "ann", path: "/big") != nil, "parts: given back, the next upload has it")

        // 19. a big download goes on where it broke off
        func answer(_ s: Int, _ range: String?, _ etag: String = "v1", have: Int64 = 100, tag: String = "v1") -> PartialDownload.Answer {
            PartialDownload.answer(status: s, range: range, etag: etag, have: have, tag: tag)
        }
        ok(answer(206, "bytes 100-199/200") == .rest(total: 200) && answer(206, "Bytes 100-199/200") == .rest(total: 200) && answer(200, nil) == .whole,
           "range: the rest, or the whole file again")
        ok([answer(206, "bytes 99-199/200"), answer(206, "bytes 100-150/200"), answer(206, "bytes 100-199/*"), answer(206, nil), answer(206, "bytes 100-199/200", "v2"),
            answer(206, "bytes 100-199/200", ""), answer(206, "bytes 0-199/200", have: 0), answer(206, "bytes 100-199/200", "", tag: "")].allSatisfy { $0 == .wrong },
           "range: another part, another version or an answer that does not say is not used")

        let content = Data((0..<100_000).map { UInt8(truncatingIfNeeded: $0 &* 31 >> 3) })
        let getter = WebDAV(protocolClasses: [FakeFile.self])
        getter.resumesFrom = 1
        getter.retryPause = 0.01
        let dest = tmp.appendingPathComponent("got")
        var outcomes: [String] = []
        let watching = WebDAV.monitor
        WebDAV.monitor = { switch $0 { case .http(let c): outcomes.append("\(c)"); case .noConnect: outcomes.append("no connection"); case .noAnswer: outcomes.append("no answer") } }
        defer { WebDAV.monitor = watching }
        /// Fetches it; what the server was asked for, and the bytes that arrived (nil: failed).
        func fetch(_ plan: [FakeFile.Reply], known: String = "v1") -> (String, Data?) {
            FakeFile.reset(content, plan)
            outcomes = []
            let done = DispatchSemaphore(value: 0)
            let worked = Guarded(false)
            Task.detached {
                let r = try? await getter.download("/big", to: dest, progress: Progress(totalUnitCount: 100_000), known: (known, 100_000), password: "pw")
                worked.withLock { $0 = r != nil }
                done.signal()
            }
            _ = done.wait(timeout: .now() + 60)
            return (FakeFile.seen, worked.withLock { $0 } ? try? Data(contentsOf: dest) : nil)
        }
        let whole1 = fetch([.init()])
        ok(whole1 == ("all", content), "download: in one piece (was \(whole1.0))")
        let broken = fetch([.init(stop: 40_000), .init(stop: 30_000), .init()])
        ok(broken == ("all | 40000- if v1 | 70000- if v1", content), "download: two broken connections, nothing comes twice (was \(broken.0), \(broken.1?.count ?? -1) bytes)")
        let short = fetch([.init(stop: 40_000, quiet: true), .init()])
        ok(short == ("all | 40000- if v1", content), "download: an answer that just ends early is gone on with too (was \(short.0))")
        let odd = fetch([.init(length: 60_000)])
        ok(odd == ("all", content), "download: all bytes of the version are whole, whatever length the answer names (was \(odd.0))")
        let newer = fetch([.init(stop: 40_000), .init(etag: "v2")])
        ok(newer == ("all | 40000- if v1", content), "download: another version by now comes whole (was \(newer.0), \(newer.1?.count ?? -1) bytes)")
        let deaf = fetch([.init(stop: 40_000), .init(ignoresRange: true)])
        ok(deaf == ("all | 40000- if v1", content), "download: a server without ranges sends it whole (was \(deaf.0))")
        let liar = fetch([.init(stop: 40_000), .init(shift: 10), .init()])
        ok(liar == ("all | 40000- if v1 | all", content), "download: the wrong part is not used (was \(liar.0))")
        let weak = fetch([.init(stop: 40_000, weak: true), .init()])
        ok(weak == ("all | all", content), "download: a weak ETag promises nothing (was \(weak.0))")
        let hopeless = fetch([.init(stop: 10), .init(stop: 10), .init(stop: 10), .init(stop: 10), .init()])
        ok(hopeless.1 == nil && !fm.fileExists(atPath: dest.path), "download: four tries that hardly move end it, and leave nothing (was \(hopeless.0))")
        // If-Match: goes with every request of a download, the rest too. 412 ends it at once, with nothing left, as for a small file.
        func only(_ plan: [FakeFile.Reply], resumesFrom: Int64 = 1) -> (String, String) {
            FakeFile.reset(content, plan)
            let done = DispatchSemaphore(value: 0)
            let outcome = Guarded("")
            getter.resumesFrom = resumesFrom
            defer { getter.resumesFrom = 1 }
            Task.detached {
                do {
                    _ = try await getter.download("/big", to: dest, progress: Progress(totalUnitCount: 100_000), known: ("v1", 100_000), ifMatch: "v1", password: "pw")
                    outcome.withLock { $0 = "came" }
                } catch DAVError.preconditionFailed { outcome.withLock { $0 = "412" } } catch { outcome.withLock { $0 = "\(error)" } }
                done.signal()
            }
            _ = done.wait(timeout: .now() + 60)
            return (FakeFile.seen, outcome.withLock { $0 })
        }
        let same = only([.init(stop: 40_000), .init()])
        ok(same == ("all only v1 | 40000- if v1 only v1", "came") && (try? Data(contentsOf: dest)) == content, "download: If-Match with the rest too (was \(same))")
        let first412 = only([.init(etag: "v2"), .init()]), rest412 = only([.init(stop: 40_000), .init(etag: "v2"), .init()])
        ok(first412 == ("all only v1", "412") && rest412 == ("all only v1 | 40000- if v1 only v1", "412") && !fm.fileExists(atPath: dest.path),
           "download: another version by now is 412, not asked again, nothing left (was \(first412), \(rest412))")
        let small412 = only([.init(etag: "v2"), .init()], resumesFrom: .max)
        ok(small412 == ("all only v1", "412"), "download: the same for a small file (was \(small412))")
        let mover = PartialDownload(dest, known: ("v1", 1))
        ok(!mover.gained() && mover.gained(0), "download: only a try that got further starts the count again")

        // 20. the download of a folder zip counts for the health of the server like every other request
        func zip(_ r: FakeFile.Reply) -> [String] {
            FakeFile.reset(content, [r])
            outcomes = []
            let done = DispatchSemaphore(value: 0)
            Task.detached {
                _ = try? await getter.downloadZip("/folder", to: dest, progress: nil, password: "pw")
                done.signal()
            }
            _ = done.wait(timeout: .now() + 60)
            return outcomes
        }
        let zips = [zip(.init(status: 503)), zip(.init(stop: 0, dead: true)), zip(.init())]
        ok(zips == [["503"], ["no answer"], ["200"]], "folder zip: a busy or silent server is reported (was \(zips))")

        return bad
    }
}

/// A stand-in for a server with one file: answers one request after the other as planned.
final class FakeFile: URLProtocol {
    struct Reply {
        var status = 200
        var stop: Int?                   // the connection breaks after so many bytes of this answer
        var quiet = false                // ... without an error
        var dead = false                 // no answer at all
        var etag = "v1", weak = false
        var ignoresRange = false
        var length: Int?                 // what it names as its length
        var shift = 0                    // the part begins so many bytes too late
    }
    private static let state = Guarded((file: Data(), plan: [Reply](), log: [String]()))
    static func reset(_ file: Data, _ plan: [Reply]) { state.withLock { $0 = (file: file, plan: plan, log: []) } }
    static var seen: String { state.withLock { $0.log.joined(separator: " | ") } }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}
    override func startLoading() {
        let range = request.value(forHTTPHeaderField: "Range")?.replacingOccurrences(of: "bytes=", with: "")
        let iff = (request.value(forHTTPHeaderField: "If-Range") ?? "").replacingOccurrences(of: "\"", with: "")
        let only = request.value(forHTTPHeaderField: "If-Match")?.replacingOccurrences(of: "\"", with: "")
        let (file, r): (Data, Reply) = Self.state.withLock { s in
            s.log.append((range.map { "\($0) if \(iff)" } ?? "all") + (only.map { " only \($0)" } ?? ""))
            return (s.file, s.plan.isEmpty ? Reply(status: 404) : s.plan.removeFirst())
        }
        if r.dead { client?.urlProtocol(self, didFailWithError: URLError(.timedOut)); return }
        var headers = ["ETag": (r.weak ? "W/" : "") + "\"\(r.etag)\"", "Content-Type": "application/octet-stream"]
        var body = file, status = r.status
        if let only, only != r.etag { body = Data(); status = 412 }
        if let from = range.flatMap({ Int($0.dropLast()) }), iff == r.etag, !r.ignoresRange, status == 200 {
            let start = from + r.shift
            status = 206
            body = Data(file[start...])
            headers["Content-Range"] = "bytes \(start)-\(file.count - 1)/\(file.count)"
        }
        headers["Content-Length"] = String(r.length ?? body.count)
        let h = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: headers)!
        client?.urlProtocol(self, didReceive: h, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.prefix(r.stop ?? body.count)))
        guard r.stop != nil, !r.quiet else { client?.urlProtocolDidFinishLoading(self); return }
        Thread.sleep(forTimeInterval: 0.3)       // the system drops a body that has not arrived when the error comes
        client?.urlProtocol(self, didFailWithError: URLError(.networkConnectionLost))
    }
}

/// A stand-in for the server's upload folder: takes every request, but refuses a part once with the status it was given.
final class FakeDAV: URLProtocol {
    private static let state = Guarded((refuse: [String: Int](), log: [String]()))
    static func reset(_ refuse: [String: Int]) { state.withLock { $0 = (refuse: refuse, log: []) } }
    static var seen: String { state.withLock { $0.log.joined(separator: " ") } }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}
    override func startLoading() {
        let url = request.url!, method = request.httpMethod ?? "", part = url.lastPathComponent
        let status: Int = Self.state.withLock { s in
            s.log.append(method == "PUT" ? String(Int(part) ?? 0) : method)
            return s.refuse.removeValue(forKey: part) ?? 201
        }
        let h = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "text/plain"])!
        client?.urlProtocol(self, didReceive: h, cacheStoragePolicy: .notAllowed)
        client?.urlProtocolDidFinishLoading(self)
    }
}
