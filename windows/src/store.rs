//! What the app knows about the server: one row per file or folder (SQLite in %LOCALAPPDATA%\CloudSync).
//! `listed` = the folder's children exist as placeholders on this PC, so remote changes inside it
//! must be applied locally. `local_id` = the NTFS id of the item's local copy when the app last saw it: with it
//! the next start can tell where a file went that was removed while the app was closed (census.rs).

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::dav::Entry;

pub struct Store {
    db: Connection,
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

impl Store {
    pub fn open() -> anyhow::Result<Store> {
        let db = Connection::open(crate::config::data_dir().join("cloudsync.sqlite"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS items(path TEXT PRIMARY KEY, parent TEXT NOT NULL, id TEXT NOT NULL,
               etag TEXT NOT NULL, isdir INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
               listed INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS items_parent ON items(parent);
             CREATE INDEX IF NOT EXISTS items_id ON items(id);
             CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )?;
        Self::add_local_id(&db)?;
        Ok(Store { db })
    }

    /// A database made by an earlier version has no `local_id` column yet.
    fn add_local_id(db: &Connection) -> rusqlite::Result<()> {
        if !db.prepare("SELECT 1 FROM pragma_table_info('items') WHERE name = 'local_id'")?.exists([])? {
            db.execute_batch("ALTER TABLE items ADD COLUMN local_id INTEGER")?;
        }
        Ok(())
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

    pub fn get(&self, rel: &str) -> Option<Item> {
        self.db
            .query_row(&format!("SELECT {COLS} FROM items WHERE path = ?"), [rel], item)
            .optional()
            .ok()
            .flatten()
    }

    pub fn by_id(&self, id: &str) -> Option<Item> {
        self.db
            .query_row(&format!("SELECT {COLS} FROM items WHERE id = ? LIMIT 1"), [id], item)
            .optional()
            .ok()
            .flatten()
    }

    pub fn children(&self, rel: &str) -> Vec<Item> {
        let Ok(mut s) = self.db.prepare(&format!("SELECT {COLS} FROM items WHERE parent = ? AND path != ''")) else {
            return vec![];
        };
        s.query_map([rel], item).map(|r| r.flatten().collect()).unwrap_or_default()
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
        Ok(())
    }

    /// The item and everything below it.
    pub fn delete_tree(&self, rel: &str) -> rusqlite::Result<()> {
        if rel.is_empty() {
            return Ok(());
        }
        self.db.execute(
            "DELETE FROM items WHERE path = ?1 OR substr(path, 1, length(?1) + 1) = ?1 || '/'",
            [rel],
        )?;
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

    /// The rows of `from` and of everything below it get the path `to`; rows that were at `to` go. With no row at
    /// `from` nothing happens.
    ///
    /// Before, the rows at `to` went in that case too: the store then knew nothing of an item the server has
    /// there, and an edit of it was uploaded as a conflict copy, a delete of it was not sent.
    pub fn rename_tree(&self, from: &str, to: &str) -> rusqlite::Result<()> {
        if from.is_empty() || from == to {
            return Ok(());
        }
        let tx = || -> rusqlite::Result<()> {
            if !self.db.prepare("SELECT 1 FROM items WHERE path = ?1")?.exists([from])? {
                return Ok(());
            }
            self.db.execute("DELETE FROM items WHERE path = ?1 OR substr(path, 1, length(?1) + 1) = ?1 || '/'", [to])?;
            self.db.execute(
                "UPDATE items SET path = ?2 || substr(path, length(?1) + 1),
                   parent = CASE WHEN path = ?1 THEN ?3 ELSE ?2 || substr(parent, length(?1) + 1) END
                 WHERE path = ?1 OR substr(path, 1, length(?1) + 1) = ?1 || '/'",
                params![from, to, parent_of(to)],
            )?;
            Ok(())
        };
        // Both steps or none: half a rename would leave rows under two names.
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        match tx().and_then(|()| self.db.execute_batch("COMMIT")) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = self.db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn meta(&self, k: &str) -> Option<String> {
        self.db.query_row("SELECT v FROM meta WHERE k = ?", [k], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn set_meta(&self, k: &str, v: &str) -> rusqlite::Result<()> {
        self.db.execute("INSERT OR REPLACE INTO meta(k, v) VALUES (?, ?)", [k, v])?;
        Ok(())
    }

    /// Forgets everything (another account, or a folder registered anew): both tables or none.
    pub fn clear(&self) -> rusqlite::Result<()> {
        self.db.execute_batch("BEGIN IMMEDIATE; DELETE FROM items; DELETE FROM meta; COMMIT;").inspect_err(|_| {
            let _ = self.db.execute_batch("ROLLBACK");
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(p: &str, dir: bool) -> Entry {
        Entry { path: p.into(), id: p.into(), etag: "x".into(), is_dir: dir, size: 1, mtime: 0 }
    }

    fn store() -> Store {
        let s = Store { db: Connection::open_in_memory().unwrap() };
        // The tables as the versions before 4.5.18 made them: the new column is added as at a real start.
        s.db.execute_batch(
            "CREATE TABLE items(path TEXT PRIMARY KEY, parent TEXT NOT NULL, id TEXT NOT NULL, etag TEXT NOT NULL,
               isdir INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL, listed INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO items(path, parent, id, etag, isdir, size, mtime, listed) VALUES ('old.txt', '', 'o', 'x', 0, 1, 0, 0);",
        )
        .unwrap();
        Store::add_local_id(&s.db).unwrap();
        Store::add_local_id(&s.db).unwrap(); // a second start changes nothing
        s.delete_tree("old.txt").unwrap();
        s
    }

    #[test]
    fn rename_and_delete() {
        let s = store();
        for (p, d) in [("a", true), ("a/b", true), ("a/b/c.txt", false), ("ab", false)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        s.rename_tree("a", "x/y").unwrap();
        assert!(s.get("a").is_none());
        assert_eq!(s.get("x/y/b/c.txt").unwrap().e.id, "a/b/c.txt");
        assert_eq!(s.children("x/y/b").len(), 1);
        assert_eq!(s.children("x/y").len(), 1);
        assert!(s.get("ab").is_some());
        s.delete_tree("x/y").unwrap();
        assert!(s.get("x/y/b/c.txt").is_none());
        assert!(s.get("ab").is_some());
        // A rename takes the place of the rows at the new path. With nothing at the old path, they stay.
        for (p, d) in [("old", true), ("old/f.txt", false), ("new", true), ("new/other.txt", false)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        s.rename_tree("not there", "new").unwrap();
        assert!(s.get("new/other.txt").is_some(), "the rows at the new path are lost when nothing is renamed");
        s.rename_tree("old", "new").unwrap();
        assert!(s.get("new/other.txt").is_none() && s.get("old").is_none());
        assert_eq!(s.get("new/f.txt").unwrap().e.id, "old/f.txt");
        s.delete_tree("new").unwrap();
        s.upsert(&e("ab", false), None).unwrap();
        assert!(s.get("ab").unwrap().listed);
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
        assert!(s.rename_tree("a", "z").is_err());
        assert!(s.relist("a").is_err());
        assert!(s.set_meta("account", "other").is_err());
        assert!(s.set_local_id("a", 7).is_err());
        assert!(s.set_local_ids(&[("a".into(), 7)]).is_err());
        assert!(s.clear().is_err());
        // Nothing of it happened, and nothing is left half done.
        s.db.execute_batch("PRAGMA query_only = OFF").unwrap();
        assert!(s.get("new.txt").is_none());
        assert_eq!(s.get("a/b.txt").unwrap().e.etag, "x");
        assert!(s.get("z").is_none());
        assert_eq!(s.meta("account").as_deref(), Some("u"));
        s.upsert(&e("new.txt", false), None).unwrap();
    }

    #[test]
    fn the_id_of_the_local_copy_stays_with_its_item() {
        let s = store();
        for (p, d) in [("", true), ("a", true), ("a/b.txt", false), ("c.txt", false)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        assert_eq!(s.get("a/b.txt").unwrap().local_id, None);
        s.set_local_id("a/b.txt", 41).unwrap();
        s.set_local_ids(&[("a".into(), 40), ("c.txt".into(), -5), ("not there".into(), 1)]).unwrap();
        assert_eq!(s.all().unwrap().len(), 4);
        // New facts about the same server item keep it; a rename takes it along.
        let mut newer = e("a/b.txt", false);
        newer.etag = "y".into();
        s.upsert(&newer, None).unwrap();
        assert_eq!(s.get("a/b.txt").unwrap().local_id, Some(41));
        s.rename_tree("a", "z").unwrap();
        assert_eq!((s.get("z").unwrap().local_id, s.get("z/b.txt").unwrap().local_id), (Some(40), Some(41)));
        // Another server item at the same path is another local file: the old id says nothing about it.
        let mut other = e("c.txt", false);
        other.id = "another".into();
        s.upsert(&other, None).unwrap();
        assert_eq!(s.get("c.txt").unwrap().local_id, None);
        // Another folder on the disk: no id counts.
        s.clear_local_ids().unwrap();
        assert!(s.all().unwrap().iter().all(|i| i.local_id.is_none()));
        assert_eq!(s.get("z/b.txt").unwrap().e.etag, "y");
    }

    #[test]
    fn a_folder_to_list_again_is_reached_from_the_top() {
        let s = store();
        for (p, d) in [("", true), ("a", true), ("a/b", true), ("a/b/c.txt", false), ("a/other", true), ("z", true)] {
            s.upsert(&e(p, d), Some(true)).unwrap();
        }
        s.relist("a/b").unwrap();
        for p in ["", "a", "a/b"] {
            assert_eq!(s.get(p).unwrap().e.etag, "", "{p:?}");
        }
        // Not its files, and not the folders beside the way.
        for p in ["a/b/c.txt", "a/other", "z"] {
            assert_eq!(s.get(p).unwrap().e.etag, "x", "{p}");
        }
        assert!(s.get("a/b").unwrap().listed);
    }
}
