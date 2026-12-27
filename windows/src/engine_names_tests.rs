//! Items with a new name or place that the server does not know yet, on a real Windows with the stand-in server (see
//! engine_tests.rs): what waits for the server names a path as it was then, and by the time of its turn the item, a folder above
//! it or the folder on the server can have another one. The item's id decides then where it is, and not what is at that path.

use super::{
    review::{text, texts},
    window::ok,
    *,
};
use crate::ui_api::Command as Cmd;

fn begin(files: &[&str], dirs: &[&str]) -> (Fake, Pc) {
    end_after(10);
    let server = Fake::start();
    for f in files {
        server.put(f, format!("this is {f}\n").as_bytes());
    }
    let pc = Pc::began(&server, dirs);
    pc.idle(20);
    (server, pc)
}

/// What there has to be in the end: these files and no others, with these texts, on the server and here; every one opens.
fn ends_with(server: &Fake, pc: &Pc, want: &[(&str, &str)]) {
    let files = || server.paths().into_iter().filter(|p| !p.ends_with('/')).collect::<Vec<_>>();
    let names: Vec<&str> = {
        let mut n: Vec<&str> = want.iter().map(|w| w.0).collect();
        n.sort();
        n
    };
    for _ in 0..8 {
        pc.settle(2);
        if files() == names && pc.waiting() == 0 {
            break;
        }
    }
    for d in server.paths().iter().filter(|p| p.ends_with('/') && p.len() > 1) {
        act(&["list", &pc.path(d.trim_end_matches('/'))]); // (a folder that was never opened shows nothing yet)
    }
    pc.show_both();
    pc.check(files() == names, &format!("the server has {names:?}: {:?}", files()));
    pc.check(pc.waiting() == 0, &format!("nothing waits: {}", pc.waiting()));
    for (rel, t) in want {
        pc.check(text(server, rel).as_deref() == Some(*t), &format!("on the server {rel} is {t:?}: {:?}", text(server, rel)));
        let got = pc.shows(rel);
        pc.check(got.contains(t.trim()), &format!("here {rel} opens with it: {got}"));
    }
}

/// A file goes into a folder, a new one gets its old name, and the folder gets another name. The new file is not the next
/// version of the old one.
fn moved_and_the_folder_renamed(offline: bool, restart: bool) {
    let (server, mut pc) = begin(&["w/doc.txt", "w/Sub/x.txt"], &["w", "w/Sub"]);
    if offline {
        server.down(true);
    } else {
        ok(Cmd::Pause { minutes: None });
    }
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/Sub/doc.txt")]);
    pc.does(&["write", &pc.path("w/doc.txt"), "a new document"]);
    pc.does(&["rename", &pc.path("w/Sub"), &pc.path("w/Sub2")]);
    pc.does(&["rename", &pc.path("w/Sub2"), &pc.path("Top")]);
    thread::sleep(Duration::from_secs(1));
    if restart {
        pc.quit_and_start();
    }
    server.down(false);
    if !offline {
        ok(Cmd::Resume);
    }
    ends_with(&server, &pc, &[("Top/doc.txt", "this is w/doc.txt\n"), ("Top/x.txt", "this is w/Sub/x.txt\n"), ("w/doc.txt", "a new document")]);
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_moved_then_the_folder_on_this_pc() {
    moved_and_the_folder_renamed(false, false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_moved_then_the_folder_offline_on_this_pc() {
    moved_and_the_folder_renamed(true, true);
}

/// A file gets another name, a new one with the old name is made and deleted, and the first one gets a third name. The delete
/// is about the new file only, however long the server does not take the renames.
fn a_try_with_the_old_name(restart: bool) {
    let (server, mut pc) = begin(&["w/doc.txt", "w/k.txt"], &["w"]);
    server.fail_times("MOVE", "w/doc.txt", 503, 100_000);
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/old.txt")]);
    thread::sleep(Duration::from_secs(2));
    pc.does(&["write", &pc.path("w/doc.txt"), "a try"]);
    thread::sleep(Duration::from_secs(3));
    pc.does(&["delete", &pc.path("w/doc.txt")]);
    thread::sleep(Duration::from_secs(1));
    pc.does(&["rename", &pc.path("w/old.txt"), &pc.path("w/older.txt")]);
    // (Longer than the app waits for the program that saves.)
    for _ in 0..8 {
        thread::sleep(Duration::from_secs(2));
        let _ = crate::ui_api::command(Cmd::SyncNow);
    }
    if restart {
        pc.quit_and_start();
        thread::sleep(Duration::from_secs(13));
    }
    pc.check(!server.requests().iter().any(|r| r.starts_with("DELETE")), "nothing was deleted on the server");
    server.heal();
    ends_with(&server, &pc, &[("w/k.txt", "this is w/k.txt\n"), ("w/older.txt", "this is w/doc.txt\n")]);
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_try_with_the_old_name_on_this_pc() {
    a_try_with_the_old_name(false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_try_with_the_old_name_restart_on_this_pc() {
    a_try_with_the_old_name(true);
}

/// Saved in each of the ways that programs have, and deleted at once, or after the server has it: it is gone there too.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_saved_and_deleted_on_this_pc() {
    let ways = ["write", "replace", "word-save", "replace-file", "resave"];
    let all: Vec<String> = ways.iter().flat_map(|w| [format!("w/{w}-now.txt"), format!("w/{w}-later.txt"), format!("w/{w}-paused.txt")]).chain(["w/k.txt".into()]).collect();
    let (server, pc) = begin(&all.iter().map(String::as_str).collect::<Vec<_>>(), &["w"]);
    for way in ways {
        pc.does(&[way, &pc.path(&format!("w/{way}-now.txt")), "the next version"]);
        pc.does(&["delete-when-free", &pc.path(&format!("w/{way}-now.txt"))]);
        pc.does(&[way, &pc.path(&format!("w/{way}-later.txt")), "the next version"]);
    }
    pc.settle(2);
    for way in ways {
        pc.does(&["delete-when-free", &pc.path(&format!("w/{way}-later.txt"))]);
    }
    ok(Cmd::Pause { minutes: None });
    for way in ways {
        pc.does(&[way, &pc.path(&format!("w/{way}-paused.txt")), "the next version"]);
        pc.does(&["delete-when-free", &pc.path(&format!("w/{way}-paused.txt"))]);
    }
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    ends_with(&server, &pc, &[("w/k.txt", "this is w/k.txt\n")]);
    pc.end();
}

/// "New folder" is made, items are moved into it, and then it gets its real name, twice, with a folder in it that is new too.
fn new_folder_named_later(paused: bool, restart: bool, closed: bool) {
    let (server, mut pc) = begin(&["w/doc.txt", "w/other.txt", "w/D/in.txt"], &["w", "w/D"]);
    if paused {
        ok(Cmd::Pause { minutes: None });
    } else {
        server.fail_times("MKCOL", "New folder", 503, 100_000);
    }
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["mkdir", &pc.path("New folder/Inner")]);
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("New folder/doc.txt")]);
    pc.does(&["rename", &pc.path("w/other.txt"), &pc.path("New folder/Inner/other.txt")]);
    pc.does(&["rename", &pc.path("w/D"), &pc.path("New folder/D")]);
    pc.does(&["rename", &pc.path("New folder"), &pc.path("Almost")]);
    thread::sleep(Duration::from_secs(1));
    if closed {
        super::review::app_quit(&mut pc);
    }
    pc.does(&["rename", &pc.path("Almost"), &pc.path("w/Real")]);
    if closed {
        super::review::app_start(&mut pc);
    }
    thread::sleep(Duration::from_secs(2));
    if restart {
        pc.quit_and_start();
    }
    server.heal();
    if paused {
        ok(Cmd::Resume);
    }
    ends_with(&server, &pc, &[("w/Real/D/in.txt", "this is w/D/in.txt\n"), ("w/Real/Inner/other.txt", "this is w/other.txt\n"), ("w/Real/doc.txt", "this is w/doc.txt\n")]);
    for old in ["New folder", "Almost"] {
        pc.check(!server.has(old) && !pc.here(old), &format!("no {old:?} is left: server {}, here {}", server.has(old), pc.here(old)));
    }
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_named_later_on_this_pc() {
    new_folder_named_later(true, false, false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_named_later_restart_on_this_pc() {
    new_folder_named_later(true, true, false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_named_later_live_on_this_pc() {
    new_folder_named_later(false, false, false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_named_while_closed_on_this_pc() {
    new_folder_named_later(true, false, true);
}

/// The same for a new folder that is moved, and keeps its name.
fn new_folder_moved(paused: bool) {
    let (server, pc) = begin(&["w/doc.txt", "w/D/in.txt", "w/k.txt"], &["w", "w/D"]);
    if paused {
        ok(Cmd::Pause { minutes: None });
    } else {
        server.down(true);
    }
    for (from, to) in [("w", ""), ("", "w/D")] {
        let (dir, new) = (join(from, "New"), join(to, "New"));
        let file = if from.is_empty() { "w/k.txt" } else { "w/doc.txt" };
        if !pc.here(&dir) {
            pc.does(&["mkdir", &pc.path(&dir)]);
        }
        pc.does(&["rename", &pc.path(file), &pc.path(&join(&dir, &file[2..]))]);
        pc.does(&["rename", &pc.path(&dir), &pc.path(&new)]);
        thread::sleep(Duration::from_secs(1));
    }
    server.down(false);
    if paused {
        ok(Cmd::Resume);
    }
    ends_with(&server, &pc, &[("w/D/New/doc.txt", "this is w/doc.txt\n"), ("w/D/New/k.txt", "this is w/k.txt\n"), ("w/D/in.txt", "this is w/D/in.txt\n")]);
    pc.check(!server.has("New") && !server.has("w/New"), &format!("it is at one place: {:?}", server.paths()));
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_moved_on_this_pc() {
    new_folder_moved(true);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_moved_offline_on_this_pc() {
    new_folder_moved(false);
}

/// In a pause a file is moved into a folder and one is made in it, and one of the folder is edited. Meanwhile another device
/// renames that folder, and (`taken`) makes a new one with its old name, or (`gone`) deletes it instead.
fn the_folder_has_another_name_there(taken: bool, gone: bool) {
    let (server, pc) = begin(&["P/R/a.txt", "P/R/edit.txt", "Q/c.txt", "Q/k.txt"], &["P", "P/R", "Q"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("Q/c.txt"), &pc.path("P/R/c.txt")]);
    pc.does(&["write", &pc.path("P/R/new.txt"), "made here"]);
    pc.does(&["write", &pc.path("P/R/edit.txt"), "edited here"]);
    if gone {
        server.remove("P");
    } else {
        server.rename("P", "S");
    }
    if taken {
        server.put("P/R/z.txt", b"in the new folder\n");
    }
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    let q = ("Q/k.txt", "this is Q/k.txt\n");
    if gone {
        // What was done here stays, in a folder made again; what was only on the server is deleted.
        ends_with(&server, &pc, &[("P/R/c.txt", "this is Q/c.txt\n"), ("P/R/edit.txt", "edited here"), ("P/R/new.txt", "made here"), q]);
    } else {
        let mut want = vec![("S/R/a.txt", "this is P/R/a.txt\n"), ("S/R/c.txt", "this is Q/c.txt\n"), ("S/R/edit.txt", "edited here"), ("S/R/new.txt", "made here"), q];
        if taken {
            want.push(("P/R/z.txt", "in the new folder\n"));
        }
        ends_with(&server, &pc, &want);
        pc.check(server.has("P") == taken, &format!("the old name is {} on the server: {:?}", if taken { "the new folder's" } else { "gone" }, server.paths()));
    }
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_folder_renamed_there_on_this_pc() {
    the_folder_has_another_name_there(false, false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_folder_renamed_there_and_made_anew_on_this_pc() {
    the_folder_has_another_name_there(true, false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_folder_deleted_there_on_this_pc() {
    the_folder_has_another_name_there(false, true);
}

/// Files and a folder are deleted here while another device gives their folder another name, and (`taken`) makes a new one with
/// the old name and files of the same names. What was deleted goes, and only that; what the other device changed stays.
fn deleted_in_a_folder_renamed_there(taken: bool) {
    let (server, pc) = begin(&["P/R/a.txt", "P/R/bin.txt", "P/R/del.txt", "P/R/edited.txt", "P/D/x.txt", "Q/k.txt"], &["P", "P/R", "P/D", "Q"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["delete", &pc.path("P/R/del.txt")]);
    pc.does(&["recycle", &pc.path("P/R/bin.txt")]);
    pc.does(&["delete", &pc.path("P/R/edited.txt")]);
    pc.does(&["recycle", &pc.path("P/D")]);
    server.put("P/R/edited.txt", b"edited by another device");
    server.rename("P/D", "Q/D"); // (in use there: it comes back)
    server.rename("P", "S");
    let mut want = vec![("Q/D/x.txt", "this is P/D/x.txt\n"), ("Q/k.txt", "this is Q/k.txt\n"), ("S/R/a.txt", "this is P/R/a.txt\n"), ("S/R/edited.txt", "edited by another device")];
    if taken {
        server.put("P/R/del.txt", b"a new one");
        server.put("P/D/x.txt", b"a new x");
        want.extend([("P/R/del.txt", "a new one"), ("P/D/x.txt", "a new x")]);
    }
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    ends_with(&server, &pc, &want);
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_deleted_in_a_folder_renamed_there_on_this_pc() {
    deleted_in_a_folder_renamed_there(false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_deleted_in_a_folder_renamed_there_and_made_anew_on_this_pc() {
    deleted_in_a_folder_renamed_there(true);
}

/// A rename that the server refuses, because another device has the name, when the folder has another name here by then.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_refused_in_a_renamed_folder_on_this_pc() {
    let (server, pc) = begin(&["P/x.txt", "P/read.txt", "P/k.txt"], &["P"]);
    act(&["read", &pc.path("P/read.txt")]);
    pc.idle(20);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("P/x.txt"), &pc.path("P/y.txt")]);
    pc.does(&["rename", &pc.path("P/read.txt"), &pc.path("P/z.txt")]);
    server.put("P/y.txt", b"y of another device, longer");
    server.put("P/z.txt", b"z of another device, longer still");
    pc.does(&["rename", &pc.path("P"), &pc.path("S")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    ends_with(&server, &pc, &[("S/k.txt", "this is P/k.txt\n"), ("S/read.txt", "this is P/read.txt\n"), ("S/x.txt", "this is P/x.txt\n"), ("S/y.txt", "y of another device, longer"), ("S/z.txt", "z of another device, longer still")]);
    pc.end();
}

/// How Office saves, step by step and slowly, so that the app sends each step before the next one is done: the old file gets a
/// helper name, the new text its name, and the helper goes. No helper is left on the server, and the file is there.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_office_helpers_on_this_pc() {
    // How long after the first step the new version is written, and after that how long until the helper goes (seconds).
    let speeds = [(0, 4), (4, 0), (4, 4), (14, 14)];
    let all: Vec<String> = (0..speeds.len()).map(|i| format!("d{i}/doc.txt")).chain(["w/gone.txt".into(), "w/back.txt".into(), "w/word.txt".into()]).collect();
    let (server, pc) = begin(&all.iter().map(String::as_str).collect::<Vec<_>>(), &["d0", "d1", "d2", "d3", "w"]);
    thread::scope(|x| {
        for (i, (write, delete)) in speeds.into_iter().enumerate() {
            let pc = &pc;
            x.spawn(move || {
                let (doc, helper) = (pc.path(&format!("d{i}/doc.txt")), pc.path(&format!("d{i}/~WRL000{i}.tmp")));
                pc.does(&["rename", &doc, &helper]);
                thread::sleep(Duration::from_secs(write));
                pc.does(&["write", &doc, &format!("the next version of {i}")]);
                thread::sleep(Duration::from_secs(delete));
                pc.does(&["delete", &helper]);
            });
        }
        // The program fails after the first step, and the helper is deleted: so is the file. Or it puts the old file back.
        x.spawn(|| {
            pc.does(&["rename", &pc.path("w/gone.txt"), &pc.path("w/~WRL0008.tmp")]);
            thread::sleep(Duration::from_secs(3));
            pc.does(&["delete", &pc.path("w/~WRL0008.tmp")]);
        });
        x.spawn(|| {
            pc.does(&["rename", &pc.path("w/back.txt"), &pc.path("w/~WRL0009.tmp")]);
            thread::sleep(Duration::from_secs(3));
            pc.does(&["rename", &pc.path("w/~WRL0009.tmp"), &pc.path("w/back.txt")]);
        });
    });
    // Often, one right after the other.
    for i in 0..5 {
        pc.does(&["word-save", &pc.path("w/word.txt"), &format!("save {i} by Word")]);
        thread::sleep(Duration::from_millis(400 * i));
    }
    let mut want: Vec<(String, String)> = (0..speeds.len()).map(|i| (format!("d{i}/doc.txt"), format!("the next version of {i}"))).collect();
    want.push(("w/back.txt".into(), "this is w/back.txt\n".into()));
    want.push(("w/word.txt".into(), "save 4 by Word".into()));
    ends_with(&server, &pc, &want.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>());
    pc.check(texts(&server, "").len() == want.len(), "and no text is there twice");
    pc.end();
}

/// What another device saved comes back here in the middle of a delete of its folder, and the program that deletes the folder
/// deletes it too: nobody has seen it, and the server keeps it.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_back_in_the_middle_of_a_delete_on_this_pc() {
    let (server, pc) = begin(&["one/a.txt", "one/b.txt", "two/a.txt", "two/b.txt", "w/k.txt"], &["one", "two", "w"]);
    for dir in ["one", "two"] {
        let a = join(dir, "a.txt");
        server.put(&a, b"changed by another device");
        pc.does(&["delete", &pc.path(&a)]);
        pc.wait(20, "the changed one is back", || pc.here(&a));
        pc.does(&["delete", &pc.path(&join(dir, "b.txt"))]);
        if dir == "one" {
            pc.does(&["delete", &pc.path(&a)]);
        }
        // (By itself or in its folder.)
        act(&[if dir == "one" { "delete" } else { "recycle" }, &pc.path(dir)]);
    }
    ends_with(&server, &pc, &[("one/a.txt", "changed by another device"), ("two/a.txt", "changed by another device"), ("w/k.txt", "this is w/k.txt\n")]);
    pc.end();
}

/// In a pause a file is moved into a new folder, and the folder goes to the Recycle Bin: the file is deleted on the server. And
/// one that is saved ("write it beside, then replace") and deleted at once, in a folder that has another name.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_deletes_that_nobody_tells_on_this_pc() {
    let (server, pc) = begin(&["w/moved.txt", "w/D/in.txt", "w/k.txt", "P/R/save.txt", "P/R/k.txt"], &["w", "w/D", "P", "P/R"]);
    // (On this disk: what is only in the cloud comes back, see `guarded_moves_out_in_a_new_folder_on_this_pc`.)
    pc.reads("w/moved.txt", "this is w/moved.txt\n");
    pc.reads("w/D/in.txt", "this is w/D/in.txt\n");
    pc.idle(20);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path("w/moved.txt"), &pc.path("New folder/moved.txt")]);
    pc.does(&["rename", &pc.path("w/D"), &pc.path("New folder/D")]);
    pc.does(&["rename", &pc.path("New folder"), &pc.path("T")]);
    pc.does(&["recycle", &pc.path("T")]);
    pc.does(&["rename", &pc.path("P"), &pc.path("Q")]);
    pc.does(&["replace", &pc.path("Q/R/save.txt"), "the next version"]);
    pc.does(&["delete", &pc.path("Q/R/save.txt")]);
    pc.does(&["rename", &pc.path("Q/R"), &pc.path("Q/S")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    ends_with(&server, &pc, &[("Q/S/k.txt", "this is P/R/k.txt\n"), ("w/k.txt", "this is w/k.txt\n")]);
    pc.check(!server.has("T") && !server.has("New folder") && !server.has("w/D"), &format!("no folder of it is left: {:?}", server.paths()));
    pc.end();
}

/// A new folder gets the name that a folder of the server had until a moment ago, after something was moved into it. Windows does
/// not tell that name. The old folder is in the new one by now ("P" is "P/P"), has another name ("B" is "C"), or is deleted ("E", "F").
/// Nothing may go into the old folder on the server: it would get the wrong name, or be deleted with it.
fn new_folder_with_an_old_name(paused: bool, restart: bool) {
    let files = ["w/1.txt", "w/2.txt", "w/3.txt", "w/4.txt", "w/k.txt", "P/a.txt", "P/R/b.txt", "B/in.txt", "E/gone.txt", "F/gone.txt"];
    let (server, mut pc) = begin(&files, &["w", "P", "P/R", "B", "E", "F"]);
    if paused {
        ok(Cmd::Pause { minutes: None });
    }
    let mv = |pc: &Pc, from: &str, to: &str| {
        pc.does(&["rename", &pc.path(from), &pc.path(to)]);
    };
    for n in 1..=4 {
        pc.does(&["mkdir", &pc.path(&format!("New {n}"))]);
    }
    mv(&pc, "P", "New 1/P");
    mv(&pc, "New 1/P/R", "New 1/P/S");
    mv(&pc, "New 1", "P");
    mv(&pc, "P/P/a.txt", "P/P/A2.txt");
    // (Into the old "B", and this one stays in it.)
    mv(&pc, "w/4.txt", "B/4.txt");
    mv(&pc, "w/1.txt", "New 2/1.txt");
    mv(&pc, "B", "C");
    mv(&pc, "New 2", "B");
    mv(&pc, "w/2.txt", "New 3/2.txt");
    pc.does(&["delete", &pc.path("E/gone.txt")]);
    pc.does(&["delete", &pc.path("E")]);
    mv(&pc, "New 3", "E");
    mv(&pc, "w/3.txt", "New 4/3.txt");
    pc.does(&["recycle", &pc.path("F")]);
    mv(&pc, "New 4", "F");
    thread::sleep(Duration::from_secs(1));
    if restart {
        pc.quit_and_start();
    }
    if paused {
        ok(Cmd::Resume);
    }
    let want = [
        ("B/1.txt", "this is w/1.txt\n"),
        ("C/4.txt", "this is w/4.txt\n"),
        ("C/in.txt", "this is B/in.txt\n"),
        ("E/2.txt", "this is w/2.txt\n"),
        ("F/3.txt", "this is w/3.txt\n"),
        ("P/P/A2.txt", "this is P/a.txt\n"),
        ("P/P/S/b.txt", "this is P/R/b.txt\n"),
        ("w/k.txt", "this is w/k.txt\n"),
    ];
    ends_with(&server, &pc, &want);
    let mut dirs: Vec<String> = server.paths().into_iter().filter(|p| p.ends_with('/') && p.len() > 1).collect();
    dirs.sort();
    pc.check(dirs == ["B/", "C/", "E/", "F/", "P/", "P/P/", "P/P/S/", "w/"], &format!("no other folder is left: {dirs:?}"));
    // Each is a folder of its own by now: what another device does in it comes here, and the other way round.
    server.remove("P/P/S/b.txt");
    server.put("B/there.txt", b"made there");
    pc.does(&["write", &pc.path("E/here.txt"), "made here"]);
    pc.settle(3);
    pc.wait(40, "what another device did is here", || !pc.here("P/P/S/b.txt") && pc.here("B/there.txt") && server.has("E/here.txt"));
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_with_an_old_name_on_this_pc() {
    new_folder_with_an_old_name(true, false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_with_an_old_name_restart_on_this_pc() {
    new_folder_with_an_old_name(true, true);
}

/// The same with everything running: the app sees the new name and sends the renames in the same moment.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_new_folder_with_an_old_name_live_on_this_pc() {
    new_folder_with_an_old_name(false, false);
}

/// A file is replaced and deleted, and at once its folder gets another name: it is deleted on the server, also when Windows says
/// that something is gone only after that. And in a folder that came into a new one, which has another name, and out of it again.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_deleted_just_before_the_folder_is_renamed_on_this_pc() {
    let dirs = ["A", "B", "C", "D", "P", "P/R"];
    let files: Vec<String> = dirs.iter().flat_map(|d| [format!("{d}/gone.txt"), format!("{d}/k.txt")]).collect();
    let (server, pc) = begin(&files.iter().map(String::as_str).collect::<Vec<_>>(), &dirs);
    let go = |from: &str, to: &str| {
        pc.does(&["rename", &pc.path(from), &pc.path(to)]);
    };
    let replace_and_delete = |rel: &str| {
        pc.does(&["replace", &pc.path(rel), "the next version"]);
        pc.does(&["delete-when-free", &pc.path(rel)]);
    };
    for d in ["A", "B"] {
        replace_and_delete(&format!("{d}/gone.txt"));
        go(d, &format!("{d}2"));
        go(&format!("{d}2"), &format!("{d}3"));
    }
    ok(Cmd::Pause { minutes: None });
    for d in ["C", "D"] {
        replace_and_delete(&format!("{d}/gone.txt"));
        go(d, &format!("{d}2"));
        go(&format!("{d}2"), &format!("{d}3"));
    }
    pc.does(&["mkdir", &pc.path("New folder")]);
    go("P", "New folder/P");
    go("New folder", "Q");
    go("Q/P", "New folder");
    replace_and_delete("New folder/R/gone.txt");
    replace_and_delete("New folder/gone.txt");
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    let want: Vec<(String, String)> = [("A3", "A"), ("B3", "B"), ("C3", "C"), ("D3", "D"), ("New folder/R", "P/R"), ("New folder", "P")].iter().map(|(now, was)| (format!("{now}/k.txt"), format!("this is {was}/k.txt\n"))).collect();
    ends_with(&server, &pc, &want.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>());
    pc.end();
}

/// A folder gets its name while the server makes it, and the app looks at the new name before it has noted it: one folder.
/// `early`: before the answer of the server. Else just after the folder has become a placeholder.
fn named_while_it_is_made(early: bool) {
    let (server, pc) = begin(&["w/k.txt"], &["w"]);
    let (from, to) = (pc.path("New folder"), pc.path("Project"));
    let (core, project) = (pc.core.clone(), pc.local("Project"));
    let look = move || {
        core.enqueue(Work::Sync(project));
        thread::sleep(Duration::from_secs(3));
    };
    if early {
        server.before_answer("MKCOL", "New folder", move || {
            act(&["rename", &from, &to]);
            look();
        });
    } else {
        server.before_answer("MKCOL", "New folder", move || {
            act(&["rename", &from, &to]);
        });
        super::safety::at_the_moment("a placeholder now", "New folder", look);
    }
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.settle(3);
    pc.does(&["write", &pc.path("Project/in.txt"), "in it"]);
    ends_with(&server, &pc, &[("Project/in.txt", "in it"), ("w/k.txt", "this is w/k.txt\n")]);
    pc.check(!server.has("New folder") && !pc.here("New folder"), &format!("and no second folder: {:?}", server.paths()));
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_folder_named_while_it_is_made_on_this_pc() {
    named_while_it_is_made(false);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_a_folder_named_while_the_server_makes_it_on_this_pc() {
    named_while_it_is_made(true);
}
