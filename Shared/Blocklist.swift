import Foundation
import Darwin

/// gitignore-style block list. Paths are relative to the sync root, "/"-separated.
///  - `node_modules`, `*.log`, `.Trash*`  match a file or folder name at any depth
///  - `Projects/**/dist`, `/build`       match a path from the sync root (`**` = any number of folders)
///  - a trailing `/` matches folders only; `#` starts a comment
/// Anything inside a blocked folder is blocked too.
struct Blocklist {
    /// For new installs; the same as on Windows, but for `.git`. A list that exists stays as it is.
    static let defaults = ["node_modules", ".git", ".DS_Store", ".venv", "__pycache__", "dist", "build", ".next",
                           "*.tmp", "*.log", ".Trash*", "~$*", "chrome-profile", "desktop.ini", "Thumbs.db", "._*"]

    struct Rule {
        let segments: [String]
        let anchored: Bool
        let dirOnly: Bool
    }

    /// A name Nextcloud will not store (its default `forbidden_filename_extensions` `.part` / `.filepart`, and a backslash). It
    /// answers 400 for `x.filepart` and `a\\b`; for `x.part` it takes the PUT and hides the file (no listing shows it, GET
    /// and MOVE of it fail with 404/409/500), so the Mac's file looked uploaded, was "missing" at every check and could
    /// not be renamed (2026-12-15: a browser's `.part` download). Such a new item stays on the Mac only, like a blocked one.
    static func serverRefuses(_ name: String) -> Bool {
        let n = name.lowercased()
        return n.hasSuffix(".part") || n.hasSuffix(".filepart") || n.contains("\\")
    }

    let patterns: [String]
    private let rules: [Rule]

    init(patterns: [String]) {
        self.patterns = patterns
        rules = patterns.compactMap(Self.rule)
    }

    /// Stable signature, used to detect edits.
    var signature: String { patterns.joined(separator: "\n") }

    /// Names compare in NFC: "é" typed in the list is one character, a name from an HFS+ drive or another device may
    /// spell it as "e" + accent. Plain ASCII (nearly every name) is returned as it is.
    private static func nfc(_ s: String) -> String {
        s.utf8.allSatisfy { $0 < 0x80 } ? s : s.precomposedStringWithCanonicalMapping
    }

    private static func rule(_ raw: String) -> Rule? {
        var p = nfc(raw.trimmingCharacters(in: .whitespaces))
        if p.isEmpty || p.hasPrefix("#") { return nil }
        var dirOnly = false
        while p.hasSuffix("/") { p.removeLast(); dirOnly = true }
        var anchored = p.contains("/")
        while p.hasPrefix("/") { p.removeFirst(); anchored = true }
        let segs = p.split(separator: "/").map { openBracket(String($0)) }.filter { !$0.isEmpty }
        if segs.isEmpty { return nil }
        if anchored && segs.first == "**" && segs.count == 2 { return Rule(segments: [segs[1]], anchored: false, dirOnly: dirOnly) }
        return Rule(segments: segs, anchored: anchored, dirOnly: dirOnly)
    }

    /// A `[` without its `]` is a plain character, as on Windows. The fnmatch of macOS lets such a pattern match nothing:
    /// what the user blocked with `a[b` was uploaded. With a backslash before it, it takes the `[` as it is.
    private static func openBracket(_ s: String) -> String {
        let c = Array(s.utf8), open = UInt8(ascii: "["), close = UInt8(ascii: "]"), escape = UInt8(ascii: "\\")
        guard c.contains(open) else { return s }
        var out: [UInt8] = [], i = 0
        while i < c.count {
            if c[i] == escape, i + 1 < c.count { out += c[i...(i + 1)]; i += 2; continue }
            guard c[i] == open else { out.append(c[i]); i += 1; continue }
            var j = i + 1
            if j < c.count, c[j] == UInt8(ascii: "!") || c[j] == UInt8(ascii: "^") { j += 1 }
            if j < c.count, c[j] == close { j += 1 }             // a "]" at the start belongs to the set
            while j < c.count, c[j] != close { j += c[j] == escape ? 2 : 1 }
            if j < c.count { out += c[i...j]; i = j + 1 } else { out += [escape, open]; i += 1 }
        }
        return String(decoding: out, as: UTF8.self)
    }

    func isBlocked(_ path: String, isDirectory: Bool) -> Bool {
        let comps = Self.nfc(path).split(separator: "/").map(String.init)
        if comps.isEmpty { return false }
        for r in rules {
            if r.anchored {
                for k in 1...comps.count where (!r.dirOnly || k < comps.count || isDirectory) {
                    if Self.match(r.segments[...], comps[0..<k]) { return true }
                }
            } else {
                for (i, c) in comps.enumerated() where (!r.dirOnly || i < comps.count - 1 || isDirectory) {
                    if Self.glob(r.segments[0], c) { return true }
                }
            }
        }
        return false
    }

    /// isBlocked for an item whose parent folder's answer is known (walking a tree, parents first): the parent's
    /// path was already checked, so only the patterns that end at this item's own name are left. Same answer,
    /// much less work over 100,000s of items.
    func isBlocked(_ path: String, isDirectory: Bool, parentBlocked: Bool) -> Bool {
        if parentBlocked { return true }
        let comps = Self.nfc(path).split(separator: "/").map(String.init)
        guard let last = comps.last else { return false }
        for r in rules where !r.dirOnly || isDirectory {
            if r.anchored ? Self.match(r.segments[...], comps[...]) : Self.glob(r.segments[0], last) { return true }
        }
        return false
    }

    private static func match(_ p: ArraySlice<String>, _ c: ArraySlice<String>) -> Bool {
        guard let first = p.first else { return c.isEmpty }
        if first == "**" {
            var rest = c
            while true {
                if match(p.dropFirst(), rest) { return true }
                if rest.isEmpty { return false }
                rest = rest.dropFirst()
            }
        }
        guard let cf = c.first else { return false }
        return glob(first, cf) && match(p.dropFirst(), c.dropFirst())
    }

    private static func glob(_ pattern: String, _ name: String) -> Bool {
        fnmatch(pattern, name, FNM_CASEFOLD) == 0
    }

    // MARK: - File

    /// The patterns in blocklist.txt: the defaults when the file is missing, nil when it is there but can't be read.
    ///
    /// Until 4.5.17 every read error meant "the defaults", also for a file with one byte that is not UTF-8 (a
    /// comment typed in another encoding). The user's own lines were then gone without a word: what they kept on
    /// this Mac only was uploaded, and "Blocked Files…" saved the defaults over the file.
    static func read(_ url: URL = Config.blocklistURL) -> [String]? {
        do {
            return patterns(in: try Data(contentsOf: url))
        } catch {
            return FileManager.default.fileExists(atPath: url.path) ? nil : defaults
        }
    }

    /// One pattern a line. Bytes that are not UTF-8 are read as they are (their line matches nothing, the others
    /// count); a byte order mark at the start is not part of the first pattern.
    static func patterns(in data: Data) -> [String] {
        var s = String(decoding: data, as: UTF8.self)
        if s.hasPrefix("\u{FEFF}") { s.removeFirst() }
        return s.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
    }

    /// (Not readable right now: the list as it was last read. The defaults would upload what the user blocked, and
    /// "Blocked Files…" would save them over the user's list.)
    static func load() -> [String] {
        atStart(read: read(), last: Config.defaults.stringArray(forKey: BlocklistStore.lastKey))
    }

    static func save(_ patterns: [String]) throws {
        let text = patterns.joined(separator: "\n") + "\n"
        try text.write(to: Config.blocklistURL, atomically: true, encoding: .utf8)
    }

    static func ensureFile() {
        if !FileManager.default.fileExists(atPath: Config.blocklistURL.path) { try? save(defaults) }
    }
}

/// Current block list, reloaded when blocklist.txt changes (checked at most once a second).
final class BlocklistStore {
    static let shared = BlocklistStore()
    private let lock = NSLock()
    private var cached = Blocklist(patterns: Blocklist.atStart(read: Blocklist.read(), last: Config.defaults.stringArray(forKey: BlocklistStore.lastKey)))
    static let lastKey = "blocklistLast"     // the list as it was last read
    private var stamp: Date?
    private var checkedAt = Date.distantPast

    var current: Blocklist {
        lock.lock(); defer { lock.unlock() }
        if Date().timeIntervalSince(checkedAt) > 1 {
            checkedAt = Date()
            let m = (try? FileManager.default.attributesOfItem(atPath: Config.blocklistURL.path))?[.modificationDate] as? Date
            // There but not readable right now: the list as it was stays, and the file is read again at the next check.
            if m != stamp, let patterns = Blocklist.read() {
                stamp = m
                cached = Blocklist(patterns: patterns)
                Config.defaults.set(patterns, forKey: Self.lastKey)
            }
        }
        return cached
    }
}

extension Blocklist {
    /// The list a process starts with. `read`: the file, nil when it is there but can't be read right now. Until 4.5.19
    /// that meant the defaults: what the user had blocked was not blocked for that time, so it was uploaded, and a
    /// deletion of it here went to the server. `last`: the list as it was last read.
    static func atStart(read: [String]?, last: [String]?) -> [String] { read ?? last ?? defaults }

    /// True for a pattern that matches every name (`*`, `**`, `/*`): it would stop all syncing. "Blocked Files…" refuses it.
    static func blocksEverything(_ pattern: String) -> Bool {
        let b = Blocklist(patterns: [pattern])
        return ["a", "Zq9.dat", "Name with space", ".x"].allSatisfy { b.isBlocked($0, isDirectory: false) }
    }
}
