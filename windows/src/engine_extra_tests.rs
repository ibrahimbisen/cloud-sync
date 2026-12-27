//! What the server refuses, big folders that are deleted, conflicts whose upload fails, and the end of a sign-in, on a
//! real Windows with the stand-in server (see engine_tests.rs). Each test failed before its fix.

use super::{
    review::{app_quit, app_start, text},
    *,
};
use crate::{app, config::{self, Settings}, fake::Line, ui_api};

const APP_PASSWORD: &str = "DELETE /ocs/v2.php/core/apppassword";

/// An account of this test, with the folder `dir` opened, and its engine in the window.
fn opened(server: &Fake, dir: &str) -> Pc {
    let pc = Pc::start(server.clone());
    pc.show_in_app();
    pc.checked();
    act(&["list", &pc.path("")]);
    act(&["list", &pc.path(dir)]);
    pc.idle(20);
    pc
}

/// The lines of "Needs attention": title, text, path.
fn told() -> Vec<(String, String, String)> {
    ui_api::state().problems.into_iter().map(|p| (p.title, p.text, p.path.unwrap_or_default())).collect()
}

/// The names that conflict copies of `rel` get in the next minutes.
fn copy_names(rel: &str) -> Vec<String> {
    let first = conflict_name(rel, 1);
    let now = chrono::Local::now();
    let stamp = |m: i64| (now + chrono::Duration::minutes(m)).format("%Y-%m-%d %H%M").to_string();
    let mut all: Vec<String> = (0..6).map(|m| first.replace(&stamp(0), &stamp(m))).collect();
    all.dedup();
    all
}

fn copies(server: &Fake, stem: &str) -> Vec<String> {
    server.paths().into_iter().filter(|p| p.starts_with(stem) && p.contains("conflict")).collect()
}

/// A folder with more than 2,000 folders in it, that was never opened here.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn a_folder_with_very_many_folders_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    server.put("w/there.txt", b"first");
    for i in 0..2100 {
        server.mkdir(&format!("big/s{}/d{i:04}", i % 7));
    }
    server.put("big/s1/d0001/deep.txt", b"deep");
    let pc = opened(&server, "w");
    let said = act(&["recycle", &pc.path("big")]);
    pc.check(said.starts_with("ok") && !pc.here("big"), &format!("it is deleted here: {said}"));
    thread::sleep(Duration::from_secs(2));
    pc.check(act(&["write", &pc.path("w/meanwhile.txt"), "mine"]).starts_with("ok"), "a file is saved while the folder is looked through");
    pc.wait(240, "the folder is gone on the server too", || !server.has("big"));
    pc.idle(20);
    pc.checked();
    pc.check(!pc.here("big"), "it does not come back");
    pc.check(server.paths() == ["w/", "w/meanwhile.txt", "w/there.txt"], &format!("only it went: {:?}", server.paths().len()));
    pc.check(told().is_empty(), &format!("nothing is told: {:?}", told()));
    pc.end();
}

/// Another device saves a file in the folder, in a part that was looked through already, before the folder is deleted.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn changed_while_a_folder_is_looked_through_on_this_pc() {
    end_after(5);
    let server = Fake::start();
    server.put("race/z/f.txt", b"first");
    server.put("race/a/c/d/g.txt", b"deep");
    let pc = opened(&server, "race");
    for dir in ["race/z", "race/a", "race/a/c", "race/a/c/d"] {
        act(&["list", &pc.path(dir)]);
    }
    pc.idle(20);
    let (other, mark) = (server.clone(), pc.mark());
    server.before_answer("PROPFIND", "race/a/c/d", move || other.put("race/z/f.txt", b"theirs"));
    let said = act(&["recycle", &pc.path("race")]);
    pc.check(said.starts_with("ok"), &format!("it is deleted here: {said}"));
    pc.wait(30, "it is looked through", || server.get("race/z/f.txt").as_deref() != Some(b"first"));
    pc.idle(30);
    pc.check(server.get("race/z/f.txt").as_deref() == Some(b"theirs"), "the server keeps the other device's version");
    pc.check(!pc.since(mark).1.contains(&"DELETE race".to_string()), "the folder is not deleted on the server");
    // (What is in it is listed for another program only, not for this process.)
    pc.wait(30, "it comes back here", || pc.here("race"));
    pc.reads("race/z/f.txt", "theirs");
    let lines = told();
    pc.check(lines.len() == 1 && lines[0].0 == "race was not deleted online", &format!("the window says so: {lines:?}"));
    pc.end();
}

/// The server allows no delete, or a file was changed online: the window says so, with one line for a folder.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn refused_deletes_are_told_on_this_pc() {
    end_after(5);
    let server = Fake::start();
    for i in 0..40 {
        server.put(&format!("shared/f{i:02}.txt"), b"theirs");
    }
    for f in ["w/changed.txt", "w/changed2.txt", "w/changed3.txt", "w/changed4.txt"] {
        server.put(f, b"first");
    }
    server.put("w/other.txt", b"first");
    server.read_only("shared", true);
    let pc = opened(&server, "shared");
    act(&["list", &pc.path("w")]);
    pc.idle(20);

    // (They are on this disk. What is deleted while it is being downloaded goes another way.)
    let read = (0..40).filter(|i| act(&["read", &pc.path(&format!("shared/f{i:02}.txt"))]).starts_with("ok")).count();
    pc.check(read == 40, "they are opened");
    pc.idle(20);
    pc.check(act(&["delete-files", &pc.path("shared")]).starts_with("ok"), "40 files are deleted here");
    pc.wait(60, "each is asked for", || server.requests().iter().filter(|r| r.starts_with("DELETE shared/")).count() >= 40);
    pc.idle(40);
    let lines = told();
    pc.check(lines.len() == 1, &format!("one line for all of them: {lines:?}"));
    pc.check(lines.iter().any(|l| l.0.contains("40 items in \u{201c}shared\u{201d}") && l.1.contains("does not allow") && l.2.ends_with("shared")), "it says what and why");
    pc.check((0..40).all(|i| pc.here(&format!("shared/f{i:02}.txt"))), "the files come back");

    // (When any program on this PC reads the file in this very moment, the new version is here before the delete, and that is what
    // is deleted then. Another file is taken instead.)
    let one = ["w/changed.txt", "w/changed2.txt", "w/changed3.txt", "w/changed4.txt"].into_iter().find(|f| {
        server.put(f, b"theirs");
        pc.check(act(&["delete", &pc.path(f)]).starts_with("ok"), "a file that was changed online is deleted here");
        pc.wait(30, "the server is asked", || server.requests().iter().any(|r| *r == format!("DELETE {f}")));
        !pc.log().contains(&format!("updated from server: {f}"))
    });
    let changed = one.expect("one that no other program read");
    let title = format!("{} was not deleted online", changed.trim_start_matches("w/"));
    pc.idle(20);
    let lines = told();
    pc.check(lines.len() == 2 && lines.iter().any(|l| l.0 == title && l.1.contains("changed online")), &format!("that is told too: {lines:?}"));
    pc.check(server.get(changed).as_deref() == Some(b"theirs"), "the server keeps it");
    pc.check(lines.iter().all(|l| !l.1.contains("403") && !l.1.contains("412") && !l.1.contains("HTTP")), "in plain words");
    pc.end();
}

/// The upload of a conflict copy arrives, and what comes after it fails, again and again.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn one_conflict_makes_one_copy_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    for name in ["lost", "later", "edited", "restart"] {
        server.put(&format!("w/{name}.txt"), b"first");
    }
    let mut pc = opened(&server, "w");
    for name in ["lost", "later", "edited", "restart"] {
        pc.reads(&format!("w/{name}.txt"), "first");
    }
    let conflict = |pc: &Pc, rel: &'static str| {
        // (In the moment before the upload. Before, a check of the server could bring the other version here before the user saved:
        // that is no conflict.)
        pc.idle(20);
        let other = server.clone();
        super::safety::at_the_moment("work", rel, move || drop(other.put(rel, b"theirs")));
        pc.check(act(&["write", &pc.path(rel), "mine"]).starts_with("ok"), "it is saved here");
        pc.wait(30, "the copy arrives", || !copies(&server, rel.trim_end_matches(".txt")).is_empty());
        pc.idle(3);
    };
    let again = |pc: &Pc, rel: &str| {
        pc.core.enqueue(Work::Retry(pc.local(rel)));
        pc.idle(3);
    };
    let one = |pc: &Pc, rel: &str, text: &str| {
        let there = copies(&server, rel.trim_end_matches(".txt"));
        pc.check(there.len() == 1, &format!("{rel}: there is one copy on the server: {there:?}"));
        pc.check(there.iter().all(|c| server.get(c).as_deref() == Some(text.as_bytes())), "with this PC's text");
        pc.check(server.get(rel).as_deref() == Some(b"theirs"), "the file itself has the other device's");
        let told = told().into_iter().filter(|t| there.iter().any(|c| t.2.ends_with(&c.replace('/', "\\")) || t.2.ends_with(&rel.replace('/', "\\")))).count();
        pc.check(told == 1, &format!("and one line about it in the window: {told}"));
    };

    println!("== the answer to its upload is lost, twice");
    // (Each name twice, and those that a second and a third copy would get.)
    let names = |rel: &str| -> Vec<String> { copy_names(rel).into_iter().flat_map(|c| [c.clone(), c.replace(").txt", " 2).txt"), c.replace(").txt", " 3).txt")]).collect() };
    names("w/lost.txt").iter().for_each(|c| server.line("PUT", c, Line::Lost, 1));
    conflict(&pc, "w/lost.txt");
    for _ in 0..3 {
        again(&pc, "w/lost.txt");
    }
    pc.wait(40, "nothing waits", || pc.waiting() == 0);
    server.heal();
    one(&pc, "w/lost.txt", "mine");

    println!("== the question after it fails");
    // (What the server has now is asked for right after the copy.)
    let fail_after_the_copy = |rel: &'static str, times: usize| {
        for c in names(rel) {
            let s = server.clone();
            server.before_answer("PUT", &c, move || s.fail_times("PROPFIND", rel, 500, times));
        }
    };
    fail_after_the_copy("w/later.txt", 1);
    conflict(&pc, "w/later.txt");
    for _ in 0..4 {
        again(&pc, "w/later.txt");
    }
    server.heal();
    again(&pc, "w/later.txt");
    pc.wait(40, "nothing waits", || pc.waiting() == 0);
    one(&pc, "w/later.txt", "mine");

    println!("== the file is saved again between two tries");
    fail_after_the_copy("w/edited.txt", 99);
    conflict(&pc, "w/edited.txt");
    pc.check(act(&["write", &pc.path("w/edited.txt"), "mine, second version"]).starts_with("ok"), "it is saved again");
    pc.idle(3);
    server.heal();
    again(&pc, "w/edited.txt");
    pc.wait(40, "nothing waits", || pc.waiting() == 0);
    one(&pc, "w/edited.txt", "mine, second version");

    println!("== Cloud Sync is quit between two tries");
    fail_after_the_copy("w/restart.txt", 99);
    conflict(&pc, "w/restart.txt");
    pc.quit_and_start();
    server.heal();
    pc.idle(5);
    again(&pc, "w/restart.txt");
    pc.wait(40, "nothing waits", || pc.waiting() == 0);
    one(&pc, "w/restart.txt", "mine");

    println!("== a later conflict of the same file has its own copy");
    server.put("w/lost.txt", b"theirs again");
    pc.sync_until(30, "this PC has the new version", || act(&["read", &pc.path("w/lost.txt")]).contains("theirs again"));
    pc.idle(10);
    server.put("w/lost.txt", b"theirs, third");
    pc.check(act(&["write", &pc.path("w/lost.txt"), "mine too"]).starts_with("ok"), "it is saved here");
    pc.wait(30, "there is a second copy", || copies(&server, "w/lost").len() == 2);
    pc.idle(20);
    let texts: Vec<Vec<u8>> = copies(&server, "w/lost").iter().filter_map(|c| server.get(c)).collect();
    pc.check(texts.contains(&b"mine".to_vec()) && texts.contains(&b"mine too".to_vec()), "and the first one is as it was");
    pc.end();
}

/// Large files in a shared folder in which this account may only read.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_large_file_in_a_read_only_folder_on_this_pc() {
    end_after(8);
    const MB: usize = 1024 * 1024;
    let server = Fake::start();
    server.put("ro/there.bin", &big_data(5 * MB));
    server.read_only("ro", true);
    let pc = opened(&server, "ro");
    pc.check(act(&["sum", &pc.path("ro/there.bin")]).starts_with("ok"), "the file there is opened");
    let sent = || server.requests().iter().filter(|r| ["PUT ro/", "PIECE ro/", "JOIN ro/"].iter().any(|m| r.starts_with(m))).count();
    let files = [("ro/huge.bin", 70 * MB), ("ro/large.bin", 5 * MB), ("ro/there.bin", 6 * MB)];
    for (name, size) in files {
        pc.check(act(&["write-big", &pc.path(name), &size.to_string()]).starts_with("ok"), "it is saved here");
    }
    pc.wait(30, "the window says that they can't be uploaded", || told().len() == 3);
    for _ in 0..2 {
        files.iter().for_each(|f| pc.core.enqueue(Work::Retry(pc.local(f.0))));
        pc.idle(4);
        let _ = pc.core.poll();
    }
    pc.check(sent() == 0, &format!("nothing of them was sent: {}", sent()));
    pc.check(told().len() == 3, &format!("each is told once: {:?}", told()));
    pc.check(pc.here("ro/huge.bin") && server.paths() == ["ro/", "ro/there.bin"], "they stay on this PC");

    server.read_only("ro", false);
    pc.poll();
    // (Sooner than any of the slow tries by itself.)
    pc.wait(25, "with the permission they are uploaded", || files.iter().all(|f| server.get(f.0).is_some_and(|d| d.len() == f.1)));
    pc.idle(20);
    pc.check(told().is_empty(), &format!("and nothing is told any more: {:?}", told()));
    pc.end();
}

/// The app password is given back at the sign-out, and only then.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_sign_out_gives_the_password_back_on_this_pc() {
    end_after(5);
    const PASSWORD: &str = "app-pw-7Qx2Lm";
    let server = Fake::start();
    server.put("w/there.txt", b"first");
    let mut pc = opened(&server, "w");
    let asked = || count(&server.requests(), APP_PASSWORD);

    // The app's own sign-out, with this test's account (see engine_sync_tests.rs).
    let me = Settings { user: "u".into(), user_id: format!("t{}", std::process::id()) };
    assert_eq!(app::sync_root_id(&me.user_id).unwrap().as_hstring(), pc.id.as_hstring());
    pc.quit_and_start();
    app::accept_sign_in(&pc.core, &me, "u", &me.user_id, PASSWORD).unwrap();
    pc.checked();
    pc.check(asked() == 0 && !server.is_revoked("u", "p"), "a restart and a new sign-in give nothing back");

    println!("== a sign-out, and the server takes long to answer");
    server.line("DELETE", "", Line::Late(Duration::from_secs(12)), 1);
    pc.conn = None;
    let began = Instant::now();
    app::sign_out();
    let took = began.elapsed();
    pc.check(took < Duration::from_secs(9), &format!("it does not wait for that: {took:?}"));
    pc.check(app::is_signed_out() && !Settings::load().signed_in() && config::password().is_none(), "this PC is signed out");
    pc.check(asked() == 1 && server.is_revoked("u", PASSWORD), "the server was asked once, and the password is not valid any more");

    println!("== one with no engine, as the uninstaller does it");
    for (status, what) in [(500, "the server fails"), (200, "the server answers")] {
        config::for_tests::use_server(&server.url);
        let other = format!("{PASSWORD}-{status}");
        config::set_password("u", &other).unwrap();
        me.save().unwrap();
        if status != 200 {
            server.fail_once("DELETE", "/ocs/v2.php/core/apppassword", status);
        }
        let (before, began) = (asked(), Instant::now());
        app::sign_out();
        pc.check(began.elapsed() < Duration::from_secs(9) && asked() == before + 1, &format!("{what}: it was asked once, in {:?}", began.elapsed()));
        pc.check(server.is_revoked("u", &other) == (status == 200), "the server has the last word");
        pc.check(app::is_signed_out() && !Settings::load().signed_in() && config::password().is_none(), "this PC is signed out");
    }
    println!("== with no connection");
    config::for_tests::use_server("http://127.0.0.1:9");
    config::set_password("u", PASSWORD).unwrap();
    me.save().unwrap();
    let began = Instant::now();
    app::sign_out();
    pc.check(began.elapsed() < Duration::from_secs(9) && !Settings::load().signed_in() && config::password().is_none(), &format!("this PC is signed out all the same: {:?}", began.elapsed()));
    thread::sleep(Duration::from_secs(1));
    let log = pc.log();
    pc.check(!log.contains(PASSWORD) && !log.contains(&crate::dav::basic("u", PASSWORD)[6..]), "the password is not in the log");
    pc.end();
}

/// The app is closed and the database is damaged. Then the app is started, with a new one.
fn new_database(pc: &mut Pc, meanwhile: impl FnOnce(&Pc)) {
    app_quit(pc);
    let db = config::data_dir().join("cloudsync.sqlite");
    for end in ["-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{end}", db.display()));
    }
    fs::write(&db, vec![0xA5u8; 40_000]).unwrap();
    meanwhile(pc);
    app_start(pc);
}

/// Everything this PC asked for since `mark`, without the looks.
fn sent(pc: &Pc, mark: (usize, usize)) -> Vec<String> {
    pc.since(mark).1.into_iter().filter(|r| !r.starts_with("PROPFIND ") && !r.starts_with("GET ")).collect()
}

/// Files were deleted online while the database was lost: what is on this disk goes up as new, what is not goes.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn kept_files_after_a_new_database_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    let here = ["w/here.txt", "w/open.txt", "w/renamed.txt", "gone/here.txt", "gone/deep/here.txt", "taken/here.txt"];
    let cloud = ["w/cloud.txt", "gone/cloud.txt", "gone/deep/cloud.txt", "only-cloud/a.txt", "only-cloud/deep/b.txt"];
    let part = "gone/part.bin";
    for f in here.iter().chain(&cloud).chain(&["w/same.txt", "w/there.txt"]) {
        server.put(f, format!("this is {f}\n").as_bytes());
    }
    server.put("gone/empty.txt", b"");
    server.put(part, &big_data(8 * 1024 * 1024));
    let mut pc = Pc::began(&server, &["w", "gone", "gone/deep", "only-cloud", "only-cloud/deep", "taken"]);
    for f in here.iter().chain(&["w/same.txt"]) {
        pc.reads(f, &format!("this is {f}\n"));
    }
    // (The connection breaks after 5 MB, and the server is away then.)
    server.line("GET", part, Line::Cut(5 * 1024 * 1024), 1);
    let away = server.clone();
    server.before_answer("GET", part, move || away.fail_times("GET", part, 503, 1000));
    pc.check(act(&["read", &pc.path(part)]).starts_with("error"), "of one file only a part is here");
    server.heal();
    pc.idle(20);
    let there = server.get("w/there.txt");
    let (mut held, mark) = (None, pc.mark());
    new_database(&mut pc, |pc| {
        for f in ["w/here.txt", "w/open.txt", "w/cloud.txt", "gone", "only-cloud", "taken/here.txt"] {
            server.remove(f);
        }
        server.rename("w/renamed.txt", "w/another name.txt");
        let path = pc.path("w/open.txt");
        held = Some(thread::spawn(move || act(&["hold", &path, "12000"])));
        thread::sleep(Duration::from_secs(1));
    });
    pc.wait(10, "another program still has a file open", || pc.log().contains("adopting what is here"));
    pc.check(held.take().unwrap().join().unwrap().starts_with("ok"), "and closes it later");
    // Another device takes one of the names before this PC sends its file... or after: nothing of it may be lost.
    server.put("taken/here.txt", b"another device's");
    pc.settle(5);
    pc.show_both();
    let sent = sent(&pc, mark);
    println!("  sent: {sent:?}");
    pc.check(!sent.iter().any(|r| r.starts_with("DELETE ") || r.starts_with("MOVE ")), "nothing is deleted or moved on the server");
    for f in here.iter().filter(|f| **f != "taken/here.txt") {
        pc.check(text(&server, f).as_deref() == Some(&format!("this is {f}\n")), &format!("{f} is on the server again"));
        pc.reads(f, &format!("this is {f}\n"));
    }
    for f in cloud.iter().chain(&[part]) {
        pc.check(!server.has(f) && !pc.here(f), &format!("{f} was only in the cloud, or not all of it was here: it is gone on both sides"));
    }
    pc.check(!pc.here("only-cloud") && !server.has("only-cloud"), "and so is the folder that had nothing else");
    let texts = super::review::texts(&server, "taken/");
    pc.check(texts.contains(&"another device's".to_string()), &format!("what another device made is not overwritten: {texts:?}"));
    pc.check(text(&server, "w/another name.txt").as_deref() == Some("this is w/renamed.txt\n"), "the file with a new name online is there");
    pc.check(server.get("w/there.txt") == there && pc.shows("w/there.txt").contains("this is w/there.txt"), "and what nobody touched");
    let mut empty: Vec<String> = server.paths().into_iter().filter(|p| server.get(p).is_some_and(|d| d.is_empty())).collect();
    empty.retain(|p| p != "gone/empty.txt");
    pc.check(empty.is_empty(), &format!("no file went up empty: {empty:?}"));
    for d in ["", "w", "gone", "gone/deep", "taken"] {
        for e in fs::read_dir(pc.local(d)).into_iter().flatten().flatten() {
            let rel = join(d, &e.file_name().to_string_lossy());
            pc.check(server.has(&rel), &format!("{rel}, which is here, is on the server"));
        }
    }
    pc.wait(10, "nothing waits", || pc.waiting() == 0);
    // They are files like any other from now on.
    pc.does(&["delete", &pc.path("gone/here.txt")]);
    pc.wait(40, "a delete here reaches the server", || !server.has("gone/here.txt"));
    server.remove("w/here.txt");
    pc.sync_until(40, "a delete online arrives here", || !pc.here("w/here.txt"));
    pc.end();
}

/// While the app is closed a folder gets another name, and files in it are deleted: for good, or to the Recycle Bin.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn deleted_in_a_renamed_folder_while_closed_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    let all = ["S/stays.txt", "S/for-good.txt", "S/cloud.txt", "S/bin.txt", "S/bin-newer.txt", "S/sub/in.txt", "S/sub/out.txt", "S/bin-dir/x.txt"];
    for f in all {
        server.put(f, format!("this is {f}\n").as_bytes());
    }
    let mut pc = Pc::began(&server, &["S", "S/sub", "S/bin-dir"]);
    for f in all.iter().filter(|f| !f.contains("cloud") && !f.contains("sub")) {
        pc.reads(f, &format!("this is {f}\n"));
    }
    // (One start, so that the store has the NTFS ids: as on a PC that was started yesterday.)
    pc.quit_and_start();
    pc.idle(20);
    app_quit(&mut pc);
    let mark = pc.mark();
    pc.does(&["rename", &pc.path("S"), &pc.path("T")]);
    pc.does(&["delete", &pc.path("T/for-good.txt")]);
    pc.does(&["recycle", &pc.path("T/cloud.txt")]); // (Windows can't keep it: it has no content here)
    pc.does(&["recycle", &pc.path("T/bin.txt")]);
    pc.does(&["recycle", &pc.path("T/bin-newer.txt")]);
    pc.does(&["recycle", &pc.path("T/bin-dir")]);
    pc.does(&["rename", &pc.path("T/sub/out.txt"), &pc.path("T/out.txt")]);
    pc.does(&["delete", &pc.path("T/sub")]);
    server.put("S/bin-newer.txt", b"newer, from another device");
    app_start(&mut pc);
    pc.settle(5);
    pc.show_both();
    act(&["list", &pc.path("T/sub")]);
    for (f, was) in [("stays", "S/stays"), ("for-good", "S/for-good"), ("cloud", "S/cloud"), ("out", "S/sub/out"), ("sub/in", "S/sub/in")] {
        let (f, want) = (format!("T/{f}.txt"), format!("this is {was}.txt\n"));
        pc.check(text(&server, &f).as_deref() == Some(&want), &format!("{f} is on the server: {:?}", text(&server, &f)));
        pc.reads(&f, &want);
    }
    for f in ["T/bin.txt", "T/bin-dir"] {
        pc.check(!server.has(f) && !pc.here(f), &format!("{f} went to the Recycle Bin: it is deleted on the server, and does not come back"));
    }
    pc.check(text(&server, "T/bin-newer.txt").as_deref() == Some("newer, from another device"), "a version that this PC never had is not deleted");
    pc.reads("T/bin-newer.txt", "newer, from another device");
    let deletes: Vec<String> = sent(&pc, mark).into_iter().filter(|r| r.starts_with("DELETE ")).collect();
    pc.check(deletes.iter().all(|r| r.contains("bin")), &format!("no other delete was sent: {deletes:?}"));
    pc.check(!server.has("S") && !pc.here("S") && pc.waiting() == 0, "the old name is gone, and nothing waits");
    pc.end();
}

/// A conflict copy arrives and what comes after it fails. Until this PC goes on, something else happened to the copy, to the
/// file or to the server's version: then the copy is not this PC's to write to.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn a_conflict_copy_that_is_not_ours_any_more_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    let cases = ["edited", "edited-restart", "other-file", "renamed", "newer-there"];
    for name in cases {
        server.put(&format!("w/{name}.txt"), b"first");
    }
    let mut pc = opened(&server, "w");
    for name in cases {
        pc.reads(&format!("w/{name}.txt"), "first");
    }
    for name in cases {
        println!("== {name}");
        let rel: &'static str = format!("w/{name}.txt").leak();
        // (Only the first copy breaks it: a second one in another minute has another of these names, and can come after `heal`.)
        let first = Arc::new(AtomicBool::new(true));
        for c in copy_names(rel) {
            let (s, first) = (server.clone(), first.clone());
            server.before_answer("PUT", &c, move || if first.swap(false, Ordering::SeqCst) { s.fail_times("PROPFIND", rel, 500, 1000) });
        }
        server.put(rel, b"theirs");
        pc.does(&["write", &pc.path(rel), "mine, first"]);
        let stem = format!("w/{name} (");
        pc.wait(30, "the copy arrives", || !copies(&server, &stem).is_empty());
        pc.idle(3);
        let mut want = vec!["mine, second and longer", "theirs"];
        match name {
            "other-file" => {
                // The first one is deleted, and another file has its name from now on.
                pc.does(&["recycle", &pc.path(rel)]);
                pc.does(&["write", &pc.path(rel), "mine, second and longer"]);
                want.push("mine, first");
            }
            "renamed" => {
                // The first one lives on beside the new one, and the server's goes with it.
                pc.does(&["rename", &pc.path(rel), &pc.path("w/renamed (aside).txt")]);
                pc.does(&["write", &pc.path(rel), "mine, second and longer"]);
                want.push("mine, first");
            }
            "newer-there" => {
                server.put(rel, b"theirs, once more");
                pc.does(&["write", &pc.path(rel), "mine, second and longer"]);
                want = vec!["mine, second and longer", "theirs, once more", "mine, first"];
            }
            _ => {
                server.put(&copies(&server, &stem)[0], b"the copy, edited by another device");
                pc.does(&["write", &pc.path(rel), "mine, second and longer"]);
                want.push("the copy, edited by another device");
            }
        }
        thread::sleep(Duration::from_secs(1));
        if name == "edited-restart" {
            app_quit(&mut pc);
        }
        server.heal();
        if name == "edited-restart" {
            app_start(&mut pc);
        }
        pc.core.enqueue(Work::Retry(pc.local(rel)));
        pc.settle(3);
        let mut all = super::review::texts(&server, rel);
        all.extend(super::review::texts(&server, &stem));
        for t in want {
            pc.check(all.iter().any(|a| a == t), &format!("the server has {t:?}: {all:?}"));
        }
        // (The renamed one has a copy of its own beside the one under its old name.)
        pc.check(copies(&server, &stem).len() == 2, &format!("one copy each: {:?}", copies(&server, &stem)));
        pc.check(pc.waiting() == 0, "nothing waits");
    }
    pc.end();
}

/// A folder that was never opened here is deleted. Between the two looks through it the app ends, or not, and another device
/// makes a new file in it or changes one.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn changed_between_the_looks_through_a_folder_on_this_pc() {
    end_after(10);
    for (i, (restart, new)) in [(false, true), (true, true), (false, false), (true, false)].into_iter().enumerate() {
        println!("== app ends: {restart}, a new file: {new}");
        // (Each time another name: Windows still asks for the last one's items after its delete, and then this one would
        // count as opened.)
        let big: &'static str = format!("big{i}").leak();
        let z: &'static str = format!("{big}/z").leak();
        let server = Fake::start();
        server.put(&format!("{z}/f.txt"), b"first");
        server.put(&format!("{z}/g.txt"), b"first");
        server.put("w/x.txt", b"x");
        let mut pc = opened(&server, "w");
        let s = server.clone();
        server.before_answer("PROPFIND", z, move || s.fail_times("PROPFIND", big, 500, 1000));
        pc.does(&["recycle", &pc.path(big)]);
        pc.wait(30, "what is in it is written down", || pc.log().contains("recording its"));
        thread::sleep(Duration::from_secs(1));
        pc.check(server.has(&format!("{z}/f.txt")), "it is not deleted yet");
        if restart {
            app_quit(&mut pc);
        }
        let changed = &format!("{z}/{}.txt", if new { "new" } else { "f" });
        server.put(changed, b"another device's");
        server.heal();
        if restart {
            app_start(&mut pc);
        }
        pc.wait(60, "the window says that the folder stays", || told().iter().any(|t| t.0 == format!("{big} was not deleted online")));
        pc.settle(2);
        pc.check(text(&server, changed).as_deref() == Some("another device's"), "the server keeps the other device's file");
        pc.check(!server.requests().iter().any(|r| r.starts_with(&format!("DELETE {big}"))), "no delete was sent");
        act(&["list", &pc.path(big)]);
        act(&["list", &pc.path(z)]);
        pc.reads(changed, "another device's");
        pc.check(pc.waiting() == 0, "nothing waits");
        pc.end();
    }
}
