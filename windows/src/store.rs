//! What the app knows about the server: one row per file or folder (SQLite in %LOCALAPPDATA%\CloudSync).
//! `listed` = the folder's children exist as placeholders on this PC, so remote changes inside it
//! must be applied locally.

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
    })
}

const COLS: &str = "path, id, etag, isdir, size, mtime, listed";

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
        Ok(Store { db })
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
    pub fn upsert(&self, e: &Entry, listed: Option<bool>) {
        let _ = self.db.execute(
            "INSERT INTO items(path, parent, id, etag, isdir, size, mtime, listed) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(path) DO UPDATE SET id=excluded.id, etag=excluded.etag, isdir=excluded.isdir,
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
        );
    }

    pub fn set_listed(&self, rel: &str, listed: bool) {
        let _ = self.db.execute("UPDATE items SET listed = ? WHERE path = ?", params![listed as i64, rel]);
    }

    /// The item and everything below it.
    pub fn delete_tree(&self, rel: &str) {
        if rel.is_empty() {
            return;
        }
        let _ = self.db.execute(
            "DELETE FROM items WHERE path = ?1 OR substr(path, 1, length(?1) + 1) = ?1 || '/'",
            [rel],
        );
    }

    pub fn rename_tree(&self, from: &str, to: &str) {
        if from.is_empty() || from == to {
            return;
        }
        let tx = || -> rusqlite::Result<()> {
            self.db.execute("DELETE FROM items WHERE path = ?1 OR substr(path, 1, length(?1) + 1) = ?1 || '/'", [to])?;
            self.db.execute(
                "UPDATE items SET path = ?2 || substr(path, length(?1) + 1),
                   parent = CASE WHEN path = ?1 THEN ?3 ELSE ?2 || substr(parent, length(?1) + 1) END
                 WHERE path = ?1 OR substr(path, 1, length(?1) + 1) = ?1 || '/'",
                params![from, to, parent_of(to)],
            )?;
            Ok(())
        };
        let _ = self.db.execute_batch("BEGIN");
        match tx() {
            Ok(()) => {
                let _ = self.db.execute_batch("COMMIT");
            }
            Err(_) => {
                let _ = self.db.execute_batch("ROLLBACK");
            }
        }
    }

    pub fn meta(&self, k: &str) -> Option<String> {
        self.db.query_row("SELECT v FROM meta WHERE k = ?", [k], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn set_meta(&self, k: &str, v: &str) {
        let _ = self.db.execute("INSERT OR REPLACE INTO meta(k, v) VALUES (?, ?)", [k, v]);
    }

    pub fn clear(&self) {
        let _ = self.db.execute_batch("DELETE FROM items; DELETE FROM meta;");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(p: &str, dir: bool) -> Entry {
        Entry { path: p.into(), id: p.into(), etag: "x".into(), is_dir: dir, size: 1, mtime: 0 }
    }

    #[test]
    fn rename_and_delete() {
        let s = Store { db: Connection::open_in_memory().unwrap() };
        s.db.execute_batch(
            "CREATE TABLE items(path TEXT PRIMARY KEY, parent TEXT NOT NULL, id TEXT NOT NULL, etag TEXT NOT NULL,
               isdir INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL, listed INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .unwrap();
        for (p, d) in [("a", true), ("a/b", true), ("a/b/c.txt", false), ("ab", false)] {
            s.upsert(&e(p, d), Some(true));
        }
        s.rename_tree("a", "x/y");
        assert!(s.get("a").is_none());
        assert_eq!(s.get("x/y/b/c.txt").unwrap().e.id, "a/b/c.txt");
        assert_eq!(s.children("x/y/b").len(), 1);
        assert_eq!(s.children("x/y").len(), 1);
        assert!(s.get("ab").is_some());
        s.delete_tree("x/y");
        assert!(s.get("x/y/b/c.txt").is_none());
        assert!(s.get("ab").is_some());
        s.upsert(&e("ab", false), None);
        assert!(s.get("ab").unwrap().listed);
    }
}
