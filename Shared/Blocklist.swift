import Foundation
import Darwin

/// gitignore-style block list. Paths are relative to the sync root, "/"-separated.
///  - `node_modules`, `*.log`, `.Trash*`  match a file or folder name at any depth
///  - `Projects/**/dist`, `/build`       match a path from the sync root (`**` = any number of folders)
///  - a trailing `/` matches folders only; `#` starts a comment
/// Anything inside a blocked folder is blocked too.
struct Blocklist {
    static let defaults = ["node_modules", ".git", ".DS_Store", ".venv", "__pycache__", "dist", "build", ".next",
                           "*.tmp", "*.log", ".Trash*", "~$*"]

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

    private static func rule(_ raw: String) -> Rule? {
        var p = raw.trimmingCharacters(in: .whitespaces)
        if p.isEmpty || p.hasPrefix("#") { return nil }
        var dirOnly = false
        while p.hasSuffix("/") { p.removeLast(); dirOnly = true }
        var anchored = p.contains("/")
        while p.hasPrefix("/") { p.removeFirst(); anchored = true }
        let segs = p.split(separator: "/").map(String.init).filter { !$0.isEmpty }
        if segs.isEmpty { return nil }
        if anchored && segs.first == "**" && segs.count == 2 { return Rule(segments: [segs[1]], anchored: false, dirOnly: dirOnly) }
        return Rule(segments: segs, anchored: anchored, dirOnly: dirOnly)
    }

    func isBlocked(_ path: String, isDirectory: Bool) -> Bool {
        let comps = path.split(separator: "/").map(String.init)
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
        let comps = path.split(separator: "/").map(String.init)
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

    static func load() -> [String] {
        guard let s = try? String(contentsOf: Config.blocklistURL, encoding: .utf8) else { return defaults }
        return s.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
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
    private var cached = Blocklist(patterns: Blocklist.load())
    private var stamp: Date?
    private var checkedAt = Date.distantPast

    var current: Blocklist {
        lock.lock(); defer { lock.unlock() }
        if Date().timeIntervalSince(checkedAt) > 1 {
            checkedAt = Date()
            let m = (try? FileManager.default.attributesOfItem(atPath: Config.blocklistURL.path))?[.modificationDate] as? Date
            if m != stamp {
                stamp = m
                cached = Blocklist(patterns: Blocklist.load())
            }
        }
        return cached
    }
}

extension Blocklist {
    /// True for a pattern that matches every name (`*`, `**`, `/*`): it would stop all syncing. "Blocked Files…" refuses it.
    static func blocksEverything(_ pattern: String) -> Bool {
        let b = Blocklist(patterns: [pattern])
        return ["a", "Zq9.dat", "Name with space", ".x"].allSatisfy { b.isBlocked($0, isDirectory: false) }
    }
}
