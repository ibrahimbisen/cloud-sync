//! What an independent review of the engine found, on a real Windows with the stand-in server (see engine_tests.rs):
//! changes made in a pause that depend on each other, blocked files that are taken off the list, folders that are
//! opened below a rename that waits, uploads that fail. Each check failed before its fix.

use serde_json::Value;

use super::{
    window::{ok, state},
    *,
};
use crate::{
    blocklist, config, prefs,
    fake::Line,
    ui_api::{self, Command as Cmd, Status as Shown},
};

pub(super) fn text(server: &Fake, rel: &str) -> Option<String> {
    server.get(rel).map(|d| String::from_utf8_lossy(&d).into_owned())
}

/// What the files below `dir` on the server say, sorted.
pub(super) fn texts(server: &Fake, dir: &str) -> Vec<String> {
    let mut all: Vec<String> = server.paths().iter().filter(|p| p.starts_with(dir)).filter_map(|p| text(server, p)).collect();
    all.sort();
    all
}

impl Pc {
    pub(super) fn began(server: &Fake, dirs: &[&str]) -> Pc {
        let pc = Pc::start(server.clone());
        pc.show_in_app();
        pc.checked();
        act(&["list", &pc.path("")]);
        for d in dirs {
            act(&["list", &pc.path(d)]);
        }
        pc.idle(20);
        pc
    }

    pub(super) fn does(&self, args: &[&str]) {
        let r = act(args);
        self.check(r.starts_with("ok "), &format!("{} works: {r}", args[0]));
    }

    /// Several checks of the server, one after the other, with everything done in between.
    pub(super) fn settle(&self, rounds: usize) {
        for _ in 0..rounds {
            self.idle(40);
            let _ = ui_api::command(Cmd::SyncNow);
            thread::sleep(Duration::from_secs(2));
        }
        self.idle(40);
    }

    pub(super) fn shows(&self, rel: &str) -> String {
        if self.here(rel) { act(&["read", &self.path(rel)]) } else { "not here".into() }
    }

    pub(super) fn show_both(&self) {
        for p in self.server.paths() {
            println!("  server {p}: {:?}", text(&self.server, &p).map(|t| t.chars().take(40).collect::<String>()));
        }
        let mut todo = vec![String::new()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(self.local(&d)).into_iter().flatten().flatten() {
                let rel = join(&d, &e.file_name().to_string_lossy());
                println!("  here {rel}: {}, row {:?}", local_state(&self.local(&rel)), self.row(&rel).map(|r| (r.e.id, r.e.etag, r.listed)));
                if e.path().is_dir() {
                    todo.push(rel);
                }
            }
        }
    }
}

// MARK: - Changes in a pause that depend on each other

fn dependent_changes(restarts: usize) {
    end_after(12);
    let server = Fake::start();
    for d in ["rec", "del", "twice", "chain", "atomic", "outdir", "again", "taken"] {
        for f in ["old", "new", "third"] {
            server.put(&format!("{d}/{f}.txt"), format!("{d} {f}\n").as_bytes());
        }
    }
    for f in ["x", "z", "same"] {
        server.put(&format!("fa/{f}.txt"), format!("fa {f}\n").as_bytes());
    }
    server.put("top/sub/deep.txt", b"deep\n");
    server.put("top/sub/cloud.txt", b"cloud\n");
    server.put("top/edit.txt", b"edit\n");
    server.put("top/online.txt", b"online\n");
    // ("top/sub" is not opened yet.)
    let mut pc = Pc::began(&server, &["rec", "del", "twice", "chain", "atomic", "outdir", "again", "taken", "fa", "top"]);
    for d in ["rec", "del", "twice", "atomic", "outdir", "again", "taken"] {
        for f in ["old", "new", "third"] {
            pc.reads(&format!("{d}/{f}.txt"), &format!("{d} {f}\n"));
        }
    }
    pc.reads("top/edit.txt", "edit\n");
    pc.idle(20);
    ok(Cmd::Pause { minutes: None });
    let p = |rel: &str| pc.path(rel);

    println!("== the old version goes to the Recycle Bin, and the new one gets its name; the same with a delete for good");
    pc.does(&["recycle", &p("rec/old.txt")]);
    pc.does(&["rename", &p("rec/new.txt"), &p("rec/old.txt")]);
    pc.does(&["delete", &p("del/old.txt")]);
    pc.does(&["rename", &p("del/new.txt"), &p("del/old.txt")]);
    println!("== one name is replaced twice");
    pc.does(&["rename", &p("twice/new.txt"), &p("twice/old.txt")]);
    pc.does(&["rename", &p("twice/third.txt"), &p("twice/old.txt")]);
    println!("== a file is renamed twice, and another device takes the name in between; it is only in the cloud");
    pc.does(&["rename", &p("chain/old.txt"), &p("chain/b.txt")]);
    pc.does(&["rename", &p("chain/b.txt"), &p("chain/c.txt")]);
    server.put("chain/b.txt", b"another device's b\n");
    println!("== a rename, then two saves of the \"write beside it, then replace\" kind");
    pc.does(&["rename", &p("atomic/old.txt"), &p("atomic/doc.txt")]);
    pc.does(&["replace", &p("atomic/doc.txt"), "save one"]);
    pc.does(&["replace", &p("atomic/doc.txt"), "save two"]);
    println!("== a folder is moved out, and another one is made with its name");
    pc.does(&["rename", &p("outdir"), &pc.base.join("outside").join("outdir").display().to_string()]);
    pc.does(&["mkdir", &p("outdir")]);
    pc.does(&["write", &p("outdir/fresh.txt"), "fresh"]);
    println!("== a file goes to the Recycle Bin, and a new one is made with its name");
    pc.does(&["recycle", &p("again/old.txt")]);
    pc.does(&["write", &p("again/old.txt"), "made again"]);
    println!("== a file is renamed to a name that another device takes, and a new one is made with the old name");
    pc.does(&["rename", &p("taken/old.txt"), &p("taken/b.txt")]);
    pc.does(&["write", &p("taken/old.txt"), "a new one of the old name"]);
    server.put("taken/b.txt", b"another device's\n");
    println!("== a folder is renamed twice with changes in it in between, and another device takes the name in between");
    pc.does(&["rename", &p("fa"), &p("fb")]);
    pc.does(&["rename", &p("fb/x.txt"), &p("fb/y.txt")]);
    pc.does(&["delete", &p("fb/z.txt")]);
    pc.does(&["rename", &p("fb"), &p("fc")]);
    server.put("fb/theirs.txt", b"another device's folder\n");
    println!("== a folder is renamed, then one in it is opened for the first time, and a file in it edited");
    pc.does(&["rename", &p("top"), &p("top2")]);
    pc.does(&["list", &p("top2/sub")]);
    pc.reads("top2/sub/deep.txt", "deep\n");
    pc.does(&["write", &p("top2/edit.txt"), "edited below a renamed folder"]);
    server.put("top/online.txt", b"online, changed there\n");

    for _ in 0..restarts {
        thread::sleep(Duration::from_secs(1));
        pc.quit_and_start();
        thread::sleep(Duration::from_secs(2));
        println!("  journal: {:?}", pc.core.st().journal());
    }
    ok(Cmd::Resume);
    pc.settle(5);
    pc.show_both();

    let is = |rel: &str, t: &str| text(&server, rel).as_deref() == Some(t);
    pc.check(is("rec/old.txt", "rec new\n") && !server.has("rec/new.txt"), "6: recycled, and another one has its name: so on the server");
    pc.check(is("del/old.txt", "del new\n") && !server.has("del/new.txt"), "6: deleted, and another one has its name: so on the server");
    pc.check(pc.shows("rec/old.txt").contains("rec new") && pc.shows("del/old.txt").contains("del new"), "and here");
    pc.check(is("twice/old.txt", "twice third\n") && texts(&server, "twice/").len() == 1, &format!("6: replaced twice: the last one is there, alone: {:?}", texts(&server, "twice/")));
    pc.check(is("chain/b.txt", "another device's b\n"), "3: the other device's file is still under its name");
    pc.check(is("chain/c.txt", "chain old\n") && !server.has("chain/old.txt"), "3: the renamed file has its last name");
    pc.check(pc.shows("chain/c.txt").contains("chain old") && pc.shows("chain/b.txt").contains("another device's b"), "3: both open here, each with its own text");
    pc.check(is("atomic/doc.txt", "save two") && !server.has("atomic/old.txt"), "5: the last save is on the server");
    pc.check(is("outdir/fresh.txt", "fresh") && texts(&server, "outdir/").len() == 1, &format!("6: of the folder that was moved out nothing is left, the new one is there: {:?}", texts(&server, "outdir/")));
    pc.check(is("again/old.txt", "made again") && texts(&server, "again/").len() == 3, "a file made again has its new text");
    let all = texts(&server, "taken/");
    pc.check(["taken old\n", "a new one of the old name", "another device's\n"].iter().all(|t| all.iter().any(|a| a == t)), &format!("of three files that want two names none is lost: {all:?}"));
    pc.check(is("fb/theirs.txt", "another device's folder\n") && texts(&server, "fb/").len() == 1, "3: the other device's folder is as it was");
    pc.check(is("fc/y.txt", "fa x\n") && is("fc/same.txt", "fa same\n") && !server.has("fa") && !server.has("fc/x.txt"), "3: the folder that was renamed twice has its last name");
    pc.check(!server.has("fc/z.txt") && !pc.here("fc/z.txt"), "what was deleted in it is gone on both sides, also after restarts");
    pc.check(is("top2/edit.txt", "edited below a renamed folder") && !server.has("top"), "4: the edit in a renamed folder arrives");
    pc.check(pc.shows("top2/online.txt").contains("changed there"), "4: what another device changed in it meanwhile is here");

    println!("== later changes in the folder that was opened during the pause");
    server.put("top2/sub/from-server.txt", b"later\n");
    pc.does(&["delete", &pc.path("top2/sub/deep.txt")]);
    pc.does(&["write", &pc.path("top2/sub/cloud.txt"), "edited here later"]);
    pc.sync_until(40, "4: an edit in it arrives", || is("top2/sub/cloud.txt", "edited here later"));
    pc.wait(20, "4: a delete in it reaches the server", || !server.has("top2/sub/deep.txt"));
    pc.sync_until(20, "4: what another device adds in it shows up", || pc.here("top2/sub/from-server.txt"));
    pc.check(!server.paths().iter().any(|p| p.starts_with("top2") && p.contains("conflict")), "with no conflict copy");
    pc.wait(40, "nothing waits any more", || state().waiting_count == 0 && pc.waiting() == 0);
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn dependent_changes_on_this_pc() {
    dependent_changes(0);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn dependent_changes_with_a_restart_on_this_pc() {
    dependent_changes(1);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn dependent_changes_with_two_restarts_on_this_pc() {
    dependent_changes(2);
}

// MARK: - Blocked files that are taken off the list

#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    Button,
    ByHand,
    ByHandWhileClosed,
}

/// Rows, disk and server drift apart while an item is blocked. Taken off the list, nothing may be lost on either side.
fn unblocked(how: How) {
    end_after(15);
    let server = Fake::start();
    // Two rounds: the changes are made, and the lines taken off the list, without and in a pause.
    for d in ["go", "pause"] {
        for f in ["web", "webcloud", "bin", "del", "out", "both", "edit", "same"] {
            server.put(&format!("{d}/{f}.raw"), format!("{d} {f}\n").as_bytes());
        }
        for f in ["web", "bin", "same"] {
            server.put(&format!("{d}/{d}priv/in/{f}.txt"), format!("{d} priv {f}\n").as_bytes());
            server.put(&format!("{d}/{d}weg/{f}.txt"), format!("{d} weg {f}\n").as_bytes());
            server.put(&format!("{d}/{d}rec/{f}.txt"), format!("{d} rec {f}\n").as_bytes());
        }
        server.put(&format!("{d}/other.txt"), b"other\n");
    }
    let dirs = ["go", "go/gopriv", "go/gopriv/in", "go/goweg", "go/gorec", "pause", "pause/pausepriv", "pause/pausepriv/in", "pause/pauseweg", "pause/pauserec"];
    let mut pc = Pc::began(&server, &dirs);
    for d in ["go", "pause"] {
        for f in ["web", "bin", "del", "out", "both", "edit", "same"] {
            pc.reads(&format!("{d}/{f}.raw"), &format!("{d} {f}\n"));
        }
        for f in ["web", "bin", "same"] {
            for sub in ["priv/in", "weg", "rec"] {
                let what = sub.split('/').next().unwrap();
                pc.reads(&format!("{d}/{d}{sub}/{f}.txt"), &format!("{d} {what} {f}\n"));
            }
        }
    }
    pc.idle(20);
    for d in ["go", "pause"] {
        println!("== {how:?}, {d}: blocked, and then changed on both sides");
        let patterns = ["*.raw".to_string(), format!("{d}priv/"), format!("{d}weg"), format!("/{d}/{d}rec")];
        for p in &patterns {
            ok(Cmd::AddBlocked { pattern: p.clone() });
        }
        thread::sleep(Duration::from_secs(1));
        if d == "pause" {
            ok(Cmd::Pause { minutes: None });
        }
        let p = |rel: &str| pc.path(&format!("{d}/{rel}"));
        pc.does(&["recycle", &p("bin.raw")]);
        pc.does(&["delete", &p("del.raw")]);
        pc.does(&["rename", &p("out.raw"), &pc.base.join("outside").join(format!("{d}.raw")).display().to_string()]);
        pc.does(&["delete", &p("both.raw")]);
        pc.does(&["write", &p("edit.raw"), "edited while it was blocked"]);
        pc.does(&["write", &p("made.raw"), "made while it was blocked"]);
        pc.does(&["recycle", &p(&format!("{d}priv/in/bin.txt"))]);
        pc.does(&["recycle", &p(&format!("{d}rec"))]);
        for f in ["web.raw", "webcloud.raw", "both.raw"] {
            server.remove(&format!("{d}/{f}"));
        }
        server.remove(&format!("{d}/{d}priv/in/web.txt"));
        server.remove(&format!("{d}/{d}weg"));
        let _ = ui_api::command(Cmd::SyncNow);
        thread::sleep(Duration::from_secs(4));
        pc.idle(20);
        pc.check(pc.here(&format!("{d}/web.raw")) && pc.here(&format!("{d}/{d}weg/web.txt")), "while blocked, what is deleted online stays here");
        pc.check(["bin.raw", "del.raw", "out.raw"].iter().all(|f| server.has(&format!("{d}/{f}"))), "2: and what is deleted here stays online");

        println!("== {how:?}, {d}: taken off the list");
        let by_hand = || {
            let file = config::data_dir().join("blocklist.txt");
            let now = fs::read_to_string(&file).unwrap();
            fs::write(&file, now.lines().filter(|l| !patterns.iter().any(|p| p == l.trim())).map(|l| format!("{l}\r\n")).collect::<String>()).unwrap();
            println!("  blocked now: {:?}", blocklist::listed().len());
        };
        match how {
            How::Button => patterns.iter().for_each(|p| {
                ok(Cmd::RemoveBlocked { pattern: p.clone() });
            }),
            How::ByHand => by_hand(),
            How::ByHandWhileClosed => {
                app_quit(&mut pc);
                by_hand();
                app_start(&mut pc);
            }
        }
        thread::sleep(Duration::from_secs(1));
        if d == "pause" {
            ok(Cmd::Resume);
        }
        server.put(&format!("{d}/other.txt"), b"other, changed\n"); // (anything in the folder changes)
        pc.settle(4);
        for round in ["after it", "after a restart"] {
            let on = |rel: &str, t: &str| text(&server, &format!("{d}/{rel}")).as_deref() == Some(t);
            let shows = |rel: &str, t: &str| pc.shows(&format!("{d}/{rel}")).contains(t);
            pc.check(on("web.raw", &format!("{d} web\n")) && shows("web.raw", &format!("{d} web")), &format!("1, {round}: a file that was only here is uploaded, and stays"));
            for f in ["bin", "del", "out"] {
                pc.check(on(&format!("{f}.raw"), &format!("{d} {f}\n")) && shows(&format!("{f}.raw"), &format!("{d} {f}")), &format!("2, {round}: a file that was removed here ({f}) stays on the server and comes back"));
            }
            pc.check(on("edit.raw", "edited while it was blocked") && on("made.raw", "made while it was blocked"), &format!("{round}: what was edited or made meanwhile is uploaded"));
            pc.check(on("same.raw", &format!("{d} same\n")) && !server.has(&format!("{d}/both.raw")), &format!("{round}: the others are as they were"));
            for (dir, f) in [("priv/in", "web"), ("priv/in", "bin"), ("priv/in", "same"), ("weg", "web"), ("weg", "same"), ("rec", "bin"), ("rec", "same")] {
                let (rel, t) = (format!("{d}{dir}/{f}.txt"), format!("{d} {} {f}\n", dir.split('/').next().unwrap()));
                act(&["list", &pc.path(&format!("{d}/{d}{dir}"))]);
                pc.check(on(&rel, &t) && shows(&rel, t.trim()), &format!("1 and 2, {round}: {rel} is on both sides"));
            }
            pc.check(!server.paths().iter().any(|p| p.contains("conflict")), &format!("{round}: no conflict copy"));
            if round == "after it" {
                pc.quit_and_start();
                server.put(&format!("{d}/other.txt"), b"other, changed once more\n");
                pc.settle(3);
            }
        }
        pc.wait(40, "nothing waits any more", || state().waiting_count == 0 && pc.waiting() == 0);
    }
    println!("== from now on they are synced like any other");
    pc.does(&["delete", &pc.path("go/same.raw")]);
    server.remove("go/bin.raw");
    pc.wait(20, "a delete here reaches the server", || !server.has("go/same.raw"));
    pc.sync_until(20, "a delete online arrives here", || !pc.here("go/bin.raw"));
    pc.show_both();
    pc.end();
}

pub(super) fn app_quit(pc: &mut Pc) {
    crate::app::quit();
    pc.conn = None;
    thread::sleep(Duration::from_secs(1));
    pc.core.wait_stopped(Duration::from_secs(20));
    pc.core.close_store();
    prefs::forget();
}

pub(super) fn app_start(pc: &mut Pc) {
    pc.core = Core::new(pc.root.clone(), pc.server.dav(), Store::open().unwrap());
    prefs::get().apply(&pc.core.dav.control);
    start_worker(pc.core.clone());
    pc.connect();
    pc.show_in_app();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn unblocked_by_button_on_this_pc() {
    unblocked(How::Button);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn unblocked_by_hand_on_this_pc() {
    unblocked(How::ByHand);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn unblocked_while_closed_on_this_pc() {
    unblocked(How::ByHandWhileClosed);
}

/// The list changes in the middle of a pause, and a renamed item leaves the list by its new name.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn blocked_for_a_while_on_this_pc() {
    end_after(12);
    let server = Fake::start();
    for f in ["bin", "web", "early", "late", "same"] {
        server.put(&format!("b/{f}.raw"), format!("{f}\n").as_bytes());
        server.put(&format!("n/{f}.raw"), format!("n {f}\n").as_bytes());
        server.put(&format!("dir/obj/{f}.txt"), format!("build {f}\n").as_bytes());
    }
    let mut pc = Pc::began(&server, &["b", "n", "dir", "dir/obj"]);
    for f in ["bin", "web", "early", "late", "same"] {
        pc.reads(&format!("b/{f}.raw"), &format!("{f}\n"));
        pc.reads(&format!("n/{f}.raw"), &format!("n {f}\n"));
        pc.reads(&format!("dir/obj/{f}.txt"), &format!("build {f}\n"));
    }
    pc.idle(20);

    println!("== put on the list and taken off again within one pause");
    ok(Cmd::Pause { minutes: None });
    pc.does(&["recycle", &pc.path("b/early.raw")]); // (before that: meant for the server too)
    ok(Cmd::AddBlocked { pattern: "/b/*.raw".into() });
    pc.does(&["recycle", &pc.path("b/bin.raw")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::RemoveBlocked { pattern: "/b/*.raw".into() });
    pc.quit_and_start();
    ok(Cmd::Resume);
    pc.settle(4);
    pc.check(server.has("b/bin.raw") && pc.here("b/bin.raw"), "2: what was removed here while it was blocked is on both sides");
    pc.check(server.has("b/late.raw") && pc.here("b/late.raw"), "the others too");

    println!("== blocked items get a name that is not on the list");
    ok(Cmd::AddBlocked { pattern: "/n/*.raw".into() });
    ok(Cmd::AddBlocked { pattern: "/dir/obj".into() });
    thread::sleep(Duration::from_secs(1));
    server.remove("n/web.raw");
    server.remove("dir/obj/web.txt");
    pc.does(&["recycle", &pc.path("dir/obj/bin.txt")]);
    let _ = ui_api::command(Cmd::SyncNow);
    thread::sleep(Duration::from_secs(3));
    pc.does(&["rename", &pc.path("n/web.raw"), &pc.path("n/web.txt")]);
    pc.does(&["rename", &pc.path("n/same.raw"), &pc.path("n/same.txt")]);
    pc.does(&["rename", &pc.path("dir"), &pc.path("dir2")]);
    pc.settle(4);
    pc.show_both();
    pc.check(text(&server, "n/web.txt").as_deref() == Some("n web\n") && pc.shows("n/web.txt").contains("n web"), "1: a file that was only here is uploaded under its new name, and stays");
    pc.check(text(&server, "n/same.txt").as_deref() == Some("n same\n") && pc.shows("n/same.txt").contains("n same"), "a file that the server has gets the new name there");
    for f in ["web", "bin", "same"] {
        act(&["list", &pc.path("dir2/obj")]);
        pc.check(text(&server, &format!("dir2/obj/{f}.txt")) == Some(format!("build {f}\n")) && pc.shows(&format!("dir2/obj/{f}.txt")).contains(&format!("build {f}")), &format!("1 and 2: {f}.txt of a folder that is no longer on the list is on both sides"));
    }

    println!("== a folder with a blocked file in it is deleted here");
    ok(Cmd::AddBlocked { pattern: "/dir2/obj/same.txt".into() });
    thread::sleep(Duration::from_secs(1));
    pc.does(&["recycle", &pc.path("dir2/obj")]);
    pc.settle(2);
    pc.check(server.has("dir2/obj/same.txt"), "2: the server keeps the blocked file");

    println!("== renamed off the list while the app is closed");
    app_quit(&mut pc);
    pc.does(&["rename", &pc.path("n/late.raw"), &pc.path("n/late.txt")]);
    app_start(&mut pc);
    pc.settle(3);
    pc.check(texts(&server, "n/").contains(&"n late\n".to_string()) && server.has("n/late.txt") && pc.shows("n/late.txt").contains("n late"), "it has the new name on both sides");
    pc.end();
}

// MARK: - Items that are deleted online and made again there

/// The server gives an item that is made again another id. What is done to it here afterwards is done to the new one, and
/// what was done before the new one was seen here is not.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn made_again_online_on_this_pc() {
    end_after(12);
    let server = Fake::start();
    let dirs = ["del", "ren", "bin", "unseen", "paused", "mine", "closed", "early", "early2", "stale", "swap"];
    for d in dirs {
        server.put(&format!("x/{d}/a.txt"), format!("{d} a\n").as_bytes());
        server.put(&format!("x/{d}/in/deep.txt"), format!("{d} deep\n").as_bytes());
    }
    for f in ["del", "ren", "same"] {
        server.put(&format!("x/{f}.txt"), format!("{f} one\n").as_bytes());
    }
    let opened: Vec<String> = std::iter::once("x".to_string()).chain(dirs.iter().filter(|d| **d != "unseen").flat_map(|d| [format!("x/{d}"), format!("x/{d}/in")])).collect();
    let mut pc = Pc::began(&server, &opened.iter().map(String::as_str).collect::<Vec<_>>());
    pc.reads("x/del.txt", "del one\n");
    pc.reads("x/del/a.txt", "del a\n");
    let blob = |pc: &Pc, rel: &str| open_placeholder(&pc.local(rel)).ok().and_then(|p| p.info().ok().flatten()).map(|i| String::from_utf8_lossy(i.blob()).into_owned());
    let agree = |pc: &Pc, rel: &str| pc.check(blob(pc, rel).is_some() && blob(pc, rel) == pc.row(rel).map(|r| r.e.id), &format!("{rel}: its placeholder has the id of its row: {:?}, {:?}", blob(pc, rel), pc.row(rel).map(|r| r.e.id)));
    let again = |d: &str| {
        server.remove(&format!("x/{d}"));
        server.put(&format!("x/{d}/b.txt"), format!("{d} b\n").as_bytes());
        server.put(&format!("x/{d}/in/deep.txt"), format!("{d} deep, again\n").as_bytes());
    };

    println!("== deleted and made again, and seen here; then deleted and renamed here");
    for d in ["del", "ren", "bin", "unseen", "closed"] {
        again(d);
    }
    server.rename("x/swap", "x/swapped"); // (this one lives on under another name)
    server.put("x/swap/b.txt", b"swap b\n");
    for f in ["del", "ren", "same"] {
        server.remove(&format!("x/{f}.txt"));
        server.put(&format!("x/{f}.txt"), format!("{f} two\n").as_bytes());
    }
    pc.sync_until(30, "the new ones are here", || ["del", "ren", "bin", "closed"].iter().all(|d| pc.here(&format!("x/{d}/b.txt")) && !pc.here(&format!("x/{d}/a.txt"))));
    pc.settle(2);
    act(&["list", &pc.path("x/swap")]);
    act(&["list", &pc.path("x/swapped")]);
    pc.idle(20);
    for rel in ["x/del", "x/del/in", "x/ren", "x/ren/in", "x/bin", "x/closed", "x/unseen", "x/swap", "x/swapped", "x/del.txt", "x/ren.txt", "x/same.txt"] {
        agree(&pc, rel);
    }
    pc.check(pc.shows("x/swap/b.txt").contains("swap b") && !pc.here("x/swap/a.txt") && pc.shows("x/swapped/a.txt").contains("swap a") && !pc.here("x/swapped/b.txt"), "a folder that was renamed online, and the new one of its old name, each have their own content");
    pc.reads("x/same.txt", "same two\n");
    pc.reads("x/bin/in/deep.txt", "bin deep, again\n");
    pc.does(&["delete", &pc.path("x/swap")]);
    pc.does(&["delete", &pc.path("x/del")]);
    pc.does(&["rename", &pc.path("x/ren"), &pc.path("x/ren2")]);
    pc.does(&["recycle", &pc.path("x/bin")]);
    pc.does(&["delete", &pc.path("x/unseen")]);
    pc.does(&["delete", &pc.path("x/del.txt")]);
    pc.does(&["rename", &pc.path("x/ren.txt"), &pc.path("x/ren2.txt")]);
    pc.wait(30, "the deletes reach the server", || ["x/del", "x/bin", "x/unseen", "x/swap", "x/del.txt"].iter().all(|p| !server.has(p)));
    pc.wait(30, "and the new names", || text(&server, "x/ren2/b.txt").as_deref() == Some("ren b\n") && !server.has("x/ren") && text(&server, "x/ren2.txt").as_deref() == Some("ren two\n") && !server.has("x/ren.txt"));
    pc.settle(2);
    pc.check(server.has("x/swapped/a.txt"), "the folder that was renamed online is still there");
    pc.check(!pc.here("x/del") && !pc.here("x/bin") && pc.shows("x/ren2/b.txt").contains("ren b") && pc.shows("x/ren2/in/deep.txt").contains("again"), "so it is here");

    println!("== deleted here in a pause, while another device makes a new one of that name");
    ok(Cmd::Pause { minutes: None });
    pc.does(&["delete", &pc.path("x/paused")]);
    pc.does(&["delete", &pc.path("x/same.txt")]);
    again("paused");
    server.remove("x/same.txt");
    server.put("x/same.txt", b"another device's\n");
    ok(Cmd::Resume);
    pc.settle(3);
    act(&["list", &pc.path("x/paused")]);
    pc.check(text(&server, "x/paused/b.txt").as_deref() == Some("paused b\n") && pc.shows("x/paused/b.txt").contains("paused b"), "the new folder of the other device stays, and is here");
    pc.check(text(&server, "x/same.txt").as_deref() == Some("another device's\n") && pc.shows("x/same.txt").contains("another device"), "the new file too");
    agree(&pc, "x/paused");

    println!("== deleted online while a file is made in it here: this PC makes the folder again");
    ok(Cmd::Pause { minutes: None });
    pc.does(&["write", &pc.path("x/mine/mine.txt"), "made here"]);
    server.remove("x/mine");
    ok(Cmd::Resume);
    pc.wait(40, "the file is on the server", || server.has("x/mine/mine.txt"));
    pc.settle(3);
    pc.check(!pc.here("x/mine/a.txt") && pc.here("x/mine/mine.txt"), "what was deleted online is gone here, what was made here stays");
    agree(&pc, "x/mine");
    pc.does(&["delete", &pc.path("x/mine")]);
    pc.wait(30, "deleted here, it is gone on the server", || !server.has("x/mine"));

    println!("== sent to the Recycle Bin while the app is closed; and placeholders with an old id, as 4.5.19 left them");
    pc.settle(1);
    app_quit(&mut pc);
    pc.does(&["recycle", &pc.path("x/closed")]);
    let stale = |pc: &Pc, rel: &str| {
        let r = open_placeholder(&pc.local(rel)).map_err(|e| e.to_string()).and_then(|mut p| p.update(UpdateOptions::default().blob(b"old-id"), None).map(|_| ()).map_err(|e| e.to_string()));
        pc.check(r.is_ok(), &format!("{rel} gets an old id: {r:?}"));
    };
    {
        // (4.5.19 forgot the NTFS id of a folder when the server's id of it changed.)
        let st = Store::open().unwrap();
        for rel in ["x/early", "x/early2"] {
            stale(&pc, rel);
            let row = st.get(rel).unwrap().unwrap();
            st.upsert(&Entry { id: "other".into(), ..row.e.clone() }, None).unwrap();
            st.upsert(&row.e, None).unwrap();
            pc.check(st.get(rel).unwrap().unwrap().local_id.is_none(), "no NTFS id is known");
        }
    }
    app_start(&mut pc);
    pc.settle(2);
    pc.check(!server.has("x/closed"), "what went to the Recycle Bin is deleted on the server");
    agree(&pc, "x/early");
    agree(&pc, "x/early2");
    pc.does(&["delete", &pc.path("x/early")]);
    pc.does(&["rename", &pc.path("x/early2"), &pc.path("x/early3")]);
    pc.wait(30, "a delete and a rename of such a folder reach the server", || !server.has("x/early") && !server.has("x/early2") && server.has("x/early3/in/deep.txt"));

    println!("== an old id that nobody has put right: the folder is never on the server alone");
    stale(&pc, "x/stale");
    pc.does(&["delete", &pc.path("x/stale")]);
    pc.settle(3);
    pc.check(server.has("x/stale") == pc.here("x/stale"), &format!("both sides have it, or none: {} {}", server.has("x/stale"), pc.here("x/stale")));
    if pc.here("x/stale") {
        agree(&pc, "x/stale");
        pc.does(&["delete", &pc.path("x/stale")]);
        pc.wait(30, "deleted once more, it is gone on the server", || !server.has("x/stale"));
    }
    pc.show_both();
    pc.check(!server.paths().iter().any(|p| p.contains("conflict")), "no conflict copy");
    pc.wait(40, "nothing waits any more", || state().waiting_count == 0 && pc.waiting() == 0);
    pc.end();
}

// MARK: - A file in the place of a folder, and what was blocked from the start

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn another_kind_and_blocked_from_the_start_on_this_pc() {
    end_after(12);
    let server = Fake::start();
    for f in ["one", "two", "edit", "open"] {
        server.put(&format!("k/{f}"), format!("{f} file\n").as_bytes());
    }
    for d in ["dir1", "dir2", "dir3", "dir4"] {
        server.put(&format!("k/{d}/in.txt"), format!("{d} in\n").as_bytes());
    }
    server.put("hid/seen.txt", b"seen\n");
    server.put("hid/start.log", b"a log\n");
    server.put("hid/sub/build/x.txt", b"built\n");
    server.put("hid/sub/seen.txt", b"seen\n");
    server.put("p/part.bin", &big_data(8 * 1024 * 1024));
    server.put("p/there.txt", b"there\n");
    let mut pc = Pc::began(&server, &["k", "k/dir1", "k/dir3", "hid", "hid/sub", "p"]); // ("k/dir2" was never opened)
    pc.reads("k/one", "one file\n");
    pc.reads("k/edit", "edit file\n");
    pc.reads("k/dir1/in.txt", "dir1 in\n");

    println!("== files become folders online, and folders files");
    for f in ["one", "two", "edit"] {
        server.remove(&format!("k/{f}"));
        server.put(&format!("k/{f}/new.txt"), format!("in {f}\n").as_bytes());
    }
    for d in ["dir1", "dir2"] {
        server.remove(&format!("k/{d}"));
        server.put(&format!("k/{d}"), format!("{d} file\n").as_bytes());
    }
    pc.does(&["write", &pc.path("k/edit"), "edited here"]);
    pc.settle(4);
    for f in ["one", "two", "edit"] {
        act(&["list", &pc.path(&format!("k/{f}"))]);
        pc.check(pc.shows(&format!("k/{f}/new.txt")).contains(&format!("in {f}")), &format!("k/{f} is a folder here, with its content"));
    }
    for d in ["dir1", "dir2"] {
        pc.check(pc.shows(&format!("k/{d}")).contains(&format!("{d} file")), &format!("k/{d} is a file here"));
    }
    pc.check(texts(&server, "k/edit (").contains(&"edited here".to_string()), "what was edited here has a name of its own, and is on the server");

    println!("== made here with the name of something of the other kind that is made online");
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("k/both")]);
    pc.does(&["write", &pc.path("k/both/mine.txt"), "mine"]);
    pc.does(&["write", &pc.path("k/both2"), "my file"]);
    server.put("k/both", b"their file\n");
    server.put("k/both2/theirs.txt", b"their folder\n");
    println!("== a folder is deleted here and a file made in its place, while something changes in the folder online; and the reverse");
    pc.does(&["delete", &pc.path("k/dir3")]);
    pc.does(&["write", &pc.path("k/dir3"), "a file now"]);
    server.put("k/dir3/theirs.txt", b"new in dir3\n");
    pc.does(&["delete", &pc.path("k/open")]);
    pc.does(&["mkdir", &pc.path("k/open")]);
    pc.does(&["write", &pc.path("k/open/mine.txt"), "mine in open"]);
    server.put("k/open", b"changed online\n");
    ok(Cmd::Resume);
    pc.settle(5);
    act(&["list", &pc.path("k/both2")]);
    act(&["list", &pc.path("k/dir3")]);
    pc.show_both();
    pc.check(text(&server, "k/both").as_deref() == Some("their file\n") && pc.shows("k/both").contains("their file"), "the file of the other device is on both sides");
    pc.check(pc.shows("k/both2/theirs.txt").contains("their folder"), "the folder of the other device too");
    pc.check(pc.shows("k/dir3/theirs.txt").contains("new in dir3"), "what is new in the folder that was deleted here is on both sides");
    pc.check(pc.shows("k/open").contains("changed online"), "the new version of the file that was deleted here too");
    for mine in ["mine", "my file", "a file now", "mine in open"] {
        pc.check(texts(&server, "k/").iter().filter(|t| *t == mine).count() == 1, &format!("{mine:?}, made here, is on the server once"));
    }
    pc.wait(40, "nothing waits any more", || state().waiting_count == 0 && pc.waiting() == 0);
    let asked = server.requests().len();
    pc.settle(3);
    pc.check(server.requests().len() - asked < 12, &format!("and nothing is tried again and again: {:?}", &server.requests()[asked..]));

    println!("== a file of which a part is on this disk is blocked, deleted online, and taken off the list");
    // (The connection breaks after 5 MB, and the server is away then.)
    server.line("GET", "p/part.bin", Line::Cut(5 * 1024 * 1024), 1);
    let away = server.clone();
    server.before_answer("GET", "p/part.bin", move || away.fail_times("GET", "p/part.bin", 503, 1000));
    let r = act(&["read", &pc.path("p/part.bin")]);
    let on_disk = open_placeholder(&pc.local("p/part.bin")).unwrap().info().unwrap().unwrap().on_disk_data_size();
    pc.check(r.starts_with("error") && on_disk > 0 && on_disk < 8 * 1024 * 1024, &format!("a part is here: {on_disk} {r:?}"));
    ok(Cmd::AddBlocked { pattern: "/p/part.bin".into() });
    thread::sleep(Duration::from_secs(1));
    server.remove("p/part.bin");
    pc.settle(2);
    pc.check(pc.here("p/part.bin"), "blocked, it stays");
    ok(Cmd::RemoveBlocked { pattern: "/p/part.bin".into() });
    pc.settle(3);
    pc.check(!pc.here("p/part.bin"), "off the list, it is gone: nobody has all of it");
    pc.wait(10, "no problem is left, and nothing waits", || pc.waiting() == 0 && !state().problems.iter().any(|p| p.path.as_deref().unwrap_or("").contains("part.bin")));

    println!("== on the server only, and blocked from the start: taken off the list, it is here");
    pc.check(!pc.here("hid/start.log") && !pc.here("hid/sub/build"), "blocked, they are not here");
    ok(Cmd::RemoveBlocked { pattern: "*.log".into() });
    pc.settle(2);
    pc.check(pc.shows("hid/start.log").contains("a log"), "the file is here, though nothing changed in its folder");
    app_quit(&mut pc);
    let list = config::data_dir().join("blocklist.txt");
    let lines = fs::read_to_string(&list).unwrap();
    fs::write(&list, lines.lines().filter(|l| *l != "build").collect::<Vec<_>>().join("\r\n")).unwrap();
    app_start(&mut pc);
    pc.settle(2);
    act(&["list", &pc.path("hid/sub/build")]);
    pc.check(pc.shows("hid/sub/build/x.txt").contains("built"), "taken out of the file while the app was closed: the folder is here");
    pc.end();
}

// MARK: - Uploads that fail, big uploads, the pause itself

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn failures_and_the_pause_on_this_pc() {
    end_after(12);
    let server = Fake::start();
    server.put("w/there.txt", b"x\n");
    let mut pc = Pc::began(&server, &["w"]);
    pc.wait(20, "up to date", || state().status == Shown::UpToDate);

    println!("== 7: an upload fails and waits for its next try");
    server.fail_times("PUT", "w/open.txt", 423, 1000);
    pc.does(&["write", &pc.path("w/open.txt"), "locked on the server"]);
    pc.wait(20, "it was tried", || count(&server.requests(), "PUT w/open.txt") >= 1);
    thread::sleep(Duration::from_secs(1));
    let never = |secs: u64, what: &str| {
        let end = Instant::now() + Duration::from_secs(secs);
        let mut seen = None;
        while Instant::now() < end {
            let s = state();
            if s.status == Shown::UpToDate {
                seen = Some((s.title, s.waiting_count));
            }
            thread::sleep(Duration::from_millis(50));
        }
        pc.check(seen.is_none(), &format!("7: never \"Up to date\" {what}: {seen:?}"));
    };
    never(8, "while it waits");
    println!("  {:?} {:?} {:?}", state().status, state().title, state().subtitle);

    println!("== 8: a file that the server does not take is made smaller");
    server.fail_times("PUT", "w/big.txt", 413, 3);
    pc.does(&["write", &pc.path("w/big.txt"), "too large, says the server"]);
    pc.wait(130, "it was tried three times", || count(&server.requests(), "PUT w/big.txt") >= 3);
    thread::sleep(Duration::from_secs(2));
    for problem in state().problems {
        ok(Cmd::Dismiss { id: problem.id });
    }
    never(3, "after the problems were dismissed");
    pc.does(&["write", &pc.path("w/other.txt"), "another file in the folder"]);
    pc.wait(10, "the other file is there", || server.has("w/other.txt"));
    pc.check(!server.has("w/big.txt"), "nothing new about it: it waits on");
    pc.does(&["write", &pc.path("w/big.txt"), "small"]);
    pc.wait(10, "8: the changed file is tried at once", || server.has("w/big.txt"));
    server.heal();
    pc.wait(45, "the locked one arrives when it can", || server.has("w/open.txt"));
    pc.wait(10, "then it is up to date", || state().status == Shown::UpToDate);

    println!("== 10: the first request after a pause is lost; no part is sent twice");
    const BIG: usize = 70 * 1024 * 1024;
    let pieces = || count(&server.requests(), "PIECE w/line.bin");
    ok(Cmd::SetLimits { upload: 14 * 1024 * 1024, download: 0 });
    pc.does(&["write-big", &pc.path("w/line.bin"), &BIG.to_string()]);
    pc.wait(60, "two parts are there", || pieces() >= 2);
    ok(Cmd::Pause { minutes: None });
    pc.wait(15, "the upload has stopped", || state().transfers.is_empty());
    thread::sleep(Duration::from_secs(1));
    server.line("PROPFIND", "w/line.bin", Line::Lost, 1);
    ok(Cmd::SetLimits { upload: 0, download: 0 });
    ok(Cmd::Resume);
    pc.wait(90, "the big file arrives", || server.get("w/line.bin").is_some_and(|d| sum(&d) == sum(&big_data(BIG))));
    pc.check(pieces() == 5, &format!("10: each part was sent once: {} of 5", pieces()));

    println!("== 11: parts of an upload that never ends are forgotten");
    ok(Cmd::SetLimits { upload: 14 * 1024 * 1024, download: 0 });
    pc.does(&["write-big", &pc.path("w/lost.bin"), &BIG.to_string()]);
    pc.wait(60, "one part is there", || count(&server.requests(), "PIECE w/lost.bin") >= 1);
    ok(Cmd::Pause { minutes: None });
    pc.wait(15, "the upload has stopped", || state().transfers.is_empty());
    pc.wait(5, "its parts are written down", || pc.core.st().parts("w/lost.bin").unwrap().is_some());
    pc.does(&["delete", &pc.path("w/lost.bin")]);
    ok(Cmd::SetLimits { upload: 0, download: 0 });
    ok(Cmd::Resume);
    pc.settle(2);
    pc.check(pc.core.st().parts("w/lost.bin").unwrap().is_none(), "11: the file was deleted: so are its parts");

    println!("== 11: a pause with an end, and the clock");
    ok(Cmd::Pause { minutes: Some(0.05) });
    pc.wait(10, "it ends by itself", || !state().pause.on);
    thread::sleep(Duration::from_secs(2));
    // The clock is set back by an hour: for the file that is the same as an end that is an hour later.
    let file = config::data_dir().join("prefs.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    for key in ["pausedUntil", "pausedAt"] {
        if let Some(t) = saved[key].as_i64() {
            saved[key] = (t + 3600).into();
        }
    }
    fs::write(&file, saved.to_string()).unwrap();
    pc.quit_and_start();
    pc.check(!state().pause.on, "11: a pause that is over does not come back with the clock set back and a restart");

    println!("== 11: the settings can't be written");
    ok(Cmd::Pause { minutes: None });
    fs::create_dir_all(file.with_extension("json.tmp")).unwrap();
    let r = ui_api::command(Cmd::Resume);
    pc.check(r.is_ok() && !state().pause.on && !pc.core.is_paused(), &format!("11: it resumes all the same: {r:?}"));
    pc.does(&["write", &pc.path("w/after.txt"), "after it"]);
    pc.wait(15, "and sends what waits", || server.has("w/after.txt"));
    fs::remove_dir(file.with_extension("json.tmp")).unwrap();
    pc.sync_until(15, "11: written down as soon as it can be", || !fs::read_to_string(&file).unwrap_or_default().contains("\"paused\": true"));
    pc.end();
}

/// 9: many renames in one pause.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn many_renames_on_this_pc() {
    const MANY: usize = 1000;
    end_after(10);
    let server = Fake::start();
    for i in 0..MANY {
        server.put(&format!("ph/old{i:04}.txt"), format!("{i}\n").as_bytes());
    }
    let mut pc = Pc::began(&server, &["ph"]);
    ok(Cmd::Pause { minutes: None });
    let dir = pc.path("ph");
    let script = format!("$e=0; 0..{} | %{{ try {{ [IO.File]::Move(('{dir}\\old{{0:d4}}.txt' -f $_), ('{dir}\\new{{0:d4}}.txt' -f $_)) }} catch {{ $e++ }} }}; \"errors $e\"", MANY - 1);
    let out = Command::new("powershell.exe").args(["-NoProfile", "-Command", &script]).output().unwrap();
    pc.check(String::from_utf8_lossy(&out.stdout).trim() == "errors 0", "all of them are renamed here");
    pc.reads("ph/new0000.txt", "0\n");
    pc.wait(60, "all of them are written down", || pc.core.st().journal().unwrap().len() == MANY);
    pc.quit_and_start();
    pc.reads("ph/new0999.txt", "999\n");
    ok(Cmd::Resume);
    let began = Instant::now();
    pc.wait(120, "all of them are renamed on the server", || server.paths().iter().filter(|p| p.starts_with("ph/new")).count() == MANY);
    println!("  it took {:?}", began.elapsed());
    pc.idle(60);
    pc.check(!server.paths().iter().any(|p| p.starts_with("ph/old")), "none has its old name");
    pc.reads("ph/new0500.txt", "500\n");
    pc.wait(30, "nothing waits any more", || state().waiting_count == 0 && pc.waiting() == 0);
    pc.end();
}
