import Foundation

// MARK: - Live Docs, app mode: file format and merge (pure, no UI)
//
// An app-mode .live file is the original interactive HTML page, byte for byte, with one JSON block appended
// at the very end. The block holds what the page saves with localStorage, so it syncs instead of staying in
// one browser:
//
//   <original html…>
//   <!-- CloudSync Live App 1 -->
//   <script type="application/json" id="cloudsync-live-app">{"storage":{…},"v":1}</script>
//
// People also edit these files by hand (Claude Code through the Finder folder), so reading is forgiving about
// line endings and text added after the block, and a block that can't be read is reported, never taken as empty.

enum LiveAppFile {
    static let marker = "\n<!-- CloudSync Live App 1 -->\n<script type=\"application/json\" id=\"cloudsync-live-app\">"
    static let maxStorageBytes = 8_000_000

    typealias Storage = [String: String]

    /// What a file holds.
    enum Contents {
        case page                                           // no data block: a plain page
        case app(html: String, storage: Storage)
        case unreadable(html: String, reason: String)       // has a data block we can't read: show it, never save over it
    }

    /// True for every file with a data block, readable or not (a damaged one still opens as an app, read only).
    static func isApp(_ text: String) -> Bool { locate(text as NSString) != nil }
    static func isDoc(_ text: String) -> Bool { text.contains("id=\"cloudsync-live-state\"") }

    /// True when the page runs code (any <script> that isn't data) — those convert to app mode.
    static func hasScripts(_ html: String) -> Bool {
        guard let re = try? NSRegularExpression(pattern: "<script\\b([^>]*)>", options: [.caseInsensitive]) else { return false }
        let ns = html as NSString
        for m in re.matches(in: html, range: NSRange(location: 0, length: ns.length)) {
            let attrs = ns.substring(with: m.range(at: 1)).lowercased()
            guard let t = attrs.range(of: #"type\s*=\s*["']?([^"'\s>]+)"#, options: .regularExpression) else { return true }
            let type = attrs[t].replacingOccurrences(of: #"type\s*=\s*["']?"#, with: "", options: .regularExpression)
            if ["text/javascript", "module", "application/javascript", "text/babel"].contains(type) { return true }
        }
        return false
    }

    static func encode(html: String, storage: Storage) -> String {
        let obj: [String: Any] = ["v": 1, "storage": storage]
        let data = (try? JSONSerialization.data(withJSONObject: obj, options: [.sortedKeys])) ?? Data("{}".utf8)
        // "<" only occurs inside JSON strings, so < is safe and keeps "</script>" out of the block.
        let json = String(decoding: data, as: UTF8.self).replacingOccurrences(of: "<", with: "\\u003c")
        return html + marker + json + "</script>\n"
    }

    /// Splits a file into the page and its saved data. A file without the block is all page, no data.
    /// A block that can't be read stays inside the page text (with no data), so re-encoding keeps its bytes instead
    /// of wiping them. Anything that saves should use `parse` and refuse `.unreadable`.
    static func decode(_ text: String) -> (html: String, storage: Storage) {
        switch parse(text) {
        case .app(let h, let s): return (h, s)
        case .page, .unreadable: return (text, [:])
        }
    }

    /// Strict read: tells a damaged data block apart from no block at all.
    static func parse(_ text: String) -> Contents {
        let ns = text as NSString
        guard let b = locate(ns) else { return .page }
        var html = ns.substring(to: b.pageEnd)
        // Text after the block (say Claude Code appended a <script>) is page: keep it; it moves above the block on save.
        var tail = ns.substring(from: b.rest)
        if tail.hasPrefix("\r\n") || tail.hasPrefix("\n") { tail.removeFirst() }    // encode's own line break ("\r\n" is one Character)
        if !tail.allSatisfy(\.isWhitespace) { html += tail }
        let json = ns.substring(with: b.json).trimmingCharacters(in: .whitespacesAndNewlines)
        guard let obj = (try? JSONSerialization.jsonObject(with: Data(json.utf8))) as? [String: Any] else {
            return .unreadable(html: html, reason: "the saved data isn't valid JSON")
        }
        if let v = obj["v"], (v as? Int).map({ $0 > 1 }) ?? true {
            return .unreadable(html: html, reason: "the saved data is in a newer format")
        }
        guard let st = obj["storage"] as? [String: Any] else { return .unreadable(html: html, reason: "the saved data has no storage") }
        var out = Storage()
        for (k, v) in st {
            if let s = v as? String { out[k] = s; continue }
            // A number, true/false, null or object (hand edited): keep it as its JSON text, like localStorage would hold it.
            guard let d = try? JSONSerialization.data(withJSONObject: v, options: [.fragmentsAllowed, .sortedKeys, .withoutEscapingSlashes])
            else { return .unreadable(html: html, reason: "a saved value can't be read") }
            out[k] = String(decoding: d, as: UTF8.self)
        }
        return .app(html: html, storage: out)
    }

    // The block's open tag, even if an editor re-quoted or reordered its attributes.
    private static let openTag = try! NSRegularExpression(
        pattern: #"<script\b[^>]*\sid\s*=\s*(["']?)cloudsync-live-app\1(?=[\s/>])[^>]*>"#, options: [.caseInsensitive])
    private static let closeTag = try! NSRegularExpression(pattern: #"</script\s*>"#, options: [.caseInsensitive])
    private static let comment = "<!-- CloudSync Live App 1 -->"

    /// Where the last data block sits, in UTF-16 offsets ("\r\n" is one Swift Character, so no String indices):
    /// the page ends at `pageEnd`, the JSON is `json`, and from `rest` on is text added after the block.
    private struct Block { let pageEnd: Int; let json: NSRange; let rest: Int }

    private static func locate(_ ns: NSString) -> Block? {
        let s = ns as String
        guard let tag = openTag.matches(in: s, range: NSRange(location: 0, length: ns.length)).last else { return nil }
        // The marker comment and one line break before it (\n, or \r\n after a Windows editor) belong to the block.
        var end = tag.range.location
        var j = end
        while j > 0, let c = Unicode.Scalar(ns.character(at: j - 1)), c.properties.isWhitespace { j -= 1 }
        let n = (comment as NSString).length
        if j >= n, ns.substring(with: NSRange(location: j - n, length: n)) == comment { end = j - n }
        if end > 0, ns.character(at: end - 1) == 0x0A { end -= 1 }
        if end > 0, ns.character(at: end - 1) == 0x0D { end -= 1 }
        // The JSON ends at the first </script> (encode escapes "<", so it never holds one).
        let start = NSMaxRange(tag.range)
        let after = NSRange(location: start, length: ns.length - start)
        guard let close = closeTag.firstMatch(in: s, range: after) else { return Block(pageEnd: end, json: after, rest: ns.length) }
        return Block(pageEnd: end, json: NSRange(location: start, length: close.range.location - start), rest: NSMaxRange(close.range))
    }

    /// Bytes from the server → text, never silently mangled (every save writes UTF-8, so UTF-8 is tried first):
    /// byte-order mark, then strict UTF-8, then the page's own <meta charset>, then Windows Latin 1 (never fails).
    static func decodeText(_ d: Data) -> String {
        if d.starts(with: [0xEF, 0xBB, 0xBF]) { return String(decoding: d.dropFirst(3), as: UTF8.self) }
        if d.starts(with: [0xFF, 0xFE]), let s = String(data: d.dropFirst(2), encoding: .utf16LittleEndian) { return s }
        if d.starts(with: [0xFE, 0xFF]), let s = String(data: d.dropFirst(2), encoding: .utf16BigEndian) { return s }
        if let s = String(data: d, encoding: .utf8) { return s }
        let head = String(decoding: d.prefix(4096).map { $0 < 0x80 ? $0 : 0x20 }, as: UTF8.self)
        if let r = head.range(of: #"charset\s*=\s*["']?\s*([A-Za-z0-9_:.\-]+)"#, options: [.regularExpression, .caseInsensitive]) {
            let name = head[r].replacingOccurrences(of: #"charset\s*=\s*["']?\s*"#, with: "", options: [.regularExpression, .caseInsensitive])
            let cf = CFStringConvertIANACharSetNameToEncoding(name as CFString)
            if cf != kCFStringEncodingInvalidId {
                let enc = String.Encoding(rawValue: CFStringConvertEncodingToNSStringEncoding(cf))
                if enc != .utf8, let s = String(data: d, encoding: enc) { return s }
            }
        }
        return String(data: d, encoding: .windowsCP1252) ?? String(data: d, encoding: .isoLatin1) ?? String(decoding: d, as: UTF8.self)
    }

    static func size(_ s: Storage) -> Int { s.reduce(0) { $0 + $1.key.utf8.count + $1.value.utf8.count } }

    // MARK: Three-way merge
    //
    // base = what this page and the server last agreed on. A key one side changed wins; when both changed it,
    // JSON objects merge field by field (so two people rating different rows both keep their ratings), JSON arrays
    // element by element (mergeArrays); a true clash keeps the local value.

    static func merge(base: Storage, local: Storage, remote: Storage) -> Storage {
        var out = Storage()
        for k in Set(base.keys).union(local.keys).union(remote.keys) {
            let (b, l, r) = (base[k], local[k], remote[k])
            let v: String?
            if l == b { v = r }
            else if r == b || l == r { v = l }
            else if let l, let r {
                // Keep one side's exact text when the merge equals it, so key order alone never looks like a change.
                let m = mergeJSONText(b, l, r) ?? l
                v = jsonEqual(m, l) ? l : jsonEqual(m, r) ? r : m
            }
            else { v = l ?? r }                                  // deleted on one side, edited on the other: keep the edit
            if let v { out[k] = v }
        }
        return out
    }

    // MARK: A window that may no longer save
    //
    // The person could save this file while the window was open and can't now: the share became read only, or the
    // server refuses the save. The page still takes input (it is the person's own HTML; it can't be made read only).

    /// The page holds changes of its own that the server does not have: what it changed since `base` is not in
    /// `server`. Until 4.5.18 these were dropped without a word, by the next change of someone else (the page was
    /// loaded again with the server's data) or when the window closed.
    static func stranded(wasEditor: Bool, canEdit: Bool, base: Storage, page: Storage, server: Storage) -> Bool {
        wasEditor && !canEdit && !same(merge(base: base, local: page, remote: server), server)
    }

    /// Closing the window now loses changes the person made: an editor's that the server has not taken yet, or
    /// `stranded` ones. Never what a viewer's page wrote (a viewer from the start saves nothing, by design).
    static func unsaved(wasEditor: Bool, canEdit: Bool, base: Storage, page: Storage, server: Storage) -> Bool {
        canEdit ? !same(page, server) : stranded(wasEditor: wasEditor, canEdit: canEdit, base: base, page: page, server: server)
    }

    /// Same data, ignoring JSON key order and spacing. true and 1 are different values.
    static func jsonEqual(_ a: String, _ b: String) -> Bool {
        if a == b { return true }
        guard let x = parseJSON(a), let y = parseJSON(b) else { return false }
        return deepEqual(x, y)
    }

    /// Two storages hold the same data (key order inside JSON values doesn't matter).
    static func same(_ a: Storage, _ b: Storage) -> Bool {
        guard a.count == b.count else { return false }
        for (k, v) in a { guard let w = b[k], jsonEqual(v, w) else { return false } }
        return true
    }

    private static func parseJSON(_ s: String) -> Any? {
        try? JSONSerialization.jsonObject(with: Data(s.utf8), options: [.fragmentsAllowed])
    }

    /// NSNumber bridges true to 1, so isEqual says true == 1. A boolean is only ever equal to a boolean.
    static func isBool(_ n: NSNumber) -> Bool { CFGetTypeID(n) == CFBooleanGetTypeID() }

    /// Deep equality of parsed JSON values that keeps booleans and numbers apart.
    static func deepEqual(_ x: Any?, _ y: Any?) -> Bool {
        switch (x, y) {
        case (nil, nil): return true
        case (nil, _), (_, nil): return false
        case let (a as NSNumber, b as NSNumber): return isBool(a) == isBool(b) && a.isEqual(to: b)
        case let (a as String, b as String): return a == b
        case (is NSNull, is NSNull): return true
        case let (a as [String: Any], b as [String: Any]):
            return a.count == b.count && a.allSatisfy { k, v in b[k].map { deepEqual(v, $0) } ?? false }
        case let (a as [Any], b as [Any]):
            return a.count == b.count && zip(a, b).allSatisfy { deepEqual($0, $1) }
        default: return false
        }
    }

    private static func mergeJSONText(_ b: String?, _ l: String, _ r: String) -> String? {
        let (lv, rv) = (parseJSON(l), parseJSON(r))
        let bv = b.flatMap(parseJSON)
        let merged: Any
        if let lo = lv as? [String: Any], let ro = rv as? [String: Any] {
            merged = mergeObjects(bv as? [String: Any] ?? [:], lo, ro)
        } else if let la = lv as? [Any], let ra = rv as? [Any] {
            merged = mergeArrays(bv as? [Any] ?? [], la, ra)
        } else { return nil }
        guard let d = try? JSONSerialization.data(withJSONObject: merged, options: [.fragmentsAllowed]) else { return nil }
        return String(decoding: d, as: UTF8.self)
    }

    /// One value, three ways (nil = absent): a side that didn't change takes the other; both changed → objects and
    /// arrays merge inside, anything else keeps local; deleted on one side and edited on the other keeps the edit.
    private static func merge3(_ bv: Any?, _ lv: Any?, _ rv: Any?) -> Any? {
        if deepEqual(lv, bv) { return rv }
        if deepEqual(rv, bv) || deepEqual(lv, rv) { return lv }
        if let lo = lv as? [String: Any], let ro = rv as? [String: Any] { return mergeObjects(bv as? [String: Any] ?? [:], lo, ro) }
        if let la = lv as? [Any], let ra = rv as? [Any] { return mergeArrays(bv as? [Any] ?? [], la, ra) }
        return lv ?? rv
    }

    private static func mergeObjects(_ b: [String: Any], _ l: [String: Any], _ r: [String: Any]) -> [String: Any] {
        var out = [String: Any]()
        for k in Set(b.keys).union(l.keys).union(r.keys) {
            if let v = merge3(b[k], l[k], r[k]) { out[k] = v }
        }
        return out
    }

    // Arrays changed on both sides (three-way, never a plain union, so deletions stay deleted):
    //   • every element an object with a unique "id" / "_id" / "uuid" / "key" (string or number) on all three sides:
    //     merged element by element (edits to different rows, or different fields of one row, all kept);
    //   • otherwise, when the elements are unique values on all three sides (lists of tags, ids, whole objects):
    //     merged as a set — what either side added is added, what either side removed is removed;
    //   • anything else (duplicates): local wins, as for any other clash.
    // Order: the local order, with the other side's new elements placed after the element they follow there.
    private static func mergeArrays(_ b: [Any], _ l: [Any], _ r: [Any]) -> [Any] {
        func canon(_ v: Any) -> String? {
            (try? JSONSerialization.data(withJSONObject: v, options: [.fragmentsAllowed, .sortedKeys])).map { String(decoding: $0, as: UTF8.self) }
        }
        // Keys for every element of one array, nil unless all present and unique.
        func keys(_ a: [Any], _ key: (Any) -> String?) -> [String]? {
            var out: [String] = [], seen = Set<String>()
            for e in a { guard let k = key(e), seen.insert(k).inserted else { return nil }; out.append(k) }
            return out
        }
        func idKey(_ field: String) -> (Any) -> String? {
            return { e in
                guard let o = e as? [String: Any], let v = o[field] else { return nil }
                if let s = v as? String { return "s:" + s }
                if let n = v as? NSNumber, !isBool(n) { return "n:" + n.stringValue }
                return nil
            }
        }
        var key: ((Any) -> String?)?
        var byID = false
        for f in ["id", "_id", "uuid", "key"] {
            let k = idKey(f)
            if keys(b, k) != nil, keys(l, k) != nil, keys(r, k) != nil { key = k; byID = true; break }
        }
        if key == nil, keys(b, canon) != nil, keys(l, canon) != nil, keys(r, canon) != nil { key = canon }
        guard let key, let bk = keys(b, key), let lk = keys(l, key), let rk = keys(r, key) else { return l }

        let bm = Dictionary(uniqueKeysWithValues: zip(bk, b)), lm = Dictionary(uniqueKeysWithValues: zip(lk, l))
        let rm = Dictionary(uniqueKeysWithValues: zip(rk, r))
        func value(_ k: String) -> Any? {
            if byID { return merge3(bm[k], lm[k], rm[k]) }
            let (inB, inL, inR) = (bm[k] != nil, lm[k] != nil, rm[k] != nil)
            return (inL == inB ? inR : inL) ? (lm[k] ?? rm[k]) : nil     // a side that didn't change takes the other
        }
        var order = lk.filter { value($0) != nil }
        var placed = Set(order)
        for (i, k) in rk.enumerated() where !placed.contains(k) && value(k) != nil {
            // After the nearest element before it on the other side that is already placed; else first.
            var at = 0
            for p in rk[..<i].reversed() { if let j = order.lastIndex(of: p) { at = j + 1; break } }
            order.insert(k, at: at)
            placed.insert(k)
        }
        return order.compactMap(value)
    }
}
