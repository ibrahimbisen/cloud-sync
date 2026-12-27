//! What the app knows about the server: one row per file or folder (SQLite in %LOCALAPPDATA%\CloudSync).
//! `listed` = the folder's children exist as placeholders on this PC, so remote changes inside it
//! must be applied locally. `local_id` = the NTFS id of the item's local copy when the app last saw it: with it
//! the next start can tell where a file went that was removed while the app was closed (census.rs).

//!
//! Tables of their own hold the changes that wait for the server (`Noted`), the parts of big uploads that were broken
//! off, the items that were taken off the block list and are still to be compared (`unsure`), what happened lately and
//! what needs the user (feed.rs). An older version does not look at them.

use std::collections::HashSet;

use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::{
    dav::{Entry, Parts},
    feed::{Did, Event, Problem, Unsaved, MOST_RECENT},
};

/// A deletion or rename made on this PC that the server does not know yet. The paths are those of this PC at that
/// moment, "/"-separated; `id` is the server's id of the item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "camelCase")]
pub enum Noted {
    /// `replaced`: the file whose place it took (its server id, its NTFS id).
    /// `local_id`: its own NTFS id, by which it is found whatever the folders above it are called by now.
    Rename {
        from: String,
        to: String,
        id: String,
        replaced: Option<(String, i64)>,
        #[serde(default)]
        local_id: Option<i64>,
    },
    /// `local_id`: its NTFS id, when Windows named it.
    /// `guess`: see `Work::DeleteFile`.
    DeleteFile {
        path: String,
        id: String,
        #[serde(default)]
        local_id: Option<i64>,
        #[serde(default)]
        guess: bool,
    },
    DeleteDirectory { path: String, id: String, local_id: i64 },
    MovedOut { path: String, id: String, local_id: i64 },
}

pub struct Store {
    db: Connection,
    /// Items with another name on the server: they go along with the rows.
    pub names: crate::dav::Names,
}

pub fn parent_of(rel: &str) -> &str {
    rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("")
}

pub fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    pub e: Entry,
    pub listed: bool,
    pub local_id: Option<i64>,
}

fn item(r: &Row) -> rusqlite::Result<Item> {
    Ok(Item {
        e: Entry {
            path: r.get(0)?,
            id: r.get(1)?,
            etag: r.get(2)?,
            is_dir: r.get::<_, i64>(3)? != 0,
            size: r.get::<_, i64>(4)? as u64,
            mtime: r.get(5)?,
        },
        listed: r.get::<_, i64>(6)? != 0,
        local_id: r.get(7)?,
    })
}

const COLS: &str = "path, id, etag, isdir, size, mtime, listed, local_id";

/// The item ?1 and everything below it. ("0" is the character after "/": this way the index finds them. Before, each
/// delete and rename looked at every row.)
const AT_OR_BELOW: &str = "(path = ?1 OR (path > ?1 || '/' AND path < ?1 || '0'))";

impl Store {
    pub fn open() -> anyhow::Result<Store> {
        Self::open_at(&crate::config::data_dir().join("cloudsync.sqlite"))
    }

    /// A damaged database is put aside, and a new one begins: the app fills it from the folder and the server, as when it
    /// is lost. (A deletion that still waited for the server is lost with it, and the item comes back.) Before, the start
    /// failed for good, or every check of the server did, until somebody deleted the file by hand.
    fn open_at(file: &std::path::Path) -> anyhow::Result<Store> {
        match Self::open_sound(file) {
            Err(e) if is_damaged(&e) => {
                let aside = set_aside(file).context("the database is damaged, and can't be put aside")?;
                crate::logf!("the database is damaged ({e:#}); a new one begins, and the old one is kept as {}", aside.display());
                Self::open_sound(file)
            }
            r => r,
        }
    }

    fn open_sound(file: &std::path::Path) -> anyhow::Result<Store> {
        let db = Connection::open(file)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        // (Half a second for 450,000 items.)
        let sound: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        anyhow::ensure!(sound == "ok", Damaged(sound));
        Self::prepare(db)
    }

    fn prepare(db: Connection) -> anyhow::Result<Store> {
        // (Without the limit the log of SQLite stays as big as it ever was: 126 MB after a sign-out with 450,000 items.)
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA journal_size_limit=16777216;
             CREATE TABLE IF NOT EXISTS items(path TEXT PRIMARY KEY, parent TEXT NOT NULL, id TEXT NOT NULL,
               etag TEXT NOT NULL, isdir INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
               listed INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS items_parent ON items(parent);
             CREATE INDEX IF NOT EXISTS items_id ON items(id);
             CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )?;
        Self::add_column(&db, "local_id")?;
        Self::add_column(&db, "hides")?;
        Self::add_removals(&db)?;
        Self::add_window(&db)?;
        let store = Store { db, names: Default::default() };
        store.drop_what_an_older_version_left()?;
        store.drop_old_parts(chrono::Utc::now().timestamp() - crate::dav::PARTS_LIVE)?;
        Ok(store)
    }

    /// The sign-out of a version before 4.6 empties only `items` and `meta`. When it ran in between, the other tables are
    /// those of the account before: its changes that waited, and the names of its files in the list of the window.
    fn drop_what_an_older_version_left(&self) -> rusqlite::Result<()> {
        if self.meta(MARK)?.is_some() {
            return Ok(());
        }
        self.at_once(|| {
            self.db.execute_batch("DELETE FROM removals; DELETE FROM journal; DELETE FROM parts; DELETE FROM unsure; DELETE FROM recent; DELETE FROM problems;")?;
            self.set_meta(MARK, "1")
        })
    }

    /// A store that holds nothing and answers every question and every write with an error. It takes the place of
    /// the real one when the engine has ended: what is still under way then writes nothing any more.
    pub fn closed() -> rusqlite::Result<Store> {
        Ok(Store { db: Connection::open_in_memory()?, names: Default::default() })
    }

    /// A database made by an earlier version does not have every column yet.
    fn add_column(db: &Connection, name: &str) -> rusqlite::Result<()> {
        if !db.prepare("SELECT 1 FROM pragma_table_info('items') WHERE name = ?1")?.exists([name])? {
            db.execute_batch(&format!("ALTER TABLE items ADD COLUMN {name} INTEGER"))?;
        }
        Ok(())
    }

    /// How many items were removed here because the server no longer had them, and when (see `names::Removals`).
    fn add_removals(db: &Connection) -> rusqlite::Result<()> {
        db.execute_batch("CREATE TABLE IF NOT EXISTS removals(at INTEGER NOT NULL, n INTEGER NOT NULL)")
    }

    /// The tables that came with the window.
    fn add_window(db: &Connection) -> rusqlite::Result<()> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS journal(seq INTEGER PRIMARY KEY, data TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS parts(path TEXT PRIMARY KEY, data TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS unsure(path TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS recent(id INTEGER PRIMARY KEY, at INTEGER NOT NULL, did TEXT NOT NULL, path TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS problems(id INTEGER PRIMARY KEY, data TEXT NOT NULL);",
        )
    }

    /// All of `what`, or nothing of it.
    fn at_once(&self, what: impl FnOnce() -> rusqlite::Result<()>) -> rusqlite::Result<()> {
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        what().and_then(|()| self.db.execute_batch("COMMIT")).inspect_err(|_| {
            let _ = self.db.execute_batch("ROLLBACK");
        })
    }

    /// The changes that wait for the server, the oldest first. (One that can't be read is left out.)
    pub fn journal(&self) -> rusqlite::Result<Vec<(i64, Noted)>> {
        let mut s = self.db.prepare("SELECT seq, data FROM journal ORDER BY seq")?;
        let rows = s.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().filter_map(|(n, d)| Some((n, serde_json::from_str(&d).ok()?))).collect())
    }

    /// The highest number in the journal.
    pub fn journal_end(&self) -> rusqlite::Result<i64> {
        self.db.query_row("SELECT COALESCE(MAX(seq), 0) FROM journal", [], |r| r.get(0))
    }

    /// `done`: these changes have reached the server.
    pub fn note_changes(&self, new: &[(i64, Noted)], done: &[i64]) -> rusqlite::Result<()> {
        self.at_once(|| {
            for (seq, n) in new.iter().filter(|(seq, _)| !done.contains(seq)) {
                self.db.prepare_cached("INSERT OR REPLACE INTO journal(seq, data) VALUES (?1, ?2)")?.execute(params![seq, json(n)])?;
            }
            for seq in done {
                self.db.prepare_cached("DELETE FROM journal WHERE seq = ?1")?.execute([seq])?;
            }
            Ok(())
        })
    }

    pub fn forget_changes(&self, up_to: i64) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM journal WHERE seq <= ?1", [up_to])?;
        Ok(())
    }

    /// The parts of the file `rel` that are on the server already, from an upload that was broken off.
    pub fn parts(&self, rel: &str) -> rusqlite::Result<Option<Parts>> {
        let data: Option<String> = self.db.query_row("SELECT data FROM parts WHERE path = ?1", [rel], |r| r.get(0)).optional()?;
        Ok(data.and_then(|d| serde_json::from_str(&d).ok()))
    }

    pub fn set_parts(&self, rel: &str, parts: Option<&Parts>) -> rusqlite::Result<()> {
        match parts {
            Some(p) => self.db.execute("INSERT OR REPLACE INTO parts(path, data) VALUES (?1, ?2)", params![rel, json(p)])?,
            None => self.db.execute("DELETE FROM parts WHERE path = ?1", [rel])?,
        };
        Ok(())
    }

    /// Parts from before `at` (Unix seconds): the server has them no more.
    fn drop_old_parts(&self, at: i64) -> rusqlite::Result<()> {
        let mut s = self.db.prepare("SELECT path, data FROM parts")?;
        let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        for (path, _) in rows.iter().filter(|(_, d)| serde_json::from_str::<Parts>(d).ok().is_none_or(|p| p.at < at)) {
            self.set_parts(path, None)?;
        }
        Ok(())
    }

    /// The items (server paths) that were on the block list and are still to be compared with the server.
    pub fn unsure(&self) -> rusqlite::Result<HashSet<String>> {
        let mut s = self.db.prepare("SELECT path FROM unsure")?;
        let rows = s.query_map([], |r| r.get(0))?.collect();
        rows
    }

    pub fn add_unsure(&self, new: &[String]) -> rusqlite::Result<()> {
        self.at_once(|| self.insert_unsure(new))
    }

    fn insert_unsure(&self, new: &[String]) -> rusqlite::Result<()> {
        for path in new {
            self.db.prepare_cached("INSERT OR IGNORE INTO unsure(path) VALUES (?1)")?.execute([path])?;
        }
        Ok(())
    }

    pub fn drop_unsure(&self, path: &str) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM unsure WHERE path = ?1", [path])?;
        Ok(())
    }

    /// What happened lately (the newest first), and the problems.
    pub fn feed(&self) -> rusqlite::Result<(Vec<Event>, Vec<Problem>)> {
        let mut s = self.db.prepare("SELECT at, did, path FROM recent ORDER BY id DESC LIMIT ?1")?;
        let rows = s.query_map([MOST_RECENT as i64], |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?)))?.collect::<rusqlite::Result<Vec<(i64, String, String)>>>()?;
        let events = rows.into_iter().filter_map(|(at, did, rel)| Some(Event { did: serde_json::from_str::<Did>(&did).ok()?, rel, at })).collect();
        let mut s = self.db.prepare("SELECT data FROM problems ORDER BY id")?;
        let rows = s.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((events, rows.iter().filter_map(|d| serde_json::from_str(d).ok()).collect()))
    }

    pub fn save_feed(&self, new: &Unsaved) -> rusqlite::Result<()> {
        self.at_once(|| {
            for e in &new.events {
                self.db.prepare_cached("DELETE FROM recent WHERE path = ?1 AND did = ?2 AND at > ?3 - 60")?.execute(params![e.rel, json(&e.did), e.at])?;
                self.db.prepare_cached("INSERT INTO recent(at, did, path) VALUES (?1, ?2, ?3)")?.execute(params![e.at, json(&e.did), e.rel])?;
            }
            if !new.events.is_empty() {
                self.db.execute("DELETE FROM recent WHERE id <= (SELECT MAX(id) FROM recent) - ?1", [2 * MOST_RECENT as i64])?;
            }
            for (id, p) in &new.problems {
                match p {
                    Some(p) => self.db.prepare_cached("INSERT OR REPLACE INTO problems(id, data) VALUES (?1, ?2)")?.execute(params![id, json(p)])?,
                    None => self.db.prepare_cached("DELETE FROM problems WHERE id = ?1")?.execute([id])?,
                };
            }
            Ok(())
        })
    }

    /// `n` items are removed here at `at` (Unix seconds). What is older than `forget` is not kept. Returns the note, for
    /// `correct_removed`; None for no items.
    pub fn note_removed(&self, at: i64, n: usize, forget: i64) -> rusqlite::Result<Option<i64>> {
        if n == 0 {
            return Ok(None);
        }
        self.db.execute("DELETE FROM removals WHERE at < ?1", [forget])?;
        self.db.execute("INSERT INTO removals(at, n) VALUES (?1, ?2)", params![at, n as i64])?;
        Ok(Some(self.db.last_insert_rowid()))
    }

    /// Only `n` of the items of that note could be removed.
    pub fn correct_removed(&self, note: i64, n: usize) -> rusqlite::Result<()> {
        if n == 0 {
            self.db.execute("DELETE FROM removals WHERE rowid = ?1", [note])?;
        } else {
            self.db.execute("UPDATE removals SET n = ?2 WHERE rowid = ?1", params![note, n as i64])?;
        }
        Ok(())
    }

    pub fn removed_since(&self, at: i64) -> rusqlite::Result<usize> {
        self.db.query_row("SELECT COALESCE(SUM(n), 0) FROM removals WHERE at >= ?1", [at], |r| r.get::<_, i64>(0)).map(|n| n as usize)
    }

    /// Every row. (For the look at the folder at the start, census.rs.)
    pub fn all(&self) -> rusqlite::Result<Vec<Item>> {
        let mut s = self.db.prepare(&format!("SELECT {COLS} FROM items"))?;
        let rows = s.query_map([], item)?.collect();
        rows
    }

    /// Writes down the NTFS id of an item's local copy. No row at `rel`: nothing happens.
    pub fn set_local_id(&self, rel: &str, id: i64) -> rusqlite::Result<()> {
        self.db.execute("UPDATE items SET local_id = ?2 WHERE path = ?1 AND local_id IS NOT ?2", params![rel, id])?;
        Ok(())
    }

    /// The same for many items, all or none.
    pub fn set_local_ids(&self, ids: &[(String, i64)]) -> rusqlite::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        let all = || -> rusqlite::Result<()> {
            let mut s = self.db.prepare("UPDATE items SET local_id = ?2 WHERE path = ?1")?;
            for (rel, id) in ids {
                s.execute(params![rel, id])?;
            }
            Ok(())
        };
        match all().and_then(|()| self.db.execute_batch("COMMIT")) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = self.db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// The NTFS ids were written down in another folder than the one that is there now: none of them counts.
    pub fn clear_local_ids(&self) -> rusqlite::Result<()> {
        self.db.execute("UPDATE items SET local_id = NULL WHERE local_id IS NOT NULL", [])?;
        Ok(())
    }

    /// The row at `rel`. Ok(None): there is none.
    ///
    /// Every read says when it failed. Before, a read that failed (database locked or damaged) counted as "no such
    /// item": a known file was then uploaded as a conflict copy, a delete was not sent, and at the start the whole
    /// database was emptied because the account in it could not be read.
    pub fn get(&self, rel: &str) -> rusqlite::Result<Option<Item>> {
        self.db.query_row(&format!("SELECT {COLS} FROM items WHERE path = ?"), [rel], item).optional()
    }

    pub fn by_id(&self, id: &str) -> rusqlite::Result<Option<Item>> {
        self.db.query_row(&format!("SELECT {COLS} FROM items WHERE id = ? LIMIT 1"), [id], item).optional()
    }

    /// Every row with this file id. (More than one while an item that was moved is still at its old place here.)
    pub fn all_by_id(&self, id: &str) -> rusqlite::Result<Vec<Item>> {
        let mut s = self.db.prepare_cached(&format!("SELECT {COLS} FROM items WHERE id = ?"))?;
        let rows = s.query_map([id], item)?.collect();
        rows
    }

    pub fn children(&self, rel: &str) -> rusqlite::Result<Vec<Item>> {
        let mut s = self.db.prepare(&format!("SELECT {COLS} FROM items WHERE parent = ? AND path != ''"))?;
        let rows = s.query_map([rel], item)?.collect();
        rows
    }

    /// How many items it knows (without the top folder).
    pub fn count(&self) -> rusqlite::Result<usize> {
        self.db.query_row("SELECT COUNT(*) FROM items WHERE path != ''", [], |r| r.get::<_, i64>(0)).map(|n| n as usize)
    }

    /// The item at `rel` and every one it knows below it.
    pub fn tree(&self, rel: &str) -> rusqlite::Result<Vec<Item>> {
        let mut s = self.db.prepare(&format!("SELECT {COLS} FROM items WHERE {AT_OR_BELOW}"))?;
        let rows = s.query_map([rel], item)?.collect();
        rows
    }

    /// Saves server metadata; keeps `listed` unless `listed` is given.
    ///
    /// Every write of the store says when it failed (disk full, database locked or damaged). Before, a failed
    /// write counted as done: the caller went on as if the row were there, and a change of the server was then
    /// missed or applied twice. Now the caller stops and its work is tried again.
    pub fn upsert(&self, e: &Entry, listed: Option<bool>) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT INTO items(path, parent, id, etag, isdir, size, mtime, listed) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(path) DO UPDATE SET
               local_id=CASE WHEN items.id = excluded.id THEN items.local_id ELSE NULL END,
               id=excluded.id, etag=excluded.etag, isdir=excluded.isdir,
               size=excluded.size, mtime=excluded.mtime,
               listed=CASE WHEN ?9 THEN excluded.listed ELSE items.listed END",
            params![
                e.path,
                parent_of(&e.path),
                e.id,
                e.etag,
                e.is_dir as i64,
                e.size as i64,
                e.mtime,
                listed.unwrap_or(false) as i64,
                listed.is_some()
            ],
        )?;
        self.names.settle(self);
        Ok(())
    }

    /// The item and everything below it.
    pub fn delete_tree(&self, rel: &str) -> rusqlite::Result<()> {
        if rel.is_empty() {
            return Ok(());
        }
        self.db.execute(&format!("DELETE FROM items WHERE {AT_OR_BELOW}"), [rel])?;
        self.db.execute(&format!("DELETE FROM parts WHERE {AT_OR_BELOW}"), [rel])?;
        self.names.settle(self);
        Ok(())
    }

    /// The same, but the items at `keep` that are in it, and what is below them, stay.
    ///
    /// Before, a folder of `keep` above `rel` counted too, and nothing went: a file that was deleted for good while the app
    /// was closed, in a folder that got another name, never came back here, and the window said "Up to date".
    pub fn delete_tree_but(&self, rel: &str, keep: &HashSet<&str>) -> rusqlite::Result<()> {
        let stays = |p: &str| keep.contains(p) || p.match_indices('/').any(|(i, _)| i >= rel.len() && keep.contains(&p[..i]));
        let tree = self.tree(rel)?;
        if !tree.iter().any(|i| stays(&i.e.path)) {
            return self.delete_tree(rel);
        }
        self.at_once(|| {
            for i in tree.iter().filter(|i| !stays(&i.e.path)) {
                self.db.prepare_cached("DELETE FROM items WHERE path = ?1")?.execute([&i.e.path])?;
            }
            Ok(())
        })?;
        self.names.settle(self);
        Ok(())
    }

    /// The folder `rel` and every folder above it, up to the top, lose their ETag: the next check of the server
    /// lists them again, down to `rel`. (A check goes into a folder only when its ETag differs from the stored one.)
    pub fn relist(&self, rel: &str) -> rusqlite::Result<()> {
        let mut cur = rel;
        loop {
            self.db.execute("UPDATE items SET etag = '' WHERE path = ? AND isdir = 1", [cur])?;
            if cur.is_empty() {
                return Ok(());
            }
            cur = parent_of(cur);
        }
    }

    /// The server has items of the block list in the folder `rel`, that have no row here; or it has none.
    pub fn set_hides(&self, rel: &str, hides: bool) -> rusqlite::Result<()> {
        self.db.prepare_cached("UPDATE items SET hides = ?2 WHERE path = ?1 AND hides IS NOT ?2")?.execute(params![rel, hides])?;
        Ok(())
    }

    /// Every folder in which the server has such items, or may have (no list of it was looked at since this is written
    /// down), is listed again at the next check.
    pub fn relist_hiding(&self) -> rusqlite::Result<()> {
        self.db.execute(
            "WITH RECURSIVE above(p) AS (
               SELECT path FROM items WHERE isdir = 1 AND listed = 1 AND hides IS NOT 0
               UNION SELECT i.parent FROM items i JOIN above ON i.path = above.p WHERE i.path != '')
             UPDATE items SET etag = '' WHERE isdir = 1 AND path IN (SELECT p FROM above)",
            [],
        )?;
        Ok(())
    }

    /// The rows of `from` and of everything below it get the path `to`; rows that were at `to` go. With no row at
    /// `from` nothing happens.
    ///
    /// Before, the rows at `to` went in that case too: the store then knew nothing of an item the server has
    /// there, and an edit of it was uploaded as a conflict copy, a delete of it was not sent.
    ///
    /// `unsure`: paths below `to` that are to be compared from now on (`Store::unsure`).
    pub fn rename_tree(&self, from: &str, to: &str, unsure: &[String]) -> rusqlite::Result<()> {
        if from.is_empty() || from == to {
            return Ok(());
        }
        let tx = || -> rusqlite::Result<()> {
            // (An upload goes on only under the name it began with.)
            for path in [from, to] {
                self.db.execute(&format!("DELETE FROM parts WHERE {AT_OR_BELOW}"), [path])?;
            }
            if !self.db.prepare("SELECT 1 FROM items WHERE path = ?1")?.exists([from])? {
                return Ok(());
            }
            self.db.execute(&format!("DELETE FROM unsure WHERE {AT_OR_BELOW}"), [to])?;
            self.db.execute(&format!("UPDATE unsure SET path = ?2 || substr(path, length(?1) + 1) WHERE {AT_OR_BELOW}"), params![from, to])?;
            self.insert_unsure(unsure)?;
            self.db.execute(&format!("DELETE FROM items WHERE {AT_OR_BELOW}"), [to])?;
            self.db.execute(
                &format!(
                    "UPDATE items SET path = ?2 || substr(path, length(?1) + 1),
                       parent = CASE WHEN path = ?1 THEN ?3 ELSE ?2 || substr(parent, length(?1) + 1) END
                     WHERE {AT_OR_BELOW}"
                ),
                params![from, to, parent_of(to)],
            )?;
            Ok(())
        };
        // Both steps or none: half a rename would leave rows under two names.
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        match tx().and_then(|()| self.db.execute_batch("COMMIT")) {
            Ok(()) => {
                if !self.names.is_empty() {
                    self.names.renamed(from, to);
                    self.names.settle(self);
                    self.names.save(self)?;
                }
                Ok(())
            }
            Err(e) => {
                let _ = self.db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn meta(&self, k: &str) -> rusqlite::Result<Option<String>> {
        self.db.query_row("SELECT v FROM meta WHERE k = ?", [k], |r| r.get(0)).optional()
    }

    pub fn set_meta(&self, k: &str, v: &str) -> rusqlite::Result<()> {
        self.db.execute("INSERT OR REPLACE INTO meta(k, v) VALUES (?, ?)", [k, v])?;
        Ok(())
    }

    /// Forgets everything (another account, or a folder registered anew): every table or none.
    pub fn clear(&self) -> rusqlite::Result<()> {
        // (With the mark. Before, it went too: after a first sign-in, the next start took the changes that waited for those of an
        // older version, and dropped them.)
        self.db.execute_batch("BEGIN IMMEDIATE; DELETE FROM items; DELETE FROM meta; DELETE FROM removals; DELETE FROM journal; DELETE FROM parts; DELETE FROM unsure; DELETE FROM recent; DELETE FROM problems; INSERT INTO meta VALUES('tables of 4.6', '1'); COMMIT;").inspect_err(|_| {
            let _ = self.db.execute_batch("ROLLBACK");
        })?;
        // The space goes back to the disk. (Not vital. Before, a file of 243 MB with nothing in it stayed, also after an
        // uninstall.)
        if let Err(e) = self.db.execute_batch("VACUUM") {
            crate::logf!("the empty database was not made smaller: {e}");
        }
        Ok(())
    }
}

/// This version has emptied its own tables, or found them empty (see `drop_what_an_older_version_left`).
const MARK: &str = "tables of 4.6";

/// What `PRAGMA quick_check` found.
#[derive(Debug)]
struct Damaged(String);
impl std::fmt::Display for Damaged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.lines().next().unwrap_or_default())
    }
}
impl std::error::Error for Damaged {}

/// The file itself is broken. (Not: locked, no permission, no space, a disk that does not answer.)
fn is_damaged(e: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    e.is::<Damaged>() || matches!(e.downcast_ref(), Some(rusqlite::Error::SqliteFailure(f, _)) if matches!(f.code, DatabaseCorrupt | NotADatabase))
}

/// Beside its place, over the one that was put aside before. Its log (-wal) must not stay for the new database.
fn set_aside(file: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let with = |f: &std::path::Path, end: &str| std::path::PathBuf::from(format!("{}{end}", f.display()));
    let aside = file.with_extension("damaged.sqlite");
    for end in ["-shm", "-wal", ""] {
        let to = with(&aside, end);
        for r in [std::fs::remove_file(&to), std::fs::rename(with(file, end), &to)] {
            r.or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })?;
        }
    }
    Ok(aside)
}

/// This PC's version of a file is beside the server's as a conflict copy, or on its way there. Written down before it is
/// sent, until the conflict is over: a try after a failure goes on with this copy and makes no other one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CopyNote {
    /// Its server path.
    pub copy: String,
    /// The version that this PC stored there. None: no answer came, so nobody knows whether it is there.
    pub etag: Option<String>,
    /// The version of the server that was not to be replaced.
    pub against: String,
    /// The file here (its NTFS id), and the number of its last change then.
    pub file: i64,
    pub usn: i64,
}

impl Store {
    pub fn copy_note(&self, rel: &str) -> rusqlite::Result<Option<CopyNote>> {
        Ok(self.meta(&format!("copy:{rel}"))?.and_then(|d| serde_json::from_str(&d).ok()))
    }

    pub fn set_copy_note(&self, rel: &str, note: Option<&CopyNote>) -> rusqlite::Result<()> {
        match note {
            Some(n) => self.set_meta(&format!("copy:{rel}"), &json(n)),
            None => self.drop_meta(&format!("copy:{rel}")),
        }
    }

    pub fn drop_meta(&self, k: &str) -> rusqlite::Result<()> {
        self.db.prepare_cached("DELETE FROM meta WHERE k = ?1")?.execute([k])?;
        Ok(())
    }

    /// `upsert` for many items, all or none.
    pub fn upsert_all(&self, all: &[Entry], listed: Option<bool>) -> rusqlite::Result<()> {
        self.at_once(|| all.iter().try_for_each(|e| self.upsert(e, listed)))
    }
}

fn json(v: &impl Serialize) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

#[cfg(test)]
#[path = "store_upgrade_tests.rs"]
mod upgrade;

#[cfg(test)]
mod tests {
    use super::*;

    fn e(p: &str, dir: bool) -> Entry {
        Entry { path: p.into(), id: p.into(), etag: "x".into(), is_dir: dir, size: 1, mtime: 0 }
    }

    fn store() -> Store {
        let s = Store { db: Connection::open_in_memory().unwrap(), names: Default::default() };
        // The tables as the versions before 4.5.18 made them: the new column is added as at a real start.
        s.db.execute_batch(
            "CREATE TABLE items(path TEXT PRIMARY KEY, parent TEXT NOT NULL, id TEXT NOT NULL, etag TEXT NOT NULL,
               isdir INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL, listed INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO items(path, parent, id, etag, isdir, size, mtime, listed) VALUES ('old.txt', '', 'o', 'x', 0, 1, 0, 0);",
        )
        .unwrap();
        for _ in 0..2 {
            // (A second start changes nothing.)
            Store::add_column(&s.db, "local_id").unwrap();
            Store::add_column(&s.db, "hides").unwrap();
        }
        Store::add_removals(&s.db).unwrap();
        Store::add_window(&s.db).unwrap();
        s.delete_tree("old.txt").unwrap();
        s
    }

    /// Taken off the block list: only the folders that have, or may have, something that was not shown are listed again.
    #[test]
    fn folders_that_hide_something_are_listed_again() {
        let s = store();
        for p in ["", "a", "a/b", "c", "c/d", "new", "unopened"] {
            s.upsert(&e(p, true), Some(p != "unopened")).unwrap();
            s.set_hides(p, false).unwrap();
        }
        s.upsert(&e("a/b/f.txt", false), Some(false)).unwrap();
        let again = |s: &Store| s.all().unwrap().into_iter().filter(|i| i.e.etag.is_empty()).map(|i| i.e.path).collect::<std::collections::BTreeSet<_>>();
        s.relist_hiding().unwrap();
        assert!(again(&s).is_empty());
        s.set_hides("a/b", true).unwrap();
        s.set_hides("unopened", true).unwrap(); // (Windows asks for its list when it is opened)
        s.rename_tree("a", "z", &[]).unwrap();
        s.relist_hiding().unwrap();
        assert_eq!(again(&s), ["", "z", "z/b"].map(String::from).into());
        // Not known yet (a database of an earlier version): listed again.
        s.db.execute("UPDATE items SET hides = NULL WHERE path = 'c/d'", []).unwrap();
        s.set_hides("z/b", false).unwrap();
        for p in ["", "z", "z/b"] {
            s.upsert(&e(p, true), None).unwrap();
        }
        s.relist_hiding().unwrap();
        assert_eq!(again(&s), ["", "c", "c/d"].map(String::from).into());
    }

    #[test]
    fn rename_and_delete() {
        let s = store();
        for (p, d) in [("a", true), ("a/b", true), ("a/b/c.txt", false), ("ab", false)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        s.rename_tree("a", "x/y", &[]).unwrap();
        assert!(s.get("a").unwrap().is_none());
        assert_eq!(s.get("x/y/b/c.txt").unwrap().unwrap().e.id, "a/b/c.txt");
        assert_eq!(s.children("x/y/b").unwrap().len(), 1);
        assert_eq!(s.children("x/y").unwrap().len(), 1);
        assert!(s.get("ab").unwrap().is_some());
        s.delete_tree("x/y").unwrap();
        assert!(s.get("x/y/b/c.txt").unwrap().is_none());
        assert!(s.get("ab").unwrap().is_some());
        // A rename takes the place of the rows at the new path. With nothing at the old path, they stay.
        for (p, d) in [("old", true), ("old/f.txt", false), ("new", true), ("new/other.txt", false)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        s.rename_tree("not there", "new", &[]).unwrap();
        assert!(s.get("new/other.txt").unwrap().is_some(), "the rows at the new path are lost when nothing is renamed");
        s.rename_tree("old", "new", &[]).unwrap();
        assert!(s.get("new/other.txt").unwrap().is_none() && s.get("old").unwrap().is_none());
        assert_eq!(s.get("new/f.txt").unwrap().unwrap().e.id, "old/f.txt");
        s.delete_tree("new").unwrap();
        s.upsert(&e("ab", false), None).unwrap();
        assert!(s.get("ab").unwrap().unwrap().listed);
    }

    #[test]
    fn parts_and_unsure_items_go_with_their_file() {
        let s = store();
        for (p, d) in [("a", true), ("a/b", true), ("a/b/c.txt", false), ("x", true)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        for (p, at) in [("a/b/c.txt", 100), ("plain.bin", 100), ("ab", 100), ("old", 9)] {
            s.set_parts(p, Some(&Parts::of(p, at))).unwrap();
        }
        let has = |p: &str| s.parts(p).unwrap().is_some();
        // Renamed: they are of no use under another name. Also for a file with no row.
        s.add_unsure(&["a/b".into(), "x".into(), "z/gone".into()]).unwrap();
        s.rename_tree("a", "z", &["z/b/c.txt".into()]).unwrap();
        s.rename_tree("plain.bin", "p2.bin", &[]).unwrap();
        assert!(!has("a/b/c.txt") && !has("z/b/c.txt") && !has("plain.bin") && has("ab") && has("old"));
        assert_eq!(s.unsure().unwrap(), HashSet::from(["z/b".into(), "x".into(), "z/b/c.txt".into()]));
        s.drop_unsure("z/b").unwrap();
        assert_eq!(s.unsure().unwrap().len(), 2);
        // Deleted, and too old for the server.
        s.delete_tree("ab").unwrap();
        s.drop_old_parts(10).unwrap();
        assert!(!has("ab") && !has("old"));
    }

    #[test]
    fn a_write_that_fails_says_so() {
        let s = store();
        for (p, d) in [("", true), ("a", true), ("a/b.txt", false)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        s.set_meta("account", "u").unwrap();
        // The database takes no more writes (as when the disk is full or the file is locked).
        s.db.execute_batch("PRAGMA query_only = ON").unwrap();
        assert!(s.upsert(&e("new.txt", false), None).is_err());
        assert!(s.delete_tree("a").is_err());
        assert!(s.rename_tree("a", "z", &[]).is_err());
        assert!(s.relist("a").is_err());
        assert!(s.set_meta("account", "other").is_err());
        assert!(s.set_local_id("a", 7).is_err());
        assert!(s.set_local_ids(&[("a".into(), 7)]).is_err());
        assert!(s.clear().is_err());
        // Nothing of it happened, and nothing is left half done.
        s.db.execute_batch("PRAGMA query_only = OFF").unwrap();
        assert!(s.get("new.txt").unwrap().is_none());
        assert_eq!(s.get("a/b.txt").unwrap().unwrap().e.etag, "x");
        assert!(s.get("z").unwrap().is_none());
        assert_eq!(s.meta("account").unwrap().as_deref(), Some("u"));
        s.upsert(&e("new.txt", false), None).unwrap();
    }

    #[test]
    fn the_id_of_the_local_copy_stays_with_its_item() {
        let s = store();
        for (p, d) in [("", true), ("a", true), ("a/b.txt", false), ("c.txt", false)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        assert_eq!(s.get("a/b.txt").unwrap().unwrap().local_id, None);
        s.set_local_id("a/b.txt", 41).unwrap();
        s.set_local_ids(&[("a".into(), 40), ("c.txt".into(), -5), ("not there".into(), 1)]).unwrap();
        assert_eq!(s.all().unwrap().len(), 4);
        // New facts about the same server item keep it; a rename takes it along.
        let mut newer = e("a/b.txt", false);
        newer.etag = "y".into();
        s.upsert(&newer, None).unwrap();
        assert_eq!(s.get("a/b.txt").unwrap().unwrap().local_id, Some(41));
        s.rename_tree("a", "z", &[]).unwrap();
        assert_eq!((s.get("z").unwrap().unwrap().local_id, s.get("z/b.txt").unwrap().unwrap().local_id), (Some(40), Some(41)));
        // Another server item at the same path is another local file: the old id says nothing about it.
        let mut other = e("c.txt", false);
        other.id = "another".into();
        s.upsert(&other, None).unwrap();
        assert_eq!(s.get("c.txt").unwrap().unwrap().local_id, None);
        // Another folder on the disk: no id counts.
        s.clear_local_ids().unwrap();
        assert!(s.all().unwrap().iter().all(|i| i.local_id.is_none()));
        assert_eq!(s.get("z/b.txt").unwrap().unwrap().e.etag, "y");
    }

    #[test]
    fn a_folder_to_list_again_is_reached_from_the_top() {
        let s = store();
        for (p, d) in [("", true), ("a", true), ("a/b", true), ("a/b/c.txt", false), ("a/other", true), ("z", true)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        s.relist("a/b").unwrap();
        for p in ["", "a", "a/b"] {
            assert_eq!(s.get(p).unwrap().unwrap().e.etag, "", "{p:?}");
        }
        // Not its files, and not the folders beside the way.
        for p in ["a/b/c.txt", "a/other", "z"] {
            assert_eq!(s.get(p).unwrap().unwrap().e.etag, "x", "{p}");
        }
        assert!(s.get("a/b").unwrap().unwrap().listed);
    }

    /// `keep` has what is moved: here the folder above, and two items in the folder that goes.
    #[test]
    fn what_goes_takes_only_what_is_moved_out_of_it_along() {
        let s = Store::open_at(std::path::Path::new(":memory:")).unwrap();
        for (path, dir) in [("S", true), ("S/b.txt", false), ("S/bb.txt", false), ("S/d", true), ("S/d/x.txt", false), ("S/d/y.txt", false), ("S/d/e", true), ("S/d/e/z.txt", false)] {
            s.upsert(&Entry { path: path.into(), id: path.into(), etag: "1".into(), is_dir: dir, size: 1, mtime: 1 }, dir.then_some(true)).unwrap();
        }
        let left = || s.all().unwrap().into_iter().map(|i| i.e.path).filter(|p| !p.is_empty()).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        let keep = HashSet::from(["S", "S/d/x.txt", "S/d/e"]);
        s.delete_tree_but("S/b.txt", &keep).unwrap();
        assert_eq!(left(), ["S", "S/bb.txt", "S/d", "S/d/e", "S/d/e/z.txt", "S/d/x.txt", "S/d/y.txt"]);
        s.delete_tree_but("S/d", &keep).unwrap();
        assert_eq!(left(), ["S", "S/bb.txt", "S/d/e", "S/d/e/z.txt", "S/d/x.txt"]);
        s.delete_tree_but("S/bb.txt", &HashSet::from(["S/bb.txt"])).unwrap();
        assert_eq!(left().len(), 5, "moved itself");
    }

    #[test]
    fn a_database_of_1_0_opens_with_all_its_rows() {
        let file = std::env::temp_dir().join(format!("cloudsync-tests-{}-1.0.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let old = Connection::open(&file).unwrap();
        // As Cloud Sync 1.0.0 made it.
        old.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE items(path TEXT PRIMARY KEY, parent TEXT NOT NULL, id TEXT NOT NULL,
               etag TEXT NOT NULL, isdir INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
               listed INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX items_parent ON items(parent);
             CREATE INDEX items_id ON items(id);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO items VALUES('', '', '1', 'r', 1, 0, 0, 1), ('a', '', '2', 'x', 1, 0, 0, 1), ('a/b.txt', 'a', '3', 'y', 0, 12, 1700000000, 0);
             INSERT INTO meta VALUES('account', 'uid');",
        )
        .unwrap();
        drop(old);
        for _ in 0..2 {
            let s = Store::open_at(&file).unwrap();
            assert_eq!(s.meta("account").unwrap().as_deref(), Some("uid"));
            assert_eq!(s.count().unwrap(), 2, "without the top folder");
            let b = s.get("a/b.txt").unwrap().unwrap();
            assert_eq!((b.e.id.as_str(), b.e.etag.as_str(), b.e.size, b.e.mtime), ("3", "y", 12, 1_700_000_000));
            assert!(s.get("a").unwrap().unwrap().listed);
        }
        let s = Store::open_at(&file).unwrap();
        s.set_local_id("a/b.txt", 7).unwrap();
        assert_eq!(s.get("a/b.txt").unwrap().unwrap().local_id, Some(7));
        drop(s);
        for end in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{end}", file.display()));
        }
    }

    #[test]
    fn a_database_of_4_5_19_opens_and_that_version_opens_it_after() {
        let file = std::env::temp_dir().join(format!("cloudsync-tests-{}-4.5.19.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let old = Connection::open(&file).unwrap();
        // As 4.5.19 made it.
        const OLD: &str = "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS items(path TEXT PRIMARY KEY, parent TEXT NOT NULL, id TEXT NOT NULL,
               etag TEXT NOT NULL, isdir INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
               listed INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS items_parent ON items(parent);
             CREATE INDEX IF NOT EXISTS items_id ON items(id);
             CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);";
        old.execute_batch(OLD).unwrap();
        old.execute_batch(
            "ALTER TABLE items ADD COLUMN local_id INTEGER;
             INSERT INTO items VALUES('', '', '1', 'r', 1, 0, 0, 1, NULL), ('a.txt', '', '3', 'y', 0, 12, 1700000000, 0, 77);
             INSERT INTO meta VALUES('account', 'uid');",
        )
        .unwrap();
        drop(old);
        let s = Store::open_at(&file).unwrap();
        assert!(s.journal().unwrap().is_empty() && s.journal_end().unwrap() == 0 && s.parts("a.txt").unwrap().is_none());
        assert_eq!(s.feed().unwrap(), (vec![], vec![]));
        assert_eq!((s.get("a.txt").unwrap().unwrap().local_id, s.meta("account").unwrap().as_deref()), (Some(77), Some("uid")));
        s.note_changes(&[(1, Noted::DeleteFile { path: "a.txt".into(), id: "3".into(), local_id: Some(5), guess: true })], &[]).unwrap();
        drop(s);
        // What 4.5.19 does with it: the same start, reads and writes of its own tables, and its sign-out.
        let old = Connection::open(&file).unwrap();
        old.execute_batch(OLD).unwrap();
        old.execute_batch("INSERT OR REPLACE INTO meta(k, v) VALUES ('x', 'y'); UPDATE items SET etag = 'z' WHERE path = 'a.txt';").unwrap();
        assert_eq!(old.query_row("SELECT COUNT(*) FROM items", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        drop(old);
        let s = Store::open_at(&file).unwrap();
        assert_eq!(s.journal().unwrap().len(), 1);
        drop(s);
        for end in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{end}", file.display()));
        }
    }

    #[test]
    fn waiting_changes_and_the_lists_of_the_window_are_kept() {
        let s = store();
        let del = |p: &str| Noted::DeleteFile { path: p.into(), id: "1".into(), local_id: None, guess: false };
        let ren = Noted::Rename { from: "a".into(), to: "b".into(), id: "2".into(), replaced: Some(("9".into(), -4)), local_id: Some(77) };
        s.note_changes(&[(1, del("x")), (2, ren.clone()), (3, del("done at once"))], &[3]).unwrap();
        assert_eq!(s.journal().unwrap(), [(1, del("x")), (2, ren.clone())]);
        s.note_changes(&[], &[1]).unwrap();
        assert_eq!((s.journal().unwrap(), s.journal_end().unwrap()), (vec![(2, ren)], 2));
        s.forget_changes(2).unwrap();
        assert!(s.journal().unwrap().is_empty());

        let f = crate::feed::Feed::default();
        for i in 0..70 {
            f.did(Did::Uploaded, &format!("f{i}"));
        }
        f.problem(Problem::upload("big.bin", "full".into()));
        f.problem(Problem::conflict("c.txt", "c2.txt"));
        s.save_feed(&f.unsaved()).unwrap();
        for i in 70..300 {
            f.did(Did::Renamed, &format!("f{i}"));
            s.save_feed(&f.unsaved()).unwrap();
        }
        let (events, problems) = s.feed().unwrap();
        assert_eq!((events, &problems), (f.events(), &f.all()));
        assert!(s.db.query_row("SELECT COUNT(*) FROM recent", [], |r| r.get::<_, i64>(0)).unwrap() <= 100, "it does not grow for ever");
        // Loaded again, a problem keeps its number, and is solved for good.
        let f = crate::feed::Feed::new(vec![], problems);
        f.solved(&crate::feed::up_key("big.bin"));
        f.problem(Problem::sign_in());
        s.save_feed(&f.unsaved()).unwrap();
        let kinds: Vec<_> = s.feed().unwrap().1.iter().map(|p| (p.id, p.kind)).collect();
        assert_eq!(kinds, [(2, crate::feed::Kind::Conflict), (3, crate::feed::Kind::SignIn)]);
        s.clear().unwrap();
        assert_eq!(s.feed().unwrap(), (vec![], vec![]));
    }

    #[test]
    fn a_read_that_fails_is_not_an_empty_answer() {
        let s = Store::closed().unwrap();
        assert!(s.get("a").is_err() && s.by_id("1").is_err() && s.children("").is_err() && s.meta("account").is_err());
        assert!(s.all().is_err() && s.count().is_err() && s.tree("").is_err() && s.upsert(&e("a", false), None).is_err());
    }

    #[test]
    fn removals_are_counted_for_a_day() {
        let s = store();
        const DAY: i64 = 86_400;
        for (at, n) in [(1_000, 300), (50_000, 20), (60_000, 0)] {
            s.note_removed(at, n, at - DAY).unwrap();
        }
        assert_eq!((s.removed_since(0).unwrap(), s.removed_since(1_001).unwrap(), s.removed_since(50_001).unwrap()), (320, 20, 0));
        s.note_removed(100_000, 5, 100_000 - DAY).unwrap();
        assert_eq!(s.removed_since(0).unwrap(), 25, "older ones are forgotten");
        let (some, none) = (s.note_removed(100_000, 9, 0).unwrap().unwrap(), s.note_removed(100_000, 9, 0).unwrap().unwrap());
        s.correct_removed(some, 2).unwrap();
        s.correct_removed(none, 0).unwrap();
        assert_eq!(s.removed_since(0).unwrap(), 27);
        s.clear().unwrap();
        assert_eq!(s.removed_since(0).unwrap(), 0, "another account starts anew");
    }

    #[test]
    fn a_folder_goes_or_moves_with_what_is_below_it_and_no_more() {
        let s = store();
        for (p, d) in [("", true), ("a", true), ("a/b", true), ("a/b/c.txt", false), ("a.txt", false), ("a-b", true), ("a-b/c.txt", false), ("ab", false)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        let n = |p| s.tree(p).unwrap().len();
        assert_eq!((n("a"), n("a/b"), n("a.txt"), n("a-b"), n("none")), (3, 2, 1, 2, 0));
        s.rename_tree("a", "ab/c", &[]).unwrap();
        assert_eq!((n("a"), n("ab/c"), n("ab/c/b"), n("a.txt"), n("a-b"), n("ab")), (0, 3, 2, 1, 2, 4));
        s.delete_tree("a-b").unwrap();
        assert_eq!((n("a-b"), n("a.txt"), n("ab/c")), (0, 1, 3));
        let plan: String = s.db.query_row(&format!("EXPLAIN QUERY PLAN DELETE FROM items WHERE {AT_OR_BELOW}"), ["a"], |r| r.get(3)).unwrap();
        assert!(!plan.contains("SCAN"), "{plan}");
    }
}
