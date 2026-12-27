//! What must never be lost: an edit made here at a bad moment, and what is on this PC when the server loses files.
//! On a real Windows with the stand-in server, like engine_tests.rs. Each case is one an independent review found.

use super::*;
use crate::{
    app::{self, Phase},
    config::{self, Settings},
    fake::Line,
};

fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// `what` happens when the engine comes to `point` with the file `rel`.
pub(super) fn at_the_moment(point: &'static str, rel: &str, what: impl FnOnce() + Send + 'static) {
    MOMENTS.lock().unwrap_or_else(|e| e.into_inner()).push((point, rel.into(), Box::new(what)));
}

impl Pc {
    fn held(&self) -> usize {
        self.core.status.held_removals.load(Ordering::Relaxed)
    }

    /// The user agrees to what the menu shows.
    fn agree(&self) {
        if let Some((items, _)) = self.core.held_list() {
            self.core.approve_removals(items);
        }
    }

    /// The texts of `rel` and of its conflict copies on the server.
    fn texts_on_server(&self, rel: &str) -> Vec<String> {
        let stem = rel.rsplit_once('.').map_or(rel, |(s, _)| s);
        let paths = self.server.paths().into_iter().filter(|p| p.starts_with(stem));
        paths.filter_map(|p| Some(String::from_utf8_lossy(&self.server.get(&p)?).into_owned())).collect()
    }

    /// Cloud Sync is ended and started again.
    fn restart(&mut self) {
        self.disconnect();
        self.core.stop_worker();
        self.core.wait_stopped(Duration::from_secs(20));
        self.core.close_store();
        self.core = Core::new(self.root.clone(), self.server.dav(), Store::open().unwrap());
        start_worker(self.core.clone());
        self.connect();
        self.idle(60);
    }

    /// A folder of made-up files on the server, listed here.
    fn fill(&self, dir: &str, files: usize) {
        for i in 0..files {
            self.server.put(&format!("{dir}/f{i:04}.txt"), format!("{dir} {i}\n").as_bytes());
        }
        self.poll();
        let mut at = String::new();
        for part in dir.split('/') {
            at = join(&at, part);
            act(&["list", &self.path(&at)]);
        }
        self.idle(60);
        self.poll();
    }

    fn finish_all(self) {
        let failures = self.failures.lock().unwrap().clone();
        drop(self);
        assert!(failures.is_empty(), "{} checks failed:\n{}", failures.len(), failures.join("\n"));
    }
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn edits_on_this_pc() {
    end_after(15);
    let server = Fake::start();
    for rel in ["v/box.bin", "v/gap.txt", "v/gap2.txt", "v/lost.txt", "v/plain.txt"] {
        server.put(rel, b"first version\n");
    }
    server.put("v/liar.bin", b"0123456789");
    server.put("v/nameless.bin", b"0123456789");
    server.put("v/twice.txt", b"first version\n");
    server.put("v/refused.txt", b"first version\n");
    server.put("v/size.bin", b"first version\n");
    server.wrong_size("v/liar.bin", 15);
    let mut pc = Pc::start(server.clone());
    pc.poll();
    act(&["list", &pc.path("v")]);
    for rel in ["v/box.bin", "v/gap.txt", "v/gap2.txt", "v/lost.txt", "v/plain.txt", "v/size.bin"] {
        pc.reads(rel, "first version\n");
    }
    pc.idle(20);
    pc.poll();

    println!("== a file that keeps its size and time is edited here and on another device");
    server.put("v/box.bin", b"OTHER version\n");
    act(&["edit-quietly", &pc.path("v/box.bin"), "THESE"]);
    pc.wait(30, "this PC's edit reaches the server", || pc.texts_on_server("v/box.bin").contains(&"THESE version\n".to_string()));
    pc.check(server.get("v/box.bin").as_deref() == Some(b"OTHER version\n"), "beside the other device's");
    pc.idle(20);
    pc.poll();
    pc.reads("v/box.bin", "OTHER version\n");

    println!("== the answer to an upload is lost");
    server.line("PUT", "v/lost.txt", Line::Lost, 1);
    act(&["write", &pc.path("v/lost.txt"), "sent once"]);
    pc.wait(60, "it counts as sent in the end", || held(&pc.local("v/lost.txt")).is_some_and(|(_, in_sync)| in_sync) && pc.row("v/lost.txt").is_some_and(|r| r.e.size == 9));
    pc.check(pc.texts_on_server("v/lost.txt") == ["sent once"], &format!("with no conflict copy of itself: {:?}", pc.texts_on_server("v/lost.txt")));
    server.line("PUT", "v/lost-new.txt", Line::Lost, 1);
    act(&["write", &pc.path("v/lost-new.txt"), "new, sent once"]);
    pc.wait(60, "so does a new file", || held(&pc.local("v/lost-new.txt")).is_some_and(|(_, in_sync)| in_sync));
    pc.check(pc.texts_on_server("v/lost-new.txt") == ["new, sent once"], &format!("also with no copy: {:?}", pc.texts_on_server("v/lost-new.txt")));

    println!("== after a refused upload the server's file contradicts its list");
    server.put("v/size.bin", b"OTHER version\n");
    server.wrong_size("v/size.bin", 99);
    act(&["edit-quietly", &pc.path("v/size.bin"), "THESE"]);
    pc.wait(20, "the edit reaches the server, as a conflict copy", || pc.texts_on_server("v/size.bin").contains(&"THESE version\n".to_string()));
    pc.check(server.get("v/size.bin").as_deref() == Some(b"OTHER version\n"), "beside the other device's version");

    println!("== the user saves at the moment the server's new version is put in place");
    for (point, rel) in [("before the refresh", "v/gap.txt"), ("in the refresh", "v/gap2.txt")] {
        server.put(rel, b"second version, of another size\n");
        server.fail_times("PUT", rel, 500, 1); // (so that no upload saves the edit first)
        let path = pc.path(rel);
        at_the_moment(point, rel, move || {
            act(&["write", &path, "my edit"]);
        });
        pc.poll();
        let now = act(&["read", &pc.path(rel)]);
        pc.check(now.contains("my edit"), &format!("{point}: the edit is still here: {now}"));
        pc.wait(60, "and reaches the server", || pc.texts_on_server(rel).contains(&"my edit".to_string()));
        pc.check(server.get(rel).as_deref() == Some(b"second version, of another size\n"), "beside the other device's version");
    }

    println!("== a server that says two sizes, or no version, for a file");
    let ask = |rel: &str| {
        let gets = || count(&server.requests(), &format!("GET {rel}"));
        let before = gets();
        let path = pc.path(rel);
        let reader = thread::spawn(move || act(&["read", &path]));
        thread::sleep(Duration::from_secs(8));
        let (asked, ended) = (gets() - before, reader.is_finished());
        (asked, ended, reader)
    };
    let (asked, ended, reader) = ask("v/liar.bin");
    // (Windows itself asks some ten times before it gives a program an error.)
    pc.check(ended && asked <= 30, &format!("two sizes: the program gets an error: ended {ended}, {asked} requests in 8 s"));
    pc.check(ended && reader.join().unwrap().starts_with("error"), "(an error)");
    server.no_etag("v/nameless.bin");
    pc.core.st().relist("v").unwrap();
    let mut row = pc.row("v/nameless.bin").unwrap().e;
    row.etag.clear();
    pc.core.st().upsert(&row, None).unwrap();
    let before = server.requests().len();
    let (_, ended, _reader) = ask("v/nameless.bin");
    let asked = server.requests()[before..].iter().filter(|r| r.contains("nameless")).count();
    pc.check(ended && asked <= 40, &format!("no version: the same: ended {ended}, {asked} requests in 8 s"));
    // Windows refuses to start the download over: that must not count as "tried" for this version.
    server.put("v/refused.txt", b"other version\n");
    REFUSED_RESTARTS.store(1, Ordering::SeqCst);
    let first = act(&["read", &pc.path("v/refused.txt")]);
    pc.check(REFUSED_RESTARTS.load(Ordering::SeqCst) == 0, &format!("(a new start was refused once: {first})"));
    pc.reads("v/refused.txt", "other version\n");
    // One new start for each version: a file that changes twice still opens.
    for text in ["other version\n", "third version\n"] {
        server.put("v/twice.txt", text.as_bytes());
        pc.reads("v/twice.txt", text);
        pc.attrib_unpin("v/twice.txt");
    }

    println!("== an internal error in the lanes");
    let mine: Vec<String> = (0..12).map(|i| format!("v/panic{i}.txt")).collect();
    for rel in &mine {
        let core = pc.core.clone();
        at_the_moment("work", rel, move || {
            let _held = core.renames.lock();
            panic!("made by the test");
        });
        act(&["write", &pc.path(rel), "x"]);
    }
    act(&["write", &pc.path("v/plain.txt"), "after the errors"]);
    act(&["rename", &pc.path("v/box.bin"), &pc.path("v/box2.bin")]);
    pc.wait(20, "other files still go up", || server.get("v/plain.txt").as_deref() == Some(b"after the errors"));
    pc.wait(20, "and so do renames", || server.has("v/box2.bin"));
    pc.wait(60, "the files with the error are tried again, and arrive", || mine.iter().all(|r| server.has(r)));

    println!("== a sign-in while the sign-out still runs");
    let user_id = format!("t{}", std::process::id());
    config::set_password("u", "p").unwrap();
    Settings { user: "u".into(), user_id }.save().unwrap();
    server.line("PUT", "v/slow.txt", Line::Late(Duration::from_secs(5)), 1);
    act(&["write", &pc.path("v/slow.txt"), "x"]);
    pc.wait(10, "an upload waits for its answer", || server.requests().iter().any(|r| r == "PUT v/slow.txt"));
    let conn = pc.conn.take().unwrap();
    let (stop, stopped) = mpsc::channel::<()>();
    let connection = thread::spawn(move || {
        let _ = stopped.recv();
        drop(conn);
    });
    *app::app().phase.lock().unwrap() = Phase::Running { core: pc.core.clone(), poll: mpsc::channel().0, stop, connection };
    let out = thread::spawn(app::sign_out);
    let (mut looks, mut offered) = (0, 0);
    // (The thread may need a moment to begin: until then the account just runs.)
    while !out.is_finished() && !matches!(*app::phase(), app::Phase::SigningOut) {
        thread::sleep(millis(1));
    }
    while !out.is_finished() {
        let now = app::is_signed_out() || app::may_start();
        // (Looked at after that: the account is let go before a sign-in is offered.)
        if Settings::load().signed_in() {
            looks += 1;
            offered += now as usize;
        }
        thread::sleep(millis(20));
    }
    out.join().unwrap();
    pc.check(looks > 50 && offered == 0, &format!("no sign-in is offered or begun until it has ended: {offered} of {looks} times"));
    pc.check(app::is_signed_out() && !Settings::load().signed_in(), "after that it is");
    pc.finish_all();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn removals_on_this_pc() {
    end_after(15);
    let server = Fake::start();
    server.put("keep/open.txt", b"first version\n");
    server.put("keep/edited.txt", b"first version\n");
    for rel in ["keep/raced.txt", "keep/readonly-new.txt", "keep/readonly.txt", "keep/readonly-cloud.txt", "keep/saved.txt", "keep/counted.txt", "repo/objects/one.txt", "repo/config"] {
        server.put(rel, b"first version\n");
    }
    server.put("target/there.txt", b"x\n");
    server.put("closed/inside.txt", b"x\n");
    let mut pc = Pc::start(server.clone());
    pc.poll();
    for dir in ["keep", "target", "repo", "repo/objects"] {
        act(&["list", &pc.path(dir)]); // ("closed" is never opened)
    }
    pc.reads("keep/open.txt", "first version\n");
    for rel in ["keep/edited.txt", "keep/readonly-new.txt", "keep/readonly.txt", "keep/saved.txt", "keep/counted.txt", "repo/objects/one.txt"] {
        pc.reads(rel, "first version\n");
    }

    println!("== moves on the server are no deletes, however many");
    pc.fill("move/one", 600);
    server.rename("move/one", "target/one");
    pc.poll();
    pc.check(!pc.here("move/one") && pc.here("target/one") && pc.held() == 0, &format!("a folder of 600 files moved: {}", pc.held()));
    pc.fill("many", 600);
    server.mkdir("target/new");
    for i in 0..600 {
        let to = if i < 300 { "target/new" } else { "closed" }; // a new folder, and one that was never opened here
        server.rename(&format!("many/f{i:04}.txt"), &format!("{to}/f{i:04}.txt"));
    }
    pc.poll();
    pc.check(!pc.here("many/f0001.txt") && !pc.here("many/f0500.txt") && pc.held() == 0, &format!("600 files moved one by one: {}", pc.held()));

    println!("== this PC goes on while the server is asked what else is gone");
    // (What an upload of the file at that moment does to its row.)
    server.remove("keep/raced.txt");
    let core = pc.core.clone();
    at_the_moment("before the removal", "keep/raced.txt", move || {
        let mut now = core.st().get("keep/raced.txt").unwrap().unwrap().e;
        now.etag = "uploaded just now".into();
        core.st().upsert(&now, None).unwrap();
    });
    pc.poll();
    pc.check(pc.here("keep/raced.txt"), "a file uploaded meanwhile is not removed");
    pc.poll();
    pc.check(!pc.here("keep/raced.txt"), "the next check decides");

    println!("== read-only files, alone and in a folder");
    for rel in ["keep/readonly-new.txt", "keep/readonly.txt", "keep/readonly-cloud.txt", "repo/objects/one.txt"] {
        pc.attrib(&["+R"], rel);
    }
    pc.idle(10);
    pc.poll();
    for rel in ["keep/readonly.txt", "keep/readonly-cloud.txt", "repo"] {
        server.remove(rel);
    }
    server.put("keep/readonly-new.txt", b"the second version\n");
    pc.poll();
    pc.reads("keep/readonly-new.txt", "the second version\n");
    pc.check(fs::metadata(pc.local("keep/readonly-new.txt")).is_ok_and(|m| m.permissions().readonly()), "a read-only file gets the new version, and stays read-only");
    pc.check(!pc.here("keep/readonly.txt") && !pc.here("keep/readonly-cloud.txt"), "read-only files the server deleted are removed");
    pc.check(!pc.here("repo"), "and so is a folder with one");
    pc.poll();
    pc.check(pc.row("").zip(server.dav().stat("").ok()).is_some_and(|(row, now)| row.e.etag == now.etag), "and the top folder counts as checked");

    println!("== the user saves just before the file is removed");
    server.remove("keep/saved.txt");
    server.fail_times("PUT", "keep/saved.txt", 500, 1); // (so that no upload saves the edit first)
    let path = pc.path("keep/saved.txt");
    at_the_moment("before the disk removal", "saved.txt", move || {
        act(&["write", &path, "my edit"]);
    });
    pc.poll();
    pc.check(fs::read(pc.local("keep/saved.txt")).is_ok_and(|d| d == b"my edit"), "the edit is still here");
    pc.wait(60, "and reaches the server", || server.get("keep/saved.txt").as_deref() == Some(b"my edit"));
    pc.idle(20);
    pc.poll();

    println!("== a removal counts before it is done, and once");
    let before = pc.core.st().removed_since(0).unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let (core, seen2) = (pc.core.clone(), seen.clone());
    at_the_moment("before the disk removal", "counted.txt", move || {
        seen2.store(core.st().removed_since(0).unwrap(), Ordering::SeqCst);
    });
    server.remove("keep/counted.txt");
    let open = fs::OpenOptions::new().read(true).open(pc.local("keep/counted.txt")).unwrap();
    for _ in 0..3 {
        pc.poll(); // (in use: it can't be removed)
    }
    let after = pc.core.st().removed_since(0).unwrap();
    pc.check(seen.load(Ordering::SeqCst) == before + 1, &format!("it is written down first: {before}, then {}", seen.load(Ordering::SeqCst)));
    pc.check(pc.here("keep/counted.txt") && after == before, &format!("and taken back when it failed: {after}"));
    drop(open);
    pc.poll();
    pc.check(!pc.here("keep/counted.txt") && pc.core.st().removed_since(0).unwrap() == before + 1, "done later, it counts once");

    println!("== deletes in batches");
    pc.fill("a", 400);
    pc.fill("b", 350);
    server.remove("a");
    pc.poll();
    pc.check(!pc.here("a") && pc.held() == 0, "400 deleted files are removed here");
    server.remove("b");
    pc.poll();
    pc.check(pc.here("b/f0001.txt") && pc.held() > 0, &format!("350 more on the same day are asked about: {}", pc.held()));
    pc.restart();
    pc.poll();
    pc.check(pc.here("b/f0001.txt") && pc.held() > 0, &format!("also after a restart: {}", pc.held()));
    let before = pc.held();
    server.remove("target/there.txt");
    pc.poll();
    pc.check(pc.here("target/there.txt") && pc.held() == before + 1, &format!("one more delete waits with them: {}", pc.held()));

    println!("== an answer is for what was shown, once");
    pc.fill("later", 620);
    let open = fs::OpenOptions::new().read(true).open(pc.local("keep/open.txt")).unwrap();
    server.put("keep/open.txt", b"second version, longer\n"); // (the check has something left to do)
    pc.agree();
    server.remove("later/f0001.txt"); // deleted after the menu was looked at
    pc.poll();
    pc.check(!pc.here("b") && !pc.here("target/there.txt"), "what was shown is removed after the user agreed");
    pc.check(pc.here("later/f0001.txt") && pc.held() == 1, &format!("a file deleted after that is asked about: {}", pc.held()));
    server.remove("later");
    pc.poll();
    pc.check(pc.here("later/f0500.txt") && pc.held() >= 619, &format!("the next mass delete is asked about again: {}", pc.held()));
    // The answer is used up by the next check, also one that fails.
    pc.agree();
    server.fail_once("PROPFIND", "", 503);
    let _ = pc.core.poll();
    pc.poll();
    pc.check(pc.here("later/f0500.txt") && pc.held() >= 619, "an answer does not wait for a later check");
    pc.agree();
    pc.poll();
    pc.check(!pc.here("later"), "agreed anew, they are removed");
    drop(open);

    println!("== many deletes beside an approval");
    pc.fill("shown", 520);
    pc.fill("unseen", 300);
    server.remove("shown");
    pc.poll();
    server.remove("unseen");
    pc.agree();
    pc.poll();
    pc.check(!pc.here("shown"), "the folder the user was asked about is removed");
    pc.check(pc.here("unseen/f0001.txt") && pc.held() == 301, &format!("the other one is not: {}", pc.held()));
    pc.agree();
    pc.poll();
    pc.check(!pc.here("unseen") && pc.held() == 0, "until the user agreed to that too");

    println!("== a folder with many items is empty now");
    pc.fill("full", 520);
    for i in 0..520 {
        server.remove(&format!("full/f{i:04}.txt"));
    }
    pc.poll();
    pc.check(pc.here("full/f0001.txt") && pc.held() == 520, &format!("nothing is removed: {}", pc.held()));
    pc.agree();
    pc.poll();
    pc.check(!pc.here("full/f0001.txt") && pc.held() == 0, "until the user agrees");

    println!("== the server is restored from an old backup");
    pc.fill("work", 30);
    let backup = server.backup();
    pc.fill("since", 510);
    pc.reads("since/f0002.txt", "since 2\n");
    server.put("keep/edited.txt", b"second version, on the server\n");
    pc.poll();
    pc.reads("keep/edited.txt", "second version, on the server\n");
    act(&["edit-quietly", &pc.path("since/f0002.txt"), "SINCE"]);
    pc.wait(30, "(an edit is sent)", || server.get("since/f0002.txt").as_deref() == Some(b"SINCE 2\n"));
    pc.idle(20);
    pc.poll();
    server.restore(backup);
    // Restored servers give out the ids of the lost files again.
    for i in 0..40 {
        server.put(&format!("work/new{i:02}.txt"), b"made after the restore\n");
        server.put(&format!("since2/new{i:02}.txt"), b"made after the restore\n");
    }
    act(&["write", &pc.path("keep/edited.txt"), "edited here"]);
    pc.idle(30);
    pc.poll();
    pc.check(pc.here("since/f0001.txt") && pc.here("since/f0500.txt") && pc.held() >= 500, &format!("what is newer than the backup stays here: {}", pc.held()));
    pc.reads("since/f0002.txt", "SINCE 2\n");
    pc.wait(40, "an edit made here reaches the restored server", || pc.texts_on_server("keep/edited.txt").contains(&"edited here".to_string()));
    pc.check(server.get("keep/edited.txt").as_deref() == Some(b"first version\n"), "beside the version of the backup");
    act(&["list", &pc.path("work")]);
    pc.reads("work/new05.txt", "made after the restore\n");
    pc.finish_all();
}

impl Pc {
    fn attrib_unpin(&self, rel: &str) {
        self.attrib(&["-P", "+U"], rel);
        self.wait(20, "(its space is freed)", || held(&self.local(rel)).is_some_and(|(n, _)| n == 0));
    }
}
