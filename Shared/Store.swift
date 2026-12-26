import Foundation
import SQLite3
import FileProvider

private let SQLITE_TRANSIENT = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

enum DBError: Error { case open(String), sql(String) }

/// Tiny SQLite wrapper. One connection per process, guarded by a recursive lock.
final class SQLite {
    private var db: OpaquePointer?
    let lock = NSRecursiveLock()

    convenience init(url: URL) throws { try self.init(path: url.path) }

    /// `path` ":memory:": a database in memory only (Store.scratch).
    init(path: String) throws {
        let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX
        guard sqlite3_open_v2(path, &db, flags, nil) == SQLITE_OK else {
            throw DBError.open(String(cString: sqlite3_errmsg(db)))
        }
        sqlite3_busy_timeout(db, 5000)
        try exec("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-512; PRAGMA temp_store=MEMORY;")
    }

    deinit { sqlite3_close(db) }

    func exec(_ sql: String) throws {
        lock.lock(); defer { lock.unlock() }
        var err: UnsafeMutablePointer<CChar>?
        if sqlite3_exec(db, sql, nil, nil, &err) != SQLITE_OK {
            let msg = err.map { String(cString: $0) } ?? "?"
            sqlite3_free(err)
            throw DBError.sql(msg)
        }
    }

    private func prepare(_ sql: String, _ args: [Any?]) throws -> OpaquePointer? {
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK else {
            throw DBError.sql(String(cString: sqlite3_errmsg(db)) + " in " + sql)
        }
        for (i, a) in args.enumerated() {
            let idx = Int32(i + 1)
            switch a {
            case nil: sqlite3_bind_null(stmt, idx)
            case let v as Int: sqlite3_bind_int64(stmt, idx, Int64(v))
            case let v as Int64: sqlite3_bind_int64(stmt, idx, v)
            case let v as Bool: sqlite3_bind_int64(stmt, idx, v ? 1 : 0)
            case let v as Double: sqlite3_bind_double(stmt, idx, v)
            case let v as String: sqlite3_bind_text(stmt, idx, v, -1, SQLITE_TRANSIENT)
            case let v as Data: _ = v.withUnsafeBytes { sqlite3_bind_blob(stmt, idx, $0.baseAddress, Int32(v.count), SQLITE_TRANSIENT) }
            default: sqlite3_bind_text(stmt, idx, "\(a!)", -1, SQLITE_TRANSIENT)
            }
        }
        return stmt
    }

    /// Inside a transaction (`tx`), under `lock`: the first statement that failed. Most callers ignore a failed
    /// statement (`try?`), so the transaction keeps the failure itself: see `tx`.
    private var inTx = false
    private var txFailure: Error?

    /// Under `lock`. Before a statement: after a failure inside a transaction nothing else runs. SQLite ends the
    /// transaction by itself on some errors (disk full, I/O), and what came after would be written one by one.
    private func txCheck() throws {
        if inTx, let e = txFailure { throw e }
    }

    /// Under `lock`. Remembers a statement's failure for the transaction it ran in.
    private func txNote(_ e: Error) -> Error {
        if inTx, txFailure == nil { txFailure = e }
        return e
    }

    func run(_ sql: String, _ args: [Any?] = []) throws {
        lock.lock(); defer { lock.unlock() }
        try txCheck()
        do {
            let stmt = try prepare(sql, args)
            defer { sqlite3_finalize(stmt) }
            let rc = sqlite3_step(stmt)
            guard rc == SQLITE_DONE || rc == SQLITE_ROW else { throw DBError.sql(String(cString: sqlite3_errmsg(db))) }
        } catch { throw txNote(error) }
    }

    func rows(_ sql: String, _ args: [Any?] = []) throws -> [[Any?]] {
        lock.lock(); defer { lock.unlock() }
        try txCheck()
        do { return try readRows(sql, args) } catch { throw txNote(error) }
    }

    private func readRows(_ sql: String, _ args: [Any?]) throws -> [[Any?]] {
        let stmt = try prepare(sql, args)
        defer { sqlite3_finalize(stmt) }
        var out: [[Any?]] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_DONE { break }
            guard rc == SQLITE_ROW else { throw DBError.sql(String(cString: sqlite3_errmsg(db))) }
            let n = sqlite3_column_count(stmt)
            var row: [Any?] = []
            row.reserveCapacity(Int(n))
            for c in 0..<n {
                switch sqlite3_column_type(stmt, c) {
                case SQLITE_INTEGER: row.append(sqlite3_column_int64(stmt, c))
                case SQLITE_FLOAT: row.append(sqlite3_column_double(stmt, c))
                case SQLITE_TEXT: row.append(String(cString: sqlite3_column_text(stmt, c)))
                case SQLITE_BLOB:
                    let n = Int(sqlite3_column_bytes(stmt, c))
                    row.append(n > 0 ? Data(bytes: sqlite3_column_blob(stmt, c), count: n) : Data())
                default: row.append(nil)
                }
            }
            out.append(row)
        }
        return out
    }

    /// A transaction. Inside another one (this thread holds the lock) the body simply joins it: SQLite has no nested
    /// BEGIN, and the error ("cannot start a transaction within a transaction") would drop the body's writes.
    ///
    /// All or nothing, also when the body ignores a statement's error. The store's writes are `try?` nearly
    /// everywhere, so until 4.5.17 a transaction in which one statement failed (disk full, an I/O error, a damaged
    /// page) was committed with the rest: an item deleted without the tombstone that tells macOS, a listing applied
    /// in part, a change number used without its change. Now the first failure stops every later statement of the
    /// transaction, the transaction is rolled back and `tx` throws that error.
    func tx<T>(_ body: () throws -> T) throws -> T {
        lock.lock(); defer { lock.unlock() }
        if inTx || sqlite3_get_autocommit(db) == 0 { return try body() }
        try exec("BEGIN IMMEDIATE")
        inTx = true; txFailure = nil
        defer { inTx = false; txFailure = nil }
        do {
            let r = try body()
            if let e = txFailure { throw e }
            try exec("COMMIT")
            return r
        } catch {
            try? exec("ROLLBACK")
            throw error
        }
    }
}

/// Server item as stored locally.
struct ItemRecord {
    var id: String
    var parent: String?
    var name: String
    var isDir: Bool
    var etag: String
    var size: Int64
    var mtime: Double
    var perms: String
    var listedEtag: String?   // folders: ETag when children were last listed (nil = never listed)
    var pinned: Bool
    var missing: Bool         // not seen in its parent's last listing; resolved at the end of a poll
    var seq: Int64            // change sequence (sync anchor)
    var touched: Double       // time of last local operation (protects against stale listings)
    var materialized = false  // on disk (downloaded file / enumerated folder), from the system's materialized set
    var lazy = false          // user chose "Keep Only in Cloud" (overrides a pinned parent folder)
    /// Not 0: a server listing (not an operation of this Mac) brought this item, a file's current version, or its
    /// place in this folder, and macOS has not been handed that change yet (the number is its `seq`; see
    /// `cameFromServer`, `Store.markShown`). The Mac's user can't have seen it, so a folder deletion must not take
    /// it along (`Store.unknownBelow`).
    var unseen: Int64 = 0

    /// A server listing recorded this item as new for macOS (call after `seq` is set).
    mutating func cameFromServer() { unseen = seq }
}

struct OpRecord {
    var id: String, name: String, kind: String, state: String, done: Int64, total: Int64, error: String?, updated: Double
}

/// Shared metadata database in the App Group container.
final class Store {
    static let rootID = NSFileProviderItemIdentifier.rootContainer.rawValue
    let db: SQLite
    private let fileNumber: Int?

    /// Without the App Group container, `Config.dbURL` is a path in the temporary directory: opening it there made an
    /// empty database (a new generation, so macOS's anchors expired and everything was re-synced). The default
    /// location therefore fails without the container, and the extension's storeFailure path answers with errors.
    init(url: URL = Config.dbURL) throws {
        if url == Config.dbURL, !Config.hasContainer { throw DBError.open("App Group container unavailable") }
        db = try SQLite(url: url)
        fileNumber = (try? FileManager.default.attributesOfItem(atPath: url.path)[.systemFileNumber]) as? Int
        try migrate()
    }

    private init(memory: Void) throws {
        db = try SQLite(path: ":memory:")
        fileNumber = nil
        try migrate()
    }

    /// An empty database in memory, for a process whose real one can't be opened (SyncEngine.storeFailure): it holds
    /// the place, nothing is answered from it. Opening one in memory fails only without memory.
    static func scratch() -> Store {
        do { return try Store(memory: ()) } catch { fatalError("no in-memory database: \(error)") }
    }

    /// True if the database file was deleted or replaced since this connection was opened.
    var isReplaced: Bool {
        let now = (try? FileManager.default.attributesOfItem(atPath: Config.dbURL.path)[.systemFileNumber]) as? Int
        return now != fileNumber
    }

    /// Number of item records.
    func itemCount() -> Int {
        Int((try? db.rows("SELECT COUNT(*) FROM items"))?.first?.first as? Int64 ?? 0)
    }

    /// Rows in `items` of the database file at `path`, nil if it can't be read (corrupt, not a database).
    private static func itemCount(atPath path: String) -> Int? {
        guard let db = try? SQLite(path: path),
              let r = try? db.rows("SELECT COUNT(*) FROM items"), let n = r.first?.first as? Int64 else { return nil }
        return Int(n)
    }

    /// Starts over with an empty database. A database with items is never deleted: it is renamed to
    /// `cloudsync.sqlite.bak-YYYYMMDD-HHmmss` (with its `-wal` and `-shm`, so it opens as it was). One without any
    /// items row (a launch with nothing synced yet) is deleted: backing it up would, after a few wipes, push the one
    /// real backup out. Five backups are kept; when there are more, the ones with the fewest items go first (the
    /// oldest among equals), so the backup with the most items is never pruned. A file that can't be read counts as
    /// a backup (kept, but the first to be pruned). Returns false, with the database where it was, if the rename
    /// (or delete) failed.
    @discardableResult
    static func wipe(dbURL: URL = Config.dbURL, now: Date = Date()) -> Bool {
        let fm = FileManager.default
        guard fm.fileExists(atPath: dbURL.path) else { return true }
        if itemCount(atPath: dbURL.path) == 0 {
            do { try fm.removeItem(at: dbURL) } catch { return false }
            for ext in ["-wal", "-shm"] { try? fm.removeItem(atPath: dbURL.path + ext) }
            return true
        }
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX"); f.dateFormat = "yyyyMMdd-HHmmss"
        var tag = f.string(from: now), n = 1
        while fm.fileExists(atPath: dbURL.path + ".bak-" + tag) { n += 1; tag = f.string(from: now) + "-\(n)" }
        do { try fm.moveItem(atPath: dbURL.path, toPath: dbURL.path + ".bak-" + tag) } catch { return false }
        for ext in ["-wal", "-shm"] where fm.fileExists(atPath: dbURL.path + ext) {
            try? fm.moveItem(atPath: dbURL.path + ext, toPath: dbURL.path + ".bak-" + tag + ext)
        }
        let dir = dbURL.deletingLastPathComponent(), base = dbURL.lastPathComponent + ".bak-"
        let backups = ((try? fm.contentsOfDirectory(atPath: dir.path)) ?? [])
            .filter { $0.hasPrefix(base) && !$0.hasSuffix("-wal") && !$0.hasSuffix("-shm") }.sorted()
        if backups.count > 5 {
            // (count, name) ascending: fewest items first, the oldest first among equals (names sort by time).
            let ranked = backups.map { (count: itemCount(atPath: dir.appendingPathComponent($0).path) ?? -1, name: $0) }
                .sorted { ($0.count, $0.name) < ($1.count, $1.name) }
            for old in ranked.prefix(backups.count - 5) {
                for ext in ["", "-wal", "-shm"] { try? fm.removeItem(at: dir.appendingPathComponent(old.name + ext)) }
            }
        }
        return true
    }

    private func migrate() throws {
        try db.exec("""
        CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE IF NOT EXISTS items (
          id TEXT PRIMARY KEY, parent TEXT, name TEXT NOT NULL, isdir INTEGER NOT NULL,
          etag TEXT NOT NULL DEFAULT '', size INTEGER NOT NULL DEFAULT 0, mtime REAL NOT NULL DEFAULT 0,
          perms TEXT NOT NULL DEFAULT '', listed_etag TEXT, pinned INTEGER NOT NULL DEFAULT 0,
          missing INTEGER NOT NULL DEFAULT 0, seq INTEGER NOT NULL DEFAULT 0, touched REAL NOT NULL DEFAULT 0);
        CREATE INDEX IF NOT EXISTS items_parent ON items(parent);
        CREATE INDEX IF NOT EXISTS items_seq ON items(seq);
        CREATE TABLE IF NOT EXISTS tombstones (id TEXT PRIMARY KEY, parent TEXT, seq INTEGER NOT NULL, at REAL NOT NULL);
        CREATE INDEX IF NOT EXISTS tomb_seq ON tombstones(seq);
        CREATE TABLE IF NOT EXISTS skipped (path TEXT PRIMARY KEY, parent TEXT NOT NULL, origin TEXT NOT NULL, at REAL NOT NULL);
        CREATE INDEX IF NOT EXISTS skipped_parent ON skipped(parent);
        CREATE TABLE IF NOT EXISTS ops (id TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL, state TEXT NOT NULL,
          done INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, error TEXT, updated REAL NOT NULL);
        CREATE TABLE IF NOT EXISTS keeps (id TEXT PRIMARY KEY, until REAL NOT NULL);
        CREATE TABLE IF NOT EXISTS history (at REAL NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL, error TEXT);
        CREATE INDEX IF NOT EXISTS history_at ON history(at);
        CREATE TABLE IF NOT EXISTS frozen_gone (id TEXT PRIMARY KEY, at REAL NOT NULL);
        CREATE TABLE IF NOT EXISTS moves (id TEXT PRIMARY KEY, target TEXT NOT NULL, at REAL NOT NULL);
        CREATE TABLE IF NOT EXISTS unblocked (id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS held (id TEXT PRIMARY KEY, path TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS removals (at REAL NOT NULL, n INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS left_there (id TEXT PRIMARY KEY, at REAL NOT NULL, dropped INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS reused (id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS sent (path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL, at REAL NOT NULL);
        CREATE TABLE IF NOT EXISTS hashes (id TEXT NOT NULL, etag TEXT NOT NULL, size INTEGER NOT NULL, hash TEXT NOT NULL,
          data TEXT, at REAL NOT NULL, PRIMARY KEY (id, etag));
        INSERT OR IGNORE INTO meta(key, value) VALUES ('seq', '0');
        INSERT OR IGNORE INTO meta(key, value) VALUES ('tomb_floor', '0');
        INSERT OR IGNORE INTO meta(key, value) VALUES ('bytes_up', '0');
        INSERT OR IGNORE INTO meta(key, value) VALUES ('bytes_down', '0');
        INSERT OR IGNORE INTO meta(key, value) VALUES ('files_up', '0');
        INSERT OR IGNORE INTO meta(key, value) VALUES ('files_down', '0');
        """)
        try db.run("INSERT OR IGNORE INTO meta(key, value) VALUES ('generation', ?)", [UUID().uuidString])
        let columns = try db.rows("PRAGMA table_info(items)").compactMap { $0[1] as? String }
        if !columns.contains("materialized") {
            try db.exec("ALTER TABLE items ADD COLUMN materialized INTEGER NOT NULL DEFAULT 0")
        }
        if !columns.contains("lazy") {
            try db.exec("ALTER TABLE items ADD COLUMN lazy INTEGER NOT NULL DEFAULT 0")
        }
        // 4.5.18: server changes macOS has not been handed yet (ItemRecord.unseen). Rows from before are 0: shown.
        if !columns.contains("unseen") {
            try db.exec("ALTER TABLE items ADD COLUMN unseen INTEGER NOT NULL DEFAULT 0")
        }
        // 4.5.13: where a content hash comes from. 1 = the Mac is known to have held that version (uploaded by it, the
        // same bytes as its file, or macOS listed it with that version); 0 = handed to macOS by a download, which macOS
        // may drop. Rows from before are 0: they still recognise known bytes, but no longer make a re-import an edit.
        let hashColumns = try db.rows("PRAGMA table_info(hashes)").compactMap { $0[1] as? String }
        if !hashColumns.contains("onmac") {
            try db.exec("ALTER TABLE hashes ADD COLUMN onmac INTEGER NOT NULL DEFAULT 0")
        }
        // Only the few pinned items: pinnedBacklog() starts from them without scanning the whole table.
        try db.exec("CREATE INDEX IF NOT EXISTS items_pinned ON items(pinned) WHERE pinned = 1")
    }

    // MARK: - Meta

    func meta(_ key: String) -> String? {
        (try? db.rows("SELECT value FROM meta WHERE key = ?", [key]))?.first?.first as? String
    }

    func setMeta(_ key: String, _ value: String?) {
        if let value {
            try? db.run("INSERT INTO meta(key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value", [key, value])
        } else {
            try? db.run("DELETE FROM meta WHERE key = ?", [key])
        }
    }

    // MARK: Whose database this is

    /// The user ID of the account this database belongs to. nil: not written down yet (a new database, or one from
    /// before 4.5.18).
    var account: String? { meta("account").flatMap { $0.isEmpty ? nil : $0 } }

    func setAccount(_ id: String) { if !id.isEmpty { setMeta("account", id) } }

    /// A database from before 4.5.18 has its root and no account written down: it is the account's that is signed
    /// in now (`current`). A database without a root is nobody's yet (SyncEngine.ensureRoot writes the account
    /// down with the root). Returns the account, nil when there is none yet. A write that fails changes the
    /// answer not: the caller works for `current`, and the next start writes it down.
    @discardableResult
    func adoptAccount(current: String) -> String? {
        if let a = account { return a }
        guard !current.isEmpty, item(Store.rootID) != nil else { return nil }
        setAccount(current)
        return account ?? current
    }

    var generation: String { meta("generation") ?? "" }
    var currentSeq: Int64 { Int64(meta("seq") ?? "0") ?? 0 }
    var tombFloor: Int64 { Int64(meta("tomb_floor") ?? "0") ?? 0 }

    /// Reserves the next change sequence number. Call inside a transaction.
    ///
    /// A number that can't be read is never taken for 0. Until 4.5.17 it was: the next number was 1 again, below
    /// the anchor macOS holds, so the changes written with it were never sent. Now the failed read fails the
    /// caller's transaction (`SQLite.tx`); outside one nothing is written and the number stays as it is.
    func nextSeq() -> Int64 {
        (try? db.tx { () -> Int64 in
            let rows = try db.rows("SELECT value FROM meta WHERE key = 'seq'")
            let next = (Int64(rows.first?.first as? String ?? "0") ?? 0) + 1
            try db.run("INSERT INTO meta(key, value) VALUES ('seq', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                       [String(next)])
            return next
        }) ?? currentSeq
    }

    // MARK: - Items

    private static let cols = "id, parent, name, isdir, etag, size, mtime, perms, listed_etag, pinned, missing, seq, touched, materialized, lazy, unseen"

    /// What macOS is told of: not what is missing, but for the items that stay until the user agrees (`held`).
    private static let told = "(missing = 0 OR id IN (SELECT id FROM held))"

    private static func record(_ r: [Any?]) -> ItemRecord {
        ItemRecord(id: r[0] as? String ?? "", parent: r[1] as? String, name: r[2] as? String ?? "",
                   isDir: (r[3] as? Int64 ?? 0) != 0, etag: r[4] as? String ?? "", size: r[5] as? Int64 ?? 0,
                   mtime: (r[6] as? Double) ?? Double(r[6] as? Int64 ?? 0), perms: r[7] as? String ?? "",
                   listedEtag: r[8] as? String, pinned: (r[9] as? Int64 ?? 0) != 0, missing: (r[10] as? Int64 ?? 0) != 0,
                   seq: r[11] as? Int64 ?? 0, touched: (r[12] as? Double) ?? Double(r[12] as? Int64 ?? 0),
                   materialized: (r[13] as? Int64 ?? 0) != 0, lazy: (r[14] as? Int64 ?? 0) != 0, unseen: r[15] as? Int64 ?? 0)
    }

    func item(_ id: String) -> ItemRecord? {
        (try? db.rows("SELECT \(Self.cols) FROM items WHERE id = ?", [id]))?.first.map(Self.record)
    }

    /// `item`, but a read that fails throws. For the answers to macOS that "no such row" decides (SyncEngine.lookup):
    /// with `item` a database that could not be read (locked for over 5 s, an I/O error, a damaged file) looked like
    /// one that does not have the item.
    func itemChecked(_ id: String) throws -> ItemRecord? {
        try db.rows("SELECT \(Self.cols) FROM items WHERE id = ?", [id]).first.map(Self.record)
    }

    func children(of id: String, includeMissing: Bool = false) -> [ItemRecord] {
        let sql = "SELECT \(Self.cols) FROM items WHERE parent = ?" + (includeMissing ? "" : " AND missing = 0") + " ORDER BY name"
        return ((try? db.rows(sql, [id])) ?? []).map(Self.record)
    }

    /// `children`, but a read that fails throws. For a folder's content as macOS is told it (SyncEngine.shown): an
    /// empty answer from a database that could not be read would say "this folder is empty", and macOS would remove
    /// what it has in it.
    func childrenChecked(of id: String) throws -> [ItemRecord] {
        try db.rows("SELECT \(Self.cols) FROM items WHERE parent = ? AND \(Self.told) ORDER BY name", [id]).map(Self.record)
    }

    func upsert(_ r: ItemRecord) {
        try? db.run("""
        INSERT INTO items(\(Self.cols)) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
        ON CONFLICT(id) DO UPDATE SET parent=excluded.parent, name=excluded.name, isdir=excluded.isdir, etag=excluded.etag,
          size=excluded.size, mtime=excluded.mtime, perms=excluded.perms, listed_etag=excluded.listed_etag,
          pinned=excluded.pinned, missing=excluded.missing, seq=excluded.seq, touched=excluded.touched,
          materialized=excluded.materialized, lazy=excluded.lazy, unseen=excluded.unseen
        """, [r.id, r.parent, r.name, r.isDir, r.etag, r.size, r.mtime, r.perms, r.listedEtag, r.pinned, r.missing, r.seq,
              r.touched, r.materialized, r.lazy, r.unseen])
    }

    /// The record for an entry the server just answered with, below `parentID`. What only this Mac knows about the
    /// item is kept from `old` (its record so far): pinned, "Keep Only in Cloud" (dropped until 4.5.17: a folder kept
    /// only in the cloud inside a pinned one went back to "always on this Mac" after a rename or an edit), on disk,
    /// the listing state. `local`: the entry is the result of this Mac's own operation (macOS made that version);
    /// else it is the server's, and when it is a new item, a file at another ETag or an item from another folder it
    /// is marked as not yet handed to macOS (`unseen`).
    static func record(for e: DAVEntry, parentID: String, old: ItemRecord?, local: Bool, listed: String?, seq: Int64,
                       now: Double = Date().timeIntervalSince1970) -> ItemRecord {
        var r = ItemRecord(id: e.fileID, parent: parentID, name: e.name, isDir: e.isDirectory, etag: e.etag,
                           size: e.size, mtime: e.mtime, perms: e.permissions,
                           listedEtag: listed ?? old?.listedEtag, pinned: old?.pinned ?? false, missing: false,
                           seq: seq, touched: local ? now : (old?.touched ?? 0),
                           materialized: local || (old?.materialized ?? false), lazy: old?.lazy ?? false)
        if !local {
            r.unseen = old?.unseen ?? 0
            if old == nil || old?.parent != parentID || (!e.isDirectory && old?.etag != e.etag) { r.cameFromServer() }
        }
        return r
    }

    /// macOS was handed these records (an enumeration's answer): their server changes are no longer unseen. A record
    /// that changed again meanwhile keeps its mark (the number is compared).
    func markShown(_ records: [ItemRecord]) {
        let marked = records.filter { $0.unseen != 0 }
        guard !marked.isEmpty else { return }
        try? db.tx { for r in marked { try db.run("UPDATE items SET unseen = 0 WHERE id = ? AND unseen = ?", [r.id, r.unseen]) } }
    }

    /// Unseen items below a folder get a new change number, so the next answer to macOS carries them again and
    /// clears their mark. For a refused folder deletion: a mark that was never cleared (its write failed, or macOS
    /// dropped that answer) would else refuse the deletion for good. Returns how many.
    @discardableResult
    func resendUnseen(below folderID: String) -> Int {
        (try? db.tx { () -> Int in
            let ids = tree(of: folderID).filter { $0.r.unseen != 0 }.map(\.r.id)
            guard !ids.isEmpty else { return 0 }
            let seq = nextSeq()
            for id in ids { try db.run("UPDATE items SET seq = ?, unseen = ? WHERE id = ?", [seq, seq, id]) }
            return ids.count
        }) ?? 0
    }

    /// Path relative to the sync root ("" for the root), or nil if the chain is broken.
    func relPath(of id: String) -> String? {
        (try? relPathChecked(of: id)) ?? nil
    }

    /// `relPath`, but a read that fails throws (as `itemChecked`). For the answers to macOS that "no path" decides:
    /// with `relPath` a database that could not be read looked like an item that is not below the root any more,
    /// and the caller answered "no such item" (macOS removes its copy) or took a deletion for done.
    func relPathChecked(of id: String) throws -> String? {
        var parts: [String] = []
        var cur = id
        for _ in 0..<512 {
            if cur == Self.rootID { return parts.reversed().joined(separator: "/") }
            guard let r = try itemChecked(cur), let p = r.parent else { return nil }
            parts.append(r.name)
            cur = p
        }
        return nil
    }

    /// Deepest folder level the recursive queries walk (as relPath). A parent cycle (two folders moved into each
    /// other on the server, seen in two listings) made them run for ever with the database lock held.
    static let maxDepth = 512

    // MARK: - Download state (Finder badges)

    func materializedIDs() -> Set<String> {
        Set(((try? db.rows("SELECT id FROM items WHERE materialized = 1")) ?? []).compactMap { $0[0] as? String })
    }

    func setMaterialized(_ ids: [String], _ value: Bool) {
        for id in ids { try? db.run("UPDATE items SET materialized = ? WHERE id = ?", [value, id]) }
    }

    /// Re-reports items to the system (their badge changed).
    func bump(_ ids: [String], seq: Int64) {
        for id in ids { try? db.run("UPDATE items SET seq = ? WHERE id = ?", [seq, id]) }
    }

    func ancestors(of id: String) -> [String] {
        var out: [String] = []
        var cur = item(id)?.parent
        while let p = cur, p != Self.rootID, out.count < 512 {
            out.append(p)
            cur = item(p)?.parent
        }
        return out
    }

    /// Pinned itself or through a parent folder, unless "Keep Only in Cloud" was chosen on the way up.
    func isEffectivelyPinned(_ r: ItemRecord) -> Bool {
        var cur: ItemRecord? = r
        var n = 0
        while let c = cur, n < 512 {
            if c.lazy { return false }
            if c.pinned { return true }
            guard let p = c.parent, p != Self.rootID else { return false }
            cur = item(p)
            n += 1
        }
        return false
    }

    /// "Keep Only in Cloud" was chosen on the item or a folder above it (and not undone by a pin in between).
    func isInCloudOnlyFolder(_ r: ItemRecord) -> Bool {
        var cur: ItemRecord? = r
        var n = 0
        while let c = cur, n < 512 {
            if c.lazy { return true }
            if c.pinned { return false }
            guard let p = c.parent, p != Self.rootID else { return false }
            cur = item(p)
            n += 1
        }
        return false
    }

    /// Files below a folder, how many are downloaded, and how many sub-folders were never opened.
    func folderStats(_ id: String) -> (files: Int, localFiles: Int, cloudDirs: Int) {
        let r = (try? db.rows("""
        WITH RECURSIVE d(id, isdir, mat, lvl) AS (
          SELECT id, isdir, materialized, 0 FROM items WHERE parent = ? AND missing = 0
          UNION ALL
          SELECT i.id, i.isdir, i.materialized, d.lvl + 1 FROM items i JOIN d ON i.parent = d.id
          WHERE i.missing = 0 AND d.lvl < \(Store.maxDepth))
        SELECT COALESCE(SUM(isdir = 0), 0), COALESCE(SUM(isdir = 0 AND mat = 1), 0), COALESCE(SUM(isdir = 1 AND mat = 0), 0) FROM d
        """, [id]))?.first
        return (Int(r?[0] as? Int64 ?? 0), Int(r?[1] as? Int64 ?? 0), Int(r?[2] as? Int64 ?? 0))
    }

    /// Files still to download for "Always Keep on This Mac": not on disk (materialized = 0) below a pinned item,
    /// down to any "Keep Only in Cloud" folder; a pinned item further down starts its own count. Includes frozen
    /// (block-listed) items the Mac already has: the system downloads those too. Leaves out frozen items that are no
    /// longer on this Mac (frozen_gone, found by the app's FrozenCleanup): nothing will download them. The system
    /// schedules these a few at a time, so its own progress doesn't know about most of them. Walks every pinned folder
    /// (about 0.1 s for 100,000 items): callers cache it (PinnedBacklog). nil if the database can't answer.
    func pinnedBacklog() -> Int? { pinnedCounts()?.left }

    /// Files in "Always Keep on This Mac" folders (the same set as pinnedBacklog): on the Mac (materialized: the
    /// green check) and still to come. The menu's bar is "on the Mac / all" for those folders.
    func pinnedCounts() -> (onMac: Int, left: Int)? {
        guard let r = try? db.rows("""
        WITH RECURSIVE \(Self.pinnedTree)
        SELECT COALESCE(SUM(isdir = 0 AND mat = 1), 0), COALESCE(SUM(isdir = 0 AND mat = 0), 0) FROM d
        """), let row = r.first, row.count >= 2 else { return nil }
        return (Int(row[0] as? Int64 ?? 0), Int(row[1] as? Int64 ?? 0))
    }

    /// Ids of files in "Always Keep on This Mac" folders that are not on the Mac yet (at most `limit`), for the app's
    /// download pump. nil if the database can't answer.
    func pinnedMissing(limit: Int) -> [String]? {
        (try? db.rows("""
        WITH RECURSIVE \(Self.pinnedTree)
        SELECT id FROM d WHERE isdir = 0 AND mat = 0 LIMIT ?
        """, [limit]))?.compactMap { $0[0] as? String }
    }

    private static let pinnedTree = """
        d(id, isdir, mat, lvl) AS (
          SELECT id, isdir, materialized, 0 FROM items WHERE pinned = 1 AND lazy = 0 AND missing = 0
            AND id NOT IN (SELECT id FROM frozen_gone)
          UNION ALL
          SELECT i.id, i.isdir, i.materialized, d.lvl + 1 FROM items i JOIN d ON i.parent = d.id
          WHERE i.missing = 0 AND i.pinned = 0 AND i.lazy = 0 AND d.lvl < \(Store.maxDepth)
            AND i.id NOT IN (SELECT id FROM frozen_gone))
        """

    // MARK: - Frozen (block-listed) items no longer on this Mac (App/FrozenCleanup.swift)

    /// Tops of frozen subtrees that are gone from this Mac but may still be on the server. Kept as they are (4.4.6:
    /// the block list never deletes), only left out of pinnedBacklog. Replaced as a whole by every cleanup run.
    func setFrozenGone(_ ids: [String]) {
        try? db.tx {
            try db.run("DELETE FROM frozen_gone")
            let now = Date().timeIntervalSince1970
            for id in ids { try db.run("INSERT OR REPLACE INTO frozen_gone(id, at) VALUES (?, ?)", [id, now]) }
        }
    }

    func frozenGoneIDs() -> Set<String> {
        Set(((try? db.rows("SELECT id FROM frozen_gone")) ?? []).compactMap { $0[0] as? String })
    }

    /// Forgets an item and everything below it. Without `reportTop` nothing is reported to the system, so macOS
    /// deletes nothing (the same as forgetIfBlocked). With `reportTop` (a frozen item gone from this Mac and from the
    /// server, FrozenCleanup) the top alone gets a tombstone: macOS still holds the whole subtree, and without a
    /// deletion from our side it never finished deleting it (2026-12-04: `_wk` stuck for hours, its files listed as
    /// "waiting to upload"). One tombstone is enough: the system removes what is below a deleted folder itself.
    /// The folders above are re-reported (their badges counted the forgotten items). Returns how many records went.
    @discardableResult
    func forgetSubtree(_ id: String, reportTop: Bool = false) -> Int {
        guard id != Self.rootID, let top = item(id) else { return 0 }
        let base = relPath(of: id)
        let above = ancestors(of: id)
        let tree = "WITH RECURSIVE t(id, lvl) AS (SELECT ?, 0 UNION ALL SELECT i.id, t.lvl + 1 FROM items i JOIN t ON i.parent = t.id WHERE t.lvl < \(Store.maxDepth)) "
        return (try? db.tx { () -> Int in
            let n = Int(try db.rows(tree + "SELECT COUNT(DISTINCT id) FROM t", [id]).first?.first as? Int64 ?? 0)
            for table in ["frozen_gone", "hashes", "keeps", "items"] {     // items last: `t` walks it
                try db.run(tree + "DELETE FROM \(table) WHERE id IN (SELECT id FROM t)", [id])
            }
            if let base { removeSkipped(under: base) }
            let seq = nextSeq()
            bump(above, seq: seq)
            if reportTop {
                try db.run("INSERT OR REPLACE INTO tombstones(id, parent, seq, at) VALUES (?,?,?,?)",
                           [id, top.parent, seq, Date().timeIntervalSince1970])
            }
            return n
        }) ?? 0
    }

    /// Reports the deletion of an item the database no longer has (no record, no tombstone) but macOS still holds:
    /// a frozen subtree that 4.4.8 forgot without a tombstone (FrozenCleanup.ghosts). False if the item is known.
    @discardableResult
    func reportGhostDeleted(_ id: String, parent: String?) -> Bool {
        guard id != Self.rootID else { return false }
        return (try? db.tx { () -> Bool in
            guard item(id) == nil, tombstoneTime(id) == nil else { return false }
            try db.run("INSERT INTO tombstones(id, parent, seq, at) VALUES (?,?,?,?)",
                       [id, parent, nextSeq(), Date().timeIntervalSince1970])
            return true
        }) ?? false
    }

    /// Item id for a path relative to the sync root.
    func id(forRel rel: String) -> String? {
        var cur = Self.rootID
        for name in rel.split(separator: "/").map(String.init) {
            guard let next = (try? db.rows("SELECT id FROM items WHERE parent = ? AND name = ?", [cur, name]))?.first?.first as? String
            else { return nil }
            cur = next
        }
        return cur
    }

    /// All items below (and including) `id`, with their relative paths.
    func subtree(of id: String) -> [(id: String, path: String, isDir: Bool)] {
        let base = relPath(of: id) ?? ""
        let rows = (try? db.rows("""
        WITH RECURSIVE t(id, path, isdir, lvl) AS (
          SELECT id, ?, isdir, 0 FROM items WHERE id = ?
          UNION ALL
          SELECT i.id, CASE WHEN t.path = '' THEN i.name ELSE t.path || '/' || i.name END, i.isdir, t.lvl + 1
          FROM items i JOIN t ON i.parent = t.id WHERE t.lvl < \(Store.maxDepth))
        SELECT id, path, isdir FROM t
        """, [base, id])) ?? []
        return rows.map { ($0[0] as? String ?? "", $0[1] as? String ?? "", ($0[2] as? Int64 ?? 0) != 0) }
    }

    /// Every item below `id` (not `id` itself, not missing ones) with its path from the sync root. For folder zips.
    func tree(of id: String) -> [(r: ItemRecord, rel: String)] {
        guard let base = relPath(of: id) else { return [] }
        let cols = Self.cols.split(separator: ",").map { "i." + $0.trimmingCharacters(in: .whitespaces) }.joined(separator: ", ")
        let rows = (try? db.rows("""
        WITH RECURSIVE t(id, path, lvl) AS (
          SELECT id, CASE WHEN ? = '' THEN name ELSE ? || '/' || name END, 0 FROM items WHERE parent = ? AND missing = 0
          UNION ALL
          SELECT i.id, t.path || '/' || i.name, t.lvl + 1 FROM items i JOIN t ON i.parent = t.id
          WHERE i.missing = 0 AND t.lvl < \(Store.maxDepth))
        SELECT \(cols), t.path FROM t JOIN items i ON i.id = t.id
        """, [base, base, id])) ?? []
        return rows.map { (Self.record($0), $0.last as? String ?? "") }     // the path is the column after the record's
    }

    /// Folders below `id` (and `id`) whose last listing is older than their known ETag: the database is catching up.
    func staleFolders(under id: String) -> Int {
        let r = try? db.rows("""
        WITH RECURSIVE t(id, lvl) AS (SELECT ?, 0 UNION ALL SELECT i.id, t.lvl + 1 FROM items i JOIN t ON i.parent = t.id
          WHERE i.isdir = 1 AND t.lvl < \(Store.maxDepth))
        SELECT COUNT(DISTINCT i.id) FROM items i JOIN t ON i.id = t.id
        WHERE i.isdir = 1 AND i.listed_etag IS NOT NULL AND i.listed_etag != i.etag
        """, [id])
        return Int(r?.first?.first as? Int64 ?? 0)
    }

    /// Removes an item and its descendants. With `tombstone`, records deletions for the working set.
    /// Block-list entries ("skipped") below it go too: what they counted is gone with the folder.
    func deleteSubtree(_ id: String, tombstone: Bool, seq: Int64) {
        if id != Self.rootID, let base = relPath(of: id) { removeSkipped(under: base) }
        for e in subtree(of: id) {
            let parent = item(e.id)?.parent
            try? db.run("DELETE FROM items WHERE id = ?", [e.id])
            try? db.run("DELETE FROM hashes WHERE id = ?", [e.id])
            if tombstone {
                try? db.run("INSERT OR REPLACE INTO tombstones(id, parent, seq, at) VALUES (?,?,?,?)",
                            [e.id, parent, seq, Date().timeIntervalSince1970])
            }
        }
    }

    func tombstoneTime(_ id: String) -> Double? {
        (try? db.rows("SELECT at FROM tombstones WHERE id = ?", [id]))?.first?.first as? Double
    }

    func removeTombstone(_ id: String) { try? db.run("DELETE FROM tombstones WHERE id = ?", [id]) }

    func markMissing(_ id: String) { try? db.run("UPDATE items SET missing = 1 WHERE id = ?", [id]) }

    func missingItems() -> [ItemRecord] {
        ((try? db.rows("SELECT \(Self.cols) FROM items WHERE missing = 1")) ?? []).map(Self.record)
    }

    /// Listed folders whose known ETag differs from the ETag of their last listing.
    func dirtyFolders() -> [ItemRecord] {
        ((try? db.rows("SELECT \(Self.cols) FROM items WHERE isdir = 1 AND missing = 0 AND listed_etag IS NOT NULL AND listed_etag != etag")) ?? []).map(Self.record)
    }

    /// Changes after `since` (up to `upTo`), optionally limited to one parent.
    func changes(since: Int64, upTo: Int64, parent: String?) -> (updated: [ItemRecord], deleted: [String]) {
        var sql = "SELECT \(Self.cols) FROM items WHERE seq > ? AND seq <= ? AND missing = 0 AND id != ?"
        var args: [Any?] = [since, upTo, Self.rootID]
        if let parent { sql += " AND parent = ?"; args.append(parent) }
        let updated = ((try? db.rows(sql, args)) ?? []).map(Self.record)
        var tsql = "SELECT id FROM tombstones WHERE seq > ? AND seq <= ?"
        var targs: [Any?] = [since, upTo]
        if let parent { tsql += " AND parent = ?"; targs.append(parent) }
        let deleted = ((try? db.rows(tsql, targs)) ?? []).compactMap { $0[0] as? String }
        return (updated, deleted)
    }

    /// One page of changes after the cursor (seq, id), up to `upTo`, sorted by (seq, id): updates and deletions
    /// together. Paging keeps every enumerateChanges answer small (FileProvider aborts the extension when one is too big).
    /// A read that fails throws. Until 4.5.17 it was an empty page: macOS was told "no changes up to here", its
    /// anchor moved on, and the changes it was never sent stayed unknown to it until the items changed again.
    func changesPage(afterSeq: Int64, afterID: String?, upTo: Int64, parent: String?, limit: Int) throws
        -> (updated: [ItemRecord], deleted: [String], last: (seq: Int64, id: String)?, more: Bool) {
        let after = afterID == nil ? "seq > ?" : "(seq > ? OR (seq = ? AND id > ?))"
        var afterArgs: [Any?] = afterID == nil ? [afterSeq] : [afterSeq, afterSeq, afterID]
        if let parent { afterArgs.append(parent) }
        let par = parent == nil ? "" : " AND parent = ?"
        let sql = """
            SELECT seq, id, 0 FROM items WHERE missing = 0 AND id != ? AND seq <= ? AND \(after)\(par)
            UNION ALL
            SELECT seq, id, 1 FROM tombstones WHERE seq <= ? AND \(after)\(par)
            ORDER BY 1, 2 LIMIT ?
            """
        let args: [Any?] = [Self.rootID, upTo] + afterArgs + [upTo] + afterArgs + [limit + 1]
        let rows = try db.rows(sql, args)
        let more = rows.count > limit
        var updated: [ItemRecord] = [], deleted: [String] = []
        var last: (Int64, String)?
        for row in rows.prefix(limit) {
            guard let seq = row[0] as? Int64, let id = row[1] as? String else { continue }
            last = (seq, id)
            if (row[2] as? Int64) == 1 { deleted.append(id) } else if let r = try itemChecked(id) { updated.append(r) }
        }
        return (updated, deleted, last.map { (seq: $0.0, id: $0.1) }, more)
    }

    /// One page of every item (the working set's first listing), in the order of the table's rows. `token`: nil for
    /// the first page, else the `next` of the page before; `next` is nil after the last page.
    ///
    /// The token names the last row sent ("r<rowid>"), not a count. With a count (LIMIT/OFFSET, until 4.5.17) every
    /// item deleted or marked missing while macOS paged moved the rest up by one, and as many items of the next page
    /// were never sent: macOS did not know them until they changed. A row keeps its number for as long as the item
    /// lives, so a page starts where the last one ended whatever happened in between. A plain number is a token
    /// from before this change (an enumeration that was under way during the update): its row is looked up once.
    /// A read that fails throws: an empty page would end the listing as if it were complete.
    func itemsPage(token: Data?, limit: Int) throws -> (items: [ItemRecord], next: Data?) {
        var after: Int64 = 0
        if let token, let s = String(data: token, encoding: .utf8) {
            if s.hasPrefix("r"), let row = Int64(s.dropFirst()) {
                after = row
            } else if let offset = Int(s), offset > 0 {
                let r = try db.rows("SELECT rowid FROM items WHERE id != ? AND missing = 0 ORDER BY rowid LIMIT 1 OFFSET ?",
                                    [Self.rootID, offset - 1])
                after = r.first?.first as? Int64 ?? Int64.max      // past the end: nothing left
            }
        }
        let rows = try db.rows("SELECT rowid, \(Self.cols) FROM items WHERE rowid > ? AND id != ? AND \(Self.told) ORDER BY rowid LIMIT ?",
                               [after, Self.rootID, limit])
        let last = rows.last?.first as? Int64
        return (rows.map { Self.record(Array($0.dropFirst())) }, rows.count == limit ? last.map { Data("r\($0)".utf8) } : nil)
    }

    /// Forgets tombstones older than 30 days; anchors older than them become expired.
    /// One transaction: with the tombstones gone and the floor not written (two separate writes until 4.5.17), an
    /// old anchor was still taken, and macOS never heard of the deletions between it and the floor.
    func pruneTombstones(now: Double = Date().timeIntervalSince1970) {
        let cutoff = now - 30 * 86400
        try? db.tx {
            guard let maxSeq = try db.rows("SELECT MAX(seq) FROM tombstones WHERE at < ?", [cutoff]).first?.first as? Int64 else { return }
            let floor = Int64(try db.rows("SELECT value FROM meta WHERE key = 'tomb_floor'").first?.first as? String ?? "0") ?? 0
            try db.run("INSERT INTO meta(key, value) VALUES ('tomb_floor', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                       [String(max(maxSeq, floor))])
            try db.run("DELETE FROM tombstones WHERE at < ?", [cutoff])
        }
    }

    // MARK: - Content hashes (what the Mac's copy of a file holds)
    //
    // SHA-256 of the bytes the Mac got for (or sent as) a server version, so the extension can tell a real local
    // edit from macOS handing back bytes it already has. A table rather than a column: keyed by version, the last
    // few kept, because the system's base version can lag behind the newest download.
    // `data`: app-mode .live files only, a hash of the saved data block (tells stale data from a page-code edit).

    // `onMac`: the Mac is known to have held these bytes as that version (see migrate). A download handed to macOS
    // is not: macOS drops downloads (2026-12: while it re-imported), and the file on disk stays the older version.

    struct HashRecord { var etag: String, size: Int64, hash: String, data: String?, onMac: Bool = false }

    func setContentHash(_ id: String, etag: String, size: Int64, hash: String, data: String?, onMac: Bool) {
        guard !etag.isEmpty else { return }
        // One commit for both statements (this runs for every file downloaded or uploaded).
        try? db.tx {
        // The same bytes recorded again (a download of a version this Mac uploaded) keep what was known.
        try db.run("""
        INSERT INTO hashes(id, etag, size, hash, data, at, onmac) VALUES (?,?,?,?,?,?,?)
        ON CONFLICT(id, etag) DO UPDATE SET size = excluded.size, data = excluded.data, at = excluded.at,
          onmac = CASE WHEN hash = excluded.hash THEN MAX(onmac, excluded.onmac) ELSE excluded.onmac END,
          hash = excluded.hash
        """, [id, etag, size, hash, data, Date().timeIntervalSince1970, onMac])
        try db.run("""
        DELETE FROM hashes WHERE id = ? AND rowid NOT IN
          (SELECT rowid FROM hashes WHERE id = ? ORDER BY at DESC, rowid DESC LIMIT 8)
        """, [id, id])
        }
    }

    /// Newest first.
    func contentHashes(_ id: String) -> [HashRecord] {
        ((try? db.rows("SELECT etag, size, hash, data, onmac FROM hashes WHERE id = ? ORDER BY at DESC, rowid DESC", [id])) ?? []).map {
            HashRecord(etag: $0[0] as? String ?? "", size: $0[1] as? Int64 ?? -1, hash: $0[2] as? String ?? "", data: $0[3] as? String,
                       onMac: ($0[4] as? Int64 ?? 0) != 0)
        }
    }

    /// macOS holds these versions (the base version of a change): their hashes are the Mac's. Not fed from the materialized
    /// listing (4.5.15): the version it shows is the newest macOS knows, not necessarily what is on the disk.
    func confirmOnMac(_ versions: [String: String]) {
        guard !versions.isEmpty else { return }
        try? db.tx {
            for (id, etag) in versions where !etag.isEmpty {
                try db.run("UPDATE hashes SET onmac = 1 WHERE id = ? AND etag = ? AND onmac = 0", [id, etag])
            }
        }
    }

    // MARK: - Skipped (block list)

    func addSkipped(path: String, parent: String, origin: String) {
        try? db.run("INSERT OR REPLACE INTO skipped(path, parent, origin, at) VALUES (?,?,?,?)",
                    [path, parent, origin, Date().timeIntervalSince1970])
    }

    func clearSkipped(parent: String, origin: String) {
        try? db.run("DELETE FROM skipped WHERE parent = ? AND origin = ?", [parent, origin])
    }

    func removeSkipped(path: String) { try? db.run("DELETE FROM skipped WHERE path = ?", [path]) }

    /// Entries for `base` itself and everything below it.
    func removeSkipped(under base: String) {
        guard !base.isEmpty else { return }
        try? db.run("DELETE FROM skipped WHERE path = ? OR instr(path, ?) = 1 OR parent = ? OR instr(parent, ?) = 1",
                    [base, base + "/", base, base + "/"])
    }

    func skipped() -> [(path: String, parent: String, origin: String)] {
        ((try? db.rows("SELECT path, parent, origin FROM skipped")) ?? []).map {
            ($0[0] as? String ?? "", $0[1] as? String ?? "", $0[2] as? String ?? "")
        }
    }

    func skippedCount() -> Int {
        Int((try? db.rows("SELECT COUNT(*) FROM skipped"))?.first?.first as? Int64 ?? 0)
    }

    // MARK: - Ops (pending / in-flight work shown in the menu)

    func opBegin(_ id: String, name: String, kind: String, total: Int64) {
        try? db.run("INSERT OR REPLACE INTO ops(id, name, kind, state, done, total, error, updated) VALUES (?,?,?,'active',0,?,NULL,?)",
                    [id, name, kind, total, Date().timeIntervalSince1970])
    }

    func opProgress(_ id: String, done: Int64) {
        try? db.run("UPDATE ops SET done = ?, updated = ? WHERE id = ?", [done, Date().timeIntervalSince1970, id])
    }

    func opWaiting(_ id: String, error: String) {
        try? db.run("UPDATE ops SET state = 'waiting', error = ?, updated = ? WHERE id = ?", [error, Date().timeIntervalSince1970, id])
    }

    func opRemove(_ id: String) { try? db.run("DELETE FROM ops WHERE id = ?", [id]) }

    /// One entry (Transfers.end runs for every file: not the whole table each time).
    func op(_ id: String) -> OpRecord? {
        ((try? db.rows("SELECT id, name, kind, state, done, total, error, updated FROM ops WHERE id = ?", [id])) ?? []).first.map {
            OpRecord(id: $0[0] as? String ?? "", name: $0[1] as? String ?? "", kind: $0[2] as? String ?? "",
                     state: $0[3] as? String ?? "", done: $0[4] as? Int64 ?? 0, total: $0[5] as? Int64 ?? 0,
                     error: $0[6] as? String, updated: $0[7] as? Double ?? 0)
        }
    }

    func ops() -> [OpRecord] {
        ((try? db.rows("SELECT id, name, kind, state, done, total, error, updated FROM ops ORDER BY updated DESC")) ?? []).map {
            OpRecord(id: $0[0] as? String ?? "", name: $0[1] as? String ?? "", kind: $0[2] as? String ?? "",
                     state: $0[3] as? String ?? "", done: $0[4] as? Int64 ?? 0, total: $0[5] as? Int64 ?? 0,
                     error: $0[6] as? String, updated: $0[7] as? Double ?? 0)
        }
    }

    /// Drops ops nobody retried for a while (e.g. the file was deleted while offline) and failed downloads.
    func pruneOps(olderThan age: TimeInterval) {
        try? db.run("DELETE FROM ops WHERE state = 'waiting' AND (updated < ? OR id LIKE 'download:%')",
                    [Date().timeIntervalSince1970 - age])
    }

    /// At extension start nothing can be running yet.
    func clearActiveOps() { try? db.run("DELETE FROM ops WHERE state = 'active'") }

    func addBytes(up: Int64, down: Int64) {
        guard up != 0 || down != 0 else { return }
        try? db.run("UPDATE meta SET value = CAST(value AS INTEGER) + ? WHERE key = 'bytes_up'", [up])
        try? db.run("UPDATE meta SET value = CAST(value AS INTEGER) + ? WHERE key = 'bytes_down'", [down])
    }

    /// One more file finished (the menu's overall progress counts from these).
    func addFinishedFile(download: Bool, count: Int = 1) {
        try? db.run("UPDATE meta SET value = CAST(value AS INTEGER) + ? WHERE key = ?", [count, download ? "files_down" : "files_up"])
    }

    func fileCounters() -> (up: Int, down: Int) {
        (Int(meta("files_up") ?? "0") ?? 0, Int(meta("files_down") ?? "0") ?? 0)
    }

    func byteCounters() -> (up: Int64, down: Int64) {
        (Int64(meta("bytes_up") ?? "0") ?? 0, Int64(meta("bytes_down") ?? "0") ?? 0)
    }

    // MARK: - Keep on this Mac (pin), optionally for a limited time

    /// "Always Keep on This Mac" (pinned) or "Keep Only in Cloud". `until` > 0: unpin and evict after that time.
    /// Used by the extension (Finder actions) and the app ("Keep on This Mac for…").
    /// `keepRows`: leave the items' rows in `keeps` (the end of a temporary keep, until the eviction is done:
    /// see `forgetKeeps`).
    /// Throws when the database can't be written (nothing is changed then): the caller tells the user or tries
    /// again. Until 4.5.17 the failure was dropped, and Finder's action looked done with nothing kept or freed.
    func setKeep(_ ids: [String], pinned: Bool, until: Double = 0, keepRows: Bool = false) throws {
        try db.tx {
            let seq = nextSeq()
            for id in ids {
                let was = item(id).map(isEffectivelyPinned) ?? false
                if var r = item(id) { r.pinned = pinned; r.lazy = !pinned; r.seq = seq; upsert(r) }
                let now = item(id).map(isEffectivelyPinned) ?? false
                // Descendants show the "always on this Mac" badge only through a pinned folder: re-report them
                // only when that changes. Re-reporting a big folder (10,000+ items) on every click queues work
                // in the system for minutes and delays every Finder badge. Download changes re-report the
                // affected items themselves (applyMaterialized).
                bump((was != now ? subtree(of: id).map(\.id) : [id]) + ancestors(of: id), seq: seq)
                if pinned && until > 0 {
                    try db.run("INSERT OR REPLACE INTO keeps(id, until) VALUES (?, ?)", [id, until])
                } else if !keepRows {
                    try db.run("DELETE FROM keeps WHERE id = ?", [id])
                }
            }
        }
    }

    /// The eviction after a temporary keep is done: the rows can go. (Not before: the extension is often stopped
    /// within seconds, and a row deleted first left the files on the Mac for good.)
    func forgetKeeps(_ ids: [String]) {
        try? db.tx { for id in ids { try db.run("DELETE FROM keeps WHERE id = ? AND until <= ?", [id, Date().timeIntervalSince1970]) } }
    }

    /// Temporary keeps whose time is up.
    func expiredKeeps(now: Double = Date().timeIntervalSince1970) -> [String] {
        ((try? db.rows("SELECT id FROM keeps WHERE until <= ?", [now])) ?? []).compactMap { $0[0] as? String }
    }

    // MARK: - Offline file names

    /// Folders whose contents were never listed (for "Offline file names").
    func unlistedFolders(limit: Int) -> [ItemRecord] {
        ((try? db.rows("SELECT \(Self.cols) FROM items WHERE isdir = 1 AND missing = 0 AND listed_etag IS NULL LIMIT ?",
                       [limit])) ?? []).map(Self.record)
    }

    /// Folders at or below `id` that were never listed get an empty `listed_etag`: no longer "never listed" but "listed
    /// before the ETag known now", so the next poll lists them (dirtyFolders). For a folder deletion refused because the
    /// server has items below a folder this Mac never listed: after that listing they are known and a later delete can
    /// go through. Returns how many folders were marked.
    @discardableResult
    func markUnlistedForListing(under id: String) -> Int {
        let n = (try? db.rows("""
        WITH RECURSIVE t(id, lvl) AS (SELECT ?, 0 UNION ALL SELECT i.id, t.lvl + 1 FROM items i JOIN t ON i.parent = t.id
          WHERE i.isdir = 1 AND t.lvl < \(Store.maxDepth))
        SELECT COUNT(DISTINCT i.id) FROM items i JOIN t ON i.id = t.id WHERE i.isdir = 1 AND i.missing = 0 AND i.listed_etag IS NULL
        """, [id]))?.first?.first as? Int64 ?? 0
        guard n > 0 else { return 0 }
        try? db.run("""
        UPDATE items SET listed_etag = '' WHERE isdir = 1 AND missing = 0 AND listed_etag IS NULL AND id IN
          (WITH RECURSIVE t(id, lvl) AS (SELECT ?, 0 UNION ALL SELECT i.id, t.lvl + 1 FROM items i JOIN t ON i.parent = t.id
             WHERE i.isdir = 1 AND t.lvl < \(Store.maxDepth))
           SELECT id FROM t)
        """, [id])
        return Int(n)
    }

    // MARK: - History (Preferences → History)

    struct HistoryRecord: Identifiable {
        let id = UUID()
        var at: Double, kind: String, name: String, error: String?
    }

    func addHistory(kind: String, name: String, error: String?, at: Double = Date().timeIntervalSince1970) {
        try? db.run("INSERT INTO history(at, kind, name, error) VALUES (?,?,?,?)", [at, kind, name, error])
        try? db.run("DELETE FROM history WHERE at < (SELECT at FROM history ORDER BY at DESC LIMIT 1 OFFSET 499)")
    }

    func history(limit: Int = 500) -> [HistoryRecord] {
        ((try? db.rows("SELECT at, kind, name, error FROM history ORDER BY at DESC LIMIT ?", [limit])) ?? []).map {
            HistoryRecord(at: $0[0] as? Double ?? 0, kind: $0[1] as? String ?? "", name: $0[2] as? String ?? "",
                          error: $0[3] as? String)
        }
    }

    func clearHistory() { try? db.run("DELETE FROM history") }
}

// MARK: - Data safety checks (decisions kept here, without the server, so tools/meter-tests can run them)

extension Store {
    // MARK: Is the server's item the one, in the version, that this Mac knew?

    /// The version that a change of the system may replace or delete on the server (If-Match), or nil when none is
    /// known: then nothing may be replaced or deleted. An empty ETag sends no If-Match at all, and the request would
    /// take whatever is there. `unseen`: the recorded version is another device's that macOS was not handed yet, so
    /// without a base version from macOS it is not the one the change was made from.
    static func knownETag(base: Data, recorded: String, unseen: Bool) -> String? {
        let tag = expectedETag(base: base, recorded: unseen ? "" : recorded)
        return tag.isEmpty ? nil : tag
    }

    /// Where the server has an item that was renamed or moved here, by the file IDs at its old and its new path (nil:
    /// nothing there). `here`: at the old one, the MOVE may go out. `landed`: at the new one, an earlier MOVE got
    /// through and only its answer was lost. `elsewhere`: at neither; whatever is at the old path is not this item.
    enum MovePlace { case here, landed, elsewhere }

    static func movePlace(_ id: String, atOld: String?, atNew: String?) -> MovePlace {
        if atOld == id { return .here }
        return atNew == id ? .landed : .elsewhere
    }

    /// Whether a listing is that of the folder `folderID`; `me`: the listed folder's own entry. False: another folder has
    /// its name on the server by now. (The root is known by its place, not by its file ID.)
    static func isListing(of folderID: String, me: DAVEntry?) -> Bool {
        guard let me else { return false }
        return folderID == rootID || me.fileID == folderID
    }

    /// Before a folder is deleted: the same folder, and nothing in it changed since its ETag was `etag`. Nextcloud gives every
    /// folder above a change a new ETag.
    static func isUnchanged(_ now: DAVEntry, id: String, etag: String) -> Bool {
        now.isDirectory && now.fileID == id && now.etag == etag
    }

    /// `entries` without the files that a system makes by itself (.DS_Store), before a folder is deleted.
    static func withoutJunk(_ entries: [DAVEntry]) -> [DAVEntry] { entries.filter { !isJunk($0) } }

    /// The first item of `entries` (a listing below `folderID` at every level) that the block list has: the server's copy
    /// of such an item is never deleted from here. Nil when there is none. `root`: the server path of the sync root.
    static func blockedBelow(_ entries: [DAVEntry], folderID: String, root: String, blocklist: Blocklist) -> String? {
        entries.first { e in
            guard e.fileID != folderID, e.path.hasPrefix(root + "/") else { return false }
            return blocklist.isBlocked(String(e.path.dropFirst(root.count + 1)), isDirectory: e.isDirectory)
        }?.path
    }

    /// `id` is the folder `folderID` or below it.
    func isInside(_ id: String, folderID: String) -> Bool { id == folderID || ancestors(of: id).contains(folderID) }

    /// The folder that holds `id` is listed at the next check, whatever its ETag says.
    func relistFolder(of id: String) {
        guard let parent = item(id)?.parent else { return }
        try? db.run("UPDATE items SET listed_etag = '' WHERE id = ? AND isdir = 1", [parent])
    }

    // Moves made here that are not on the server yet. macOS sends the move of an item and the deletion of the folder it
    // was in as two calls, at the same time or one after the other, and the first can fail (server busy) while the
    // second gets through: the server then deleted the folder with the item in it.

    /// A deletion waits this long for a move out of the folder; then it is refused, and the folder stays.
    static let moveWait = 15 * 60.0

    /// The time of a note is that of the first try, so that a move which never gets through ends the waiting.
    func noteMove(_ id: String, to target: String, now: Double = Date().timeIntervalSince1970) throws {
        try db.run("INSERT INTO moves(id, target, at) VALUES (?,?,?) ON CONFLICT(id) DO UPDATE SET target = excluded.target",
                   [id, target, now])
    }

    func moveDone(_ id: String) { try? db.run("DELETE FROM moves WHERE id = ?", [id]) }

    /// An item that is below `folderID` on the server as far as known, and was moved out of it here. However old the note
    /// is: after days without the server, the deletion can still come before the move. What ends it: `moveAnswer`.
    func movingOut(of folderID: String) throws -> (id: String, at: Double)? {
        for row in try db.rows("SELECT id, target, at FROM moves ORDER BY at DESC") {
            guard let id = row[0] as? String, let target = row[1] as? String, let at = row[2] as? Double, id != folderID,
                  isInside(id, folderID: folderID), !isInside(target, folderID: folderID) else { continue }
            return (id, at)
        }
        return nil
    }

    /// The server took a rename or a move. `last`: the record from before it. A check that ran at the same time may have
    /// marked the item missing, or deleted it with all below it: it is back, and a folder is listed again.
    func recordMove(_ id: String, name: String, parent: String, last: ItemRecord,
                    now: Double = Date().timeIntervalSince1970) throws -> ItemRecord {
        try db.tx {
            let kept = item(id)
            var r = kept ?? last
            if kept == nil {
                if r.isDir { r.listedEtag = "" }
                removeTombstone(id)
            }
            r.name = name; r.parent = parent; r.missing = false
            r.touched = now; r.seq = nextSeq()
            upsert(r)
            moveDone(id)
            return r
        }
    }

    // Items just taken off the block list, until a whole check compared them with the server (SyncEngine.resolveMissing).

    func noteUnblocked(_ id: String) { try? db.run("INSERT OR IGNORE INTO unblocked(id) VALUES (?)", [id]) }
    func clearUnblocked() { try? db.run("DELETE FROM unblocked") }
    func unblockedIDs() -> Set<String> {
        Set(((try? db.rows("SELECT id FROM unblocked")) ?? []).compactMap { $0[0] as? String })
    }

    /// The server version a change from the system is based on: its base version's ETag, or `recorded` (the newest
    /// ETag here) for an item the system had before its first sync. Sent as If-Match, so a newer server version (saved
    /// by another device, seen by a poll) is never overwritten or deleted by a change made to an older one.
    static func expectedETag(base: Data, recorded: String) -> String {
        if base == NSFileProviderItemVersion.beforeFirstSyncComponent { return recorded }
        let tag = String(data: base, encoding: .utf8) ?? ""
        return tag.isEmpty ? recorded : tag
    }

    /// A re-imported file whose name the server has: what the Mac's bytes are, by content hash (never by size).
    /// `same`: the server's version. `stale`: an older version this Mac had (a download dropped while macOS rebuilt
    /// its records): not an edit, the server's newer version must not be overwritten by it. `edit`: the server's
    /// version was on this Mac (onMac: uploaded by it, or macOS listed it) and the bytes differ: a local edit of it.
    /// `unknown`: no such record. A version only handed to macOS by a download is not enough: the download may have
    /// been dropped, and the file is then an edit of an older version (sent as an edit, it would replace another
    /// device's newer one): the caller keeps both.
    enum ReimportMatch { case same, stale, edit, unknown }

    static func reimportMatch(localHash: String, serverETag: String, known: [HashRecord]) -> ReimportMatch {
        if known.contains(where: { $0.etag == serverETag && $0.hash == localHash }) { return .same }
        if known.contains(where: { $0.etag != serverETag && $0.hash == localHash }) { return .stale }
        return known.contains(where: { $0.etag == serverETag && $0.onMac }) ? .edit : .unknown
    }

    /// Same file only if both content hashes are known and equal: a size, or a size and a date, never decides.
    static func sameContent(local: String?, server: String?) -> Bool {
        guard let local, let server, !local.isEmpty else { return false }
        return local == server
    }

    /// "Upload to Cloud" (App/Uploader.swift): the name is taken on the server; is it this very file, uploaded by an
    /// earlier run (resuming)? Only if the size and the modification second match: the uploader sends X-OC-Mtime, so
    /// its own uploads carry the source's date. The same size alone skipped an edited file that kept its size as
    /// "already there", and the server kept the old version. Anything else: both are kept.
    static func alreadyUploaded(serverSize: Int64, serverMtime: Double, size: Int64, mtime: Date?) -> Bool {
        guard serverSize == size, let mtime else { return false }
        return Int64(serverMtime) == Int64(mtime.timeIntervalSince1970)
    }

    /// A folder deletion (deleteOnServer): true when everything the server has below the folder is known here in that
    /// very folder (files at the same ETag), so the Mac has seen it all and the deletion may go ahead. `entries`: a
    /// listing of the folder at every level (the folder itself included; see listingRecursed, listByLevels): a
    /// sub-folder is accepted without looking at its ETag, its contents are checked one by one.
    func knowsAll(_ entries: [DAVEntry], below folderID: String) -> Bool {
        unknownBelow(entries, folderID: folderID) == nil
    }

    /// The first item of `entries` (a listing below `folderID` at every level) that this Mac doesn't have as it is:
    /// unknown, changed (a file at another ETag), or known elsewhere (moved in on the server). Nil when there is none.
    /// A folder this Mac never listed, or a sub-folder it never listed, is no exception (it was until 4.5.14: deleted
    /// as a whole, with everything another device put in it): the server's listing of it must be empty or hold only
    /// items known here. A new empty folder has nothing below it and is deleted at once.
    ///
    /// Known here is not enough: a server check may have recorded another device's new item (or a file's new version)
    /// a moment ago, before macOS was handed it. Until 4.5.17 a folder deletion that ran in between (the usual order
    /// after the Mac was offline: the check first, then the deletions that waited) took that item along, though
    /// nobody on this Mac had seen it. Such an item (`unseen`) refuses the deletion like an unknown one.
    func unknownBelow(_ entries: [DAVEntry], folderID: String) -> String? {
        for e in entries where e.fileID != folderID {
            if !e.fileID.isEmpty, let r = item(e.fileID), !r.missing,
               r.parent == folderID || ancestors(of: r.id).contains(folderID) {
                if r.unseen != 0 { return e.path + " (new on the server, not shown on this Mac yet)" }
                if e.isDirectory || r.etag == e.etag { continue }
                return e.path + " (changed on the server)"
            }
            return e.path
        }
        return nil
    }

    /// Whether a Depth-infinity answer for the folder `folderID` really went below its first level. Sabre (Nextcloud)
    /// answers with Depth 1 when infinity is turned off, and then everything inside the sub-folders is missing from
    /// it. True when some entry is inside a sub-folder of the answer, or there is no sub-folder at all; false when
    /// sub-folders came without anything inside them (empty, or not listed: can't tell, so the caller lists them).
    static func listingRecursed(_ entries: [DAVEntry], folderID: String) -> Bool {
        guard entries.contains(where: { $0.fileID == folderID }) else { return false }
        let subfolders = Set(entries.filter { $0.isDirectory && $0.fileID != folderID }.map(\.path))
        if subfolders.isEmpty { return true }
        return entries.contains { e in
            guard let slash = e.path.lastIndex(of: "/") else { return false }
            return subfolders.contains(String(e.path[..<slash]))
        }
    }

    /// Everything below the folder at `path` (id `folderID`, its own entry included), folder by folder with Depth 1
    /// (`list`), as App/ZipTests.swift lists when infinity is off. Each sub-folder's own entry must have the ETag its
    /// parent's listing gave it: a folder that changed while it was walked, or vanished (404), gives nil, and so does
    /// a tree of more than `maxFolders` folders (the caller refuses the deletion). Errors of the top folder's listing
    /// are thrown (404: the folder is gone); errors of a sub-folder's other than 404 too.
    static func listByLevels(_ path: String, folderID: String, maxFolders: Int = 2000,
                             list: (String) async throws -> [DAVEntry]) async throws -> [DAVEntry]? {
        var out: [DAVEntry] = []
        var todo: [(path: String, id: String, etag: String?)] = [(path, folderID, nil)]
        var listed = 0
        while let f = todo.popLast() {
            listed += 1
            if listed > maxFolders { return nil }
            let entries: [DAVEntry]
            do { entries = try await list(f.path) } catch DAVError.notFound where f.etag != nil { return nil }
            guard let me = entries.first(where: { $0.fileID == f.id }) else { return nil }
            if let etag = f.etag, me.etag != etag { return nil }
            if f.etag == nil { out.append(me) }
            for e in entries where e.fileID != f.id {
                if e.fileID.isEmpty || e.fileID == folderID { return nil }
                out.append(e)
                if e.isDirectory { todo.append((e.path, e.fileID, e.etag)) }
            }
        }
        return out
    }

    /// An item marked missing that the server still has (resolveMissing): shown again with a new sequence number, so
    /// the system hears of it and of what changed meanwhile (`e`, the server's answer, refreshes the record).
    /// Throws when the write fails: the item is then still marked missing, and the caller must not go on to
    /// delete it as "gone from the server" (SyncEngine.resolveMissing).
    func restoreMissing(_ id: String, from e: DAVEntry) throws {
        try db.tx {
            let seq = nextSeq()
            // A file that also changed on the server meanwhile: that version is new for macOS (see `unseen`).
            try db.run("""
                UPDATE items SET missing = 0, seq = ?, unseen = CASE WHEN isdir = 0 AND etag != ? THEN ? ELSE unseen END,
                  etag = ?, size = ?, mtime = ?, perms = ? WHERE id = ?
                """, [seq, e.etag, seq, e.etag, e.size, e.mtime, e.permissions, id])
        }
    }
}
