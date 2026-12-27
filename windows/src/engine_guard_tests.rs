//! What engine_guard.rs is for, on a real Windows with the stand-in server (see engine_tests.rs): the server's only copy of a file
//! stays as long as something needs it, in every way that was found to get around the earlier checks. (`Pc` ends each test in which
//! the last copy of something goes that is still needed here.)

use super::{
    review::{app_quit, app_start, text, texts},
    window::ok,
    *,
};
use crate::ui_api::{state, Command as Cmd};

fn begin(files: &[&str], dirs: &[&str]) -> (Fake, Pc) {
    end_after(12);
    let server = Fake::start();
    for f in files {
        server.put(f, format!("this is {f}\n").as_bytes());
    }
    let pc = Pc::began(&server, dirs);
    pc.idle(20);
    (server, pc)
}

fn has_text_of(server: &Fake, f: &str) -> bool {
    texts(server, "").contains(&format!("this is {f}\n"))
}

/// Files that are only in the cloud, in a new folder that leaves Cloud Sync before the server has it: the server keeps them,
/// they are here again, and the window says so.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_moves_out_in_a_new_folder_on_this_pc() {
    let (server, pc) = begin(&["w/a.txt", "w/b.txt", "w/D/in.txt", "w/open.txt", "w/plain.txt", "w/k.txt"], &["w", "w/D"]);
    pc.reads("w/open.txt", "this is w/open.txt\n");
    pc.idle(20);
    ok(Cmd::Pause { minutes: None });
    let outside = |n: &str| pc.base.join("outside").join(n).display().to_string();
    for (folder, what) in [("New1", "w/a.txt"), ("New2", "w/b.txt"), ("New3", "w/D"), ("New4", "w/open.txt")] {
        pc.does(&["mkdir", &pc.path(folder)]);
        pc.does(&["rename", &pc.path(what), &pc.path(&format!("{folder}/{}", what.rsplit('/').next().unwrap()))]);
    }
    pc.does(&["recycle", &pc.path("New2")]);
    for f in ["New1", "New3", "New4"] {
        pc.does(&["rename", &pc.path(f), &outside(f)]);
    }
    pc.does(&["rename", &pc.path("w/plain.txt"), &outside("plain.txt")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    for f in ["w/a.txt", "w/b.txt", "w/D"] {
        pc.wait(60, &format!("{f} is here again"), || pc.here(f));
    }
    pc.wait(60, "what is complete outside is deleted on the server", || !server.has("w/open.txt") && !server.has("w/plain.txt"));
    pc.settle(2);
    pc.does(&["list", &pc.path("w/D")]);
    for f in ["w/a.txt", "w/b.txt", "w/D/in.txt"] {
        pc.check(text(&server, f).as_deref() == Some(format!("this is {f}\n").as_str()), &format!("the server has {f}: {:?}", server.paths()));
        let got = pc.shows(f);
        pc.check(got.contains(&format!("this is {f}")), &format!("{f} opens here: {got}"));
    }
    for (f, t) in [("New4/open.txt", "this is w/open.txt"), ("plain.txt", "this is w/plain.txt")] {
        let got = act(&["read", &outside(f)]);
        pc.check(got.contains(t), &format!("{f} opens outside: {got}"));
    }
    let told: Vec<String> = state().problems.into_iter().map(|p| p.title.replace('\u{a0}', " ")).collect();
    pc.check(told.iter().any(|t| t.contains("3 items") && t.contains("not deleted online")), &format!("the window says so: {told:?}"));
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// A file that is only in the cloud goes out of `D` into a new folder, that one gets the name that another folder had, and `D` is
/// deleted. The new folder's file is not deleted with it.
fn between(closed: bool) {
    let (server, mut pc) = begin(&["D/x.txt", "D/y.txt", "N/n.txt", "w/k.txt"], &["D", "N", "w"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("Tmp")]);
    pc.does(&["rename", &pc.path("D/x.txt"), &pc.path("Tmp/x.txt")]);
    pc.does(&["rename", &pc.path("N"), &pc.path("M")]);
    if closed {
        pc.does(&["delete", &pc.path("D")]);
        thread::sleep(Duration::from_millis(1500));
        app_quit(&mut pc);
        pc.does(&["rename", &pc.path("Tmp"), &pc.path("N")]);
        app_start(&mut pc);
    } else {
        pc.does(&["rename", &pc.path("Tmp"), &pc.path("N")]);
        pc.does(&["delete", &pc.path("D")]);
    }
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.settle(5);
    pc.show_both();
    let want = ["M/n.txt", "N/x.txt", "w/k.txt"];
    let there: Vec<String> = server.paths().into_iter().filter(|p| !p.ends_with('/')).collect();
    pc.check(there == want, &format!("the server has {want:?}: {there:?}"));
    pc.check(text(&server, "N/x.txt").as_deref() == Some("this is D/x.txt\n"), "with its text");
    let got = pc.shows("N/x.txt");
    pc.check(got.contains("this is D/x.txt"), &format!("it opens here: {got}"));
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_out_of_a_folder_that_is_deleted_on_this_pc() {
    between(false);
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_out_of_a_folder_that_is_deleted_with_a_restart_on_this_pc() {
    between(true);
}

/// A folder goes into a new one, that one gets the first one's name, and is deleted. Nothing of it stays on the server.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_a_new_folder_deleted_with_what_is_in_it_on_this_pc() {
    let (server, pc) = begin(&["T/a.txt", "w/k.txt"], &["T", "w"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("N1")]);
    pc.does(&["rename", &pc.path("T"), &pc.path("N1/T")]);
    pc.does(&["rename", &pc.path("N1"), &pc.path("T")]);
    pc.does(&["delete", &pc.path("T")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.settle(4);
    pc.show_both();
    pc.check(server.paths() == ["/", "w/", "w/k.txt"] || server.paths() == ["w/", "w/k.txt"], &format!("nothing of it is on the server: {:?}", server.paths()));
    pc.check(!pc.here("T") && !pc.here("N1") && pc.waiting() == 0, "and nothing here");
    pc.end();
}

/// "New folder" gets its real name in the moment in which the server makes it for something that was moved or saved in it.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_a_new_folder_named_while_the_server_makes_it_on_this_pc() {
    let (server, pc) = begin(&["w/D/in.txt", "w/k.txt"], &["w", "w/D"]);
    for (new, real) in [("New folder", "Real"), ("New folder (2)", "Real2")] {
        let (from, to) = (pc.path(new), pc.path(real));
        server.before_answer("MKCOL", new, move || assert!(act(&["rename", &from, &to]).starts_with("ok ")));
    }
    pc.core.enqueue(Work::Sync(pc.local("w")));
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path("w/D"), &pc.path("New folder/D")]);
    pc.does(&["mkdir", &pc.path("New folder (2)")]);
    pc.does(&["write", &pc.path("New folder (2)/new.txt"), "a new one"]);
    pc.wait(60, "both have their real names on the server", || server.has("Real/D/in.txt") && server.has("Real2/new.txt"));
    pc.settle(3);
    pc.show_both();
    let left: Vec<String> = server.paths().into_iter().filter(|p| p.contains("New folder")).collect();
    pc.check(left.is_empty(), &format!("nothing has the old names: {left:?}"));
    pc.check(has_text_of(&server, "w/D/in.txt") && text(&server, "Real2/new.txt").as_deref() == Some("a new one"), "the texts are there");
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// A new file gets another name while it is sent, and then its folder does.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_a_file_and_its_folder_renamed_while_it_is_sent_on_this_pc() {
    let (server, pc) = begin(&["F/k.txt"], &["F"]);
    server.line("PUT", "F/c.txt", crate::fake::Line::SlowUpload(5, Duration::from_millis(1500)), 1);
    pc.does(&["write", &pc.path("F/c.txt"), "twenty bytes of text"]);
    pc.wait(20, "it is on its way", || pc.core.status.uploading.load(Ordering::Relaxed) > 0);
    pc.does(&["rename", &pc.path("F/c.txt"), &pc.path("F/d.txt")]);
    pc.does(&["rename", &pc.path("F"), &pc.path("G")]);
    pc.wait(60, "the server has it under its new name", || text(&server, "G/d.txt").as_deref() == Some("twenty bytes of text"));
    pc.settle(3);
    pc.show_both();
    let there: Vec<String> = server.paths().into_iter().filter(|p| !p.ends_with('/')).collect();
    pc.check(there == ["G/d.txt", "G/k.txt"], &format!("and under no other: {there:?}"));
    let got = pc.shows("G/d.txt");
    pc.check(got.contains("twenty bytes"), &got);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// A delete arrives for an item whose place nobody knows (no NTFS id is known, and no rename was told): it is looked for, and it
/// is under another name. The same when a new file has its old name.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_when_nobody_knows_where_it_is_on_this_pc() {
    let (server, mut pc) = begin(&["w/a.txt", "w/b.txt", "w/dir/in.txt", "w/gone.txt"], &["w", "w/dir"]);
    pc.conn = None; // (the worker goes on)
    thread::sleep(Duration::from_secs(1));
    let id = |rel: &str| pc.row(rel).unwrap().e.id;
    let (a, dir, gone) = (id("w/a.txt"), id("w/dir"), id("w/gone.txt"));
    pc.does(&["rename", &pc.path("w/a.txt"), &pc.path("w/a2.txt")]);
    pc.does(&["rename", &pc.path("w/b.txt"), &pc.path("w/b2.txt")]);
    pc.does(&["write", &pc.path("w/b.txt"), "a new b"]);
    pc.does(&["rename", &pc.path("w/dir"), &pc.path("w/dir2")]);
    pc.does(&["delete", &pc.path("w/gone.txt")]);
    pc.core.st().clear_local_ids().unwrap();
    pc.core.enqueue(Work::DeleteFile { path: pc.local("w/a.txt"), id: a, local_id: None, since: None, guess: false });
    pc.core.enqueue(Work::DeleteFile { path: pc.local("w/gone.txt"), id: gone, local_id: None, since: None, guess: false });
    pc.core.enqueue(Work::DeleteDirectory { path: pc.local("w/dir"), id: dir, local_id: 0x7fff_0000_0000_0001 });
    pc.core.enqueue(Work::Sync(pc.local("w/b.txt")));
    pc.wait(60, "the one that is gone is deleted", || !server.has("w/gone.txt"));
    pc.idle(20);
    thread::sleep(Duration::from_secs(5));
    for f in ["w/a.txt", "w/b.txt", "w/dir/in.txt"] {
        pc.check(has_text_of(&server, f), &format!("the server has what was {f}: {:?}", server.paths()));
    }
    pc.end();
}

/// A program saves a file anew, and it is deleted before the new version is sent: the delete of the old one meets the new one,
/// and then that one is gone too. The server's goes with it. The same with its folder in a new one, and a quit.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_saved_anew_and_deleted_on_this_pc() {
    let files: Vec<String> = (0..8).map(|n| format!("Q/b{n}.txt")).collect();
    let all: Vec<&str> = files.iter().map(String::as_str).chain(["Q/c.txt", "Q/k.txt", "w/k.txt"]).collect();
    let (server, mut pc) = begin(&all, &["Q", "w"]);
    // (Each is sent slowly, so the later ones wait while their old versions are deleted.)
    for f in &files {
        server.line("PUT", f, crate::fake::Line::SlowUpload(5, Duration::from_millis(1000)), 1);
        pc.does(&["resave", &pc.path(f), "a new version of it"]);
    }
    for f in &files {
        pc.does(&["delete", &pc.path(f)]);
    }
    pc.wait(90, "they are deleted on the server", || files.iter().all(|f| !server.has(f)));
    pc.settle(3);
    pc.check(files.iter().all(|f| !server.has(f) && !pc.here(f)), "and it stays so");

    ok(Cmd::Pause { minutes: None });
    pc.does(&["replace", &pc.path("Q/c.txt"), "another version"]);
    // (Windows tells the save a moment later, and the delete of a file that is no placeholder only as "something changed there".
    // The app must know of both before it quits: otherwise nothing shows the delete, and the server's version comes back.)
    let noted = |pc: &Pc| locked(&pc.core.stand_ins).contains_key(&path_key(Path::new(&pc.path("Q/c.txt"))));
    pc.wait(10, "the save is told", || noted(&pc));
    pc.does(&["delete", &pc.path("Q/c.txt")]);
    pc.wait(10, "the delete is told", || !noted(&pc));
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path("Q"), &pc.path("New folder/Q")]);
    pc.does(&["rename", &pc.path("New folder"), &pc.path("S")]);
    app_quit(&mut pc);
    app_start(&mut pc);
    ok(Cmd::Resume);
    pc.wait(60, "its folder is at its new place", || server.has("S/Q/k.txt"));
    pc.settle(5);
    pc.show_both();
    let there: Vec<String> = server.paths().into_iter().filter(|p| !p.ends_with('/')).collect();
    pc.check(there == ["S/Q/k.txt", "w/k.txt"], &format!("nothing else is on the server: {there:?}"));
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// Windows tells a folder's way to the Recycle Bin as "deleted", "not deleted", "renamed". The app was closed when only the first of
/// these was written down: the folder is deleted all the same. One that is back is not.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_a_recycled_folder_of_which_only_the_delete_is_known_on_this_pc() {
    let (server, mut pc) = begin(&["w/dir/in.txt", "w/back/in.txt", "w/k.txt"], &["w", "w/dir", "w/back"]);
    pc.conn = None; // (the worker goes on)
    thread::sleep(Duration::from_secs(1));
    let (dir, back) = (pc.row("w/dir").unwrap(), pc.row("w/back").unwrap());
    pc.does(&["recycle", &pc.path("w/dir")]);
    for (rel, row) in [("w/dir", dir), ("w/back", back)] {
        pc.core.enqueue(Work::DeleteDirectory { path: pc.local(rel), id: row.e.id, local_id: row.local_id.unwrap() });
    }
    pc.wait(60, "the one in the Recycle Bin is deleted on the server", || !server.has("w/dir"));
    pc.idle(20);
    pc.check(has_text_of(&server, "w/back/in.txt"), &format!("the other one stays: {:?}", server.paths()));
    pc.end();
}

/// A file gets another name, its folder goes into "New folder", and that one gets its real name, all before the server has any of
/// it: the server has the folder once, with what this PC never opened.
fn file_then_folder(paused: bool) {
    let (server, pc) = begin(&["w/D/a.txt", "w/D/in.txt", "w/k.txt"], &["w", "w/D"]);
    if paused {
        ok(Cmd::Pause { minutes: None });
    } else {
        server.line("MOVE", "w/D/a.txt", crate::fake::Line::Late(Duration::from_secs(2)), 1);
    }
    pc.does(&["rename", &pc.path("w/D/a.txt"), &pc.path("w/D/b.txt")]);
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path("w/D"), &pc.path("New folder/D")]);
    pc.does(&["rename", &pc.path("New folder"), &pc.path("Real")]);
    thread::sleep(Duration::from_secs(1));
    if paused {
        ok(Cmd::Resume);
    }
    pc.wait(60, "the folder is at its new place", || server.has("Real/D/in.txt") && server.has("Real/D/b.txt"));
    pc.settle(3);
    pc.show_both();
    pc.check(server.paths().iter().filter(|p| p.ends_with("D/")).count() == 1, &format!("and at no other: {:?}", server.paths()));
    pc.check(!server.has("New folder"), "nothing has the old name");
    for (f, t) in [("Real/D/in.txt", "this is w/D/in.txt"), ("Real/D/b.txt", "this is w/D/a.txt")] {
        let got = pc.shows(f);
        pc.check(got.contains(t), &format!("{f} opens here: {got}"));
    }
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_a_file_then_its_folder_into_a_new_one_on_this_pc() {
    file_then_folder(true);
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_a_file_then_its_folder_into_a_new_one_while_it_runs_on_this_pc() {
    file_then_folder(false);
}

/// Nothing that the server has is missing here, or the other way round.
fn both_sides_are_equal(server: &Fake, pc: &Pc) {
    let there: Vec<String> = server.paths().into_iter().filter(|p| p.len() > 1).collect();
    for d in there.iter().filter(|p| p.ends_with('/')) {
        act(&["list", &pc.path(d.trim_end_matches('/'))]);
    }
    let (mut here, mut todo) = (vec![], vec![String::new()]);
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(pc.local(&d)).into_iter().flatten().flatten() {
            let rel = join(&d, &e.file_name().to_string_lossy());
            if e.path().is_dir() {
                here.push(format!("{rel}/"));
                todo.push(rel);
            } else {
                here.push(rel);
            }
        }
    }
    here.sort();
    let mut there = there;
    there.sort();
    pc.check(here == there, &format!("both sides are equal: here {here:?}, there {there:?}"));
}

/// The item leaves Cloud Sync in a new folder. (With Cloud Sync closed, Windows does not let one leave by itself that is only in
/// the cloud. It does not look into a folder that is none of its own.)
fn leaves(pc: &Pc, rel: &str) {
    let name = rel.rsplit('/').next().unwrap();
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path(rel), &pc.path(&format!("New folder/{name}"))]);
    pc.does(&["rename", &pc.path("New folder"), &pc.base.join("outside").join(format!("with {name}")).display().to_string()]);
}

/// Cloud Sync is closed. A file and a folder that are only in the cloud leave a folder and Cloud Sync, and the folder goes to the
/// Recycle Bin. Nobody told that they left: the server has the only copy, and keeps it. A folder that only a whole file left is
/// deleted. (Seed 572 of the random test.)
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_out_of_a_folder_recycled_while_closed_on_this_pc() {
    let (server, mut pc) = begin(&["P/a.txt", "P/R/c.txt", "O/D/in.txt", "O/k.txt", "G/open.txt", "G/k.txt", "w/k.txt"], &["P", "P/R", "O", "G", "w"]);
    pc.reads("G/open.txt", "this is G/open.txt\n");
    pc.idle(20);
    app_quit(&mut pc);
    for item in ["P/R/c.txt", "O/D", "G/open.txt"] {
        leaves(&pc, item); // (O/D was never opened)
    }
    for d in ["P", "O", "G"] {
        pc.does(&["recycle", &pc.path(d)]);
    }
    app_start(&mut pc);
    pc.wait(60, "what only a whole file left is deleted", || !server.has("G"));
    pc.settle(4);
    pc.show_both();
    both_sides_are_equal(&server, &pc);
    for f in ["P/R/c.txt", "O/D/in.txt"] {
        pc.check(has_text_of(&server, f), &format!("the server has {f}: {:?}", server.paths()));
        let got = pc.shows(f);
        pc.check(got.contains(&format!("this is {f}")), &format!("{f} opens here: {got}"));
    }
    let told: Vec<String> = state().problems.into_iter().map(|p| p.title).collect();
    pc.check(told.iter().any(|t| t.contains("not deleted online")), &format!("the window says so: {told:?}"));
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// A folder is opened for the first time, and Cloud Sync is quit in the same moment. Files that are only in the cloud leave it then,
/// and new ones get their names. The new ones go up beside them: the server has the only copy of each. (Seed 614 of the random
/// test.) `forgotten`: the store has no NTFS ids at all, as when they could not be written down.
fn moved_out_and_replaced(forgotten: bool) {
    let (server, mut pc) = begin(&["Q/b.txt", "Q/c.txt", "Z/x.txt", "Z/k.txt", "w/k.txt"], &["w"]);
    pc.does(&["list", &pc.path("Q")]);
    pc.does(&["list", &pc.path("Z")]);
    if forgotten {
        pc.idle(20);
        pc.core.st().clear_local_ids().unwrap();
    }
    app_quit(&mut pc);
    if !forgotten {
        let known = |rel: &str| Store::open().unwrap().get(rel).unwrap().unwrap().local_id.is_some();
        pc.check(known("Q/b.txt") && known("Z/x.txt"), "their ids were written down with the list");
    }
    leaves(&pc, "Q/b.txt");
    pc.does(&["write", &pc.path("Q/b.txt"), "a new one"]);
    leaves(&pc, "Z/x.txt");
    pc.does(&["recycle", &pc.path("Z")]);
    app_start(&mut pc);
    pc.wait(60, "the new file is on the server", || texts(&server, "").contains(&"a new one".to_string()));
    pc.settle(5);
    pc.show_both();
    for f in ["Q/b.txt", "Q/c.txt", "Z/x.txt", "w/k.txt"] {
        pc.check(has_text_of(&server, f), &format!("the server has the text of {f}: {:?}", server.paths()));
    }
    both_sides_are_equal(&server, &pc);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_moved_out_and_replaced_while_closed_on_this_pc() {
    moved_out_and_replaced(false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_moved_out_and_replaced_with_no_ids_on_this_pc() {
    moved_out_and_replaced(true);
}

/// The delete of a file is refused, because another device changed it. It comes back, and in the same moment its folder goes to the
/// Recycle Bin, for which Windows downloads it. Nobody has seen that version here: the server keeps it.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_a_version_that_nobody_saw_goes_with_its_folder_on_this_pc() {
    let (server, pc) = begin(&["race/z/f.txt", "race/k.txt", "w/k.txt"], &["race", "race/z", "w"]);
    let other = server.clone();
    super::safety::at_the_moment("delete", "race/z/f.txt", move || drop(other.put("race/z/f.txt", b"the version of another device")));
    pc.does(&["delete", &pc.path("race/z/f.txt")]);
    pc.wait(30, "it comes back", || pc.here("race/z/f.txt"));
    // (Windows tells that a program deletes it, and takes that back. Then it reads the file.)
    pc.core.came_back_just_now(&pc.local("race"));
    let got = pc.shows("race/z/f.txt");
    pc.check(got.contains("another device"), &format!("the new version is on this disk: {got}"));
    thread::sleep(SAVE_WAIT + Duration::from_secs(1)); // (what is deleted at once is kept for another reason)
    pc.does(&["recycle", &pc.path("race")]);
    pc.settle(4);
    pc.show_both();
    pc.check(text(&server, "race/z/f.txt").as_deref() == Some("the version of another device"), &format!("the server has it: {:?}", server.paths()));
    pc.wait(30, "it is here again", || pc.here("race"));
    both_sides_are_equal(&server, &pc);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// A folder goes into "New folder", that one gets the first one's name, a folder in it goes into the next "New folder", and the first
/// one to the Recycle Bin, all before the server has any of it, and with a restart. What was moved out is at one place, on both
/// sides. (Seed 504 of the random test.)
fn out_of_a_folder_in_a_new_one(restart: bool) {
    // (Windows refuses a new name for a folder while any program looks into something in it: a moment later it works.)
    let rename = |pc: &Pc, from: &str, to: &str| {
        let (from, to) = (pc.path(from), pc.path(to));
        let mut said = act(&["rename", &from, &to]);
        for _ in 0..20 {
            if !said.contains("Access is denied") {
                break;
            }
            thread::sleep(Duration::from_millis(50));
            said = act(&["rename", &from, &to]);
        }
        pc.check(said.starts_with("ok"), &format!("rename works: {said}"));
    };
    let (server, mut pc) = begin(&["P/a.txt", "P/R/in.txt", "P/R/k.txt", "w/k.txt"], &["P", "P/R", "w"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("New folder")]);
    rename(&pc, "P", "New folder/P");
    rename(&pc, "New folder", "P");
    pc.does(&["mkdir", &pc.path("New folder")]);
    rename(&pc, "P/P/R", "New folder/R");
    pc.does(&["recycle", &pc.path("P/P")]);
    thread::sleep(Duration::from_secs(1));
    if restart {
        app_quit(&mut pc);
        app_start(&mut pc);
    }
    ok(Cmd::Resume);
    pc.wait(60, "what was moved out is at its new place", || server.has("New folder/R/in.txt") && server.has("New folder/R/k.txt"));
    pc.settle(5);
    pc.show_both();
    pc.check(server.paths().iter().filter(|p| p.ends_with("/in.txt")).count() == 1, &format!("and at no other: {:?}", server.paths()));
    both_sides_are_equal(&server, &pc);
    let got = pc.shows("New folder/R/in.txt");
    pc.check(got.contains("this is P/R/in.txt"), &format!("it opens here: {got}"));
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_out_of_a_folder_in_a_new_one_on_this_pc() {
    out_of_a_folder_in_a_new_one(false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_out_of_a_folder_in_a_new_one_with_a_restart_on_this_pc() {
    out_of_a_folder_in_a_new_one(true);
}

/// Another device lets two folders change names. What is done here in one of them, before (`known`: after) this PC has heard of it,
/// is done to that folder and to nothing in the other one.
fn swapped_folder_names(known: bool) {
    let pairs = ["del", "ren", "edit", "whole"];
    let files: Vec<String> = pairs.iter().flat_map(|p| [format!("{p}1/one.txt"), format!("{p}2/two.txt")]).collect();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let dirs: Vec<&str> = files.iter().map(|f| f.split('/').next().unwrap()).collect();
    let (server, pc) = begin(&files, &dirs);
    // (On this disk: nothing under the old name could be downloaded any more, and then it can't be edited.)
    pc.reads("edit1/one.txt", "this is edit1/one.txt\n");
    pc.idle(20);
    ok(Cmd::Pause { minutes: None });
    for p in pairs {
        server.rename(&format!("{p}1"), "tmp");
        server.rename(&format!("{p}2"), &format!("{p}1"));
        server.rename("tmp", &format!("{p}2"));
    }
    // Where the first folder of each pair is here now.
    let n = if known { 2 } else { 1 };
    if known {
        ok(Cmd::Resume);
        pc.settle(3);
        both_sides_are_equal(&server, &pc);
        pc.check(pc.here("del2/one.txt"), "the names are swapped here too");
    }
    pc.does(&["delete", &pc.path(&format!("del{n}/one.txt"))]);
    pc.does(&["rename", &pc.path(&format!("ren{n}/one.txt")), &pc.path(&format!("ren{n}/new name.txt"))]);
    pc.does(&["write", &pc.path(&format!("edit{n}/one.txt")), "edited here"]);
    pc.does(&["delete", &pc.path(&format!("whole{n}"))]);
    thread::sleep(Duration::from_secs(1));
    if !known {
        ok(Cmd::Resume);
    }
    pc.settle(5);
    pc.show_both();
    for p in pairs {
        pc.check(text(&server, &format!("{p}1/two.txt")).as_deref() == Some(format!("this is {p}2/two.txt\n").as_str()), &format!("{p}: the other folder has its file"));
    }
    if known {
        pc.check(!server.has("del2/one.txt"), "the file is deleted where it is now");
    } else {
        // (It may also come back: the check that swaps the names here can come before the delete, and shows it at its new place.)
        println!("  the deleted file: on the server {}, here {}", server.has("del2/one.txt"), pc.here("del2/one.txt"));
    }
    pc.check(server.has("ren2/new name.txt") && !server.has("ren2/one.txt"), "the file has its new name where it is now");
    if known {
        pc.check(text(&server, "edit2/one.txt").as_deref() == Some("edited here"), "the edit is in the file where it is now");
    } else {
        // (For this PC the file went from one folder to another: "deleted there, new here", see README. The edit then stays where it
        // was made, as a new file, and the file at its new place is as it was. Both are on the server.)
        let now = texts(&server, "");
        println!("  the edited file: {:?}, {:?}", text(&server, "edit1/one.txt"), text(&server, "edit2/one.txt"));
        pc.check(now.iter().filter(|t| *t == "edited here").count() == 1, "the edit is on the server, once");
        pc.check(!server.has("edit1/one.txt") || has_text_of(&server, "edit1/one.txt"), "and so is the file as it was, when the edit did not go into it");
    }
    pc.check(server.paths().iter().all(|p| !p.contains("conflict")), &format!("no conflict copy: {:?}", server.paths()));
    both_sides_are_equal(&server, &pc);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_swapped_folder_names_on_this_pc() {
    swapped_folder_names(false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_swapped_folder_names_that_are_known_on_this_pc() {
    swapped_folder_names(true);
}

/// Windows tells the new name of a folder only some seconds after it told that something changed there: a PC with much to do. The
/// folder is renamed on the server, and not made a second time; so is a file.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_a_folder_whose_new_name_is_told_late_on_this_pc() {
    let (server, pc) = begin(&["B/in.txt", "w/a.txt", "w/k.txt", "w/old.txt"], &["B", "w"]);
    pc.does(&["mkdir", &pc.path("New")]);
    pc.wait(30, "the new folder is on the server", || server.has("New"));
    pc.does(&["rename", &pc.path("w/a.txt"), &pc.path("New/a.txt")]);
    pc.wait(30, "the file is in it", || server.has("New/a.txt"));
    pc.idle(20);
    for name in ["C", "B", "w/new.txt"] {
        super::safety::at_the_moment("renamed", name, || thread::sleep(Duration::from_secs(6)));
    }
    let (from, to) = (pc.path("B"), pc.path("C"));
    pc.does(&["rename", &from, &to]);
    pc.does(&["write", &pc.path("C/new.txt"), "a new one"]);
    pc.does(&["rename", &pc.path("New"), &pc.path("B")]);
    pc.does(&["rename", &pc.path("w/old.txt"), &pc.path("w/new.txt")]);
    pc.wait(90, "both have their new names on the server", || server.has("C/in.txt") && server.has("B/a.txt") && server.has("C/new.txt"));
    pc.settle(3);
    pc.show_both();
    let files: Vec<String> = server.paths().into_iter().filter(|p| !p.ends_with('/')).collect();
    pc.check(files == ["B/a.txt", "C/in.txt", "C/new.txt", "w/k.txt", "w/new.txt"], &format!("each file is there once: {files:?}"));
    pc.check(!server.has("New"), "nothing has the old name");
    both_sides_are_equal(&server, &pc);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// The delete of a folder was refused, and Windows tells of it once more. By then the folder counts as one that was never opened
/// here, and the renames of what was moved out of it are not known any more. What is needed here, or outside, is still found.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_a_refused_delete_that_is_told_again_on_this_pc() {
    let (server, pc) = begin(&["P/a.txt", "P/R/in.txt", "O/a.txt", "O/x.txt", "N/a.txt", "w/k.txt"], &["P", "P/R", "O", "N", "w"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path("P/R"), &pc.path("New folder/R")]);
    pc.does(&["mkdir", &pc.path("New 2")]);
    pc.does(&["rename", &pc.path("O/x.txt"), &pc.path("New 2/x.txt")]);
    pc.does(&["rename", &pc.path("New 2"), &pc.base.join("outside").join("New 2").display().to_string()]);
    for d in ["P", "O", "N"] {
        pc.does(&["recycle", &pc.path(d)]);
    }
    thread::sleep(Duration::from_secs(2));
    let verdict = |dir: &str| {
        let list = |d: &str| server.dav().propfind(d, 1).unwrap();
        let mut tree = list(dir);
        let inner: Vec<String> = tree.iter().filter(|e| e.is_dir && e.path != dir).map(|e| e.path.clone()).collect();
        inner.iter().for_each(|d| tree.extend(list(d).into_iter().filter(|e| e.path != *d)));
        // (As `restore_from_server` and `folder_delete_refusal` leave it.)
        let core = &pc.core;
        core.remember_ids(dir).unwrap();
        core.st().delete_tree(dir).unwrap();
        core.st().upsert(&tree[0], Some(false)).unwrap();
        core.record_unseen(&tree[1..]).unwrap();
        *locked(&core.renames) = Default::default();
        let known = core.st().get(dir).unwrap().unwrap();
        match core.may_delete(&known, None, &tree) {
            Ok(guard::Verdict::May(_)) => "deleted".to_string(),
            Ok(guard::Verdict::Refused(why)) => format!("{why:?}"),
            Ok(guard::Verdict::Here(at)) => format!("here: {}", at.display()),
            Err(e) => format!("{e:#}"),
        }
    };
    let p = verdict("P");
    pc.check(p.starts_with("Needed"), &format!("P is kept for what is in the new folder: {p}"));
    let o = verdict("O");
    pc.check(o == "NotWhole", &format!("O is kept for what is outside, and only in the cloud: {o}"));
    let n = verdict("N");
    pc.check(n == "deleted", &format!("N is deleted: {n}"));
    // (And with no NTFS ids at all.)
    locked(&pc.core.left_ids).clear();
    pc.core.st().clear_local_ids().unwrap();
    let p = verdict("P");
    pc.check(p.starts_with("Needed"), &format!("P is still kept: {p}"));
    pc.end();
}

/// A file that is only in the cloud leaves with a folder that Windows says nothing about, and the folder that it was in gets
/// another name and goes to the Recycle Bin. Windows tells of that delete twice. The first one is refused, and that counts for the
/// second one, also after a restart. What came back can be deleted. (Seed 792 of the random test: the file was lost.)
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_a_refused_delete_counts_for_the_next_one_on_this_pc() {
    let (server, mut pc) = begin(&["P/b.txt", "w/k.txt"], &["P", "w"]);
    let row = pc.core.st().get("P").unwrap().unwrap();
    let old = row.local_id.or_else(|| open_placeholder(&pc.local("P")).unwrap().info().unwrap().map(|i| i.file_id()));
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path("P/b.txt"), &pc.path("New folder/b.txt")]);
    pc.does(&["rename", &pc.path("New folder"), &pc.base.join("outside").join("New folder").display().to_string()]);
    pc.does(&["rename", &pc.path("P"), &pc.path("S")]);
    pc.does(&["mkdir", &pc.path("P")]);
    pc.does(&["recycle", &pc.path("S")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.settle(4);
    let kept = |pc: &Pc, when: &str| pc.check(text(&server, "P/b.txt").is_some(), &format!("{when}: its only copy is on the server: {:?}", server.paths()));
    kept(&pc, "after the delete");
    pc.core.delete_remote("P", &row.e.id, old, false).unwrap();
    kept(&pc, "told once more");
    app_quit(&mut pc);
    app_start(&mut pc);
    pc.settle(2);
    pc.core.delete_remote("P", &row.e.id, old, false).unwrap();
    kept(&pc, "told once more after a restart");
    pc.settle(3);
    pc.show_both();
    both_sides_are_equal(&server, &pc);
    // (The one outside can't be opened, and the window says so. The user deletes it first.)
    pc.does(&["delete", &pc.base.join("outside").join("New folder").join("b.txt").display().to_string()]);
    pc.settle(1);
    pc.check(server.has("P/b.txt") && pc.here("P/b.txt"), "the one that came back has nothing to do with that");
    // (Explorer deletes a file that is only in the cloud first, and then sometimes says that the folder can't be recycled. The user
    // does it again.)
    for _ in 0..3 {
        if pc.here("P") {
            println!("  {}", act(&["recycle", &pc.path("P")]));
        }
    }
    pc.wait(30, "what came back can be deleted", || !server.has("P"));
    pc.settle(1);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// A new folder leaves Cloud Sync, with a file that is only in the cloud, in the moment in which the server makes it. (Seed 720 of
/// the random test.)
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_a_new_folder_that_leaves_while_it_is_made_on_this_pc() {
    let (server, pc) = begin(&["w/a.txt", "w/k.txt"], &["w"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path("w/a.txt"), &pc.path("New folder/a.txt")]);
    let (from, to) = (pc.path("New folder"), pc.base.join("outside").join("New folder").display().to_string());
    super::safety::at_the_moment("before the placeholder", "New folder", move || assert!(act(&["rename", &from, &to]).starts_with("ok ")));
    ok(Cmd::Resume);
    pc.wait(60, "the folder was made on the server", || server.has("New folder"));
    pc.settle(4);
    pc.show_both();
    pc.check(has_text_of(&server, "w/a.txt"), "the server keeps the only copy");
    both_sides_are_equal(&server, &pc);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// Another device puts another file at the name in the moment between the question for it and the move: that one stays where it is.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_moved_in_the_last_moment_on_this_pc() {
    let (server, pc) = begin(&["w/a.txt", "w/b.txt", "w/k.txt"], &["w"]);
    let other = server.clone();
    super::safety::at_the_moment("move", "w/a.txt", move || {
        other.rename("w/a.txt", "w/first.txt");
        other.rename("w/b.txt", "w/a.txt");
    });
    pc.does(&["rename", &pc.path("w/a.txt"), &pc.path("w/mine.txt")]);
    pc.settle(5);
    pc.show_both();
    pc.check(text(&server, "w/a.txt").as_deref() == Some("this is w/b.txt\n"), &format!("the other file is not moved: {:?}", server.paths()));
    pc.check(has_text_of(&server, "w/a.txt"), "the first one is there");
    both_sides_are_equal(&server, &pc);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// A folder that was never opened here is deleted, and another device has put a file in it that this PC has not heard of: it comes
/// back. One that is as it was when it was last seen here is deleted, with everything in it.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn guarded_a_folder_never_opened_that_changed_on_this_pc() {
    let (server, pc) = begin(&["far/z/a.txt", "same/z/a.txt", "late/z/a.txt", "w/k.txt"], &["w"]);
    ok(Cmd::Pause { minutes: None });
    server.put("far/z/new.txt", b"of another device");
    for d in ["far", "same", "late"] {
        // (To the Recycle Bin, as Explorer does it: the folder goes there as a whole. A program that deletes one item after the
        // other lists them first, and then they are known.)
        pc.does(&["recycle", &pc.path(d)]);
    }
    server.put("late/z/new.txt", b"of another device, later");
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.wait(60, "the one that did not change is deleted", || !server.has("same"));
    pc.settle(4);
    pc.show_both();
    pc.check(text(&server, "far/z/new.txt").is_some() && server.has("far/z/a.txt"), "the one that had changed stays");
    pc.check(text(&server, "late/z/new.txt").is_some() && server.has("late/z/a.txt"), "the one that changed after the delete stays");
    pc.check(pc.here("far") && pc.here("late") && !pc.here("same"), "they are here again");
    println!("  what the log says: {}", pc.log().lines().filter(|l| l.contains("never opened")).collect::<Vec<_>>().join("\n  "));
    // Nobody changes it any more: now it goes.
    pc.does(&["recycle", &pc.path("far")]);
    pc.wait(60, "it is deleted when it is deleted again", || !server.has("far"));
    pc.settle(2);
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

/// A folder with very many files is outside now: is each of them whole? (Before, their folder was listed once for each.)
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_very_many_files_outside_on_this_pc() {
    let (_server, pc) = begin(&["a.txt"], &[]);
    let dir = pc.base.join("many outside");
    fs::create_dir_all(dir.join("in")).unwrap();
    let like = pc.row("a.txt").unwrap().e;
    let mut tree = Vec::new();
    for i in 0..6000 {
        let name = if i % 2 == 0 { format!("F{i}.txt") } else { format!("in/F{i}.txt") };
        fs::write(dir.join(&name), "x").unwrap();
        tree.push(crate::dav::Entry { path: format!("P/{}", name.replace('F', "f")), ..like.clone() });
    }
    let began = Instant::now();
    let r = pc.core.not_whole_in(&dir, "P", &tree).unwrap();
    println!("== looked at in {:?}", began.elapsed());
    pc.check(r.is_none(), &format!("all are there: {r:?}"));
    pc.check(began.elapsed() < Duration::from_secs(4), &format!("in a moment: {:?}", began.elapsed()));
    fs::remove_file(dir.join("in/F77.txt")).unwrap();
    pc.check(pc.core.not_whole_in(&dir, "P", &tree).unwrap().as_deref() == Some("P/in/f77.txt"), "one that is missing is seen");
    pc.end();
}

/// A rename is refused and the item gets a free name. Another device gives its place to another item just then: that one is not
/// renamed.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn guarded_a_free_name_for_the_right_item_on_this_pc() {
    let (server, pc) = begin(&["a.txt", "b.txt", "c.txt"], &[]);
    let id = |f: &str| pc.row(f).unwrap().e.id;
    let (a, b, c) = (id("a.txt"), id("b.txt"), id("c.txt"));
    let other = server.clone();
    let swap = move |f: &'static str| {
        other.rename(f, &format!("moved {f}"));
        other.put(f, b"of another device\n");
    };
    swap("a.txt");
    pc.check(pc.core.free_name("a.txt", "new a.txt", &a, None, 0).is_err(), "another item has the name");
    pc.check(text(&server, "a.txt").as_deref() == Some("of another device\n"), &format!("it stays: {:?}", server.paths()));
    super::safety::at_the_moment("free name", "b.txt", move || swap("b.txt"));
    pc.check(pc.core.free_name("b.txt", "new b.txt", &b, None, 0).is_err(), "also when it got it in the last moment");
    pc.check(text(&server, "b.txt").as_deref() == Some("of another device\n"), &format!("it stays: {:?}", server.paths()));
    pc.core.free_name("c.txt", "new c.txt", &c, None, 0).unwrap();
    pc.check(!server.has("c.txt") && server.paths().iter().any(|p| p.starts_with("new c")), &format!("the right one gets a name: {:?}", server.paths()));
    pc.end();
}
