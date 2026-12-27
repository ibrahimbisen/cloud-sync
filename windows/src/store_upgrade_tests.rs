//! The database at a start: from 4.5.19 and back to it, broken off in the middle, damaged, on a full disk, and with
//! as many rows as a big account has.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use super::*;

/// A folder of its own, that goes with the test.
struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("cloudsync-tests-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn file(&self) -> PathBuf {
        self.0.join("cloudsync.sqlite")
    }
    fn names(&self) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(&self.0).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        n.sort();
        n
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A database as 4.5.19 made it: `folders` folders with 24 files each.
fn made_by_4_5_19(file: &Path, folders: usize) {
    let db = Connection::open(file).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS items(path TEXT PRIMARY KEY, parent TEXT NOT NULL, id TEXT NOT NULL,
           etag TEXT NOT NULL, isdir INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
           listed INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX IF NOT EXISTS items_parent ON items(parent);
         CREATE INDEX IF NOT EXISTS items_id ON items(id);
         CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);
         ALTER TABLE items ADD COLUMN local_id INTEGER;
         INSERT INTO meta VALUES('account', 'uid'), ('root', 'r');
         BEGIN;",
    )
    .unwrap();
    {
        let mut s = db.prepare("INSERT INTO items VALUES(?1,?2,?3,?4,?5,?6,?7,?5,?8)").unwrap();
        let mut n = 0i64;
        let mut put = |path: &str, dir: bool| {
            n += 1;
            let id = (n % 10 != 0).then_some((1i64 << 48) + n); // (some have none yet)
            s.execute(params![path, parent_of(path), format!("{n:08}ocmadeup0001"), format!("{:032x}", n * 7_919), dir as i64, if dir { 0 } else { n * 37 }, 1_700_000_000 + n, id]).unwrap();
        };
        put("", true);
        for f in 0..folders {
            if f % 20 == 0 {
                put(&format!("Projects and documents {:05}", f / 20), true);
            }
            let dir = format!("Projects and documents {:05}/customer website number {f:06} é", f / 20);
            put(&dir, true);
            for i in 0..24 {
                put(&format!("{dir}/a file with a longer name {i:03}.component.tsx"), false);
            }
        }
    }
    db.execute_batch("COMMIT").unwrap();
}

/// Everything that 4.5.19 has in it.
fn content(file: &Path) -> (usize, u64, Vec<(String, String)>) {
    use std::hash::{Hash, Hasher};
    let db = Connection::open(file).unwrap();
    let mut h = std::hash::DefaultHasher::new();
    let mut n = 0;
    let mut s = db.prepare("SELECT path, parent, id, etag, isdir, size, mtime, listed, local_id FROM items ORDER BY path").unwrap();
    let mut rows = s.query([]).unwrap();
    while let Some(r) = rows.next().unwrap() {
        for i in 0..9 {
            format!("{:?}", r.get_ref(i).unwrap()).hash(&mut h);
        }
        n += 1;
    }
    let mut m = db.prepare("SELECT k, v FROM meta WHERE k IN ('account', 'root') ORDER BY k").unwrap();
    let meta = m.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap();
    (n, h.finish(), meta)
}

const HELPER: &str = "CLOUDSYNC_TEST_STORE";

#[test]
#[ignore = "the helper process of a_start_that_is_killed_loses_nothing; does nothing on its own"]
fn open_until_killed() {
    let Some(file) = std::env::var_os(HELPER) else { return };
    println!("BEGINS");
    let s = Store::open_at(Path::new(&file)).unwrap();
    let mut n = s.journal_end().unwrap();
    println!("OPEN");
    loop {
        n += 1;
        s.note_changes(&[(n, Noted::DeleteFile { path: format!("p{n}"), id: n.to_string(), local_id: None, guess: false })], &[]).unwrap();
        println!("NOTED {n}");
    }
}

#[test]
fn a_start_that_is_killed_loses_nothing() {
    use std::io::{BufRead, BufReader, Read};
    let d = Dir::new("killed");
    let first = d.0.join("first.sqlite");
    made_by_4_5_19(&first, 400);
    let before = content(&first);
    let (mut early, mut late) = (0, 0);
    for round in 0..14u64 {
        for end in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{end}", d.file().display()));
        }
        std::fs::copy(&first, d.file()).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["store::upgrade::open_until_killed", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env(HELPER, d.file())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("BEGINS") {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "the helper did not start");
        }
        let end = Instant::now() + Duration::from_micros(round * round * 400);
        while Instant::now() < end {
            std::hint::spin_loop();
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let mut rest = String::new();
        let _ = out.read_to_string(&mut rest);
        let noted: usize = rest.lines().filter(|l| l.starts_with("NOTED")).count();
        if rest.contains("OPEN") { late += 1 } else { early += 1 }
        assert_eq!(content(&d.file()), before, "round {round}");
        let s = Store::open_at(&d.file()).unwrap();
        // What was written down is there, and at most one more that was not reported any more.
        assert!((noted..=noted + 1).contains(&s.journal().unwrap().len()), "round {round}: {noted} noted, {} there", s.journal().unwrap().len());
        assert_eq!(s.db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)).unwrap(), "ok");
        drop(s);
        assert_eq!(content(&d.file()), before, "round {round}");
    }
    println!("killed before the database was open: {early}, after: {late}");
}

/// 4.5.19 empties only its own two tables when the user signs out.
#[test]
fn what_an_older_version_left_of_another_account_goes() {
    let d = Dir::new("older");
    made_by_4_5_19(&d.file(), 2);
    let s = Store::open_at(&d.file()).unwrap();
    s.note_changes(&[(1, Noted::DeleteFile { path: "a".into(), id: "7".into(), local_id: None, guess: false })], &[]).unwrap();
    s.add_unsure(&["secret of the first account".into()]).unwrap();
    s.note_removed(chrono::Utc::now().timestamp(), 40, 0).unwrap();
    let f = crate::feed::Feed::default();
    f.did(Did::Uploaded, "secret of the first account.txt");
    s.save_feed(&f.unsaved()).unwrap();
    drop(s);
    // As the same account goes on, all of it stays.
    let s = Store::open_at(&d.file()).unwrap();
    assert_eq!((s.journal().unwrap().len(), s.unsure().unwrap().len(), s.feed().unwrap().0.len(), s.removed_since(0).unwrap()), (1, 1, 1, 40));
    // Back to 4.5.19, signed out, another account signed in.
    s.db.execute_batch("BEGIN IMMEDIATE; DELETE FROM items; DELETE FROM meta; COMMIT; INSERT INTO meta VALUES('account', 'second'), ('root', 'r2');").unwrap();
    drop(s);
    let s = Store::open_at(&d.file()).unwrap();
    assert_eq!((s.journal().unwrap().len(), s.unsure().unwrap().len(), s.feed().unwrap().0.len(), s.removed_since(0).unwrap()), (0, 0, 0, 0));
    assert_eq!(s.meta("account").unwrap().as_deref(), Some("second"));
}

/// The start empties the database for a new account (and for a new database), and goes on with it.
#[test]
fn what_waits_after_a_new_sign_in_is_there_at_the_next_start() {
    let d = Dir::new("cleared");
    let s = Store::open_at(&d.file()).unwrap();
    s.clear().unwrap();
    s.set_meta("account", "uid").unwrap();
    s.note_changes(&[(1, Noted::DeleteFile { path: "a".into(), id: "7".into(), local_id: None, guess: false })], &[]).unwrap();
    s.add_unsure(&["taken off the list".into()]).unwrap();
    drop(s);
    let s = Store::open_at(&d.file()).unwrap();
    assert_eq!((s.journal().unwrap().len(), s.unsure().unwrap().len()), (1, 1));
}

fn damage(file: &Path, at: u64, n: usize) {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new().write(true).open(file).unwrap();
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(&vec![0xA5; n]).unwrap();
}

#[test]
fn a_damaged_database_does_not_keep_the_app_from_starting() {
    // Its first page, or most of it from the second page on.
    for (what, at) in [("header", 0u64), ("rows", 4096)] {
        let d = Dir::new(what);
        made_by_4_5_19(&d.file(), 40);
        let size = std::fs::metadata(d.file()).unwrap().len();
        damage(&d.file(), at, (size - at) as usize);
        let s = Store::open_at(&d.file()).unwrap_or_else(|e| panic!("{what}: the app does not start any more: {e:#}"));
        // A new, empty one: the app fills it from the folder and the server.
        assert_eq!((s.all().unwrap().len(), s.meta("account").unwrap()), (0, None), "{what}");
        s.set_meta("account", "uid").unwrap();
        drop(s);
        assert!(d.names().iter().any(|n| n.contains("damaged")), "{what}: the damaged one is kept: {:?}", d.names());
        assert_eq!(Store::open_at(&d.file()).unwrap().meta("account").unwrap().as_deref(), Some("uid"));
    }
}

/// Nothing is lost when there is no space for the new tables, and the next start goes on.
#[test]
fn a_full_disk_at_the_first_start_loses_nothing() {
    let d = Dir::new("full");
    made_by_4_5_19(&d.file(), 40);
    let before = content(&d.file());
    let full = |more: i64| {
        let db = Connection::open(d.file()).unwrap();
        let pages: i64 = db.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
        db.query_row(&format!("PRAGMA max_page_count = {}", pages + more), [], |r| r.get::<_, i64>(0)).unwrap();
        Store::prepare(db).err()
    };
    for more in 0..4 {
        let e = full(more).unwrap_or_else(|| panic!("{more} pages are enough"));
        assert!(!is_damaged(&e) && format!("{e:#}").contains("full"), "{e:#}");
        assert_eq!(content(&d.file()), before);
    }
    assert!(Store::open_at(&d.file()).unwrap().journal().unwrap().is_empty());
    assert_eq!((content(&d.file()), d.names().len()), (before, 1));
}

/// A backup program or a virus scanner has it: waited for, and never taken for a damaged one.
#[test]
fn a_locked_database_is_waited_for() {
    let d = Dir::new("locked");
    made_by_4_5_19(&d.file(), 2);
    let before = content(&d.file());
    let other = Connection::open(d.file()).unwrap();
    other.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; UPDATE meta SET v = 'r' WHERE k = 'root';").unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        other.execute_batch("COMMIT").unwrap();
        drop(other);
    });
    assert_eq!(Store::open_at(&d.file()).unwrap().count().unwrap(), before.0 - 1);
    t.join().unwrap();
    assert_eq!(content(&d.file()), before);
    assert!(!d.names().iter().any(|n| n.contains("damaged")));
}

fn memory() -> (usize, usize) {
    #[repr(C)]
    #[derive(Default)]
    struct Counters { cb: u32, faults: u32, peak: usize, now: usize, rest: [usize; 6] }
    #[link(name = "kernel32")]
    extern "system" {
        fn K32GetProcessMemoryInfo(process: isize, c: *mut Counters, cb: u32) -> i32;
        fn GetCurrentProcess() -> isize;
    }
    let mut c = Counters::default();
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, std::mem::size_of::<Counters>() as u32) };
    (c.now >> 20, c.peak >> 20)
}

/// `CLOUDSYNC_TEST_BIG`: a database of 4.5.19 to measure with (it is changed). Without it, one with 450,000 rows is made.
#[test]
#[ignore = "a measurement: about half a minute"]
fn a_start_with_450_000_items() {
    let d = Dir::new("big");
    let file = match std::env::var_os("CLOUDSYNC_TEST_BIG") {
        Some(f) => PathBuf::from(f),
        None => {
            made_by_4_5_19(&d.file(), 17_650);
            d.file()
        }
    };
    let before = content(&file);
    println!("{} rows, {} MB on the disk", before.0, std::fs::metadata(&file).unwrap().len() >> 20);
    let time = |what: &str, t: Instant| println!("{what}: {:.0} ms; memory now and at most {:?} MB", t.elapsed().as_secs_f64() * 1000.0, memory());
    let t = Instant::now();
    let s = Store::open_at(&file).unwrap();
    time("first start: opened", t);
    drop(s);
    let t = Instant::now();
    let s = Store::open_at(&file).unwrap();
    time("later start: opened", t);
    let t = Instant::now();
    let q: String = s.db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0)).unwrap();
    time(&format!("quick_check {q}"), t);
    let t = Instant::now();
    let all = s.all().unwrap();
    time("every row read", t);
    let rows: Vec<crate::census::Row> = all.into_iter().map(|i| crate::census::Row { rel: i.e.path, id: i.e.id, is_dir: i.e.is_dir, listed: i.listed, local_id: i.local_id }).collect();
    let r = crate::census::replay(rows, vec![], &|_, _| false);
    let seen: Vec<crate::census::Seen> = r.rows.iter().filter(|r| !r.rel.is_empty()).map(|r| crate::census::Seen { rel: r.rel.clone(), is_dir: r.is_dir, server_id: Some(r.id.clone()), local_id: r.local_id, filled: r.is_dir }).collect();
    let t = Instant::now();
    let found = crate::census::compare(&r.rows, &seen, &|_, _| false);
    time(&format!("compared with the folder ({} findings)", found.len()), t);
    drop((r, seen, found));
    println!("memory after it: {:?} MB", memory());
    assert_eq!(content(&file), before);
    let t = Instant::now();
    s.clear_local_ids().unwrap();
    time("every NTFS id forgotten", t);
    let wal = || std::fs::metadata(format!("{}-wal", file.display())).map_or(0, |m| m.len() >> 20);
    println!("WAL {} MB", wal());
    let t = Instant::now();
    s.clear().unwrap();
    time("signed out", t);
    println!("WAL {} MB, database {} MB", wal(), std::fs::metadata(&file).unwrap().len() >> 20);
    assert!(wal() <= 16);
    drop(s);
    assert!(std::fs::metadata(&file).unwrap().len() < 1 << 20, "the space goes back to the disk");
}
