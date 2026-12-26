import CryptoKit
import Foundation

// The rules that the Mac and the Windows app agreed on (4.6), as far as they are decisions and records: no server
// here, so that tools/meter-tests can run them (AgreeTests in App/MeterTests.swift).

// MARK: - The server lost much at once: ask before it is removed here

/// An item that the server no longer has and that would be removed from this Mac. `top`: nothing above it is gone.
struct Removal: Equatable {
    var id: String, path: String
    var isDir = false, top = false
}

/// The removals that wait for the user's answer, as the window gets them ("heldRemovals" in ui-contract.md).
struct HeldRemovals: Codable, Equatable {
    var count: Int
    var names: [String]         // at most `mostNames`
    var token: String           // names this very list
    static let mostNames = 200

    var json: String { (try? JSONEncoder().encode(self)).map { String(decoding: $0, as: UTF8.self) } ?? "{}" }
}

/// Whether the server's deletions are carried out here now. The limits are those of the Windows app
/// (windows/src/names.rs, mass_delete_reason): a server restored from an old backup, a disk that is not mounted or a
/// bulk deletion on another device look like this, and this Mac's copies may then be the last ones.
enum RemovalCheck: Equatable {
    /// `counted`: how many of them count for the next 24 hours (none when the user agreed to this list).
    case remove(counted: Int)
    case hold(String)

    static let day = 86400.0
    /// A folder with more items than this never goes, and is never emptied, without a question.
    static let largeFolder = 500

    /// How many items may go in 24 hours, of `known` items: a tenth, at least 500 and at most 5,000.
    static func limit(known: Int) -> Int { min(max(known / 10, 500), 5000) }

    /// `before`: removed here in the last 24 hours. `emptied`: folders that are still there with nothing in them.
    /// `waiting`: a list waits for an answer already. `approved`: the token of the list the user agreed to.
    static func decide(_ list: [Removal], known: Int, before: Int, serverEmpty: Bool, emptied: [String],
                       waiting: Bool, approved: String?) -> RemovalCheck {
        if list.isEmpty { return .remove(counted: 0) }
        if let approved, approved == token(list) { return .remove(counted: 0) }
        if serverEmpty { return .hold("the server folder is empty, \(known) items were synced") }
        if let (folder, n) = largest(list, emptied: emptied), n > largeFolder { return .hold("\(folder) had \(n) items and has none now") }
        if before + list.count > limit(known: known) {
            return .hold("\(list.count) of \(known) items, after \(before) in the last 24 hours")
        }
        return waiting ? .hold("earlier removals still wait for an answer") : .remove(counted: list.count)
    }

    /// The folder, gone or emptied, that lost the most items.
    private static func largest(_ list: [Removal], emptied: [String]) -> (String, Int)? {
        var counts = Dictionary((list.filter(\.isDir).map(\.path) + emptied).map { ($0, 0) }, uniquingKeysWith: { a, _ in a })
        for r in list {
            var p = parentPath(r.path)
            while !p.isEmpty {
                if let n = counts[p] { counts[p] = n + 1 }
                p = parentPath(p)
            }
        }
        return counts.max { ($0.value, $1.key) < ($1.value, $0.key) }.map { ($0.key, $0.value) }
    }

    /// The same for the same items, whatever their order.
    static func token(_ list: [Removal]) -> String {
        var sha = SHA256()
        for line in list.map({ $0.id + "\n" + $0.path + "\0" }).sorted() { sha.update(data: Data(line.utf8)) }
        return sha.finalize().prefix(16).map { String(format: "%02x", $0) }.joined()
    }
}

extension Store {
    private static let heldToken = "held_token", approvedToken = "approved_removals"

    /// These items (marked missing) with everything below them.
    func removals(of gone: [ItemRecord]) -> [Removal] {
        let ids = Set(gone.map(\.id))
        return gone.filter { !ancestors(of: $0.id).contains(where: ids.contains) }.flatMap { t in
            subtree(of: t.id).map { Removal(id: $0.id, path: $0.path, isDir: $0.isDir, top: $0.id == t.id) }
        }
    }

    /// The folders of `list`'s top items that have nothing else in them.
    func emptied(by list: [Removal]) -> [String] {
        Set(list.filter(\.top).compactMap { item($0.id)?.parent }).filter { $0 != Self.rootID && children(of: $0).isEmpty }
            .compactMap { relPath(of: $0) }
    }

    /// The server's listing of the sync folder had nothing in it (blocked items count: they are there).
    func serverIsEmpty(_ blocklist: Blocklist) -> Bool {
        children(of: Self.rootID).allSatisfy { blocklist.isBlocked($0.name, isDirectory: $0.isDir) }
            && !skipped().contains { $0.origin == "server" && $0.parent.isEmpty }
    }

    /// Items stay on this Mac until the user agrees. True when it is another list than before.
    @discardableResult
    func hold(_ list: [Removal]) throws -> Bool {
        let token = RemovalCheck.token(list)
        if meta(Self.heldToken) == token { return false }
        try db.tx {
            try db.run("DELETE FROM held")
            for r in list { try db.run("INSERT OR REPLACE INTO held(id, path) VALUES (?, ?)", [r.id, r.path]) }
            setMeta(Self.heldToken, token)
            setMeta(Self.approvedToken, nil)
        }
        return true
    }

    /// Nothing waits any more: the items were removed, or the server has them again.
    func releaseHeld() {
        guard meta(Self.heldToken) != nil else { return }
        try? db.tx {
            try db.run("DELETE FROM held")
            setMeta(Self.heldToken, nil)
            setMeta(Self.approvedToken, nil)
        }
    }

    func heldIDs() -> Set<String> { Set(((try? db.rows("SELECT id FROM held")) ?? []).compactMap { $0[0] as? String }) }
    func heldCount() -> Int { Int((try? db.rows("SELECT COUNT(*) FROM held"))?.first?.first as? Int64 ?? 0) }
    var removalsWait: Bool { meta(Self.heldToken) != nil }
    var approvedRemovals: String? { meta(Self.approvedToken) }

    /// Items of a folder that the server no longer has and that stay here for now: macOS is still told of them.
    func heldChildren(of id: String) -> [ItemRecord] {
        guard removalsWait else { return [] }
        let held = heldIDs()
        return children(of: id, includeMissing: true).filter { $0.missing && held.contains($0.id) }
    }

    /// What may lose its content here ("Keep Only in Cloud"): nothing that waits for the user's answer, for this Mac may
    /// have the last copy. `inside`: only some of what is in the folder.
    enum Evictable { case all, inside, nothing }
    func evictable(_ id: String) -> Evictable {
        guard removalsWait else { return .all }
        let held = heldIDs()
        if held.contains(id) { return .nothing }
        return held.contains { ancestors(of: $0).contains(id) } ? .inside : .all
    }

    /// For the window and the menu; nil when nothing waits.
    func heldRemovals() -> HeldRemovals? {
        guard let token = meta(Self.heldToken) else { return nil }
        let names = ((try? db.rows("SELECT path FROM held ORDER BY path LIMIT ?", [HeldRemovals.mostNames])) ?? []).compactMap { $0[0] as? String }
        let count = heldCount()
        return count > 0 ? HeldRemovals(count: count, names: names, token: token) : nil
    }

    /// The user agreed to remove these items here: this very list, at the next check. False: the list is another one
    /// by now (or could not be written), and the user has to look again.
    func approveRemovals(token: String) -> Bool {
        (try? db.tx { () -> Bool in
            guard !token.isEmpty, meta(Self.heldToken) == token else { return false }
            setMeta(Self.approvedToken, token)
            return true
        }) ?? false
    }

    /// Removals that the server caused, for the limit of a day.
    func noteRemovals(_ n: Int, now: Double = Date().timeIntervalSince1970) throws {
        try db.run("DELETE FROM removals WHERE at < ?", [now - RemovalCheck.day])
        if n > 0 { try db.run("INSERT INTO removals(at, n) VALUES (?, ?)", [now, n]) }
    }

    func removalsToday(now: Double = Date().timeIntervalSince1970) throws -> Int {
        Int(try db.rows("SELECT COALESCE(SUM(n), 0) FROM removals WHERE at >= ?", [now - RemovalCheck.day]).first?.first as? Int64 ?? 0)
    }

    // MARK: - A rename to a blocked name: the server keeps its copy

    /// The item is about to become "only on this Mac"; the deletion that macOS sends for it is not the user's.
    /// True when it is noted for the first time.
    func noteLeft(_ id: String, now: Double = Date().timeIntervalSince1970) throws -> Bool {
        try db.tx {
            let new = try db.rows("SELECT 1 FROM left_there WHERE id = ? AND dropped = 0", [id]).isEmpty
            try db.run("INSERT INTO left_there(id, at) VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET dropped = 0", [id, now])
            try db.run("DELETE FROM left_there WHERE dropped = 1 AND at < ?", [now - 30 * 86400])
            return new
        }
    }

    func forgetLeft(_ id: String) throws { try db.run("DELETE FROM left_there WHERE id = ?", [id]) }

    /// The item, or a folder above it, was renamed to a blocked name here. A read that fails throws: it must not turn
    /// into a deletion on the server.
    ///
    /// Also after that deletion was answered (`dropped`), until macOS was handed the server's copy, which has the same ID:
    /// macOS sends a deletion again when the extension ended before its answer arrived, and a check may have recorded
    /// the copy by then. What macOS was not handed, the user can't have deleted.
    func isLeft(_ id: String) throws -> Bool {
        var dropped: [String: Bool] = [:]
        for row in try db.rows("SELECT id, dropped FROM left_there") {
            if let n = row[0] as? String { dropped[n] = row[1] as? Int64 != 0 }
        }
        if dropped.isEmpty { return false }
        for n in [id] + ancestors(of: id) {
            guard let was = dropped[n] else { continue }
            if !was { return true }
            if let r = try itemChecked(id), r.unseen != 0 { return true }
            if let r = try itemChecked(n), r.unseen != 0 { return true }
        }
        return false
    }

    /// Items whose deletion macOS has yet to send (see `noteLeft`).
    func leftThere() throws -> Set<String> {
        Set(try db.rows("SELECT id FROM left_there WHERE dropped = 0").compactMap { $0[0] as? String })
    }

    /// macOS dropped its item: forgotten here, and the server's copy comes back under its name at the next check.
    func dropLeft(_ id: String) throws {
        try db.tx {
            relistFolder(of: id)
            deleteSubtree(id, tombstone: false, seq: 0)
            try db.run("INSERT INTO left_there(id, at, dropped) VALUES (?, ?, 1) ON CONFLICT(id) DO UPDATE SET at = excluded.at, dropped = 1",
                       [id, Date().timeIntervalSince1970])
        }
    }

    /// Every file of it is on this Mac.
    func isAllHere(_ r: ItemRecord) -> Bool {
        guard r.isDir else { return r.materialized }
        let s = folderStats(r.id)
        return r.materialized && s.localFiles == s.files && s.cloudDirs == 0
    }

    // MARK: - A file ID that names another file by now

    /// The server gave a known file ID to another item: a server restored from a backup gives the IDs of the files it
    /// lost to new ones. Another name alone is a rename, another size and date alone an edit.
    static func isAnother(_ r: ItemRecord, _ e: DAVEntry) -> Bool {
        if r.isDir != e.isDirectory { return true }
        return !r.isDir && r.name != e.name && r.size != e.size && abs(r.mtime - e.mtime) > 1
    }

    /// The old item is gone from the server; the new one is taken once macOS has heard of that (`waitsForDeletion`).
    func noteReused(_ id: String) {
        try? db.run("INSERT OR IGNORE INTO reused(id) VALUES (?)", [id])
        markMissing(id)
    }

    /// Whether macOS still has to be told that the item which had this ID is gone. Without that it would take the new
    /// one for a change of the old one, and replace the old one's content.
    func waitsForDeletion(_ id: String) -> Bool {
        guard let n = (try? db.rows("SELECT COUNT(*) FROM reused WHERE id = ?", [id]))?.first?.first as? Int64, n > 0,
              let seq = (try? db.rows("SELECT seq FROM tombstones WHERE id = ?", [id]))?.first?.first as? Int64 else { return false }
        return seq > takenSeq
    }

    func forgetReused(_ id: String) { try? db.run("DELETE FROM reused WHERE id = ?", [id]) }

    /// macOS has everything up to this change: it asked for what comes after it.
    var takenSeq: Int64 { Int64(meta("taken_seq") ?? "0") ?? 0 }
    func noteTaken(_ seq: Int64) { if seq > takenSeq { setMeta("taken_seq", String(seq)) } }

    // MARK: - The same name, size and second is not the same content

    /// Before a file too big to compare is sent: its answer can be lost, and the next try must know its own upload.
    func noteSent(_ path: String, size: Int64, mtime: Date?, now: Double = Date().timeIntervalSince1970) {
        guard let mtime else { return }
        try? db.run("DELETE FROM sent WHERE at < ?", [now - 30 * 86400])
        try? db.run("INSERT OR REPLACE INTO sent(path, size, mtime, at) VALUES (?, ?, ?, ?)",
                    [path, size, Int64(mtime.timeIntervalSince1970), now])
    }

    /// A file too big to compare: the server's is taken for this one only when this Mac sent it there before.
    func isOwnUpload(_ path: String, serverSize: Int64, serverMtime: Double, size: Int64, mtime: Date?) -> Bool {
        Self.alreadyUploaded(serverSize: serverSize, serverMtime: serverMtime, size: size, mtime: mtime) && hasSent(path, size: size, mtime: mtime)
    }

    /// This Mac sent a file of this size and date to this path.
    func hasSent(_ path: String, size: Int64, mtime: Date?) -> Bool {
        guard let mtime, let row = (try? db.rows("SELECT size, mtime FROM sent WHERE path = ?", [path]))?.first else { return false }
        return row[0] as? Int64 == size && row[1] as? Int64 == Int64(mtime.timeIntervalSince1970)
    }

    /// Which of the places that the search found for a file ID is meant: one can be there more than once (a share that is
    /// also in another folder). The first below the sync folder that is not blocked, from the sync folder; nil: none.
    static func place(in found: [String], root: String, blocklist: Blocklist) -> String? {
        found.lazy.filter { $0.hasPrefix(root + "/") }.map { String($0.dropFirst(root.count + 1)) }
            .first { !blocklist.isBlocked($0, isDirectory: false) }
    }

    // MARK: - Names

    /// An item of the parent's listing whose name differs from `name` only in capitals. Nil when the very name is there.
    static func caseTwin(of name: String, in entries: [DAVEntry]) -> DAVEntry? {
        func nfc(_ s: String) -> String { s.precomposedStringWithCanonicalMapping }
        let mine = nfc(name)
        if entries.contains(where: { nfc($0.name) == mine }) { return nil }
        return entries.first { nfc($0.name).lowercased() == mine.lowercased() }
    }

    /// Files that the systems make by themselves and that one of the apps hides. They do not keep a folder from being
    /// deleted, and go with it.
    static func isJunk(_ e: DAVEntry) -> Bool {
        guard !e.isDirectory else { return false }
        let n = e.name.lowercased()
        return ["desktop.ini", "thumbs.db", ".ds_store", "icon\r"].contains(n) || n.hasPrefix("._")
    }

    // MARK: - Decisions of the engine

    /// What the server's listing says about a folder that is to be deleted. `go`: the folder's own entry, for the last
    /// look before the deletion. The others name the item that stands in the way.
    enum FolderDeletion: Equatable {
        case go(etag: String), notThis, notEmpty, blocked(String), unseen(String)
    }

    /// `entries`: the folder's listing, at every level when `recursive`.
    func mayDelete(_ id: String, entries: [DAVEntry], recursive: Bool, root: String, blocklist: Blocklist) -> FolderDeletion {
        let tree = Self.withoutJunk(entries)
        guard let me = tree.first(where: { $0.fileID == id }) else { return .notThis }
        if !recursive { return tree.count > 1 ? .notEmpty : .go(etag: me.etag) }
        // Blocked items are never deleted because of what happens here, also not with their folder.
        if let b = Self.blockedBelow(tree, folderID: id, root: root, blocklist: blocklist) { return .blocked(b) }
        if let u = unknownBelow(tree, folderID: id) { return .unseen(u) }
        return .go(etag: me.etag)
    }

    /// Where macOS has an item whose move out of a folder is not on the server yet, when that folder is deleted.
    enum MovedItem { case outside, inside, gone, unknown }
    enum MoveAnswer { case drop, wait, refuse, refuseOnce }

    /// `drop`: the item went back into the folder, and the deletion is about it as well. `gone`: macOS says it has no such
    /// item. Apple does not say when it does, so that is no proof that the user deleted it (a deletion would come as one
    /// and end the note). `refuseOnce`: the folder comes back with what the server has in it and the note is
    /// forgotten, so that a second deletion of it goes through.
    static func moveAnswer(_ place: MovedItem, age: Double) -> MoveAnswer {
        switch place {
        case .inside: return .drop
        case .outside: return age < moveWait ? .wait : .refuse
        case .gone, .unknown: return age < moveWait ? .wait : .refuseOnce
        }
    }

    /// What becomes of an item that a listing did not have.
    enum MissingFate { case wait, unfreeze, keepHere, hold, remove }

    /// `undecided`: the server would not say. `blocked`: frozen by the block list. `unblocked`: just taken off it.
    /// `counted`: it was in the list that was looked at as a whole; one that came later waits for the next check.
    static func fate(undecided: Bool, blocked: Bool, unblocked: Bool, counted: Bool, check: RemovalCheck) -> MissingFate {
        if undecided { return .wait }
        if blocked { return .unfreeze }
        if unblocked { return .keepHere }
        if !counted { return .wait }
        if case .hold = check { return .hold }
        return .remove
    }

    /// What a check does when a folder could not be listed. `gone`: marked missing. `refused`: no permission, left as it
    /// is. `stop`: it is about the server or the login, not this folder. `ask`: only when the server is well otherwise
    /// is it this folder's trouble. `later`: this folder at the next check.
    enum ListingTrouble { case gone, refused, stop, ask, later }

    static func trouble(_ e: DAVError) -> ListingTrouble {
        switch e {
        case .notFound: return .gone
        case .forbidden: return .refused
        case .unauthorized, .cancelled, .unreachable: return .stop
        case .busy: return .ask
        default: return .later
        }
    }

    /// The answer to macOS for an item that is not at its path on the (healthy) server. `noSuchItem` removes it here:
    /// only for a frozen one, which no check looks for. `again`: the next check finds out where it is. `cannotSync`:
    /// no check can, the server does not let this account list the folder; macOS keeps the item and stops asking.
    enum NotThere { case noSuchItem, again, cannotSync }

    static func notThere(blocked: Bool, folderRefused: Bool) -> NotThere {
        blocked ? .noSuchItem : folderRefused ? .cannotSync : .again
    }

    /// The server refuses a rename for good: the item gets its old name back here.
    static func refusesRename(_ e: DAVError) -> Bool {
        switch e {
        case .forbidden: return true
        case .http(let code): return DAVError.refusesForGood(code)
        default: return false
        }
    }

    // MARK: - What the user is told (menu and Settings → History)

    static let noticeKinds = ["onlyHere", "deleteRefused", "renameRefused"]

    /// The newest notices of the last day, for the menu.
    func notices(now: Double = Date().timeIntervalSince1970, limit: Int = 3) -> [HistoryRecord] {
        Array(history(limit: 100).filter { Self.noticeKinds.contains($0.kind) && now - $0.at < 86400 }.prefix(limit))
    }
}

// MARK: - Where the server has a file now

extension WebDAV {
    /// Nextcloud's search for a file ID in the account's files (not in its trash).
    static func findBody(fileID: String, userID: String) -> Data {
        func xml(_ s: String) -> String {
            s.replacingOccurrences(of: "&", with: "&amp;").replacingOccurrences(of: "<", with: "&lt;").replacingOccurrences(of: ">", with: "&gt;")
        }
        return Data("""
        <?xml version="1.0" encoding="UTF-8"?>
        <d:searchrequest xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:basicsearch>\
        <d:select><d:prop><oc:fileid/><d:getetag/></d:prop></d:select>\
        <d:from><d:scope><d:href>/files/\(xml(userID))</d:href><d:depth>infinity</d:depth></d:scope></d:from>\
        <d:where><d:eq><d:prop><oc:fileid/></d:prop><d:literal>\(xml(fileID))</d:literal></d:eq></d:where>\
        <d:orderby/></d:basicsearch></d:searchrequest>
        """.utf8)
    }

    /// The server paths of the item with this file ID, none when the account has no such item. One request, 30 s at most.
    func find(fileID: String) async throws -> [String] {
        let (d, h) = try await send(makeRequest("SEARCH", Config.server.appendingPathComponent("remote.php/dav/"),
                                                headers: ["Content-Type": "text/xml; charset=utf-8"],
                                                body: Self.findBody(fileID: fileID, userID: Config.userID), timeout: 30))
        try Self.check(h.statusCode, [207])
        return try PropfindParser.parse(d).filter { $0.fileID == fileID }.map(\.path)
    }
}
