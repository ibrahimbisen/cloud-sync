//! What the window shows and does, on a real Windows with the stand-in server (see engine_tests.rs): pause, speed
//! limits, progress, the lists of what happened and of the problems. Everything goes through ui_api.rs, as in the app.

use serde_json::Value;

use super::*;
use crate::{
    app::{self, Phase},
    config::{self, Settings},
    fake::Line,
    prefs,
    ui_api::{self, Command as Cmd, State, Status as Shown},
};

pub(super) fn ok(c: Cmd) -> Option<String> {
    let said = format!("{c:?}");
    let r = ui_api::command(c);
    println!("  window: {said} -> {r:?}");
    r.unwrap_or_else(|e| panic!("{said}: {e}"))
}

fn refused(c: Cmd) -> bool {
    let said = format!("{c:?}");
    let r = ui_api::command(c);
    println!("  window: {said} -> {r:?}");
    r.is_err_and(|e| !e.is_empty())
}

pub(super) fn state() -> State {
    ui_api::state()
}

fn sent(requests: &[String]) -> Vec<&String> {
    requests.iter().filter(|r| ["PUT ", "MOVE ", "DELETE ", "MKCOL ", "PIECE ", "JOIN "].iter().any(|m| r.starts_with(m))).collect()
}

impl Pc {
    /// The engine is that of the app from now on, with its checks of the server, as after a start.
    pub(super) fn show_in_app(&self) {
        app::set_account(Some(Settings { user: "u".into(), user_id: "uid".into() }));
        prefs::get().apply(&self.core.dav.control);
        let (stop, stopped) = mpsc::channel::<()>();
        let connection = thread::spawn(move || {
            let _ = stopped.recv();
        });
        let poll = start_poller(self.core.clone());
        *app::phase() = Phase::Running { core: self.core.clone(), poll, stop, connection };
    }

    /// Cloud Sync is quit and started again, whatever waits.
    pub(super) fn quit_and_start(&mut self) {
        app::quit();
        self.check(self.core.saved.load(Ordering::SeqCst), "at the end everything is written down");
        self.conn = None;
        thread::sleep(Duration::from_secs(1));
        self.core.wait_stopped(Duration::from_secs(20));
        self.core.close_store();
        prefs::forget();
        self.core = Core::new(self.root.clone(), self.server.dav(), Store::open().unwrap());
        prefs::get().apply(&self.core.dav.control);
        start_worker(self.core.clone());
        self.connect();
        self.show_in_app();
    }

    pub(super) fn checked(&self) {
        self.wait(30, "the server was checked", || state().last_check.is_some());
    }

    /// "Sync now", until something is so.
    pub(super) fn sync_until(&self, secs: u64, what: &str, mut done: impl FnMut() -> bool) -> bool {
        let mut asked = Instant::now() - Duration::from_secs(9);
        self.wait(secs, what, || {
            if done() {
                return true;
            }
            if asked.elapsed() > Duration::from_secs(3) {
                let _ = ui_api::command(Cmd::SyncNow);
                asked = Instant::now();
            }
            false
        })
    }

    pub(super) fn end(self) {
        app::quit();
        let mut failures = self.failures.lock().unwrap().clone();
        failures.extend(self.server.lost());
        drop(self);
        assert!(failures.is_empty(), "{} checks failed:\n{}", failures.len(), failures.join("\n"));
    }
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn pause_on_this_pc() {
    end_after(15);
    let server = Fake::start();
    for name in ["a", "b", "both", "changed", "del", "del2", "edit", "open", "out", "pin", "recycle"] {
        server.put(&format!("p/{name}.txt"), format!("{name}, first version\n").as_bytes());
    }
    server.put("p/dir/in.txt", b"in\n");
    let mut pc = Pc::start(server.clone());
    pc.show_in_app();
    pc.checked();
    for dir in ["", "p", "p/dir"] {
        act(&["list", &pc.path(dir)]);
    }
    for name in ["b", "edit", "out", "recycle"] {
        pc.reads(&format!("p/{name}.txt"), &format!("{name}, first version\n"));
    }
    pc.idle(20);

    println!("== a big upload is paused, survives a restart, and goes on where it was");
    const BIG: usize = 70 * 1024 * 1024;
    ok(Cmd::SetLimits { upload: 12 * 1024 * 1024, download: 0 });
    act(&["write-big", &pc.path("p/big.bin"), &BIG.to_string()]);
    let pieces = || count(&server.requests(), "PIECE p/big.bin");
    pc.wait(60, "two parts are on the server", || pieces() >= 2);
    ok(Cmd::Pause { minutes: None });
    let s = state();
    pc.check(s.pause.on && s.pause.until.is_none(), "it is paused");
    pc.wait(15, "the upload has stopped", || state().transfers.is_empty());
    pc.check(state().status == Shown::Paused, &format!("the window says so: {:?} {}", state().status, state().subtitle));
    let there = pieces();

    println!("== changes of every kind during the pause");
    let mark = pc.mark();
    let to = |name: &str| pc.path(&format!("p/{name}"));
    for a in [
        vec!["write", &to("new.txt"), "new"],
        vec!["write", &to("edit.txt"), "edited in the pause"],
        vec!["rename", &to("a.txt"), &to("a2.txt")],
        vec!["rename", &to("a2.txt"), &to("a3.txt")],
        vec!["rename", &to("b.txt"), &to("b2.txt")],
        vec!["write", &to("b2.txt"), "b, renamed and edited"],
        vec!["delete", &to("del.txt")],
        vec!["recycle", &to("recycle.txt")],
        vec!["rename", &to("out.txt"), &pc.base.join("outside").join("out.txt").display().to_string()],
        vec!["rename", &to("dir"), &to("dir2")],
        vec!["mkdir", &to("made")],
        vec!["write", &to("made/inside.txt"), "inside"],
    ] {
        let r = act(&a);
        pc.check(r.starts_with("ok "), &format!("{} works: {r}", a[0]));
    }
    server.put("p/from-server.txt", b"from the server\n");
    pc.attrib(&["+P"], "p/pin.txt");
    pc.wait(10, "the window lists what waits", || {
        let s = state();
        let kinds: HashSet<&str> = s.waiting.iter().map(|w| w.kind).collect();
        s.waiting_count >= 9 && kinds.len() == 3 && s.waiting.iter().any(|w| w.path == "p\\new.txt" && w.name == "new.txt")
    });
    pc.check(refused(Cmd::SyncNow), "\"Sync now\" asks to resume first");
    thread::sleep(Duration::from_secs(3));

    println!("== files that are only in the cloud still open");
    pc.reads("p/open.txt", "open, first version\n");
    pc.reads("p/a3.txt", "a, first version\n");
    server.put("p/changed.txt", b"changed on the server, with another size\n");
    act(&["read", &to("changed.txt")]); // (the first try tells the program to try again)
    let end = Instant::now() + Duration::from_secs(15);
    while !act(&["read", &to("changed.txt")]).contains("another size") && Instant::now() < end {
        thread::sleep(Duration::from_millis(500));
    }
    pc.reads("p/changed.txt", "changed on the server, with another size\n");
    let requests = pc.since(mark).1;
    pc.check(sent(&requests).is_empty(), &format!("nothing was sent: {:?}", sent(&requests)));
    pc.check(!requests.iter().any(|r| r == "PROPFIND " || r == "GET p/pin.txt"), "the server was not checked, and nothing downloaded that nobody opened");
    pc.check(!pc.here("p/from-server.txt"), "what is new on the server does not show up yet");

    println!("== Cloud Sync is quit and started again during the pause");
    let mark = pc.mark();
    pc.quit_and_start();
    pc.check(state().pause.on && state().pause.until.is_none(), "it is still paused");
    let to = |name: &str| pc.path(&format!("p/{name}"));
    act(&["write", &to("new2.txt"), "new after the restart"]);
    act(&["rename", &to("a3.txt"), &to("a4.txt")]);
    act(&["delete", &to("del2.txt")]);
    act(&["write", &to("both.txt"), "both, edited here"]);
    server.put("p/both.txt", b"both, edited there\n");
    pc.reads("p/a4.txt", "a, first version\n");
    pc.wait(30, "the window lists what waits, as before", || state().waiting_count >= 11);
    thread::sleep(Duration::from_secs(3));
    let requests = pc.since(mark).1;
    pc.check(sent(&requests).is_empty(), &format!("nothing was sent: {:?}", sent(&requests)));

    println!("== resumed");
    ok(Cmd::SetLimits { upload: 0, download: 0 });
    ok(Cmd::Resume);
    let text = |rel: &str, t: &str| server.get(rel).as_deref() == Some(t.as_bytes());
    pc.wait(60, "new files are on the server", || text("p/new.txt", "new") && text("p/new2.txt", "new after the restart") && text("p/made/inside.txt", "inside"));
    pc.wait(30, "the edit too", || text("p/edit.txt", "edited in the pause"));
    pc.wait(30, "a file renamed three times has its last name", || text("p/a4.txt", "a, first version\n") && !["a", "a2", "a3"].iter().any(|n| server.has(&format!("p/{n}.txt"))));
    pc.wait(30, "a file renamed and edited has both", || text("p/b2.txt", "b, renamed and edited") && !server.has("p/b.txt"));
    pc.wait(30, "what was deleted, recycled or moved out is gone", || !["del", "del2", "recycle", "out"].iter().any(|n| server.has(&format!("p/{n}.txt"))));
    pc.wait(30, "a renamed folder has its new name", || server.has("p/dir2/in.txt") && !server.has("p/dir"));
    pc.wait(60, "the big file is there, whole", || server.get("p/big.bin").is_some_and(|d| d.len() == BIG && sum(&d) == sum(&big_data(BIG))));
    pc.check(pieces() == 5, &format!("no part of it was sent twice: {} parts, {there} before the restart", pieces()));
    pc.wait(30, "what is to be kept here is downloaded", || held(&pc.local("p/pin.txt")).is_some_and(|(n, _)| n > 0));
    pc.sync_until(30, "what is new on the server shows up", || pc.here("p/from-server.txt"));
    pc.wait(30, "a file edited on both sides is kept twice", || {
        let all: Vec<String> = server.paths().into_iter().filter(|p| p.starts_with("p/both")).filter_map(|p| Some(String::from_utf8_lossy(&server.get(&p)?).into_owned())).collect();
        all.len() == 2 && all.contains(&"both, edited here".into()) && all.contains(&"both, edited there\n".into())
    });
    pc.wait(30, "nothing waits any more", || state().waiting_count == 0 && pc.waiting() == 0);
    pc.check(count(&server.paths(), "") == 0 && server.paths().iter().filter(|p| p.contains("conflict")).count() == 1, &format!("only that file has a conflict copy: {:?}", server.paths()));
    pc.check(!pc.core.is_paused() && !state().pause.on, "it is not paused any more");

    println!("== a pause with an end");
    pc.check(refused(Cmd::Pause { minutes: Some(0.0) }) && refused(Cmd::Pause { minutes: Some(-5.0) }), "a pause needs a time to come");
    ok(Cmd::Pause { minutes: Some(0.1) });
    pc.check(state().pause.until.is_some(), "the window knows its end");
    act(&["write", &pc.path("p/timed.txt"), "in a short pause"]);
    thread::sleep(Duration::from_secs(2));
    pc.check(!server.has("p/timed.txt"), "the file waits");
    pc.wait(30, "it is sent when the time is over", || text("p/timed.txt", "in a short pause"));
    pc.check(!state().pause.on, "the pause has ended by itself");
    pc.end();
}

/// What an update that installs itself waits for (auto_update.rs), seen with the real engine.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn updates_on_this_pc() {
    use crate::{auto_update::{Moment, Wait, PATIENCE_SECS}, updater};
    end_after(10);
    let server = Fake::start();
    server.put("u/film.bin", &big_data(3_000_000));
    server.put("u/other.txt", b"other\n");
    let mut pc = Pc::start(server.clone());
    pc.show_in_app();
    pc.checked();
    // (There is no tray icon in a test: that alone would hold every update back.)
    let now = || Moment { ending: false, ..updater::moment() };
    let wait = || now().wait_for(0, false);
    pc.check(updater::moment().ending, "without an icon that answers, nothing is installed");
    act(&["list", &pc.path("u")]);
    pc.check(wait() == Some(Wait::Transfer), "a program has just looked into a folder");
    pc.wait(60, "a good moment comes by itself", || wait().is_none());

    println!("== a file is opened");
    server.line("GET", "u/film.bin", Line::Slow(300_000, Duration::from_millis(500)), 1);
    let film = pc.path("u/film.bin");
    let opened = thread::spawn(move || act(&["sum", &film]));
    pc.wait(20, "its download holds the update back", || pc.core.status.downloading.load(Ordering::Relaxed) > 0 && wait() == Some(Wait::Transfer));
    opened.join().unwrap();
    pc.check(wait() == Some(Wait::Transfer), "and for a moment after it: a program may open the next one");
    pc.wait(60, "then it is a good moment again", || wait().is_none());

    println!("== a check of the server");
    server.line("PROPFIND", "", Line::Late(Duration::from_secs(4)), 1);
    app::sync_now();
    pc.wait(10, "it holds the update back", || wait() == Some(Wait::Engine));
    pc.wait(20, "until it is over", || wait().is_none());

    println!("== an upload, then one that the server never takes");
    server.line("PUT", "u/up.bin", Line::SlowUpload(200_000, Duration::from_millis(500)), 1);
    act(&["write-big", &pc.path("u/up.bin"), "2000000"]);
    pc.wait(20, "the upload holds it back", || now().moving > 0 && wait() == Some(Wait::Transfer));
    pc.wait(60, "it is sent", || server.has("u/up.bin"));
    server.fail_times("PUT", "u/never.txt", 403, 10_000);
    act(&["write", &pc.path("u/never.txt"), "never"]);
    pc.wait(30, "it was refused", || !state().problems.is_empty());
    pc.wait(60, "it does not hold the update back between its tries", || wait().is_none());

    println!("== a delete that the server never takes");
    server.fail_times("DELETE", "u/other.txt", 500, 10_000);
    act(&["delete", &pc.path("u/other.txt")]);
    pc.wait(20, "it holds the update back", || wait() == Some(Wait::Queue));
    pc.wait(20, "for an hour, not for ever", || now().wait_for(PATIENCE_SECS, false).is_none());

    println!("== a pause");
    ok(Cmd::Pause { minutes: None });
    act(&["write", &pc.path("u/later.txt"), "later"]);
    pc.wait(30, "the change waits, and the update need not", || state().waiting_count >= 2 && now().queued == 0 && wait().is_none());
    pc.quit_and_start();
    pc.check(state().pause.on && state().pause.until.is_none(), "after the restart it is still paused");
    pc.check(!server.has("u/later.txt") && server.has("u/other.txt"), "nothing was sent");
    server.heal();
    ok(Cmd::Resume);
    pc.wait(60, "and then all of it is", || server.get("u/later.txt").as_deref() == Some(b"later".as_slice()) && !server.has("u/other.txt"));
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn limits_on_this_pc() {
    end_after(15);
    let server = Fake::start();
    let film = big_data(2_300_000);
    server.put("l/film.bin", &film);
    let pc = Pc::start(server.clone());
    pc.show_in_app();
    pc.checked();
    act(&["list", &pc.path("l")]);

    println!("== eight uploads at once share the limit");
    ok(Cmd::SetLimits { upload: 400_000, download: 32 * 1024 });
    let s = state().settings;
    pc.check((s.upload_limit, s.download_limit) == (400_000, 32_768), "the window shows the limits");
    ok(Cmd::Pause { minutes: None }); // (so that all of them begin together)
    for i in 0..8 {
        act(&["write-big", &pc.path(&format!("l/u{i}.bin")), "300000"]);
    }
    pc.wait(20, "all of them wait", || state().waiting_count >= 8);
    let before = state().progress;
    pc.check(before.files_left == 8 && before.bytes_total == 2_400_000 && before.bytes_done == 0, &format!("{before:?}"));
    server.puts_at_once();
    ok(Cmd::Resume);
    let began = Instant::now();
    let (mut most, mut fastest, mut last_done, mut timed) = (0, 0, 0, 0);
    pc.wait(60, "all of them are on the server", || {
        let s = state();
        most = most.max(s.transfers.iter().filter(|t| t.direction == "up" && t.total == Some(300_000) && t.done <= 300_000).count());
        fastest = fastest.max(s.progress.up_bps);
        last_done = last_done.max(s.progress.bytes_done);
        timed += (s.status == Shown::Syncing && s.progress.seconds_left.is_some_and(|n| n <= 30)) as usize;
        (0..8).all(|i| server.has(&format!("l/u{i}.bin")))
    });
    let took = began.elapsed().as_secs_f64();
    pc.check((5.0..20.0).contains(&took), &format!("2.4 MB at 400 kB a second took {took:.1} s"));
    pc.check(server.puts_at_once().0 == 8 && most == 8, &format!("eight ran at once, and the window showed {most}"));
    pc.check((200_000..500_000).contains(&fastest), &format!("the window showed {fastest} bytes a second at most"));
    pc.check(last_done > 1_500_000 && timed > 5, &format!("and {last_done} bytes done, with the time left ({timed} times)"));
    pc.idle(20);
    pc.wait(10, "then nothing is left", || state().progress.files_left == 0 && state().transfers.is_empty());

    println!("== a file that is opened under a low limit takes more than a minute");
    let path = pc.path("l/film.bin");
    let began = Instant::now();
    let user = thread::spawn(move || act(&["sum", &path]));
    let mut seen = Vec::new();
    while !user.is_finished() {
        let s = state();
        if let Some(t) = s.transfers.iter().find(|t| t.path == "l\\film.bin" && t.direction == "down") {
            seen.push((t.done, s.progress.down_bps));
        }
        thread::sleep(Duration::from_millis(500));
    }
    let got = user.join().unwrap();
    let took = began.elapsed().as_secs();
    pc.check(took > 62, &format!("it took {took} s"));
    pc.check(got.starts_with(&format!("ok 2300000 bytes, sum {:x}", sum(&film))), &format!("and the program got all of it: {got}"));
    pc.check(seen.len() > 100 && seen.windows(2).all(|w| w[0].0 <= w[1].0), "the window showed how far it was");
    let speeds: Vec<u64> = seen.iter().skip(20).map(|s| s.1).collect();
    pc.check(speeds.iter().all(|s| *s < 60_000) && speeds.iter().any(|s| *s > 20_000), &format!("at the speed that is allowed: {:?}", speeds.iter().max()));
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn window_on_this_pc() {
    end_after(15);
    let server = Fake::start();
    server.owner("Ann Example");
    for name in ["both", "gone", "old", "open"] {
        server.put(&format!("w/{name}.txt"), format!("{name}, first version\n").as_bytes());
    }
    for i in 0..510 {
        server.put(&format!("many/f{i:03}.txt"), b"x\n");
    }
    let mut pc = Pc::start(server.clone());
    pc.show_in_app();
    pc.checked();
    for dir in ["w", "many"] {
        act(&["list", &pc.path(dir)]);
    }

    println!("== the state has every field of the contract, and nothing secret");
    pc.wait(20, "the name of the owner is known", || state().account.and_then(|a| a.display_name).as_deref() == Some("Ann Example"));
    let json = serde_json::to_value(state()).unwrap();
    let keys: Vec<&str> = json.as_object().unwrap().keys().map(String::as_str).collect();
    let mut want = ["phase", "status", "signingInAgain", "title", "subtitle", "account", "server", "folder", "version", "lastCheck", "pause", "progress", "transfers", "waiting", "waitingCount", "recent", "problems", "settings", "update"];
    want.sort_unstable();
    let mut have = keys.clone();
    have.sort_unstable();
    pc.check(have == want, &format!("{have:?}"));
    pc.check(json["phase"] == "running" && json["account"]["user"] == "u" && json["pause"]["until"] == Value::Null && json["signingInAgain"] == false, &json["account"].to_string());
    pc.check(["filesLeft", "bytesDone", "bytesTotal", "upBps", "downBps", "secondsLeft"].iter().all(|k| json["progress"].get(k).is_some()), "progress");
    pc.wait(20, "it is up to date", || state().status == Shown::UpToDate);

    println!("== asked twice a second, it must never wait");
    let took = {
        let _busy = pc.core.st(); // (a long job in the database)
        let began = Instant::now();
        for _ in 0..200 {
            state();
        }
        began.elapsed() / 200
    };
    pc.check(took < Duration::from_millis(10), &format!("one look takes {took:?} while the database is locked"));

    println!("== what happened lately");
    pc.reads("w/open.txt", "open, first version\n");
    act(&["write", &pc.path("w/new.txt"), "new"]);
    act(&["rename", &pc.path("w/old.txt"), &pc.path("w/young.txt")]);
    act(&["delete", &pc.path("w/gone.txt")]);
    let did = |kind: &str, path: &str| state().recent.iter().any(|r| r.kind == kind && r.path == path);
    let all = [("downloaded", "w\\open.txt"), ("uploaded", "w\\new.txt"), ("renamed", "w\\young.txt"), ("deleted", "w\\gone.txt")];
    pc.wait(30, "all of it is listed", || all.iter().all(|(k, p)| did(k, p)));

    println!("== uploads that fail, and why");
    server.fail_times("PUT", "w/full.txt", 507, 1000);
    server.fail_times("PUT", "w/no-right.txt", 403, 1000);
    server.fail_times("PUT", "w/locked.txt", 423, 1000);
    for name in ["full", "no-right", "locked"] {
        act(&["write", &pc.path(&format!("w/{name}.txt")), name]);
    }
    let problem = |path: &str| state().problems.into_iter().find(|p| p.path.as_deref() == Some(path));
    pc.wait(20, "the storage is full", || problem("w\\full.txt").is_some_and(|p| p.kind == "uploadFailed" && p.action == "retry" && p.text.contains("storage is full")));
    pc.wait(20, "no permission", || problem("w\\no-right.txt").is_some_and(|p| p.text.contains("permission")));
    // (A file is tried again every 30 s.)
    pc.wait(50, "a locked file only when it lasts", || problem("w\\locked.txt").is_some_and(|p| p.text.contains("locked")));
    pc.check(state().status == Shown::Attention, &format!("the window asks for attention: {}", state().title));
    let mine = problem("w\\no-right.txt").unwrap();
    ok(Cmd::Dismiss { id: mine.id.clone() });
    pc.check(problem("w\\no-right.txt").is_none(), "a problem can be put away");

    println!("== an existing database without the new tables, then a restart with them");
    // First the restart: the lists are kept.
    pc.quit_and_start();
    pc.check(all.iter().all(|(k, p)| did(k, p)), "what happened is still listed after a restart");
    pc.check(problem("w\\full.txt").is_some() && problem("w\\no-right.txt").is_none(), "so are the problems, and what was put away stays away");
    pc.checked();
    server.heal();
    let id = problem("w\\full.txt").unwrap().id;
    ok(Cmd::Retry { id: id.clone() });
    pc.wait(10, "tried again, it is uploaded at once", || server.has("w/full.txt"));
    pc.wait(10, "and the problem is gone", || problem("w\\full.txt").is_none());
    pc.check(refused(Cmd::Retry { id }), "there is nothing left to try");
    pc.wait(60, "the others arrive by themselves", || server.has("w/no-right.txt") && server.has("w/locked.txt") && state().problems.is_empty());
    pc.idle(20);
    // As the database of version 4.5.19 is: its own tables only.
    app::quit();
    pc.conn = None;
    pc.core.wait_stopped(Duration::from_secs(20));
    pc.core.close_store();
    let db = rusqlite::Connection::open(config::data_dir().join("cloudsync.sqlite")).unwrap();
    db.execute_batch("DROP TABLE journal; DROP TABLE parts; DROP TABLE recent; DROP TABLE problems; DROP TABLE IF EXISTS removals;").unwrap();
    drop(db);
    let mark = pc.mark();
    pc.core = Core::new(pc.root.clone(), server.dav(), Store::open().unwrap());
    start_worker(pc.core.clone());
    pc.connect();
    pc.show_in_app();
    pc.checked();
    pc.idle(20);
    pc.check(state().recent.is_empty() && state().problems.is_empty(), "the lists begin empty");
    pc.check(sent(&pc.since(mark).1).is_empty(), "and nothing is sent or deleted for it");
    act(&["write", &pc.path("w/after.txt"), "after"]);
    pc.wait(20, "it goes on as usual", || server.has("w/after.txt") && did("uploaded", "w\\after.txt"));

    println!("== two versions of a file");
    pc.reads("w/both.txt", "both, first version\n");
    pc.idle(10);
    server.put("w/both.txt", b"both, from another device\n");
    act(&["write", &pc.path("w/both.txt"), "both, from this PC"]);
    let conflict = || state().problems.into_iter().find(|p| p.kind == "conflict");
    pc.sync_until(40, "a conflict is shown", || conflict().is_some_and(|p| p.title.contains("both.txt") && p.action == "showBoth" && p.can_dismiss));
    pc.check(state().recent.iter().any(|r| r.kind == "conflict"), "and listed");
    let copy = server.paths().into_iter().find(|p| p.contains("conflict")).expect("a conflict copy");
    pc.check(conflict().and_then(|p| p.path) == Some(copy.replace('/', "\\")), "its path is the copy");
    pc.wait(20, "both are here soon, without a wait for the next check", || pc.here(&copy));
    pc.idle(10);
    act(&["delete", &pc.path(&copy)]);
    pc.wait(30, "one of them deleted, it is settled", || conflict().is_none());

    println!("== the sign-in expires");
    server.only_login("u", "another password");
    pc.sync_until(20, "the window asks to sign in again", || state().problems.first().is_some_and(|p| p.kind == "signIn" && p.action == "signInAgain" && !p.can_dismiss));
    pc.check(refused(Cmd::Dismiss { id: state().problems[0].id.clone() }), "that can't be put away");
    server.only_login("u", "p");
    pc.sync_until(20, "signed in, it is gone", || state().problems.is_empty());

    println!("== the server loses many files");
    pc.check(refused(Cmd::HeldRemovals), "nothing is held yet");
    for i in 0..510 {
        server.remove(&format!("many/f{i:03}.txt"));
    }
    pc.sync_until(60, "the window asks", || state().problems.iter().any(|p| p.kind == "heldRemovals" && p.count == Some(510) && p.action == "reviewRemovals"));
    let list = |s: Option<String>| -> Value { serde_json::from_str(&s.unwrap()).unwrap() };
    let first = list(ok(Cmd::HeldRemovals));
    pc.check(first["count"] == 510 && first["names"].as_array().unwrap().len() == 200, "with the first 200 names");
    server.put("many/late.txt", b"x\n");
    server.remove("w/open.txt");
    pc.sync_until(60, "one more is gone", || state().problems.iter().any(|p| p.count == Some(511)));
    pc.check(refused(Cmd::ApproveRemovals { token: first["token"].as_str().unwrap().into() }), "a yes to the first list does not count for the second");
    pc.check(refused(Cmd::ApproveRemovals { token: String::new() }) && pc.here("many/f000.txt"), "nor does a yes to nothing");
    let second = list(ok(Cmd::HeldRemovals));
    ok(Cmd::ApproveRemovals { token: second["token"].as_str().unwrap().into() });
    pc.sync_until(60, "agreed, they are removed here, and the question is gone", || !pc.here("many/f000.txt") && !pc.here("w/open.txt") && state().problems.is_empty());
    pc.check(pc.here("many/late.txt"), "and nothing else");

    println!("== files that are kept on this PC only");
    ok(Cmd::AddBlocked { pattern: "*.raw".into() });
    pc.check(state().settings.blocked.iter().any(|b| b.pattern == "*.raw" && !b.is_default) && state().settings.blocked.iter().any(|b| b.pattern == "*.tmp" && b.is_default), "the list has it");
    act(&["write", &pc.path("w/photo.raw"), "raw"]);
    thread::sleep(Duration::from_secs(4));
    pc.check(!server.has("w/photo.raw"), "such a file stays here");
    ok(Cmd::RemoveBlocked { pattern: "*.raw".into() });
    pc.wait(30, "taken off the list, it is uploaded", || server.has("w/photo.raw"));

    println!("== the server does not answer");
    server.line("PROPFIND", "", Line::Lost, 1000);
    pc.sync_until(20, "the window says offline", || state().status == Shown::Offline);
    server.heal();
    pc.sync_until(30, "then up to date", || state().status == Shown::UpToDate);
    let warning = ok(Cmd::SignOut { confirmed: false }).unwrap_or_default();
    pc.check(warning.contains("Sign out") && app::can_sign_out(), "signing out asks first");
    pc.end();
}
