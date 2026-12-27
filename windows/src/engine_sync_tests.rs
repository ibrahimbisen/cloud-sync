//! The engine under load and under bad lines, on a real Windows with the stand-in server: many and big files, slow and
//! broken connections, a sign-out in the middle, an account that lost its files. (engine_tests.rs has the rest and
//! says how these tests keep to themselves.)

use super::*;
use crate::{
    app::{self, Phase},
    config::Settings,
    fake::Line,
};

const MB: usize = 1024 * 1024;

fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

impl Pc {
    fn uploading(&self) -> usize {
        self.core.status.uploading.load(Ordering::Relaxed)
    }

    fn downloading(&self) -> usize {
        self.core.status.downloading.load(Ordering::Relaxed)
    }

    fn held_removals(&self) -> usize {
        self.core.status.held_removals.load(Ordering::Relaxed)
    }

    /// What "Always keep on this device" and "Free up space" do.
    pub(super) fn attrib(&self, args: &[&str], rel: &str) {
        let done = Command::new("attrib.exe").args(args).arg(self.local(rel)).status();
        assert!(done.is_ok_and(|s| s.success()), "attrib {args:?} {rel}");
    }

    fn finish(self) {
        let failures = self.failures.lock().unwrap().clone();
        drop(self);
        assert!(failures.is_empty(), "{} checks failed:\n{}", failures.len(), failures.join("\n"));
    }
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn transfers_on_this_pc() {
    end_after(15);
    let server = Fake::start();
    for rel in ["many/first.txt", "free/rename-me.txt", "free/delete-me.txt", "free/dir/in.txt"] {
        server.put(rel, b"text\n");
    }
    for i in 0..150 {
        server.put(&format!("del/f{i:04}.txt"), b"x\n");
    }
    server.put("pin/film.bin", &big_data(6 * MB));
    server.put("changed/same-size.txt", b"first version\n");
    server.put("changed/other-size.txt", b"first version\n");
    server.put("changed/mixed.bin", &vec![b'a'; 6 * MB]);
    server.put("cut.bin", &big_data(9 * MB));
    // The limit for a connection on which nothing moves is 3 s here (60 s in the app).
    let pc = Pc::start_with(server.clone(), server.dav().with_stall(Duration::from_secs(3)));
    pc.poll();
    for dir in ["many", "free", "free/dir", "pin", "changed", "del"] {
        act(&["list", &pc.path(dir)]);
    }
    pc.idle(30);

    println!("== many new files are uploaded several at a time");
    server.puts_at_once();
    server.line("PUT", "*", Line::Late(millis(400)), 48);
    let began = Instant::now();
    act(&["fill", &pc.path("many"), "48", "number "]);
    pc.wait(60, "all 48 files are on the server", || (0..48).all(|i| server.get(&format!("many/f{i:04}.txt")) == Some(format!("number {i}").into_bytes())));
    let took = began.elapsed();
    pc.idle(20);
    let (most, double) = server.puts_at_once();
    pc.check((4..=crate::lanes::UPLOADS_AT_ONCE).contains(&most), &format!("at most {} at a time, and several: {most}", crate::lanes::UPLOADS_AT_ONCE));
    pc.check(took < Duration::from_secs(12), &format!("faster than one after the other (19 s): {took:?}"));
    pc.check(double.is_empty(), &format!("never two uploads of one file: {double:?}"));

    println!("== a file saved again and again while it is uploaded");
    server.line("PUT", "many/often.txt", Line::Late(millis(700)), 20);
    act(&["save-often", &pc.path("many/often.txt"), "12", "150"]);
    pc.wait(60, "the last text is on the server", || server.get("many/often.txt").as_deref() == Some(b"save 12"));
    pc.idle(30);
    let (_, double) = server.puts_at_once();
    pc.check(double.is_empty(), &format!("never two uploads of it at once: {double:?}"));
    pc.check(!server.paths().iter().any(|p| p.contains("often") && p != "many/often.txt"), "and no conflict copy of it is made");
    pc.check(server.get("many/often.txt").as_deref() == Some(b"save 12"), "the last text stays");

    println!("== a rename and a delete do not wait for a long upload");
    server.line("PUT", "many/long.bin", Line::SlowUpload(MB / 4, millis(350)), 1); // 20 MB: 28 s
    act(&["write-big", &pc.path("many/long.bin"), &(20 * MB).to_string()]);
    pc.wait(20, "the long upload runs", || pc.uploading() > 0);
    act(&["rename", &pc.path("free/rename-me.txt"), &pc.path("free/renamed.txt")]);
    act(&["delete", &pc.path("free/delete-me.txt")]);
    act(&["rename", &pc.path("free/dir"), &pc.path("free/dir2")]);
    pc.wait(10, "the renames and the delete are on the server", || {
        server.has("free/renamed.txt") && !server.has("free/rename-me.txt") && !server.has("free/delete-me.txt") && server.has("free/dir2/in.txt")
    });
    pc.check(pc.uploading() > 0 && !server.has("many/long.bin"), "while the long upload still runs");
    act(&["write", &pc.path("many/beside.txt"), "beside"]);
    pc.wait(6, "a small file in the folder of the long upload does not wait for it", || server.has("many/beside.txt"));
    pc.core.enqueue(Work::Sync(pc.root.clone()));
    thread::sleep(millis(1200));
    act(&["write", &pc.path("free/after-look.txt"), "small"]);
    pc.wait(6, "nor does one after a look at the whole folder was asked for", || server.has("free/after-look.txt"));
    pc.check(pc.uploading() > 0 && !server.has("many/long.bin"), "all while the long upload runs");
    // The file that is being uploaded is locked. Renamed the moment it is free, it must not come up twice.
    act(&["rename-when-free", &pc.path("many/long.bin"), &pc.path("many/long2.bin")]);
    pc.wait(60, "a file renamed right after its upload ends up under its new name", || server.has("many/long2.bin") && !server.has("many/long.bin"));
    pc.idle(30);
    pc.check(server.get("many/long2.bin").is_some_and(|d| d == big_data(20 * MB)), "with its whole content");
    pc.check(!server.has("many/long.bin"), "and only there");

    println!("== many deletes do not hold up uploads");
    server.line("DELETE", "*", Line::Late(millis(100)), 150);
    act(&["delete-files", &pc.path("del")]);
    pc.wait(20, "the deletes run", || server.requests().iter().any(|r| r.starts_with("DELETE del/")));
    act(&["write", &pc.path("free/during-deletes.txt"), "small"]);
    pc.wait(6, "a small file goes up meanwhile", || server.has("free/during-deletes.txt"));
    let left = server.paths().iter().filter(|p| p.starts_with("del/f")).count();
    pc.check(left > 30, &format!("while most of the deletes still wait: {left}"));
    pc.wait(60, "the deletes all arrive", || !server.paths().iter().any(|p| p.starts_with("del/f")));

    println!("== a download to keep a file here does not hold up uploads");
    server.line("GET", "pin/film.bin", Line::Slow(MB / 4, millis(500)), 1); // 6 MB: 12 s
    pc.attrib(&["+P"], "pin/film.bin");
    pc.wait(20, "the download runs", || pc.downloading() > 0);
    act(&["write", &pc.path("many/meanwhile.txt"), "meanwhile"]);
    pc.wait(8, "a new file is on the server", || server.has("many/meanwhile.txt"));
    pc.check(pc.downloading() > 0, "while the download still runs");
    // (The download takes 12 s, four times the limit for a line on which nothing moves.)
    pc.wait(60, "the slow download is complete", || held(&pc.local("pin/film.bin")).is_some_and(|(n, _)| n as usize == 6 * MB));
    let got = act(&["sum", &pc.path("pin/film.bin")]);
    pc.check(got.contains(&format!("sum {:x},", sum(&big_data(6 * MB)))), &format!("with the right content: {got}"));

    println!("== the connection breaks during a download");
    server.line("GET", "cut.bin", Line::Cut(2 * MB), 1);
    let mark = pc.mark();
    let got = act(&["sum", &pc.path("cut.bin")]);
    pc.check(got.contains(&format!("sum {:x},", sum(&big_data(9 * MB)))), &format!("the file opens all the same: {got}"));
    pc.check(count(&pc.since(mark).1, "GET cut.bin") >= 2, "after a second request for the rest");

    println!("== a file is opened just after another device changed it");
    server.put("changed/same-size.txt", b"other version\n");
    pc.reads("changed/same-size.txt", "other version\n");
    server.put("changed/other-size.txt", b"a version of another size\n");
    let first = act(&["read", &pc.path("changed/other-size.txt")]);
    pc.check(!first.contains("first version"), &format!("never with a text the server no longer has: {first}"));
    let mut last = first;
    pc.wait(15, "it opens with its new text soon after", || {
        last = act(&["read", &pc.path("changed/other-size.txt")]);
        last == "ok 26 bytes: \"a version of another size\\n\""
    });
    // Changed in the middle of the download.
    server.line("GET", "changed/mixed.bin", Line::Slow(MB / 4, millis(150)), 1); // 3.6 s
    let other = server.clone();
    let change = thread::spawn(move || {
        thread::sleep(millis(1800));
        other.put("changed/mixed.bin", &vec![b'b'; 6 * MB]);
    });
    let got = act(&["sum", &pc.path("changed/mixed.bin")]);
    change.join().unwrap();
    pc.check(got.contains(&format!("{} bytes", 6 * MB)) && got.ends_with("1 kinds"), &format!("a file that changes during its download is of one version: {got}"));

    println!("== a file of more than 64 MB, up and down again");
    let size = 70 * MB + 12_345;
    let want = format!("sum {:x},", sum(&big_data(size)));
    let mark = pc.mark();
    act(&["write-big", &pc.path("many/huge.bin"), &size.to_string()]);
    pc.wait(120, "the big file is on the server", || server.has("many/huge.bin"));
    pc.check(server.get("many/huge.bin").is_some_and(|d| d == big_data(size)), "with its whole content");
    pc.check(count(&pc.since(mark).1, "PIECE many/huge.bin") > 1 && server.pieces() == 0, "it went up in pieces, and none is left over");
    pc.idle(30);
    pc.attrib(&["-P", "+U"], "many/huge.bin");
    pc.wait(30, "its space here is freed", || held(&pc.local("many/huge.bin")).is_some_and(|(n, _)| n == 0));
    server.line("GET", "many/huge.bin", Line::Cut(30 * MB), 1);
    let got = act(&["sum", &pc.path("many/huge.bin")]);
    pc.check(got.contains(&want), &format!("it opens again with its content, over a line that breaks once: {got}"));
    pc.idle(30);

    println!("== the sign-in stops working, and is renewed");
    let rows = pc.core.st().count().unwrap();
    server.only_login("u", "a new password");
    act(&["write", &pc.path("many/held.txt"), "written while signed out by the server"]);
    act(&["rename", &pc.path("free/renamed.txt"), &pc.path("free/renamed-again.txt")]);
    pc.wait(30, "Cloud Sync notices", || pc.core.status.auth_failed.load(Ordering::Relaxed));
    thread::sleep(Duration::from_secs(2));
    pc.check(!server.has("many/held.txt") && pc.waiting() > 0, &format!("the changes wait: {}", pc.waiting()));
    let me = Settings { user: "u".into(), user_id: "uid".into() };
    let refused = app::accept_sign_in(&pc.core, &me, "other", "another account", "x");
    pc.check(refused.is_err(), &format!("a sign-in to another account is refused: {refused:?}"));
    thread::sleep(Duration::from_secs(1));
    pc.check(!server.has("many/held.txt"), "and changes nothing");
    app::accept_sign_in(&pc.core, &me, "u", "uid", "a new password").unwrap();
    pc.poll();
    pc.wait(60, "after the sign-in to the same account the changes are sent", || {
        server.get("many/held.txt").as_deref() == Some(b"written while signed out by the server") && server.has("free/renamed-again.txt")
    });
    pc.idle(30);
    pc.check(!pc.core.status.auth_failed.load(Ordering::Relaxed), "the sign-in counts as working");
    pc.check(pc.core.st().count().unwrap() == rows + 1 && pc.here("many/f0001.txt"), "the database and the folder are as they were");

    println!("== a sign-out in the middle of uploads");
    server.line("PUT", "*", Line::SlowUpload(MB / 4, millis(500)), 100);
    server.puts_at_once();
    for name in ["s1", "s2", "s3"] {
        act(&["write-big", &pc.path(&format!("many/{name}.bin")), &(20 * MB).to_string()]);
    }
    act(&["fill", &pc.path("free/dir2"), "30", "not sent "]);
    pc.wait(20, "uploads run", || pc.uploading() >= 3);
    // The app's own sign-out, with this test's account: `own_id()` is what `app::sync_root_id` makes of it.
    let user_id = format!("t{}", std::process::id());
    assert_eq!(app::sync_root_id(&user_id).unwrap().as_hstring(), pc.id.as_hstring());
    Settings { user: "u".into(), user_id }.save().unwrap();
    let mut pc = pc;
    let conn = pc.conn.take().unwrap();
    let (stop, stopped) = mpsc::channel::<()>();
    let connection = thread::spawn(move || {
        let _ = stopped.recv();
        drop(conn);
    });
    *app::app().phase.lock().unwrap() = Phase::Running { core: pc.core.clone(), poll: mpsc::channel().0, stop, connection };
    pc.check(app::unsent() >= 1, &format!("the warning before a sign-out counts what is not sent: {}", app::unsent()));
    let began = Instant::now();
    app::sign_out();
    let took = began.elapsed();
    pc.check(took < Duration::from_secs(8), &format!("the sign-out does not wait for the uploads (40 s): {took:?}"));
    pc.check(pc.core.wait_stopped(millis(0)), "no work goes on");
    pc.check(pc.core.st().count().is_err(), "nothing can write to the database of the account any more");
    pc.check(Store::open().unwrap().count().unwrap() == 0, "and it is empty");
    server.heal();
    thread::sleep(Duration::from_secs(3));
    for name in ["s1", "s2", "s3"] {
        let rel = format!("many/{name}.bin");
        pc.check(!server.has(&rel), &format!("{rel}: no half file on the server"));
        pc.check(fs::read(pc.local(&rel)).is_ok_and(|d| d == big_data(20 * MB)), &format!("{rel}: the file that was not sent is still here, whole"));
    }
    let kept = (0..30).filter(|i| fs::read(pc.local(&format!("free/dir2/f{i:04}.txt"))).is_ok_and(|d| d == format!("not sent {i}").into_bytes())).count();
    pc.check(kept == 30, &format!("so are the small ones: {kept} of 30"));
    pc.finish();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guards_on_this_pc() {
    end_after(15);
    let server = Fake::start();
    for i in 0..620 {
        server.put(&format!("mass/f{i:04}.txt"), format!("file {i}").as_bytes());
    }
    for rel in ["few/a.txt", "few/b.txt", "few/c.txt", "stay/x.txt", "locked/in.txt", "off/move-me.txt", "off/edit-me.txt", "off/container.bin", "off/longer.txt", "stale/a.txt", "stale/b.txt"] {
        server.put(rel, b"first version\n");
    }
    let mut pc = Pc::start(server.clone());
    pc.poll();
    for dir in ["mass", "few", "stay", "locked", "off", "stale"] {
        act(&["list", &pc.path(dir)]);
    }
    pc.reads("off/edit-me.txt", "first version\n");
    pc.reads("off/container.bin", "first version\n");
    pc.reads("off/longer.txt", "first version\n");
    pc.reads("stale/a.txt", "first version\n");
    pc.idle(60);
    pc.poll();

    println!("== a folder is listed that has an old file, and one that is missing");
    server.put("stale/a.txt", b"second version, of another size\n");
    // (Windows tells Cloud Sync nothing about what its own process does: the item is just missing.)
    fs::remove_file(pc.local("stale/b.txt")).unwrap();
    pc.core.populate("stale").unwrap();
    pc.check(pc.here("stale/b.txt"), "the missing item is made again");
    pc.poll();
    pc.reads("stale/a.txt", "second version, of another size\n");
    pc.reads("stale/b.txt", "first version\n");
    pc.idle(20);

    println!("== an item that can't be read does not end the look at the folder at the start");
    pc.disconnect();
    act(&["rename", &pc.path("off/move-me.txt"), &pc.path("stay/moved.txt")]);
    act(&["write", &pc.path("off/edit-me.txt"), "edited while closed"]);
    act(&["write", &pc.path("off/new.txt"), "made while closed"]);
    act(&["edit-quietly", &pc.path("off/container.bin"), "FIRST"]);
    {
        // (Added to by a program that keeps the rest: Windows may still call the file in sync.)
        let mut f = fs::OpenOptions::new().append(true).open(pc.local("off/longer.txt")).unwrap();
        std::io::Write::write_all(&mut f, b"and more\n").unwrap();
    }
    println!("  after the edits: {} / {}", local_state(&pc.local("off/container.bin")), local_state(&pc.local("off/longer.txt")));
    // Nobody may list this folder.
    let access = |args: &[&str]| Command::new("icacls.exe").arg(pc.local("locked")).args(args).stdout(Stdio::null()).status().unwrap().success();
    assert!(access(&["/deny", "*S-1-1-0:(RD)"]));
    let unreadable = fs::read_dir(pc.local("locked")).is_err();
    let census = pc.core.census();
    let given_back = access(&["/remove:d", "*S-1-1-0"]);
    pc.check(unreadable && given_back, "(a folder could not be read for a while)");
    pc.check(census.is_ok(), &format!("the look at the folder goes on: {census:?}"));
    let mark = pc.mark();
    pc.connect();
    pc.wait(60, "a file moved while Cloud Sync was closed is moved on the server", || server.has("stay/moved.txt") && !server.has("off/move-me.txt"));
    pc.wait(60, "an edit made meanwhile is sent", || server.get("off/edit-me.txt").as_deref() == Some(b"edited while closed"));
    pc.wait(60, "also one that kept the size and the time of the file", || server.get("off/container.bin").as_deref() == Some(b"FIRST version\n"));
    pc.wait(60, "and one that only added to it", || server.get("off/longer.txt").as_deref() == Some(b"first version\nand more\n"));
    pc.wait(60, "and so is a new file", || server.get("off/new.txt").as_deref() == Some(b"made while closed"));
    pc.idle(20);
    pc.poll();
    let requests = pc.since(mark).1;
    pc.check(!requests.iter().any(|r| r.starts_with("DELETE ")) && server.has("locked/in.txt"), "nothing is deleted on the server");
    pc.reads("locked/in.txt", "first version\n");

    println!("== the start after a time in which nothing changed");
    pc.disconnect();
    let mark = pc.mark();
    pc.core.census().unwrap();
    pc.core.look_for_changes(&pc.root);
    let looks = pc.core.status.checking.load(Ordering::Relaxed) + pc.waiting();
    pc.idle(20);
    pc.check(looks < 20, &format!("of more than 600 items, none has to be looked at one by one: {looks}"));
    let requests = pc.since(mark).1;
    pc.check(requests.is_empty(), &format!("and nothing is asked of the server: {requests:?}"));

    println!("== a database of Cloud Sync 1.0.x");
    *pc.core.store.lock().unwrap() = Store::closed().unwrap();
    let file = crate::config::data_dir().join("cloudsync.sqlite");
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch("ALTER TABLE items DROP COLUMN local_id; DELETE FROM meta WHERE k = 'root';").unwrap();
    drop(db);
    *pc.core.store.lock().unwrap() = Store::open().unwrap();
    let (rows, before) = (pc.core.st().count().unwrap(), server.paths());
    act(&["write", &pc.path("off/new.txt"), "edited before the upgrade"]);
    let mark = pc.mark();
    pc.connect();
    pc.wait(60, "an edit made before the upgrade is sent", || server.get("off/new.txt").as_deref() == Some(b"edited before the upgrade"));
    pc.idle(20);
    pc.poll();
    let requests = pc.since(mark).1;
    pc.check(!requests.iter().any(|r| r.starts_with("DELETE ") || r.starts_with("MOVE ")) && server.paths() == before, "the server has every item it had");
    pc.check(pc.core.st().count().unwrap() == rows, "the database has every row it had");
    pc.check(pc.core.st().all().unwrap().iter().filter(|r| r.local_id.is_some()).count() > 600, "and now the NTFS ids too");
    pc.check(pc.row("off/new.txt").is_some_and(|r| server.dav().stat("off/new.txt").is_ok_and(|e| e.etag == r.e.etag)), "the edited file counts as sent");

    println!("== the server loses many files at once");
    pc.reads("mass/f0002.txt", "file 2");
    act(&["write", &pc.path("mass/f0001.txt"), "opened and edited"]);
    pc.wait(60, "an edited file is on the server", || server.get("mass/f0001.txt").as_deref() == Some(b"opened and edited"));
    pc.idle(20);
    pc.poll();
    server.remove("few/a.txt");
    pc.poll();
    pc.check(!pc.here("few/a.txt") && pc.held_removals() == 0, "one deleted file is removed here as always");
    server.remove("mass");
    server.put("few/new.txt", b"new\n");
    pc.poll();
    let held = pc.held_removals();
    pc.check(pc.here("mass/f0001.txt") && pc.here("mass/f0500.txt"), "600 deleted files stay here");
    pc.check(held > 600, &format!("and the menu asks about them: {held}"));
    pc.check(pc.here("few/new.txt"), "other changes arrive all the same");
    pc.poll();
    pc.check(pc.here("mass/f0500.txt") && pc.held_removals() == held, "they stay at the next check too");
    // An edit that is not on the server: it must live through the removal the user agrees to.
    server.fail_times("PUT", "mass/f0002.txt", 503, 1000);
    server.fail_times("MKCOL", "mass", 503, 1000);
    pc.check(act(&["write", &pc.path("mass/f0002.txt"), "not sent yet"]) == "ok written", "(one of them is edited)");
    thread::sleep(Duration::from_secs(3));
    pc.core.approve_removals(pc.core.held_list().unwrap().0);
    pc.poll();
    pc.check(!pc.here("mass/f0500.txt"), "after the user agreed they are removed");
    pc.check(fs::read(pc.local("mass/f0002.txt")).is_ok_and(|d| d == b"not sent yet"), "but not the one with an edit that was not sent");
    server.heal();

    println!("== the server says the account is empty");
    pc.idle(60);
    pc.poll();
    for rel in server.paths() {
        server.remove(rel.trim_end_matches('/'));
    }
    pc.poll();
    pc.check(pc.here("stay/x.txt") && pc.here("few/b.txt") && pc.held_removals() > 0, &format!("nothing is removed here: {}", pc.held_removals()));
    pc.finish();
}

/// How long a start takes with many items: `CLOUDSYNC_TEST_ITEMS` (20,000 when it is not set).
#[test]
#[ignore = "a measurement, for a developer: registers a sync root on this PC and makes many placeholders"]
fn start_with_many_items() {
    end_after(110);
    let items: usize = std::env::var("CLOUDSYNC_TEST_ITEMS").ok().and_then(|n| n.parse().ok()).unwrap_or(20_000);
    let server = Fake::start();
    for i in 0..items {
        server.put(&format!("d{:03}/f{i:06}.txt", i / 1000), b"made-up text\n");
    }
    let mut pc = Pc::start(server.clone());
    pc.poll();
    let began = Instant::now();
    for d in 0..items.div_ceil(1000) {
        pc.core.populate(&format!("d{d:03}")).unwrap();
    }
    println!("MEASURED {items} placeholders made in {:?}", began.elapsed());
    pc.idle(1200);
    // The first start writes down the NTFS ids; the second is what every later start is like.
    for start in ["first", "second"] {
        pc.disconnect();
        let began = Instant::now();
        let traced = Traced { inner: Filter::new(pc.core.clone()), trace: pc.trace.clone(), root: pc.root.clone() };
        let conn = connect(&pc.core, || Session::new().connect(&pc.root, traced)).unwrap();
        println!("MEASURED {start} start, the connection and the look at the folder: {:?}", began.elapsed());
        let began = Instant::now();
        conn.filter().inner.state_changed(StateWatchEvent::Changed(vec![pc.root.clone()]));
        pc.conn = Some(conn);
        println!("MEASURED {start} start, the search for changes: {:?}", began.elapsed());
        thread::sleep(millis(700));
        println!("MEASURED {start} start, items in the line: {}", pc.in_line());
        while pc.in_line() > 0 {
            thread::sleep(millis(100));
        }
        println!("MEASURED {start} start, until the line is empty: {:?}", began.elapsed());
    }
    pc.finish();
}

impl Pc {
    fn in_line(&self) -> usize {
        self.waiting() + self.core.status.checking.load(Ordering::Relaxed)
    }
}
