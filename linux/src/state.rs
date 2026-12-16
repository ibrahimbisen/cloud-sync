//! The sync state database (SQLite):
//!  - `synced`: one row per item as it was when both sides last agreed (the "base" of the three-way
//!    compare): the server ETag and the local size and modification time. A deletion is only ever
//!    passed on for an item that has a row here.
//!  - `remote`: the last server listing, so unchanged Nextcloud folders need not be listed again.
//!  - `meta`: last sync time and result, which folder and server the rows belong to.

use std::{collections::BTreeMap, path::Path};

use rusqlite::{params, Connection, OptionalExtension};

use crate::plan::{Remote, Synced};

pub struct State {
    db: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS synced(path TEXT PRIMARY KEY, isdir INTEGER NOT NULL, etag TEXT NOT NULL,
  size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS remote(path TEXT PRIMARY KEY, isdir INTEGER NOT NULL, etag TEXT NOT NULL,
  size INTEGER NOT NULL, mtime INTEGER NOT NULL, nc INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);";

fn is_damaged(e: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    matches!(e.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(f, _)) if matches!(f.code, DatabaseCorrupt | NotADatabase))
}

fn subtree_sql(table: &str) -> String {
    format!("DELETE FROM {table} WHERE path = ?1 OR substr(path, 1, length(?1) + 1) = ?1 || '/'")
}

impl State {
    /// Opens (or creates) the database. A damaged file is moved aside (`<file>.corrupt-<time>`) and a new, empty
    /// one is made: this state only says what was synced, and an empty one makes the next pass a "first sync"
    /// (copies and merges, never deletes). Before, a damaged file made every start of the service fail, for ever.
    pub fn open(file: &Path) -> anyhow::Result<State> {
        if let Some(d) = file.parent() {
            std::fs::create_dir_all(d)?;
        }
        match Self::open_checked(file) {
            Err(e) if is_damaged(&e) && file.exists() => {
                let mut aside = file.as_os_str().to_owned();
                aside.push(format!(".corrupt-{}", chrono::Utc::now().timestamp()));
                eprintln!("the sync state {} is damaged ({e:#}); moved to {aside:?}, starting empty", file.display());
                std::fs::rename(file, &aside)?;
                for ext in ["-wal", "-shm"] {
                    let mut side = file.as_os_str().to_owned();
                    side.push(ext);
                    let _ = std::fs::remove_file(side);
                }
                Self::open_checked(file)
            }
            r => r,
        }
    }

    fn open_checked(file: &Path) -> anyhow::Result<State> {
        let db = Connection::open(file)?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        db.execute_batch("PRAGMA journal_mode=WAL;")?;
        db.execute_batch(SCHEMA)?;
        let verdict: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        if verdict != "ok" {
            return Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT), Some(verdict)).into());
        }
        Ok(State { db })
    }

    pub fn in_memory() -> State {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        State { db }
    }

    pub fn synced(&self) -> anyhow::Result<BTreeMap<String, Synced>> {
        let mut s = self.db.prepare("SELECT path, isdir, etag, size, mtime_ns FROM synced")?;
        let rows = s.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Synced { is_dir: r.get::<_, i64>(1)? != 0, etag: r.get(2)?, size: r.get::<_, i64>(3)? as u64, mtime_ns: r.get(4)? },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The rows strictly below the folder `dir`.
    pub fn synced_below(&self, dir: &str) -> anyhow::Result<BTreeMap<String, Synced>> {
        let mut s = self
            .db
            .prepare("SELECT path, isdir, etag, size, mtime_ns FROM synced WHERE substr(path, 1, length(?1) + 1) = ?1 || '/'")?;
        let rows = s.query_map([dir], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Synced { is_dir: r.get::<_, i64>(1)? != 0, etag: r.get(2)?, size: r.get::<_, i64>(3)? as u64, mtime_ns: r.get(4)? },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn synced_count(&self) -> (u64, u64) {
        let q = |dir: i64| {
            self.db.query_row("SELECT count(*) FROM synced WHERE isdir = ?", [dir], |r| r.get::<_, i64>(0)).unwrap_or(0) as u64
        };
        (q(0), q(1))
    }

    pub fn set_synced(&self, path: &str, s: &Synced) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO synced(path, isdir, etag, size, mtime_ns) VALUES (?1,?2,?3,?4,?5)",
            params![path, s.is_dir as i64, s.etag, s.size as i64, s.mtime_ns],
        )?;
        Ok(())
    }

    pub fn forget(&self, path: &str) -> anyhow::Result<()> {
        self.db.execute("DELETE FROM synced WHERE path = ?", [path])?;
        Ok(())
    }

    /// The item and everything below it.
    pub fn forget_tree(&self, path: &str) -> anyhow::Result<()> {
        self.db.execute(&subtree_sql("synced"), [path])?;
        Ok(())
    }

    // MARK: Remote listing cache

    /// (path -> (entry, server has file IDs)), including the root as "".
    pub fn remote_cache(&self) -> anyhow::Result<BTreeMap<String, (Remote, bool)>> {
        let mut s = self.db.prepare("SELECT path, isdir, etag, size, mtime, nc FROM remote")?;
        let rows = s.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    Remote { is_dir: r.get::<_, i64>(1)? != 0, etag: r.get(2)?, size: r.get::<_, i64>(3)? as u64, mtime: r.get(4)? },
                    r.get::<_, i64>(5)? != 0,
                ),
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn save_remote_cache(&mut self, all: &BTreeMap<String, (Remote, bool)>) -> anyhow::Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("DELETE FROM remote", [])?;
        {
            let mut ins = tx.prepare("INSERT INTO remote(path, isdir, etag, size, mtime, nc) VALUES (?1,?2,?3,?4,?5,?6)")?;
            for (p, (r, nc)) in all {
                ins.execute(params![p, r.is_dir as i64, r.etag, r.size as i64, r.mtime, *nc as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // MARK: Meta

    pub fn meta(&self, k: &str) -> Option<String> {
        self.db.query_row("SELECT v FROM meta WHERE k = ?", [k], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn set_meta(&self, k: &str, v: &str) {
        let _ = self.db.execute("INSERT OR REPLACE INTO meta(k, v) VALUES (?, ?)", [k, v]);
    }

    /// Everything: the rows describe another folder or account.
    pub fn clear(&self) -> anyhow::Result<()> {
        self.db.execute_batch("DELETE FROM synced; DELETE FROM remote; DELETE FROM meta;")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(etag: &str) -> Synced {
        Synced { is_dir: false, etag: etag.into(), size: 1, mtime_ns: 5 }
    }

    #[test]
    fn a_damaged_file_is_set_aside_and_replaced() {
        let dir = std::env::temp_dir().join(format!("cs-state-damaged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state.sqlite");
        std::fs::write(&file, vec![0x42u8; 5000]).unwrap();
        let s = State::open(&file).unwrap();
        assert!(s.synced().unwrap().is_empty());
        s.set_synced("a", &f("a")).unwrap();
        drop(s);
        let aside: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(".corrupt-")).collect();
        assert_eq!(aside.len(), 1);
        // A healthy file is left alone.
        assert_eq!(State::open(&file).unwrap().synced().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rows_and_subtrees() {
        let s = State::in_memory();
        for p in ["a", "a/b", "a/b/c.txt", "ab"] {
            s.set_synced(p, &f(p)).unwrap();
        }
        assert_eq!(s.synced().unwrap().len(), 4);
        assert_eq!(s.synced_below("a").unwrap().keys().collect::<Vec<_>>(), vec!["a/b", "a/b/c.txt"]);
        s.forget_tree("a").unwrap();
        let left = s.synced().unwrap();
        assert_eq!(left.keys().collect::<Vec<_>>(), vec!["ab"]);
        assert_eq!(left["ab"], f("ab"));
        s.set_meta("k", "v");
        assert_eq!(s.meta("k").as_deref(), Some("v"));
        s.clear().unwrap();
        assert!(s.synced().unwrap().is_empty());
        assert!(s.meta("k").is_none());
    }
}
