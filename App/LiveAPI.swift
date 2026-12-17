import Foundation

// MARK: - Live Docs: server calls (plain WebDAV on Nextcloud, nothing extra on the server)

/// One `.live` file found on the server.
struct LiveDocInfo: Identifiable, Equatable {
    let path: String          // absolute server path, decoded ("/Notes/Plan.live")
    let fileID: String
    let ownerID: String
    let ownerName: String
    let canEdit: Bool
    let mtime: Double
    var id: String { path }
    var name: String { ((path as NSString).lastPathComponent as NSString).deletingPathExtension }
    var isMine: Bool { ownerID.isEmpty || ownerID.lowercased() == Config.userID.lowercased() }
}

enum LiveAPI {
    static let ext = "live"

    /// GET: file contents and its ETag.
    static func get(_ path: String) async throws -> (Data, String) {
        func fetch() async throws -> (Data, String) {
            let req = try WebDAV.shared.makeRequest("GET", WebDAV.shared.url(path), timeout: 30)
            let (d, h) = try await WebDAV.shared.send(req)
            try WebDAV.check(h.statusCode, [200])
            return (d, etag(h))
        }
        let (d, e) = try await fetch()
        if !e.isEmpty { return (d, e) }
        // No ETag in the answer: stat first, then read again. The bytes are that version or newer, so a save with
        // this ETag gets 412 (and a re-read) instead of overwriting a change we never saw.
        let tag = try await WebDAV.shared.stat(path).etag
        let (d2, e2) = try await fetch()
        return (d2, e2.isEmpty ? tag : e2)
    }

    /// PUT with a precondition: `ifMatch` = only if unchanged since that ETag, `createOnly` = only if missing.
    /// Throws `DAVError.preconditionFailed` (412) when someone else saved first.
    static func put(_ path: String, _ data: Data, ifMatch: String?, createOnly: Bool = false) async throws -> String {
        var headers = ["Content-Type": "text/html; charset=utf-8"]
        if let ifMatch, !ifMatch.isEmpty { headers["If-Match"] = "\"\(ifMatch)\"" }
        // No ETag known: only create, never overwrite blind (an existing file answers 412: read it, then save).
        else { headers["If-None-Match"] = "*" }
        if createOnly { headers["If-None-Match"] = "*" }
        let req = try WebDAV.shared.makeRequest("PUT", WebDAV.shared.url(path), headers: headers, body: data, timeout: 30)
        let (_, h) = try await WebDAV.shared.send(req)
        try WebDAV.check(h.statusCode, [200, 201, 204])
        let e = etag(h)
        return e.isEmpty ? (try await WebDAV.shared.stat(path).etag) : e
    }

    /// Cheap change check (PROPFIND depth 0): the current ETag and whether we may write.
    static func head(_ path: String) async throws -> (etag: String, canEdit: Bool) {
        let e = try await WebDAV.shared.stat(path)
        return (e.etag, e.permissions.isEmpty || e.permissions.contains("W"))
    }

    private static func etag(_ h: HTTPURLResponse) -> String { WebDAV.etag(of: h) }

    /// First free "name.live", "name 2.live", … in a folder ("" = the top of the account), as a path from the top
    /// ("/Notes/name.live", "/name.live": until 4.5.18 a doc at the top had no leading slash, so the window list did
    /// not know it for the doc of the same path and opened a second window on it).
    static func freePath(folder: String, base: String) async throws -> String {
        let taken = Set(try await WebDAV.shared.propfind(folder, depth: 1).map { $0.name.lowercased() })
        return freePath(folder: folder, base: base, taken: taken)
    }

    /// `taken`: the lowercased names in the folder.
    static func freePath(folder: String, base: String, taken: Set<String>) -> String {
        var n = 1
        while true {
            let name = n == 1 ? "\(base).\(ext)" : "\(base) \(n).\(ext)"
            if !taken.contains(name.lowercased()) {
                let p = joinPath(folder, name)
                return p.hasPrefix("/") ? p : "/" + p
            }
            n += 1
        }
    }

    /// The calls an open doc makes (LiveSession).
    struct Server: LiveServer {
        func get(_ path: String) async throws -> (Data, String) { try await LiveAPI.get(path) }
        func put(_ path: String, _ data: Data, ifMatch: String?, createOnly: Bool) async throws -> String {
            try await LiveAPI.put(path, data, ifMatch: ifMatch, createOnly: createOnly)
        }
        func head(_ path: String) async throws -> (etag: String, canEdit: Bool) { try await LiveAPI.head(path) }
        func freePath(folder: String, base: String) async throws -> String { try await LiveAPI.freePath(folder: folder, base: base) }
    }

    // MARK: Find every .live file (own and shared with me) with one DAV SEARCH

    static func search() async throws -> [LiveDocInfo] {
        // The scope is an href: a user ID with a space or non-ASCII letters must be percent-encoded like in every WebDAV path.
        let user = Config.userID.addingPercentEncoding(withAllowedCharacters: WebDAV.unreserved) ?? Config.userID
        let body = """
        <?xml version="1.0" encoding="UTF-8"?>
        <d:searchrequest xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns" xmlns:nc="http://nextcloud.org/ns">
        <d:basicsearch><d:select><d:prop><oc:fileid/><d:getlastmodified/><oc:owner-id/>\
        <oc:owner-display-name/><oc:permissions/><d:resourcetype/></d:prop></d:select>
        <d:from><d:scope><d:href>/files/\(xmlEscape(user))</d:href><d:depth>infinity</d:depth></d:scope></d:from>
        <d:where><d:like><d:prop><d:displayname/></d:prop><d:literal>%.\(ext)</d:literal></d:like></d:where>
        <d:orderby/><d:limit><d:nresults>500</d:nresults></d:limit></d:basicsearch></d:searchrequest>
        """
        let url = URL(string: "https://\(Config.host)/remote.php/dav/")!
        let req = try WebDAV.shared.makeRequest("SEARCH", url, headers: ["Content-Type": "text/xml; charset=utf-8"],
                                                body: Data(body.utf8), timeout: 30)
        let (d, h) = try await WebDAV.shared.send(req)
        try WebDAV.check(h.statusCode, [207])
        return LiveSearchParser.parse(d, prefix: Config.davFilesPathPrefix)
            .filter { $0.path.lowercased().hasSuffix(".\(ext)") }
    }

    private static func xmlEscape(_ s: String) -> String {
        s.replacingOccurrences(of: "&", with: "&amp;").replacingOccurrences(of: "<", with: "&lt;")
    }
}

/// Reads a DAV SEARCH answer (multistatus) into `LiveDocInfo`s.
private final class LiveSearchParser: NSObject, XMLParserDelegate {
    private var out: [LiveDocInfo] = []
    private var text = ""
    private var href = ""
    private var props: [String: String] = [:]
    private var isDir = false
    private var prefix = ""

    static func parse(_ data: Data, prefix: String) -> [LiveDocInfo] {
        let p = LiveSearchParser()
        p.prefix = prefix
        let x = XMLParser(data: data)
        x.shouldProcessNamespaces = true
        x.delegate = p
        x.parse()
        return p.out
    }

    func parser(_ parser: XMLParser, didStartElement elementName: String, namespaceURI: String?,
                qualifiedName qName: String?, attributes attributeDict: [String: String] = [:]) {
        text = ""
        if elementName == "response" { href = ""; props = [:]; isDir = false }
        if elementName == "collection" { isDir = true }
    }

    func parser(_ parser: XMLParser, foundCharacters string: String) { text += string }

    func parser(_ parser: XMLParser, didEndElement elementName: String, namespaceURI: String?, qualifiedName qName: String?) {
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        switch elementName {
        case "href": href = t
        case "fileid", "getlastmodified", "owner-id", "owner-display-name", "permissions": props[elementName] = t
        case "response":
            let decoded = href.removingPercentEncoding ?? href
            guard !isDir, decoded.hasPrefix(prefix) else { return }
            var path = String(decoded.dropFirst(prefix.count))
            if path.hasSuffix("/") { path.removeLast() }
            let perms = props["permissions"] ?? ""
            let date = props["getlastmodified"].flatMap { Self.httpDate.date(from: $0) }
            out.append(LiveDocInfo(path: path, fileID: props["fileid"] ?? "", ownerID: props["owner-id"] ?? "",
                                   ownerName: props["owner-display-name"] ?? "",
                                   canEdit: perms.isEmpty || perms.contains("W"), mtime: date?.timeIntervalSince1970 ?? 0))
        default: break
        }
    }

    private static let httpDate: DateFormatter = {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.timeZone = TimeZone(secondsFromGMT: 0)
        f.dateFormat = "EEE, dd MMM yyyy HH:mm:ss zzz"
        return f
    }()
}
