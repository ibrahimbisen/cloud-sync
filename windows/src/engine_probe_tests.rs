//! Review probes: combinations no earlier test had.
use super::{review::text, window::ok, *};
use crate::ui_api::Command as Cmd;

fn begin(files: &[&str], dirs: &[&str], restart: bool) -> (Fake, Pc) {
    end_after(8);
    let server = Fake::start();
    for f in files {
        server.put(f, format!("this is {f}\n").as_bytes());
    }
    let mut pc = Pc::began(&server, dirs);
    pc.idle(20);
    if restart {
        pc.quit_and_start();
        pc.idle(20);
    }
    (server, pc)
}

fn finish(server: &Fake, pc: Pc, want: &[(&str, &str)]) {
    pc.settle(4);
    pc.show_both();
    println!("  requests: {:?}", server.requests().into_iter().filter(|r| !r.starts_with("PROPFIND") && !r.starts_with("GET")).collect::<Vec<_>>());
    println!("  waiting {}", pc.waiting());
    for (rel, t) in want {
        pc.check(text(server, rel).as_deref() == Some(*t), &format!("the server has {rel} = {t:?}: {:?}", text(server, rel)));
        let got = pc.shows(rel);
        pc.check(got.contains(t.trim()), &format!("here {rel} opens with it: {got}"));
    }
    pc.end();
}

/// 1: moved to a folder, a new file with the old name, the folder gets another name; all in a pause.
#[test]
#[ignore = "probe"]
fn probe_moved_then_folder_renamed_on_this_pc() {
    let (server, pc) = begin(&["w/doc.txt", "w/Sub/x.txt"], &["w", "w/Sub"], false);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/Sub/doc.txt")]);
    pc.does(&["write", &pc.path("w/doc.txt"), "a new document"]);
    pc.does(&["rename", &pc.path("w/Sub"), &pc.path("w/Sub2")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    finish(&server, pc, &[("w/doc.txt", "a new document"), ("w/Sub2/doc.txt", "this is w/doc.txt\n")]);
}

/// 1b: control: the same without the folder's new name.
#[test]
#[ignore = "probe"]
fn probe_moved_control_on_this_pc() {
    let (server, pc) = begin(&["w/doc.txt", "w/Sub/x.txt"], &["w", "w/Sub"], false);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/Sub/doc.txt")]);
    pc.does(&["write", &pc.path("w/doc.txt"), "a new document"]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    finish(&server, pc, &[("w/doc.txt", "a new document"), ("w/Sub/doc.txt", "this is w/doc.txt\n")]);
}

/// 1c: no pause: the server is slow to answer the first rename's question.
#[test]
#[ignore = "probe"]
fn probe_moved_then_folder_renamed_offline_on_this_pc() {
    let (server, pc) = begin(&["w/doc.txt", "w/Sub/x.txt"], &["w", "w/Sub"], false);
    server.fail_times("MOVE", "w/doc.txt", 503, 1000);
    server.fail_times("PROPFIND", "w/doc.txt", 503, 1000);
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/Sub/doc.txt")]);
    thread::sleep(Duration::from_secs(1));
    pc.does(&["write", &pc.path("w/doc.txt"), "a new document"]);
    pc.does(&["rename", &pc.path("w/Sub"), &pc.path("w/Sub2")]);
    thread::sleep(Duration::from_secs(1));
    server.heal();
    finish(&server, pc, &[("w/doc.txt", "a new document"), ("w/Sub2/doc.txt", "this is w/doc.txt\n")]);
}

/// 2: a new file with the old name of a renamed one is deleted again, and the renamed one gets a third name.
fn stand_in(restart: bool) {
    let (server, mut pc) = begin(&["w/doc.txt", "w/k.txt"], &["w"], false);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/old.txt")]);
    pc.does(&["write", &pc.path("w/doc.txt"), "a try"]);
    thread::sleep(Duration::from_secs(2));
    pc.does(&["delete", &pc.path("w/doc.txt")]);
    thread::sleep(Duration::from_secs(2));
    pc.does(&["rename", &pc.path("w/old.txt"), &pc.path("w/older.txt")]);
    thread::sleep(Duration::from_secs(1));
    if restart {
        pc.quit_and_start();
    }
    ok(Cmd::Resume);
    finish(&server, pc, &[("w/older.txt", "this is w/doc.txt\n")]);
}

#[test]
#[ignore = "probe"]
fn probe_stand_in_on_this_pc() {
    stand_in(false);
}

#[test]
#[ignore = "probe"]
fn probe_stand_in_restart_on_this_pc() {
    stand_in(true);
}

/// 3: the rename is refused (another device has the name), and a new file with the old name got another name.
#[test]
#[ignore = "probe"]
fn probe_refused_and_new_file_renamed_on_this_pc() {
    let (server, pc) = begin(&["w/doc.txt", "w/k.txt"], &["w"], false);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/old.txt")]);
    pc.does(&["write", &pc.path("w/doc.txt"), "a new one"]);
    thread::sleep(Duration::from_secs(1));
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/doc2.txt")]);
    server.put("w/old.txt", b"another device's\n");
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    finish(&server, pc, &[("w/doc2.txt", "a new one"), ("w/old.txt", "another device's\n"), ("w/doc.txt", "this is w/doc.txt\n")]);
}

/// 4: the database is damaged; meanwhile things happened on both sides.
#[test]
#[ignore = "probe"]
fn probe_new_database_on_this_pc() {
    let (server, mut pc) = begin(&["w/gone-cloud.txt", "w/gone-here.txt", "w/edited.txt", "w/edited-both.txt", "w/ren-cloud.txt", "w/ren-here.txt", "w/deleted.txt", "x/g.txt", "x/h.txt"], &["w", "x"], false);
    for f in ["w/gone-here.txt", "w/edited.txt", "w/edited-both.txt", "w/ren-here.txt", "x/g.txt"] {
        act(&["read", &pc.path(f)]);
    }
    pc.idle(20);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["write", &pc.path("w/edited.txt"), "edited here"]);
    pc.does(&["write", &pc.path("w/edited-both.txt"), "edited both, here"]);
    server.put("w/edited-both.txt", b"edited both, there");
    pc.does(&["rename", &pc.path("w/ren-cloud.txt"), &pc.path("w/ren-cloud2.txt")]);
    pc.does(&["rename", &pc.path("w/ren-here.txt"), &pc.path("w/ren-here2.txt")]);
    pc.does(&["delete", &pc.path("w/deleted.txt")]);
    server.remove("w/gone-cloud.txt");
    server.remove("w/gone-here.txt");
    server.remove("x");
    thread::sleep(Duration::from_secs(1));
    super::review::app_quit(&mut pc);
    let db = crate::config::data_dir().join("cloudsync.sqlite");
    for end in ["-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{end}", db.display()));
    }
    fs::write(&db, vec![0xA5u8; 40_000]).unwrap();
    super::review::app_start(&mut pc);
    ok(Cmd::Resume);
    pc.settle(4);
    pc.show_both();
    println!("  waiting {}; state {:?}", pc.waiting(), crate::ui_api::state().title);
    let all = super::review::texts(&server, "");
    for t in ["edited here", "edited both, here", "edited both, there", "this is w/ren-cloud.txt\n", "this is w/ren-here.txt\n"] {
        pc.check(all.iter().any(|a| a == t), &format!("the server still has {t:?}"));
    }
    for f in ["w/gone-here.txt", "x/g.txt", "w/gone-cloud.txt", "x/h.txt", "w/ren-cloud2.txt", "w/ren-here2.txt"] {
        let info = open_placeholder(&pc.local(f)).ok().and_then(|p| p.info().ok().flatten());
        let here = pc.here(f);
        let sync = info.is_some_and(|i| i.is_in_sync());
        pc.check(!(here && sync && !server.has(f)), &format!("{f} does not count as in sync when the server does not have it: here {here}, in sync {sync}, server {}", server.has(f)));
    }
    pc.end();
}

/// 5: a folder renamed and a file in it deleted while closed. (Deleted for good: it comes back, says the app.)
fn renamed_and_deleted_in(more: u8) {
    let (server, mut pc) = begin(&["S/a.txt", "S/b.txt", "S/c.txt", "S/d.txt", "R/c.txt", "Q/x.txt"], &["S", "R", "Q"], true);
    super::review::app_quit(&mut pc);
    pc.does(&["rename", &pc.path("S"), &pc.path("T")]);
    if more & 1 != 0 {
        pc.does(&["replace-file", &pc.path("T/a.txt"), "a longer text for a"]);
    }
    if more & 2 != 0 {
        server.put("S/d.txt", b"d of another device");
    }
    pc.does(&["delete", &pc.path("T/b.txt")]);
    super::review::app_start(&mut pc);
    pc.settle(4);
    pc.settle(4);
    pc.show_both();
    println!("  title {:?}", crate::ui_api::state().title);
    pc.check(server.has("T/b.txt") == pc.here("T/b.txt"), &format!("T/b.txt is at both places or at none: server {}, here {}", server.has("T/b.txt"), pc.here("T/b.txt")));
    pc.end();
}

#[test]
#[ignore = "probe"]
fn probe_back_plain_on_this_pc() {
    renamed_and_deleted_in(0);
}

#[test]
#[ignore = "probe"]
fn probe_back_edit_on_this_pc() {
    renamed_and_deleted_in(1);
}

#[test]
#[ignore = "probe"]
fn probe_back_other_on_this_pc() {
    renamed_and_deleted_in(2);
}

#[test]
#[ignore = "probe"]
fn probe_back_both_on_this_pc() {
    renamed_and_deleted_in(3);
}

/// 6: renames wait here while another device renames the folder.
fn folder_renamed_there(write: bool, second: bool, other: u8) {
    let (server, pc) = begin(&["P/a.txt", "P/b.txt", "P/R/a.txt", "P/R/b.txt", "Q/a.txt", "Q/b.txt", "Q/c.txt"], &["P", "Q", "P/R"], false);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("P/a.txt"), &pc.path("Q/e.txt")]);
    if write {
        pc.does(&["write", &pc.path("Q/e.txt"), "a new text for e"]);
    }
    if second {
        pc.does(&["rename", &pc.path("Q/c.txt"), &pc.path("P/R/f.txt")]);
    }
    match other {
        1 => { server.rename("P", "S"); }
        2 => { server.rename("P/R", "S"); }
        _ => {}
    }
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.idle(45);
    pc.settle(3);
    pc.show_both();
    println!("  waiting {}; {:?}", pc.waiting(), crate::ui_api::state().title);
    println!("  requests: {:?}", server.requests().into_iter().rev().take(25).collect::<Vec<_>>());
    pc.check(pc.waiting() == 0, &format!("nothing waits: {}", pc.waiting()));
    let all = super::review::texts(&server, "");
    let mut want = vec![if write { "a new text for e" } else { "this is P/a.txt\n" }, "this is Q/c.txt\n", "this is P/b.txt\n", "this is P/R/a.txt\n"];
    want.dedup();
    for t in want {
        pc.check(all.iter().any(|a| a == t), &format!("the server still has {t:?}"));
    }
    pc.end();
}

#[test]
#[ignore = "probe"]
fn probe_there_a_on_this_pc() {
    folder_renamed_there(true, false, 0);
}
#[test]
#[ignore = "probe"]
fn probe_there_b_on_this_pc() {
    folder_renamed_there(true, true, 0);
}
#[test]
#[ignore = "probe"]
fn probe_there_c_on_this_pc() {
    folder_renamed_there(true, true, 1);
}
#[test]
#[ignore = "probe"]
fn probe_there_d_on_this_pc() {
    folder_renamed_there(false, true, 1);
}
#[test]
#[ignore = "probe"]
fn probe_there_e_on_this_pc() {
    folder_renamed_there(true, true, 2);
}

// ---- The folder delete and the conflict copies of fix-extra

/// 7: a folder never opened here is deleted; between the two looks the app ends (or not) and another device changes it.
fn delete_between_looks(restart: bool, edit: bool) {
    let (server, mut pc) = begin(&["big/z/f.txt", "big/z/g.txt", "w/x.txt"], &["w"], false);
    let s = server.clone();
    server.before_answer("PROPFIND", "big/z", move || s.fail_times("PROPFIND", "big", 500, 1000));
    let said = act(&["recycle", &pc.path("big")]);
    pc.check(said.starts_with("ok"), &format!("deleted here: {said}"));
    pc.wait(30, "it was recorded", || pc.log().contains("recording its"));
    thread::sleep(Duration::from_secs(2));
    pc.check(server.has("big/z/f.txt"), "not deleted yet");
    if restart {
        super::review::app_quit(&mut pc);
    }
    if edit {
        server.put("big/z/f.txt", b"f of another device, changed");
    } else {
        server.put("big/z/new.txt", b"f of another device, new");
    }
    server.heal();
    if restart {
        super::review::app_start(&mut pc);
    }
    pc.settle(4);
    pc.idle(40);
    pc.show_both();
    println!("  requests: {:?}", server.requests().into_iter().filter(|r| r.contains("big")).rev().take(20).collect::<Vec<_>>());
    let all = super::review::texts(&server, "big");
    pc.check(all.iter().any(|t| t.starts_with("f of another device")), &format!("the server keeps the other device's file: {all:?}"));
    pc.check(pc.here("big"), "the folder is back here");
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}

#[test]
#[ignore = "probe"]
fn probe_looks_restart_new_on_this_pc() {
    delete_between_looks(true, false);
}
#[test]
#[ignore = "probe"]
fn probe_looks_restart_edit_on_this_pc() {
    delete_between_looks(true, true);
}
#[test]
#[ignore = "probe"]
fn probe_looks_new_on_this_pc() {
    delete_between_looks(false, false);
}

/// 8: a big folder is deleted, and one of its name is made again with a new file while the old one is looked through.
fn made_again(restart: bool) {
    end_after(12);
    let server = Fake::start();
    server.put("w/x.txt", b"x");
    for i in 0..1200 {
        server.mkdir(&format!("big/s{}/d{i:04}", i % 7));
    }
    server.put("big/s1/old.txt", b"old text");
    let mut pc = Pc::began(&server, &["w"]);
    pc.idle(20);
    let said = act(&["recycle", &pc.path("big")]);
    pc.check(said.starts_with("ok"), &format!("deleted here: {said}"));
    pc.does(&["mkdir", &pc.path("big")]);
    pc.does(&["write", &pc.path("big/mine.txt"), "mine, new"]);
    thread::sleep(Duration::from_millis(1500));
    if restart {
        super::review::app_quit(&mut pc);
        super::review::app_start(&mut pc);
    }
    pc.idle(120);
    pc.settle(3);
    println!("  waiting {}; big on the server: {} items; {:?}", pc.waiting(), server.paths().iter().filter(|p| p.starts_with("big")).count(), crate::ui_api::state().title);
    pc.check(text(&server, "big/mine.txt").as_deref() == Some("mine, new"), &format!("the new file is on the server: {:?}", text(&server, "big/mine.txt")));
    let got = pc.shows("big/mine.txt");
    pc.check(got.contains("mine, new"), &format!("and here: {got}"));
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}
#[test]
#[ignore = "probe"]
fn probe_made_again_on_this_pc() {
    made_again(false);
}
#[test]
#[ignore = "probe"]
fn probe_made_again_restart_on_this_pc() {
    made_again(true);
}

/// 9: another device edits the conflict copy (or its answer never came) before this PC goes on with it.
fn copy_edited(lost: bool, restart: bool) {
    let (server, mut pc) = begin(&["w/doc.txt"], &["w"], false);
    act(&["read", &pc.path("w/doc.txt")]);
    pc.idle(20);
    let first = conflict_name("w/doc.txt", 1);
    let now = chrono::Local::now();
    let stamp = |m: i64| (now + chrono::Duration::minutes(m)).format("%Y-%m-%d %H%M").to_string();
    let mut names: Vec<String> = (0..4).map(|m| first.replace(&stamp(0), &stamp(m))).collect();
    names.dedup();
    for c in &names {
        if lost {
            server.line("PUT", c, crate::fake::Line::Lost, 1);
        }
        let s = server.clone();
        server.before_answer("PUT", c, move || s.fail_times("PROPFIND", "w/doc.txt", 500, 1000));
    }
    server.put("w/doc.txt", b"theirs");
    pc.does(&["write", &pc.path("w/doc.txt"), "mine, first"]);
    let copies = || server.paths().into_iter().filter(|p| p.contains("conflict")).collect::<Vec<_>>();
    pc.wait(30, "the copy arrives", || !copies().is_empty());
    thread::sleep(Duration::from_secs(1));
    let c = copies().remove(0);
    server.put(&c, b"the copy, edited by another device");
    pc.does(&["write", &pc.path("w/doc.txt"), "mine, second and longer"]);
    thread::sleep(Duration::from_secs(1));
    if restart {
        super::review::app_quit(&mut pc);
    }
    server.heal();
    if restart {
        super::review::app_start(&mut pc);
    }
    pc.core.enqueue(Work::Retry(pc.local("w/doc.txt")));
    pc.settle(4);
    pc.idle(40);
    pc.show_both();
    let all = super::review::texts(&server, "");
    for t in ["theirs", "the copy, edited by another device", "mine, second and longer"] {
        pc.check(all.iter().any(|a| a == t), &format!("the server has {t:?}: {all:?}"));
    }
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.end();
}
#[test]
#[ignore = "probe"]
fn probe_copy_edited_on_this_pc() {
    copy_edited(false, false);
}
#[test]
#[ignore = "probe"]
fn probe_copy_edited_lost_on_this_pc() {
    copy_edited(true, false);
}
#[test]
#[ignore = "probe"]
fn probe_copy_edited_restart_on_this_pc() {
    copy_edited(true, true);
}

/// 10: a rename is refused (another device has the name), and the folder has another name here by then.
fn refused_in_renamed_folder(read_first: bool) {
    let (server, pc) = begin(&["P/x.txt", "P/k.txt"], &["P"], false);
    if read_first {
        act(&["read", &pc.path("P/x.txt")]);
        pc.idle(20);
    }
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("P/x.txt"), &pc.path("P/y.txt")]);
    server.put("P/y.txt", b"y of another device, longer");
    pc.does(&["rename", &pc.path("P"), &pc.path("S")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.idle(45);
    finish(&server, pc, &[("S/x.txt", "this is P/x.txt\n"), ("S/y.txt", "y of another device, longer")]);
}
#[test]
#[ignore = "probe"]
fn probe_refused_renamed_folder_on_this_pc() {
    refused_in_renamed_folder(false);
}
#[test]
#[ignore = "probe"]
fn probe_refused_renamed_folder_read_on_this_pc() {
    refused_in_renamed_folder(true);
}

/// 11: in a pause: a new folder is made, something is moved into it, and then it gets its real name.
fn new_folder_named_later(folder: bool, paused: bool) {
    let (server, mut pc) = begin(&["w/doc.txt", "w/D/in.txt", "w/D/in2.txt"], &["w", "w/D"], false);
    if paused {
        ok(Cmd::Pause { minutes: None });
    }
    pc.does(&["mkdir", &pc.path("New folder")]);
    if folder {
        pc.does(&["rename", &pc.path("w/D"), &pc.path("New folder/D")]);
    } else {
        pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("New folder/doc.txt")]);
    }
    pc.does(&["rename", &pc.path("New folder"), &pc.path("Real")]);
    thread::sleep(Duration::from_secs(1));
    if paused {
        ok(Cmd::Resume);
    }
    pc.settle(5);
    let (rel, t) = if folder { ("Real/D/in.txt", "this is w/D/in.txt\n") } else { ("Real/doc.txt", "this is w/doc.txt\n") };
    let look = |pc: &Pc, when: &str| {
        println!("  {when}: title {:?}, waiting {}", crate::ui_api::state().title, pc.waiting());
        let paths = server.paths();
        pc.check(text(&server, rel).as_deref() == Some(t), &format!("{when}: the server has {rel}: {paths:?}"));
        let got = pc.shows(rel);
        pc.check(got.contains(t.trim()), &format!("{when}: here {rel} opens: {got}"));
        pc.check(!server.has("New folder") && !pc.here("New folder"), &format!("{when}: no \"New folder\" is left: server {}, here {}", server.has("New folder"), pc.here("New folder")));
    };
    look(&pc, "then");
    if folder {
        pc.does(&["write", &pc.path("Real/D/in2.txt"), "edited in its new place"]);
        pc.settle(3);
        pc.check(super::review::texts(&server, "").iter().any(|x| x == "edited in its new place"), "an edit there reaches the server");
    }
    pc.quit_and_start();
    pc.settle(5);
    look(&pc, "after one more start");
    pc.end();
}
#[test]
#[ignore = "probe"]
fn probe_named_later_file_on_this_pc() {
    new_folder_named_later(false, true);
}
#[test]
#[ignore = "probe"]
fn probe_named_later_folder_on_this_pc() {
    new_folder_named_later(true, true);
}
#[test]
#[ignore = "probe"]
fn probe_named_later_live_on_this_pc() {
    new_folder_named_later(true, false);
}

/// 12: saved (as many programs do it) and deleted at once.
fn saved_and_deleted(how: &str) {
    let (server, pc) = begin(&["w/doc.txt", "w/k.txt"], &["w"], false);
    pc.does(&[how, &pc.path("w/doc.txt"), "the next version"]);
    pc.does(&["delete", &pc.path("w/doc.txt")]);
    pc.settle(5);
    pc.check(server.has("w/doc.txt") == pc.here("w/doc.txt"), &format!("it is at both places or at none: server {:?}, here {}; {:?}", text(&server, "w/doc.txt"), pc.here("w/doc.txt"), crate::ui_api::state().title));
    pc.end();
}
#[test]
#[ignore = "probe"]
fn probe_saved_deleted_replace_on_this_pc() {
    saved_and_deleted("replace");
}
#[test]
#[ignore = "probe"]
fn probe_saved_deleted_write_on_this_pc() {
    saved_and_deleted("write");
}
/// 13: closed: the folder gets another name, and a file in it goes to the Recycle Bin.
#[test]
#[ignore = "probe"]
fn probe_renamed_and_recycled_on_this_pc() {
    let (server, mut pc) = begin(&["S/a.txt", "S/b.txt"], &["S"], true);
    super::review::app_quit(&mut pc);
    pc.does(&["rename", &pc.path("S"), &pc.path("T")]);
    pc.does(&["recycle", &pc.path("T/b.txt")]);
    super::review::app_start(&mut pc);
    pc.settle(5);
    pc.check(server.has("T/b.txt") == pc.here("T/b.txt"), &format!("T/b.txt is at both places or at none: {:?}, here {}", server.paths(), pc.here("T/b.txt")));
    pc.end();
}

// ---- Random changes on both sides

struct Rng(u64);
impl Rng {
    fn n(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n.max(1)
    }
    fn of<T: Clone>(&mut self, l: &[T]) -> Option<T> {
        if l.is_empty() { None } else { Some(l[self.n(l.len())].clone()) }
    }
}

/// Every content has a size of its own.
fn token(n: usize) -> String {
    format!("t{n:05}{}", "x".repeat(n))
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, bool, u64)>) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let md = e.metadata().unwrap();
        let r = crate::store::join(rel, &e.file_name().to_string_lossy());
        out.push((r.clone(), md.is_dir(), md.len()));
        if md.is_dir() {
            walk(&e.path(), &r, out);
        }
    }
}

#[test]
#[ignore = "probe"]
fn fuzz_on_this_pc() {
    let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let (seed, minutes) = (env("FUZZ_SEED", 1), env("FUZZ_MIN", 10));
    end_after(minutes + 25);
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let server = Fake::start();
    let mut n = 0usize;
    let mut made: BTreeMap<usize, String> = BTreeMap::new();
    let mut dead: BTreeMap<usize, String> = BTreeMap::new();
    let mut new = |made: &mut BTreeMap<usize, String>, what: &str| {
        n += 1;
        made.insert(n, what.to_string());
        token(n)
    };
    let id_of = |len: u64| (len as usize).checked_sub(6);
    const F: [&str; 6] = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"];
    const D: [&str; 5] = ["P", "Q", "R", "S", "T"];
    for d in ["P", "Q", "P/R"] {
        for f in &F[..3] {
            let t = new(&mut made, "start");
            server.put(&format!("{d}/{f}"), t.as_bytes());
        }
    }
    let mut pc = Pc::began(&server, &["P", "Q", "P/R"]);
    pc.idle(20);
    let begin = Instant::now();
    let mut round = 0;
    while begin.elapsed() < Duration::from_secs(minutes * 60) {
        round += 1;
        let mode = r.n(4); // 0 live (this PC alone), 1 paused, 2 paused and started anew, 3 closed
        println!("== round {round}, mode {mode}");
        if mode == 1 || mode == 2 {
            ok(Cmd::Pause { minutes: None });
        }
        if mode == 3 {
            super::review::app_quit(&mut pc);
        }
        let mut ops: Vec<String> = Vec::new();
        for step in 0..3 + r.n(7) {
            let mut disk = Vec::new();
            walk(&pc.root, "", &mut disk);
            let files: Vec<(String, u64)> = disk.iter().filter(|i| !i.1).map(|i| (i.0.clone(), i.2)).collect();
            let dirs: Vec<String> = disk.iter().filter(|i| i.1).map(|i| i.0.clone()).collect();
            let taken = |p: &str| disk.iter().any(|i| i.0.eq_ignore_ascii_case(p));
            let mut kill = |rels: Vec<(String, u64)>, how: &str| {
                for (rel, len) in rels {
                    if let Some(i) = id_of(len) {
                        dead.entry(i).or_insert(format!("round {round}: {how} {rel}"));
                    }
                }
            };
            let other = mode != 0 && r.n(5) < 2;
            if other {
                let all = server.paths();
                let sf: Vec<String> = all.iter().filter(|p| !p.ends_with('/')).cloned().collect();
                let sd: Vec<String> = all.iter().filter(|p| p.ends_with('/') && p.len() > 1).map(|p| p.trim_end_matches('/').to_string()).collect();
                let len = |p: &str| server.get(p).map_or(0, |d| d.len() as u64);
                let free = |p: &str| !server.has(p);
                match r.n(6) {
                    0 | 1 => {
                        let Some(p) = r.of(&sf) else { continue };
                        kill(vec![(p.clone(), len(&p))], "other edits");
                        let t = new(&mut made, &format!("round {round} other edit {p}"));
                        server.put(&p, t.as_bytes());
                        ops.push(format!("OTHER edit {p} = {}", t.len() - 6));
                    }
                    2 => {
                        let (Some(d), Some(f)) = (r.of(&sd), r.of(&F)) else { continue };
                        let p = format!("{d}/{f}");
                        if free(&p) {
                            let t = new(&mut made, &format!("round {round} other new {p}"));
                            server.put(&p, t.as_bytes());
                            ops.push(format!("OTHER new {p} = {}", t.len() - 6));
                        }
                    }
                    3 => {
                        let (Some(p), Some(d), Some(f)) = (r.of(&sf), r.of(&sd), r.of(&F)) else { continue };
                        let to = format!("{d}/{f}");
                        if free(&to) {
                            server.rename(&p, &to);
                            ops.push(format!("OTHER rename {p} -> {to}"));
                        }
                    }
                    4 => {
                        let (Some(p), Some(f)) = (r.of(&sd), r.of(&D)) else { continue };
                        let to = f.to_string();
                        if free(&to) {
                            server.rename(&p, &to);
                            ops.push(format!("OTHER rename folder {p} -> {to}"));
                        }
                    }
                    _ => {
                        let Some(p) = r.of(&sf) else { continue };
                        kill(vec![(p.clone(), len(&p))], "other deletes");
                        server.remove(&p);
                        ops.push(format!("OTHER delete {p}"));
                    }
                }
                continue;
            }
            let p = |rel: &str| pc.path(rel);
            if r.n(4) == 0 {
                // A new folder gets something, another folder loses its name, the new one gets that; the old folder may go.
                if pc.here("N1") || act(&["mkdir", &p("N1")]) != "ok made" { continue }
                let nap = |r: &mut Rng| thread::sleep(Duration::from_millis([0, 0, 150, 900, 2500][r.n(5)]));
                let x: Option<(String, bool)> = if r.n(4) == 0 { r.of(&dirs).map(|d| (d, true)) } else { r.of(&files).map(|f| (f.0, false)) };
                let Some((x, _)) = x else { continue };
                let name = x.rsplit('/').next().unwrap().to_string();
                let mut did = format!("combo: {x} -> N1/{name}: {}", act(&["rename", &p(&x), &p(&format!("N1/{name}"))]).chars().take(20).collect::<String>());
                nap(&mut r);
                let mut to = r.of(&D).unwrap().to_string();
                if let (Some(a), Some(free)) = (r.of(&dirs), r.of(&D)) {
                    if !taken(free) && pc.here(&a) && !a.starts_with(&format!("{x}/")) && a != x {
                        did += &format!("; folder {a} -> {free}: {}", act(&["rename", &p(&a), &p(free)]).chars().take(20).collect::<String>());
                        if !pc.here(&a) { to = a; }
                    }
                }
                nap(&mut r);
                if !pc.here(&to) {
                    did += &format!("; N1 -> {to}: {}", act(&["rename", &p("N1"), &p(&to)]).chars().take(20).collect::<String>());
                }
                if r.n(2) == 0 {
                    nap(&mut r);
                    let up = crate::store::parent_of(&x).to_string();
                    if !up.is_empty() && pc.here(&up) {
                        let mut now = Vec::new();
                        walk(&pc.local(&up), &up, &mut now);
                        let res = act(&["delete", &p(&up)]);
                        kill(now.into_iter().filter(|f| !f.1 && !pc.here(&f.0)).map(|f| (f.0, f.2)).collect(), "combo folder deleted");
                        did += &format!("; delete {up}: {}", res.chars().take(20).collect::<String>());
                    }
                }
                ops.push(did);
                continue;
            }
            let (op, res) = match r.n(12) {
                0 | 1 => {
                    let (Some(d), Some(f)) = (r.of(&dirs), r.of(&F)) else { continue };
                    let rel = format!("{d}/{f}");
                    let old: Vec<(String, u64)> = files.iter().filter(|x| x.0 == rel).cloned().collect();
                    let t = new(&mut made, &format!("round {round} here write {rel}"));
                    let res = act(&["write", &p(&rel), &t]);
                    if res.starts_with("ok") { kill(old, "here writes"); } else { made.remove(&(t.len() - 6)); }
                    (format!("write {rel} = {}", t.len() - 6), res)
                }
                2 | 3 => {
                    let Some((rel, len)) = r.of(&files) else { continue };
                    let how = ["replace", "word-save", "replace-file"][r.n(3)];
                    let t = new(&mut made, &format!("round {round} here {how} {rel}"));
                    let res = act(&[how, &p(&rel), &t]);
                    if res.starts_with("ok") { kill(vec![(rel.clone(), len)], how); } else { made.remove(&(t.len() - 6)); }
                    (format!("{how} {rel} = {}", t.len() - 6), res)
                }
                4..=6 => {
                    let (Some((rel, _)), Some(d), Some(f)) = (r.of(&files), r.of(&dirs), r.of(&F)) else { continue };
                    let to = if r.n(2) == 0 { format!("{}/{f}", crate::store::parent_of(&rel)) } else { format!("{d}/{f}") };
                    let to = to.trim_start_matches('/').to_string();
                    if taken(&to) { continue }
                    (format!("rename {rel} -> {to}"), act(&["rename", &p(&rel), &p(&to)]))
                }
                7 | 8 => {
                    let (Some(d), Some(up), Some(f)) = (r.of(&dirs), r.of(&dirs), r.of(&D)) else { continue };
                    let to = if r.n(3) > 0 { f.to_string() } else { format!("{up}/{f}") };
                    if taken(&to) || to.starts_with(&format!("{d}/")) || to.matches('/').count() > 2 { continue }
                    (format!("rename folder {d} -> {to}"), act(&["rename", &p(&d), &p(&to)]))
                }
                9 | 10 => {
                    let Some((rel, len)) = r.of(&files) else { continue };
                    let how = ["delete", "recycle"][r.n(2)];
                    let res = act(&[how, &p(&rel)]);
                    if !pc.here(&rel) { kill(vec![(rel.clone(), len)], how); }
                    (format!("{how} {rel}"), res)
                }
                _ => {
                    if dirs.len() > 4 && r.n(2) == 0 {
                        let Some(d) = r.of(&dirs) else { continue };
                        let inside: Vec<(String, u64)> = files.iter().filter(|f| f.0.starts_with(&format!("{d}/"))).cloned().collect();
                        let res = act(&["delete", &p(&d)]);
                        let gone = inside.into_iter().filter(|f| !pc.here(&f.0)).collect();
                        kill(gone, "folder deleted");
                        (format!("delete folder {d}"), res)
                    } else {
                        let Some(f) = r.of(&D) else { continue };
                        if taken(f) { continue }
                        (format!("mkdir {f}"), act(&["mkdir", &p(f)]))
                    }
                }
            };
            ops.push(format!("here {op}: {}", res.chars().take(60).collect::<String>()));
            if r.n(3) == 0 {
                thread::sleep(Duration::from_millis(700));
            }
            if mode == 2 && step == 2 || mode == 2 && r.n(6) == 0 {
                thread::sleep(Duration::from_millis(900));
                super::review::app_quit(&mut pc);
                super::review::app_start(&mut pc);
                ops.push("restart".into());
            }
        }
        thread::sleep(Duration::from_millis(800));
        if mode == 3 {
            super::review::app_start(&mut pc);
        }
        if mode == 1 || mode == 2 {
            ok(Cmd::Resume);
        }
        let look = |pc: &Pc| -> Vec<String> {
            let mut wrong = Vec::new();
            for d in server.paths().iter().filter(|p| p.ends_with('/')) {
                if pc.here(d.trim_end_matches('/')) {
                    act(&["list", &pc.path(d.trim_end_matches('/'))]);
                }
            }
            let mut disk = Vec::new();
            walk(&pc.root, "", &mut disk);
            let here: BTreeMap<String, u64> = disk.iter().map(|i| if i.1 { (i.0.clone() + "/", 0) } else { (i.0.clone(), i.2) }).collect();
            let there: BTreeMap<String, u64> = server.paths().into_iter().filter(|p| p.len() > 1).map(|p| { let l = if p.ends_with('/') { 0 } else { server.get(&p).map_or(0, |d| d.len() as u64) }; (p, l) }).collect();
            for (k, v) in &here {
                if there.get(k) != Some(v) { wrong.push(format!("here {k} ({v}), server {:?}", there.get(k))); }
            }
            for (k, v) in &there { if k.contains("~WRL") || k.contains("~RF") { println!("FUZZ-HELPER left on the server: {k}"); continue }
                if !here.contains_key(k) { wrong.push(format!("server {k} ({v}), not here")); }
            }
            let live: BTreeSet<usize> = there.iter().filter(|(k, _)| !k.ends_with('/')).filter_map(|(_, l)| id_of(*l)).collect();
            for (i, what) in made.iter().filter(|(i, _)| !dead.contains_key(i) && !live.contains(i)) {
                wrong.push(format!("LOST content {i} ({what}); here at {:?}", here.iter().filter(|(_, l)| id_of(**l) == Some(*i)).map(|x| x.0).collect::<Vec<_>>()));
            }
            if pc.waiting() > 0 { wrong.push(format!("{} still wait", pc.waiting())); }
            wrong
        };
        let mut wrong = Vec::new();
        for try_ in 0..5 {
            pc.settle(if try_ == 0 { 2 } else { 3 });
            wrong = look(&pc);
            if wrong.is_empty() { break }
            if try_ == 3 { thread::sleep(Duration::from_secs(33)); }
        }
        if !wrong.is_empty() {
            println!("  title {:?}", crate::ui_api::state().title);
            for o in &ops { println!("FUZZ seed {seed} round {round} mode {mode}: {o}"); }
            for w in &wrong { println!("FUZZ-WRONG seed {seed} round {round}: {w}"); }
            pc.check(false, &format!("round {round} (mode {mode}) ends well"));
            break;
        }
        // Some of the files come onto this disk; their content is the server's.
        let all: Vec<String> = server.paths().into_iter().filter(|p| !p.ends_with('/')).collect();
        for _ in 0..2 {
            if let Some(f) = r.of(&all) {
                let want = server.get(&f).unwrap().len();
                let got = act(&["read", &pc.path(&f)]);
                pc.check(got.starts_with(&format!("ok {want} bytes")), &format!("{f} opens: {}", got.chars().take(80).collect::<String>()));
            }
        }
    }
    println!("FUZZ seed {seed}: {round} rounds");
    pc.end();
}
