//! File safety when something ends halfway: a program that is still saving, a swap of names that the server or a restart
//! breaks off, changes that wait over a restart, a damaged database. On a real Windows with the stand-in server (see
//! engine_tests.rs).

use super::{
    review::{app_quit, app_start, text, texts},
    window::ok,
    *,
};
use crate::{fake::Line, ui_api::Command as Cmd};

const OTHERS: &str = "another device's\n";

impl Pc {
    /// Every file of the server is here and opens with the server's text, and every file here is on the server.
    fn sides_agree(&self, when: &str) {
        self.show_both();
        for rel in self.server.paths().iter().filter(|p| !p.ends_with('/')) {
            let (want, got) = (text(&self.server, rel).unwrap_or_default(), self.shows(rel));
            self.check(got == format!("ok {} bytes: {want:?}", want.len()), &format!("{when}: {rel} is the same on both sides: {got}"));
        }
        let mut todo = vec![String::new()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(self.local(&d)).unwrap().flatten() {
                let rel = join(&d, &e.file_name().to_string_lossy());
                if !rel.ends_with(".tmp") {
                    self.check(self.server.has(&rel), &format!("{when}: {rel} is on the server too"));
                }
                if e.path().is_dir() {
                    todo.push(rel);
                }
            }
        }
        self.wait(10, &format!("{when}: nothing waits any more"), || self.waiting() == 0);
    }

    fn id_on_server(&self, rel: &str) -> String {
        self.server.dav().stat(rel).map(|e| e.id).unwrap_or_default()
    }

    fn no_name_in_between(&self, when: &str) {
        let odd: Vec<String> = self.server.paths().into_iter().filter(|p| p.contains("renaming")).collect();
        self.check(odd.is_empty(), &format!("{when}: no name in between on the server: {odd:?}"));
        let odd: Vec<String> = ["", "st", "lo", "no", "tk"].iter().flat_map(|d| fs::read_dir(self.local(d)).into_iter().flatten().flatten()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains("renaming")).collect();
        self.check(odd.is_empty(), &format!("{when}: and none here: {odd:?}"));
    }
}

/// A program saves by deleting the file and writing it again some seconds later, while its last save is not sent yet.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn written_again_after_a_delete_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    let all = ["soon", "late", "newer", "newer-late", "gone", "gone-newer"];
    for f in all {
        server.put(&format!("k/{f}.txt"), format!("{f}, first\n").as_bytes());
    }
    let pc = Pc::began(&server, &["k"]);
    let p = |f: &str| pc.path(&format!("k/{f}.txt"));
    let of = |f: &str| text(&server, &format!("k/{f}.txt"));
    for f in all {
        pc.reads(&format!("k/{f}.txt"), &format!("{f}, first\n"));
        server.fail_times("PUT", &format!("k/{f}.txt"), 503, 1000);
    }
    let was = pc.id_on_server("k/soon.txt");
    println!("== each file is saved anew, and the server does not take it");
    for f in all {
        pc.does(&["replace", &p(f), "second, never sent"]);
    }
    // (After the first refusal the others are not even tried: the server counts as down.)
    pc.wait(20, "an upload was tried", || server.requests().iter().any(|r| r.starts_with("PUT k/")));
    thread::sleep(Duration::from_secs(3));
    pc.check(all.iter().all(|f| of(f) == Some(format!("{f}, first\n"))), "the server has the first versions");
    println!("== another device saves some of them; the program deletes each, and writes most of them again");
    for f in ["newer", "newer-late", "gone-newer"] {
        server.put(&format!("k/{f}.txt"), OTHERS.as_bytes());
    }
    let mark = pc.mark();
    for f in all {
        pc.does(&["delete", &p(f)]);
    }
    thread::sleep(Duration::from_secs(3));
    for f in ["soon", "newer"] {
        pc.does(&["write", &p(f), "third\n"]);
    }
    pc.wait(30, "the delete of a file that stays away reaches the server", || !server.has("k/late.txt") && !server.has("k/gone.txt"));
    pc.wait(30, "the version of the other device comes back here", || pc.here("k/newer-late.txt"));
    for f in ["late", "newer-late"] {
        pc.does(&["write", &p(f), "third\n"]);
    }
    server.heal();
    pc.settle(3);
    let sent = pc.since(mark).1;
    pc.check(of("soon").as_deref() == Some("third\n") && pc.id_on_server("k/soon.txt") == was && count(&sent, "DELETE k/soon.txt") == 0, "written again soon: a new version of the same file, and no delete");
    pc.check(of("late").as_deref() == Some("third\n"), "written again late: it is on the server");
    for f in ["newer", "newer-late"] {
        pc.check(of(f).as_deref() == Some(OTHERS), &format!("{f}: the version of the other device is still the file: {:?}", of(f)));
        let both = texts(&server, &format!("k/{f} (conflict"));
        pc.check(both == ["third\n"], &format!("{f}: and what was written here is beside it: {both:?}"));
    }
    pc.check(!server.has("k/gone.txt") && !pc.here("k/gone.txt"), "what was deleted for good is gone");
    pc.check(of("gone-newer").as_deref() == Some(OTHERS) && pc.here("k/gone-newer.txt"), "but not when another device has changed it");
    println!("== a new file is saved again while it goes up for the first time, and is deleted before it goes up again");
    let (path, busy) = (p("fresh"), server.clone());
    server.before_answer("PUT", "k/fresh.txt", move || {
        act(&["set-time", &path, "1780000100"]);
        busy.fail_times("PUT", "k/fresh.txt", 503, 1000);
    });
    pc.does(&["write", &p("fresh"), "a new file\n"]);
    pc.wait(30, "the server has it, and the next try is refused", || server.has("k/fresh.txt") && count(&server.requests(), "PUT k/fresh.txt") >= 2);
    pc.does(&["delete", &p("fresh")]);
    pc.wait(40, "it is deleted on the server too", || !server.has("k/fresh.txt"));
    server.heal();
    pc.settle(2);
    pc.check(!server.has("k/fresh.txt") && !pc.here("k/fresh.txt"), "and it does not come back");
    pc.sides_agree("at the end");
    pc.end();
}

/// Quick renames, then a delete, while the server does not answer. Then the app is started again, and later the server is back.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn renames_and_a_delete_over_a_restart_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    for f in ["s/del", "s/cloud", "s/keep", "s/again", "s/stay", "dir/in", "dir/in2"] {
        server.put(&format!("{f}.txt"), format!("{f}\n").as_bytes());
    }
    let mut pc = Pc::began(&server, &["s", "dir"]);
    for f in ["s/del", "s/keep", "s/again", "dir/in"] {
        pc.reads(&format!("{f}.txt"), &format!("{f}\n"));
    }
    pc.idle(20);
    let again = pc.id_on_server("s/again.txt");
    for from in ["s/del.txt", "s/cloud.txt", "s/keep.txt", "s/again.txt", "dir"] {
        for method in ["MOVE", "PROPFIND", "DELETE"] {
            server.fail_times(method, from, 503, 10_000);
        }
    }
    let p = |pc: &Pc, f: &str| pc.path(f);
    println!("== two renames and a delete, each right after the other");
    for f in ["s/del", "s/cloud", "s/again"] {
        let r = act(&["renames", &p(&pc, &format!("{f}.txt")), &p(&pc, &format!("{f}2.txt")), &p(&pc, &format!("{f}2.txt")), &p(&pc, &format!("{f}3.txt"))]);
        pc.check(r == "ok ok,ok", &format!("both renames work: {r}"));
        pc.does(&["delete", &p(&pc, &format!("{f}3.txt"))]);
    }
    let r = act(&["renames", &p(&pc, "dir"), &p(&pc, "dir2"), &p(&pc, "dir2"), &p(&pc, "dir3")]);
    pc.check(r == "ok ok,ok", &format!("also of a folder: {r}"));
    pc.does(&["delete", &p(&pc, "dir3")]);
    let r = act(&["renames", &p(&pc, "s/keep.txt"), &p(&pc, "s/keep2.txt"), &p(&pc, "s/keep2.txt"), &p(&pc, "s/keep3.txt")]);
    pc.check(r == "ok ok,ok", &format!("and of one that stays: {r}"));
    println!("== a new file gets the first name of a deleted one");
    pc.does(&["write", &p(&pc, "s/again.txt"), "a new one\n"]);
    thread::sleep(Duration::from_secs(4));
    pc.check(server.has("s/del.txt") && server.has("s/keep.txt") && server.has("dir/in.txt"), "the server has none of it yet");
    println!("== the app is started again, and the server is still away");
    app_quit(&mut pc);
    app_start(&mut pc);
    thread::sleep(Duration::from_secs(5));
    pc.check(["s/del.txt", "s/del2.txt", "s/del3.txt", "s/cloud.txt", "s/cloud3.txt", "dir", "dir2", "dir3"].iter().all(|f| !pc.here(f)), "nothing deleted comes back meanwhile");
    pc.check(pc.here("s/keep3.txt") && !pc.here("s/keep.txt"), "and the renamed file keeps its last name");
    println!("== the server is back");
    server.heal();
    pc.settle(4);
    pc.check(server.paths().iter().all(|f| !f.contains("del") && !f.contains("cloud") && !f.starts_with("dir")), &format!("the deleted ones are gone under every name: {:?}", server.paths()));
    pc.check(text(&server, "s/keep3.txt").as_deref() == Some("s/keep\n") && !server.has("s/keep.txt") && !server.has("s/keep2.txt"), "the renamed one has its last name");
    pc.check(text(&server, "s/again.txt").as_deref() == Some("a new one\n"), &format!("the new file is there (id {again} before, {} now)", pc.id_on_server("s/again.txt")));
    pc.check(server.has("s/stay.txt"), "and nobody touched the last one");
    pc.sides_agree("at the end");
    pc.end();
}

/// Two files changed names while the app was closed, and the exchange on the server is broken off in each of its steps.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_swap_that_ends_halfway_on_this_pc() {
    end_after(12);
    let server = Fake::start();
    // The app ends after the first step; the answer to a step is lost; the server refuses the last step; another device takes
    // the name for the last step.
    let dirs = ["st", "lo", "no", "tk"];
    for d in dirs {
        for f in ["a", "b"] {
            server.put(&format!("{d}/{f}.txt"), format!("{d}, was {f}\n").as_bytes());
        }
    }
    let mut pc = Pc::began(&server, &dirs);
    for d in dirs {
        pc.reads(&format!("{d}/a.txt"), &format!("{d}, was a\n")); // (b is only in the cloud)
    }
    pc.idle(20);
    pc.quit_and_start();
    pc.idle(20);
    app_quit(&mut pc);
    for d in dirs {
        let p = |f: &str| pc.path(&format!("{d}/{f}"));
        pc.does(&["renames", &p("a.txt"), &p("x"), &p("b.txt"), &p("a.txt"), &p("x"), &p("b.txt")]);
    }
    server.fail_times("MOVE", "st/b.txt", 503, 10_000);
    for f in ["a", "b"] {
        server.line("MOVE", &format!("lo/{f}.txt"), Line::Lost, 1);
    }
    for n in 1..=9 {
        server.fail_times("MOVE", &format!("no/a (renaming {n}).txt"), 403, 1);
    }
    let taken = server.clone();
    server.before_answer("MOVE", "tk/b.txt", move || taken.put("tk/b.txt", OTHERS.as_bytes()));

    println!("== the app is started; the server stops in the middle of the first swap");
    app_start(&mut pc);
    pc.wait(30, "one file has its name in between", || server.paths().iter().any(|p| p.starts_with("st/a (renaming")));
    thread::sleep(Duration::from_secs(6));
    pc.check(server.has("st/b.txt"), "and the swap does not go on");
    for round in ["after a start in the middle", "after one more start"] {
        app_quit(&mut pc);
        if round == "after a start in the middle" {
            println!("  server, while the app is closed: {:?}", server.paths());
            server.heal();
        }
        app_start(&mut pc);
        pc.settle(4);
        println!("== {round}");
        pc.no_name_in_between(round);
        for d in ["st", "lo"] {
            for (f, was) in [("a", "b"), ("b", "a")] {
                let got = text(&server, &format!("{d}/{f}.txt"));
                pc.check(got == Some(format!("{d}, was {was}\n")), &format!("{round}: {d}/{f}.txt is the other file: {got:?}"));
            }
        }
        for d in ["no", "tk"] {
            let all = texts(&server, &format!("{d}/"));
            pc.check(["a", "b"].iter().all(|f| all.contains(&format!("{d}, was {f}\n"))), &format!("{round}: {d}: both files are there: {all:?}"));
        }
        pc.check(text(&server, "tk/b.txt").as_deref() == Some(OTHERS), &format!("{round}: the other device's file keeps its name"));
        pc.sides_agree(round);
    }
    pc.check(server.requests().iter().all(|r| !r.starts_with("PUT ") && !r.starts_with("DELETE ")), "nothing was uploaded or deleted for it");
    pc.end();
}

/// The old version of a saved file gets a name of the block list, and stays under it.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn saved_with_a_blocked_helper_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    for f in ["doc", "pause", "cloud"] {
        server.put(&format!("w/{f}.txt"), format!("{f}, old\n").as_bytes());
    }
    let mut pc = Pc::began(&server, &["w"]);
    for f in ["doc", "pause"] {
        pc.reads(&format!("w/{f}.txt"), &format!("{f}, old\n"));
    }
    pc.idle(20);
    let ids = ["doc", "pause"].map(|f| (f, pc.id_on_server(&format!("w/{f}.txt"))));
    pc.check(pc.core.blocks().is_listed("w/doc.tmp", false), "the name of the helper is on the block list");
    let save = |pc: &Pc, f: &str, new: &str| {
        pc.does(&["rename", &pc.path(&format!("w/{f}.txt")), &pc.path(&format!("w/{f}.tmp"))]);
        pc.does(&["write", &pc.path(&format!("w/{f}.txt")), new]);
    };
    println!("== saved, and the helper stays: at once, in a pause, and for a file that was only in the cloud");
    save(&pc, "doc", "doc, new\n");
    save(&pc, "cloud", "cloud, new\n");
    pc.settle(1);
    ok(Cmd::Pause { minutes: None });
    save(&pc, "pause", "pause, new\n");
    ok(Cmd::Resume);
    pc.settle(3);
    let same = |pc: &Pc, when: &str| {
        for (f, id) in &ids {
            let now = pc.id_on_server(&format!("w/{f}.txt"));
            pc.check(now == *id && text(&server, &format!("w/{f}.txt")) == Some(format!("{f}, new\n")), &format!("{when}: {f} is the same file on the server with the new text: {id}, now {now}"));
            pc.check(!server.has(&format!("w/{f}.tmp")) && pc.here(&format!("w/{f}.tmp")), &format!("{when}: its helper is here only"));
        }
        pc.check(text(&server, "w/cloud.txt").as_deref() == Some("cloud, new\n"), &format!("{when}: the new text of the third one is there too"));
    };
    same(&pc, "saved");
    app_quit(&mut pc);
    app_start(&mut pc);
    pc.settle(2);
    same(&pc, "after a start");
    println!("== the document gets another name, and before the server knows it the helper is deleted");
    server.fail_times("MOVE", "w/doc.txt", 503, 10_000);
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/doc2.txt")]);
    pc.does(&["delete", &pc.path("w/doc.tmp")]);
    pc.does(&["delete", &pc.path("w/pause.tmp")]);
    thread::sleep(Duration::from_secs(4));
    server.heal();
    pc.settle(2);
    pc.check(text(&server, "w/doc2.txt").as_deref() == Some("doc, new\n") && pc.id_on_server("w/doc2.txt") == ids[0].1, "the document is not deleted with its helper");
    pc.check(text(&server, "w/pause.txt").as_deref() == Some("pause, new\n"), "nor is the other one");
    pc.check(!server.requests().iter().any(|r| r.starts_with("DELETE ")), "no delete was sent at all");
    pc.sides_agree("at the end");
    pc.end();
}

/// The database is damaged while changes wait, and other devices go on: a new one is filled, and nothing may be deleted or
/// overwritten on the server because of that.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_damaged_database_on_this_pc() {
    end_after(12);
    let server = Fake::start();
    let all = ["same", "cloud", "edited", "newer", "both", "moved", "moved-cloud", "deleted", "swap1", "swap2", "saved", "closed-edit", "closed-gone"];
    for f in all {
        server.put(&format!("db/{f}.txt"), format!("{f}, first\n").as_bytes());
    }
    server.put("db/sub/in.txt", b"in, first\n");
    server.put("never/opened.txt", b"opened, first\n");
    let mut pc = Pc::began(&server, &["db", "db/sub"]);
    for f in all.iter().filter(|f| !f.contains("cloud")) {
        pc.reads(&format!("db/{f}.txt"), &format!("{f}, first\n"));
    }
    pc.idle(20);
    println!("== changes that wait");
    ok(Cmd::Pause { minutes: None });
    let p = |pc: &Pc, f: &str| pc.path(&format!("db/{f}.txt"));
    pc.does(&["write", &p(&pc, "edited"), "edited here\n"]);
    pc.does(&["write", &p(&pc, "both"), "both, edited here\n"]);
    pc.does(&["replace", &p(&pc, "saved"), "saved here\n"]);
    pc.does(&["rename", &p(&pc, "moved"), &p(&pc, "moved2")]);
    pc.does(&["rename", &p(&pc, "moved-cloud"), &p(&pc, "moved-cloud2")]);
    pc.does(&["delete", &p(&pc, "deleted")]);
    pc.does(&["renames", &p(&pc, "swap1"), &pc.path("db/x"), &p(&pc, "swap2"), &p(&pc, "swap1"), &pc.path("db/x"), &p(&pc, "swap2")]);
    pc.does(&["write", &p(&pc, "new"), "new here\n"]);
    thread::sleep(Duration::from_secs(2));
    app_quit(&mut pc);
    println!("== the app is closed: the database is damaged, and both sides go on");
    let file = crate::config::data_dir().join("cloudsync.sqlite");
    let size = fs::metadata(&file).unwrap().len() as usize;
    fs::write(&file, vec![0xA5u8; size]).unwrap();
    pc.does(&["write", &p(&pc, "closed-edit"), "edited while closed\n"]);
    pc.does(&["delete", &p(&pc, "closed-gone")]);
    for f in ["newer", "both"] {
        server.put(&format!("db/{f}.txt"), OTHERS.as_bytes());
    }
    server.put("db/sub/in.txt", OTHERS.as_bytes());
    let before: Vec<(String, String)> = server.paths().iter().filter_map(|f| Some((f.clone(), text(&server, f)?))).collect();
    let mark = pc.mark();
    app_start(&mut pc);
    ok(Cmd::Resume);
    pc.settle(4);
    for round in ["with the new database", "after one more start"] {
        println!("== {round}");
        let sent: Vec<String> = pc.since(mark).1.into_iter().filter(|r| !r.starts_with("PROPFIND") && !r.starts_with("GET")).collect();
        pc.check(!sent.iter().any(|r| r.starts_with("DELETE ") || r.starts_with("MOVE ")), &format!("{round}: no delete and no move was sent: {sent:?}"));
        for (f, was) in &before {
            // What only this PC has changed may go up in its place; everything else is as it was.
            let mine = ["db/edited.txt", "db/saved.txt", "db/closed-edit.txt"].contains(&f.as_str());
            let now = text(&server, f);
            pc.check(now.as_deref() == Some(was.as_str()) || mine && now.is_some(), &format!("{round}: the server's {f} is as it was: {now:?}"));
        }
        let there = texts(&server, "db/");
        for t in ["edited here\n", "both, edited here\n", "saved here\n", "new here\n", "edited while closed\n"] {
            pc.check(there.iter().any(|x| x == t), &format!("{round}: what was written here is on the server: {t:?}"));
        }
        pc.check(pc.here("db/deleted.txt") && pc.here("db/closed-gone.txt"), &format!("{round}: what was deleted here comes back"));
        act(&["list", &pc.path("never")]);
        pc.sides_agree(round);
        if round == "with the new database" {
            pc.check(pc.log().contains("the database is damaged"), "the log says so");
            pc.check(fs::read_dir(crate::config::data_dir()).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains("damaged")), "and the damaged one is kept");
            app_quit(&mut pc);
            app_start(&mut pc);
            pc.settle(2);
        }
    }
    println!("== from then on a delete works as always");
    pc.does(&["delete", &p(&pc, "same")]);
    pc.wait(30, "it reaches the server", || !server.has("db/same.txt"));
    pc.end();
}

/// Files and folders are deleted while another program has them open, or while they are being downloaded. Windows puts
/// them in a folder of its own until the last program closes them, and names that place at the end.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn deleted_while_open_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    for i in 0..6 {
        server.put(&format!("disk/{i}.txt"), b"on this disk\n");
        server.mkdir(&format!("dirs/d{i}"));
    }
    for i in 0..20 {
        let rel = format!("load/{i:02}.bin");
        server.put(&rel, &big_data(300_000));
        server.line("GET", &rel, Line::Slow(60_000, Duration::from_millis(100)), 1);
    }
    server.put("ren/a.txt", b"renamed first\n");
    server.put("newer/x.txt", b"first\n");
    server.put("late/y.txt", b"first\n");
    for d in ["disk", "dirs", "load", "ren", "newer", "late"] {
        server.put(&format!("{d}-stays.txt"), b"stays\n");
    }
    let pc = Pc::began(&server, &["disk", "dirs", "load", "ren", "newer", "late"]);
    for i in 0..6 {
        pc.reads(&format!("disk/{i}.txt"), "on this disk\n");
        act(&["list", &pc.path(&format!("dirs/d{i}"))]);
    }
    pc.reads("ren/a.txt", "renamed first\n");
    pc.reads("newer/x.txt", "first\n");
    pc.idle(20);
    let mark = pc.mark();
    println!("== files on this disk, files that are being downloaded, and folders");
    pc.does(&["delete-open", &pc.path("disk"), "1500"]);
    pc.does(&["delete-open", &pc.path("load"), "300", "read"]);
    pc.does(&["delete-open", &pc.path("dirs"), "1500"]);
    println!("== a file with a new name that the server does not know yet");
    server.fail_times("MOVE", "ren/a.txt", 500, 1000);
    pc.does(&["rename", &pc.path("ren/a.txt"), &pc.path("ren/b.txt")]);
    pc.does(&["delete-open", &pc.path("ren"), "1000"]);
    thread::sleep(Duration::from_secs(2));
    server.heal();
    println!("== a delete of which only the end is noticed");
    let path = pc.path("late");
    let deletes = thread::spawn(move || act(&["delete-open", &path, "3000"]));
    pc.wait(10, "it is deleted here", || !pc.here("late/y.txt"));
    pc.conn.as_ref().unwrap().filter().inner.deleting.lock().unwrap().clear();
    pc.check(deletes.join().unwrap().starts_with("ok"), "and closed");
    println!("== a file that another device has changed");
    server.put("newer/x.txt", OTHERS.as_bytes());
    pc.does(&["delete-open", &pc.path("newer"), "1000"]);
    let left = || -> Vec<String> { server.paths().into_iter().filter(|p| p.contains('/') && !p.ends_with('/') || p.starts_with("dirs/d")).collect() };
    pc.wait(60, "what was deleted here is deleted on the server", || left() == ["newer/x.txt"]);
    println!("  left on the server: {:?}", left());
    pc.settle(2);
    pc.reads("newer/x.txt", OTHERS);
    let odd = pc.since(mark).0.into_iter().filter(|c| c.contains("$Extend")).count();
    println!("  Windows named its own folder {odd} times");
    let sent = pc.since(mark).1;
    pc.check(sent.iter().filter(|r| r.starts_with("DELETE ")).count() == 6 + 20 + 6 + 3, "one delete for each");
    pc.check(server.get("newer/x.txt").as_deref() == Some(OTHERS.as_bytes()), "the version of the other device is still there");
    pc.reads("newer/x.txt", OTHERS);
    pc.check(!pc.log().contains("will retry") || !pc.log().contains("NotUnderSyncRoot"), "no change fails because of its place");
    pc.check((0..6).all(|i| !pc.here(&format!("disk/{i}.txt")) && !pc.here(&format!("dirs/d{i}"))), "nothing comes back");
    pc.sides_agree("at the end");
    pc.end();
}

/// Cloud Sync is quit while a big folder that was deleted here is looked through.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn a_big_delete_over_a_restart_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    server.put("w/there.txt", b"first");
    for top in ["big", "other"] {
        for i in 0..300 {
            server.mkdir(&format!("{top}/s{}/d{i:03}", i % 4));
        }
        server.put(&format!("{top}/s1/d001/deep.txt"), b"deep");
        server.line("PROPFIND", &format!("{top}/s2"), Line::Late(Duration::from_secs(2)), 2);
    }
    // The second look at each of them does not end before Cloud Sync does. (The slow answers make each look go on beside the
    // other work; what is held comes after them, so it holds nothing else up. Before, this test counted on the two deletes being
    // made within a few seconds. On a busy PC the first folder was deleted on the server before the second one was here.)
    let (hold, held) = mpsc::channel::<()>();
    let held = Arc::new(Mutex::new(held));
    for top in ["big", "other"] {
        let (again, rel, held) = (server.clone(), format!("{top}/s2/d002"), held.clone());
        let second = rel.clone();
        server.before_answer("PROPFIND", &rel, move || again.before_answer("PROPFIND", &second, move || drop(held.lock().map(|h| h.recv()))));
    }
    let mut pc = Pc::began(&server, &["w"]);
    let mark = pc.mark();
    pc.does(&["recycle", &pc.path("big")]);
    pc.does(&["recycle", &pc.path("other")]);
    pc.wait(30, "both are looked through a second time", || pc.log().matches("recording its").count() == 2);
    pc.check(server.has("big") && server.has("other"), "the server still has them");
    pc.check(pc.core.st().journal().unwrap().len() >= 2, "both deletes are written down");
    app_quit(&mut pc);
    drop(hold);
    server.put("other/s1/d001/deep.txt", OTHERS.as_bytes());
    app_start(&mut pc);
    pc.wait(60, "the one that nobody changed is deleted on the server", || !server.has("big"));
    pc.wait(60, "the other one comes back here", || pc.here("other"));
    pc.settle(2);
    let sent = pc.since(mark).1;
    pc.check(count(&sent, "DELETE big") == 1 && count(&sent, "DELETE other") == 0, "one delete, and none for the changed one");
    pc.check(!pc.here("big") && text(&server, "other/s1/d001/deep.txt").as_deref() == Some(OTHERS), "the version of the other device is still there");
    let told: Vec<String> = crate::ui_api::state().problems.into_iter().map(|p| p.title).collect();
    pc.check(told == ["other was not deleted online"], &format!("and the window says so: {told:?}"));
    pc.check(pc.waiting() == 0 && server.has("w/there.txt"), "nothing waits, and nothing else went");
    pc.end();
}

/// The server refuses new names: the window says which and why, with one line for a folder.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn refused_renames_are_told_on_this_pc() {
    end_after(6);
    let server = Fake::start();
    for i in 0..5 {
        server.put(&format!("ro/f{i}.txt"), b"theirs");
        server.fail_times("MOVE", &format!("ro/f{i}.txt"), 403, 1);
    }
    server.put("w/a.txt", b"mine");
    server.put("w/sub/in.txt", b"in");
    let pc = Pc::began(&server, &["ro", "w", "w/sub"]);
    let told = || -> Vec<(String, String, String)> { crate::ui_api::state().problems.into_iter().map(|p| (p.title, p.text, p.path.unwrap_or_default())).collect() };
    let (from, to) = (|i: i32| pc.path(&format!("ro/f{i}.txt")), |i: i32| pc.path(&format!("ro/g{i}.txt")));
    for i in 0..5 {
        pc.does(&["rename", &from(i), &to(i)]);
    }
    pc.wait(30, "all have their old names again", || (0..5).all(|i| pc.here(&format!("ro/f{i}.txt")) && !pc.here(&format!("ro/g{i}.txt"))));
    pc.idle(20);
    let lines = told();
    pc.check(lines.len() == 1 && lines[0].0 == "5 items in \u{201c}ro\u{201d} were not renamed online" && lines[0].1.contains("does not allow") && lines[0].2.ends_with("ro"), &format!("one line for all of them: {lines:?}"));
    println!("== another device has just taken the name");
    server.put("w/b.txt", OTHERS.as_bytes());
    pc.does(&["rename", &pc.path("w/a.txt"), &pc.path("w/b.txt")]);
    pc.sync_until(40, "both are here", || pc.here("w/a.txt") && pc.here("w/b.txt"));
    pc.idle(20);
    let lines = told();
    pc.check(lines.len() == 2 && lines.iter().any(|l| l.0 == "a.txt was not renamed online" && l.1.contains("already has") && l.2.ends_with("a.txt")), &format!("that is told too: {lines:?}"));
    println!("== a move that is not allowed");
    server.fail_times("MOVE", "w/sub/in.txt", 403, 1);
    pc.does(&["rename", &pc.path("w/sub/in.txt"), &pc.path("w/in.txt")]);
    pc.wait(30, "it is back in its folder", || pc.here("w/sub/in.txt") && !pc.here("w/in.txt"));
    pc.idle(20);
    let lines = told();
    pc.check(lines.len() == 3 && lines.iter().any(|l| l.0 == "in.txt was not moved online"), &format!("and that: {lines:?}"));
    pc.check(lines.iter().all(|l| !l.1.contains("40") && !l.1.contains("41") && !l.1.contains("HTTP")), "in plain words");
    println!("== later it works");
    for i in 0..4 {
        pc.does(&["rename", &from(i), &to(i)]);
    }
    pc.does(&["rename", &pc.path("w/a.txt"), &pc.path("w/c.txt")]);
    pc.does(&["rename", &pc.path("w/sub/in.txt"), &pc.path("w/in.txt")]);
    pc.wait(40, "the server has the new names", || server.has("w/c.txt") && server.has("w/in.txt") && (0..4).all(|i| server.has(&format!("ro/g{i}.txt"))));
    pc.idle(20);
    let lines = told();
    pc.check(lines.len() == 1 && lines[0].0 == "f4.txt was not renamed online", &format!("only what is still so is told: {lines:?}"));
    pc.sides_agree("at the end");
    pc.end();
}

/// The server says that the account may write in a folder again, and refuses the file all the same.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_right_that_does_not_help_on_this_pc() {
    end_after(5);
    let server = Fake::start();
    server.put("ro/there.txt", b"theirs");
    server.read_only("ro", true);
    let pc = Pc::began(&server, &["ro"]);
    pc.does(&["write-big", &pc.path("ro/large.bin"), &(5 << 20).to_string()]);
    let lines = || pc.log().matches("the permissions have changed").count();
    pc.wait(30, "the server is asked, and says no", || pc.log().contains("this account may not write"));
    for _ in 0..4 {
        pc.poll();
    }
    pc.check(lines() == 0 && count(&server.requests(), "PUT ro/large.bin") == 0, "as long as it is so, nothing is sent");
    server.read_only("ro", false);
    server.fail_times("PUT", "ro/large.bin", 403, 1000);
    for _ in 0..8 {
        pc.poll();
        thread::sleep(Duration::from_secs(1));
    }
    let tries = count(&server.requests(), "PUT ro/large.bin");
    pc.check(lines() == 1, &format!("it is taken up once, however often the server is checked: {}", lines()));
    pc.check((1..=5).contains(&tries), &format!("and tried again at the usual pace: {tries} times"));
    server.heal();
    pc.wait(45, "when the server takes it, it is uploaded", || server.get("ro/large.bin").is_some_and(|d| d.len() == 5 << 20));
    pc.end();
}
