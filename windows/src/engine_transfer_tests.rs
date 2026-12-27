//! Uploads while something else happens to the same file, and files with odd names and times, on a real Windows with
//! the stand-in server (see engine_tests.rs). Each check failed before its fix.

use super::*;
use crate::fake::Line;

impl Pc {
    fn with_folder(server: &Fake, dir: &str) -> Pc {
        let pc = Pc::start(server.clone());
        pc.poll();
        act(&["list", &pc.path("")]);
        act(&["list", &pc.path(dir)]);
        pc.idle(20);
        pc
    }

    fn is_done(self) {
        let failures = self.failures.lock().unwrap().clone();
        drop(self);
        assert!(failures.is_empty(), "{} checks failed:\n{}", failures.len(), failures.join("\n"));
    }
}

/// Another device saves its own version right after this PC's upload, before this PC asks what became of it.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn saved_elsewhere_in_the_same_moment_on_this_pc() {
    end_after(5);
    let server = Fake::start();
    server.put("w/a.txt", b"first");
    server.put("w/same.txt", b"first");
    let pc = Pc::with_folder(&server, "w");
    for (name, theirs) in [("w/a.txt", "the other device's text"), ("w/same.txt", "THEIRS"), ("w/new.txt", "the other device's")] {
        if name != "w/new.txt" {
            pc.reads(name, "first");
        }
        let other = server.clone();
        server.before_answer("PUT", name, move || other.put(name, theirs.as_bytes()));
        pc.check(act(&["write", &pc.path(name), "mine 1"]).starts_with("ok"), "it is saved here");
        pc.wait(20, "it goes up", || count(&server.requests(), &format!("PUT {name}")) == 1);
        pc.idle(20);
        pc.poll();
        pc.idle(20);
        pc.check(server.get(name).as_deref() == Some(theirs.as_bytes()), "the server keeps the newest version");
        pc.reads(name, theirs);
    }
    pc.is_done();
}

/// Its time (or a mark of it) changes while it goes up: no byte of it does.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn touched_during_its_upload_on_this_pc() {
    end_after(5);
    let server = Fake::start();
    server.put("w/a.txt", b"first");
    let pc = Pc::with_folder(&server, "w");
    pc.reads("w/a.txt", "first");
    for name in ["w/a.txt", "w/new.txt"] {
        let path = pc.path(name);
        server.before_answer("PUT", name, move || assert!(act(&["set-time", &path, "1770000000"]).starts_with("ok")));
        pc.check(act(&["write", &pc.path(name), "mine"]).starts_with("ok"), "it is saved here");
        pc.wait(50, "it goes up, with its new time", || server.time_of(name) == Some(1_770_000_000));
        pc.idle(40);
        pc.check(server.get(name).as_deref() == Some(b"mine"), "the server has it");
    }
    pc.check(server.paths() == ["w/", "w/a.txt", "w/new.txt"], &format!("there is no second copy of it: {:?}", server.paths()));
    pc.is_done();
}

/// Cloud Sync is quit (the PC is shut down) in the middle of a big upload, with no pause.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn quit_during_a_big_upload_on_this_pc() {
    end_after(5);
    const BIG: usize = 70 * 1024 * 1024;
    let server = Fake::start();
    server.put("w/there.txt", b"first");
    let mut pc = Pc::with_folder(&server, "w");
    pc.show_in_app();
    let pieces = || count(&server.requests(), "PIECE w/big.bin");
    server.line("PUT", "w/big.bin", Line::Late(Duration::from_millis(700)), 99);
    pc.check(act(&["write-big", &pc.path("w/big.bin"), &BIG.to_string()]).starts_with("ok"), "it is saved here");
    pc.wait(30, "two parts are there", || pieces() >= 2);
    pc.quit_and_start();
    server.heal();
    pc.wait(60, "the big file arrives", || server.get("w/big.bin").is_some_and(|d| sum(&d) == sum(&big_data(BIG))));
    pc.check(pieces() <= 6, &format!("no part that had arrived was sent again: {} for 5", pieces()));
    pc.idle(20);
    pc.check(pc.core.st().parts("w/big.bin").unwrap().is_none() && server.pieces() == 0, "nothing is left over");
    pc.end();
}

/// The name of a file that comes from a Mac: "é" as two characters. Nextcloud stores it as one.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_name_from_a_mac_on_this_pc() {
    end_after(5);
    let server = Fake::start();
    server.compose_names();
    server.put("w/there.txt", b"first");
    let pc = Pc::with_folder(&server, "w");
    let (two, one) = ("w/Cafe\u{301}.txt", "w/Caf\u{e9}.txt");
    pc.check(act(&["write", &pc.path(two), "mine"]).starts_with("ok"), "it is saved here");
    pc.wait(20, "it goes up", || server.has(one));
    for _ in 0..3 {
        pc.idle(20);
        pc.poll();
    }
    pc.idle(20);
    let names = || act(&["list", &pc.path("w")]);
    println!("  here {:?}, server {:?}", names(), server.paths());
    pc.check(names().split('|').count() == 2, "there is one of it here");
    pc.check(server.paths() == ["w/", one, "w/there.txt"], "and one on the server");
    let now = if pc.here(one) { one } else { two };
    pc.reads(now, "mine");
    pc.check(act(&["write", &pc.path(now), "mine again"]).starts_with("ok"), "it is saved again");
    pc.wait(20, "that goes up too", || server.get(one).as_deref() == Some(b"mine again"));
    pc.idle(20);
    pc.poll();
    pc.check(server.paths().len() == 3, "still one");
    pc.is_done();
}

/// A file whose time is 1970, as some archives give it.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_file_with_no_time_on_this_pc() {
    end_after(5);
    let server = Fake::start();
    server.refuse_old_times();
    server.put("w/there.txt", b"first");
    let pc = Pc::with_folder(&server, "w");
    pc.check(act(&["write-old", &pc.path("w/old.txt"), "mine"]).starts_with("ok"), "it is saved here");
    pc.wait(20, "it goes up", || server.has("w/old.txt"));
    for _ in 0..3 {
        pc.idle(2);
        if pc.waiting() > 0 {
            pc.core.enqueue(Work::Retry(pc.local("w/old.txt")));
        }
    }
    pc.idle(5);
    pc.poll();
    pc.check(server.paths() == ["w/", "w/old.txt", "w/there.txt"], &format!("once: {:?}", server.paths()));
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.reads("w/old.txt", "mine");
    pc.is_done();
}

/// One download gets no whole answer. Only that file waits: before, all uploads were held back, as if the server was away.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_short_download_holds_nothing_up_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    server.put("short.bin", &vec![7; 300_000]);
    let pc = Pc::began(&server, &[]);
    pc.idle(20);
    server.line("GET", "short.bin", crate::fake::Line::Cut(0), 1000);
    let core = pc.core.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let (over, seen) = (stop.clone(), thread::spawn({
        let stop = stop.clone();
        move || {
            let mut offline = false;
            while !stop.load(Ordering::Relaxed) {
                offline |= core.status.offline.load(Ordering::Relaxed);
                thread::sleep(Duration::from_millis(5));
            }
            offline
        }
    }));
    pc.attrib(&["+P"], "short.bin");
    pc.wait(20, "the download is tried", || server.requests().iter().any(|r| r == "GET short.bin"));
    let read = act(&["read", &pc.path("short.bin")]);
    pc.check(!read.starts_with("ok"), &format!("it can't be opened: {read}"));
    act(&["write", &pc.path("up.txt"), "goes up"]);
    pc.wait(10, "an upload goes on meanwhile", || server.has("up.txt"));
    over.store(true, Ordering::Relaxed);
    pc.check(!seen.join().unwrap(), "Cloud Sync never counts as offline");
    server.heal();
    pc.wait(90, "then the file comes", || held(&pc.local("short.bin")).is_some_and(|(n, _)| n == 300_000));
    pc.end();
}
