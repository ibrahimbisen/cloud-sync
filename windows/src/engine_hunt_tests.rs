//! File safety, a second look: what is rearranged while the app is closed, the ways programs save, changes made in quick
//! succession, an item that becomes a folder. On a real Windows with the stand-in server (see engine_tests.rs).

use super::{review::text, window::ok, *};
use crate::ui_api::Command as Cmd;

/// Folders and files are rearranged while Cloud Sync is not running. Files named "c…" are only in the cloud: when their
/// server copy goes, their content is nowhere.
fn rearranged(groups: &[&str]) {
    let on = |g: &str| groups.contains(&g);
    end_after(12);
    let server = Fake::start();
    let put = |rel: &str| if on(rel.split('/').next().unwrap()) { server.put(rel, format!("this is {rel}\n").as_bytes()) };
    for d in ["mv", "mvd", "two", "two/deep"] {
        for f in ["c1", "h1"] {
            put(&format!("{d}/{f}.txt"));
        }
    }
    for f in ["ca", "cbb", "ha", "hbb"] {
        put(&format!("swap/{f}.txt"));
        put(&format!("chain/{f}.txt"));
    }
    for f in ["ca", "ha", "hbin", "stay"] {
        put(&format!("nest/{f}.txt"));
    }
    for f in ["old", "hnew"] {
        put(&format!("rep/{f}.txt"));
        put(&format!("over/{f}.txt"));
    }
    for f in ["c1", "h1"] {
        put(&format!("fresh/{f}.txt"));
    }
    put("inv/in/c1.txt");
    put("inv/c2.txt");
    let dirs = ["mv", "mvd", "two", "two/deep", "swap", "chain", "nest", "rep", "over", "fresh", "inv", "inv/in"];
    let dirs: Vec<&str> = dirs.into_iter().filter(|d| on(d.split('/').next().unwrap())).collect();
    let mut pc = Pc::began(&server, &dirs);
    for p in server.paths().iter().filter(|p| !p.ends_with('/')) {
        let name = p.rsplit('/').next().unwrap();
        if !name.starts_with('c') {
            pc.reads(p, &format!("this is {p}\n"));
        }
    }
    pc.idle(20);
    // (One start, so that the store has the NTFS ids: as on a PC that was started yesterday.)
    pc.quit_and_start();
    pc.idle(20);
    super::review::app_quit(&mut pc);

    let p = |rel: &str| pc.path(rel);
    println!("== the files of a folder go to a new folder, and the empty one to the Recycle Bin (or is deleted for good)");
    if on("mv") {
        for d in ["mv", "mvd"] {
            pc.does(&["mkdir", &p(&format!("{d}-new"))]);
            for f in ["c1", "h1"] {
                pc.does(&["rename", &p(&format!("{d}/{f}.txt")), &p(&format!("{d}-new/{f}.txt"))]);
            }
        }
        pc.does(&["recycle", &p("mv")]);
        pc.does(&["delete", &p("mvd")]);
        println!("== the same two folders deep");
        pc.does(&["mkdir", &p("two-new")]);
        for f in ["c1", "h1"] {
            pc.does(&["rename", &p(&format!("two/deep/{f}.txt")), &p(&format!("two-new/{f}.txt"))]);
        }
        pc.does(&["recycle", &p("two")]);
    }
    if on("swap") {
        println!("== two files change names, and a chain of names");
        for f in ["c", "h"] {
            pc.does(&["renames", &p(&format!("swap/{f}a.txt")), &p("swap/x"), &p(&format!("swap/{f}bb.txt")), &p(&format!("swap/{f}a.txt")), &p("swap/x"), &p(&format!("swap/{f}bb.txt"))]);
            pc.does(&["renames", &p(&format!("chain/{f}bb.txt")), &p(&format!("chain/{f}ccc.txt")), &p(&format!("chain/{f}a.txt")), &p(&format!("chain/{f}bb.txt"))]);
        }
    }
    if on("nest") {
        println!("== a folder and files in it get new names");
        pc.does(&["renames", &p("nest"), &p("nest2"), &p("nest2/ca.txt"), &p("nest2/cz.txt"), &p("nest2/ha.txt"), &p("nest2/hz.txt")]);
        pc.does(&["recycle", &p("nest2/hbin.txt")]);
        println!("== a file goes to the Recycle Bin and another one gets its name; one is moved over another");
        pc.does(&["recycle", &p("rep/old.txt")]);
        pc.does(&["rename", &p("rep/hnew.txt"), &p("rep/old.txt")]);
        pc.does(&["rename", &p("over/hnew.txt"), &p("over/old.txt")]);
    }
    if on("fresh") {
        println!("== a folder gets another name, and a new one is made with the old name");
        pc.does(&["rename", &p("fresh"), &p("fresh-old")]);
        pc.does(&["mkdir", &p("fresh")]);
        pc.does(&["write", &p("fresh/made.txt"), "made while closed"]);
        println!("== a folder goes into the one that was in it");
        pc.does(&["renames", &p("inv/in"), &p("in"), &p("inv"), &p("in/inv")]);
    }

    super::review::app_start(&mut pc);
    pc.settle(4);
    for round in ["after the start", "after one more start"] {
        println!("== {round}");
        pc.show_both();
        println!("  requests that change something: {:?}", server.requests().into_iter().filter(|r| !r.starts_with("PROPFIND") && !r.starts_with("GET")).collect::<Vec<_>>());
        let both = |rel: &str, was: &str| {
            let t = format!("this is {was}\n");
            pc.check(text(&server, rel).as_deref() == Some(&t), &format!("{round}: the server has {rel} with the text of {was}: {:?}", text(&server, rel)));
            let got = pc.shows(rel);
            pc.check(got.contains(t.trim()), &format!("{round}: here {rel} opens with it: {got}"));
        };
        if on("mv") {
            for d in ["mv", "mvd"] {
                both(&format!("{d}-new/c1.txt"), &format!("{d}/c1.txt"));
                both(&format!("{d}-new/h1.txt"), &format!("{d}/h1.txt"));
            }
            both("two-new/c1.txt", "two/deep/c1.txt");
            both("two-new/h1.txt", "two/deep/h1.txt");
            pc.check(!server.has("two/deep/c1.txt") && !server.has("mv/c1.txt") && !server.has("mvd/c1.txt"), &format!("{round}: nothing of them is left at the old place"));
            pc.check(!server.has("mv") && !server.has("two"), &format!("{round}: and the folders in the Recycle Bin are gone"));
        }
        if on("swap") {
            for f in ["c", "h"] {
                both(&format!("swap/{f}a.txt"), &format!("swap/{f}bb.txt"));
                both(&format!("swap/{f}bb.txt"), &format!("swap/{f}a.txt"));
                both(&format!("chain/{f}ccc.txt"), &format!("chain/{f}bb.txt"));
                both(&format!("chain/{f}bb.txt"), &format!("chain/{f}a.txt"));
                pc.check(!server.has(&format!("chain/{f}a.txt")), &format!("{round}: the first name of the chain is free"));
            }
        }
        if on("nest") {
            both("nest2/cz.txt", "nest/ca.txt");
            both("nest2/hz.txt", "nest/ha.txt");
            both("nest2/stay.txt", "nest/stay.txt");
            pc.check(!server.has("nest") && !server.has("nest2/ha.txt") && !server.has("nest2/ca.txt") && !server.has("nest2/hbin.txt"), &format!("{round}: the old names in the folder are gone, and what was recycled in it"));
            both("rep/old.txt", "rep/hnew.txt");
            pc.check(!server.has("rep/hnew.txt"), &format!("{round}: and it has no second name"));
            let over = super::review::texts(&server, "over/");
            pc.check(over.contains(&"this is over/hnew.txt\n".to_string()), &format!("{round}: what was moved over another file is there: {over:?}"));
        }
        if on("fresh") {
            both("fresh-old/c1.txt", "fresh/c1.txt");
            both("fresh-old/h1.txt", "fresh/h1.txt");
            pc.check(text(&server, "fresh/made.txt").as_deref() == Some("made while closed") && !server.has("fresh/c1.txt") && !pc.here("fresh/c1.txt"), &format!("{round}: the new folder has only what was made in it"));
            both("in/c1.txt", "inv/in/c1.txt");
            both("in/inv/c2.txt", "inv/c2.txt");
        }
        pc.check(!server.paths().iter().any(|p| p.contains("conflict") || p.contains("renaming")), &format!("{round}: no conflict copy, and no name in between: {:?}", server.paths()));
        pc.check(server.requests().iter().all(|r| !r.starts_with("PUT ") || r == "PUT fresh/made.txt"), &format!("{round}: nothing was uploaded for a new name"));
        for rel in server.paths().iter().filter(|p| !p.ends_with('/')) {
            pc.check(pc.here(rel), &format!("{round}: {rel} of the server is here"));
        }
        pc.wait(10, &format!("{round}: nothing waits any more"), || pc.waiting() == 0);
        if round == "after the start" {
            pc.quit_and_start();
            pc.settle(2);
        }
    }
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn moved_out_of_a_deleted_folder_while_closed_on_this_pc() {
    rearranged(&["mv", "mvd", "two"]);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_changed_round_while_closed_on_this_pc() {
    rearranged(&["swap", "chain"]);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn names_taken_over_while_closed_on_this_pc() {
    rearranged(&["nest", "rep", "over"]);
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn folders_changed_round_while_closed_on_this_pc() {
    rearranged(&["fresh", "inv"]);
}

/// How programs save.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn saves_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    for f in ["word", "replace", "word-pause", "replace-pause", "vim", "plain-del", "plain-ren"] {
        server.put(&format!("s/{f}.txt"), format!("{f}, first\n").as_bytes());
    }
    let pc = Pc::began(&server, &["s"]);
    for p in server.paths().iter().filter(|p| !p.ends_with('/')) {
        act(&["read", &pc.path(p)]);
    }
    pc.idle(20);
    let id = |f: &str| server.dav().stat(&format!("s/{f}.txt")).map(|e| e.id).unwrap_or_default();
    let p = |f: &str| pc.path(&format!("s/{f}"));
    let is = |f: &str, t: &str| text(&server, &format!("s/{f}")).as_deref() == Some(t);
    let ids: HashMap<&str, String> = ["word", "replace", "word-pause", "replace-pause"].into_iter().map(|f| (f, id(f))).collect();
    let saves = [("word", "word-save"), ("replace", "replace-file")];
    for round in 1..=2 {
        println!("== programs save, round {round}");
        for (f, how) in saves {
            let r = act(&[how, &p(&format!("{f}.txt")), &format!("{f}, save {round}")]);
            pc.check(r == "ok saved" || r == "ok replaced", &format!("{how} works, with nothing left over: {r}"));
            pc.wait(30, &format!("{f}: the new text is on the server"), || is(&format!("{f}.txt"), &format!("{f}, save {round}")));
        }
    }
    ok(Cmd::Pause { minutes: None });
    for (f, how) in saves {
        for round in 1..=2 {
            let r = act(&[how, &p(&format!("{f}-pause.txt")), &format!("{f}, save {round}")]);
            pc.check(r == "ok saved" || r == "ok replaced", &format!("{how} works in a pause, with nothing left over: {r}"));
        }
    }
    println!("== in the pause: the old version gets a name that is synced, and is deleted");
    let vim = id("vim");
    pc.does(&["rename", &p("vim.txt"), &p("vim.txt~")]);
    pc.does(&["write", &p("vim.txt"), "saved by vim"]);
    pc.does(&["delete", &p("vim.txt~")]);
    println!("== in the pause: a file that was saved anew is deleted, or gets another name");
    pc.does(&["replace", &p("plain-del.txt"), "new text"]);
    pc.does(&["replace", &p("plain-ren.txt"), "new text"]);
    thread::sleep(Duration::from_secs(1));
    pc.does(&["delete", &p("plain-del.txt")]);
    pc.does(&["rename", &p("plain-ren.txt"), &p("plain-ren2.txt")]);
    ok(Cmd::Resume);
    pc.settle(3);
    pc.check(!server.has("s/plain-del.txt") && !pc.here("s/plain-del.txt") || server.has("s/plain-del.txt") && pc.here("s/plain-del.txt"), &format!("both sides agree on the deleted file: server {}, here {}", server.has("s/plain-del.txt"), pc.here("s/plain-del.txt")));
    pc.check(is("plain-ren2.txt", "new text") && server.has("s/plain-ren.txt") == pc.here("s/plain-ren.txt"), &format!("and on the renamed one: server {}, here {}", server.has("s/plain-ren.txt"), pc.here("s/plain-ren.txt")));
    for (f, _) in saves {
        pc.check(is(&format!("{f}-pause.txt"), &format!("{f}, save 2")), &format!("{f}: the last save of the pause is on the server"));
    }
    for (f, was) in &ids {
        pc.check(id(f) == *was, &format!("{f}: it still is the same file on the server, with its shares and old versions: {was}, now {}", id(f)));
    }
    pc.check(is("vim.txt", "saved by vim") && id("vim") == vim && !server.has("s/vim.txt~"), &format!("the same for the one with a synced helper: {vim}, now {}", id("vim")));
    let junk = || server.paths().into_iter().filter(|p| p.to_lowercase().contains(".tmp")).collect::<Vec<_>>();
    pc.check(junk().is_empty(), &format!("no helper file is on the server: {:?}", junk()));

    pc.show_both();
    pc.wait(10, "nothing waits any more", || pc.waiting() == 0);
    pc.end();
}

/// Renames and deletes of the same file, one right after the other, or while the server can't be reached.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn quick_renames_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    for f in ["quick", "far", "far-gone"] {
        server.put(&format!("s/{f}.txt"), format!("{f}, first\n").as_bytes());
    }
    let pc = Pc::began(&server, &["s"]);
    let p = |f: &str| pc.path(&format!("s/{f}"));
    let is = |f: &str, t: &str| text(&server, &format!("s/{f}")).as_deref() == Some(t);
    println!("== one rename right after the other");
    let r = act(&["renames", &p("quick.txt"), &p("quick2.txt"), &p("quick2.txt"), &p("quick3.txt")]);
    pc.check(r == "ok ok,ok", &format!("both work: {r}"));
    pc.wait(20, "the server has the last name", || is("quick3.txt", "quick, first\n") && !server.has("s/quick.txt"));
    println!("== the server can't be reached for a while");
    server.fail_times("MOVE", "s/far.txt", 503, 1000);
    server.fail_times("MOVE", "s/far-gone.txt", 503, 1000);
    server.fail_times("PROPFIND", "s/far.txt", 503, 1000);
    server.fail_times("PROPFIND", "s/far-gone.txt", 503, 1000);
    pc.does(&["rename", &p("far.txt"), &p("far2.txt")]);
    pc.does(&["rename", &p("far-gone.txt"), &p("far-gone2.txt")]);
    thread::sleep(Duration::from_secs(3));
    pc.does(&["rename", &p("far2.txt"), &p("far3.txt")]);
    pc.does(&["delete", &p("far-gone2.txt")]);
    server.heal();
    pc.settle(3);
    pc.check(is("far3.txt", "far, first\n") && !server.has("s/far.txt") && !server.has("s/far2.txt"), "then the file has its last name");
    pc.check(!server.has("s/far-gone.txt") && !server.has("s/far-gone2.txt"), "and the deleted one is gone");
    for rel in server.paths().iter().filter(|p| !p.ends_with('/')) {
        pc.check(pc.here(rel), &format!("{rel} of the server is here"));
    }
    pc.show_both();
    pc.wait(10, "nothing waits any more", || pc.waiting() == 0);
    pc.end();
}

/// Rarer things that got stuck.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn files_that_become_folders_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    server.put("k/file-to-folder", b"a file\n");
    server.put("k/open-to-folder", b"a file that is here\n");
    server.put("k/folder-to-file/x.txt", b"x\n");
    server.put("k/closed-to-file/x.txt", b"x\n");
    let pc = Pc::began(&server, &["k", "k/folder-to-file"]);
    pc.reads("k/open-to-folder", "a file that is here\n");
    pc.idle(20);
    let mark = pc.mark();

    println!("== another device makes a folder of a file, and a file of a folder");
    for f in ["file-to-folder", "open-to-folder", "folder-to-file", "closed-to-file"] {
        server.remove(&format!("k/{f}"));
    }
    server.put("k/file-to-folder/in.txt", b"in it\n");
    server.put("k/open-to-folder/in.txt", b"in it\n");
    server.put("k/folder-to-file", b"now a file\n");
    server.put("k/closed-to-file", b"now a file\n");
    pc.settle(3);
    for f in ["file-to-folder", "open-to-folder"] {
        act(&["list", &pc.path(&format!("k/{f}"))]);
        pc.reads(&format!("k/{f}/in.txt"), "in it\n");
    }
    pc.reads("k/folder-to-file", "now a file\n");
    pc.reads("k/closed-to-file", "now a file\n");
    // The old item goes, as what is deleted online does. It must not stay beside the new one under a name of its own, and
    // be sent as something made here: that also shows every new item, and gives back to the server what was deleted there.
    let names = act(&["list", &pc.path("k")]);
    pc.check(names == "ok closed-to-file|file-to-folder|folder-to-file|open-to-folder", &format!("nothing else is here: {names}"));
    pc.check(server.paths().iter().filter(|p| p.starts_with("k/") && p.matches('/').count() == 1 + p.ends_with('/') as usize).count() == 4, &format!("nor on the server: {:?}", server.paths()));
    let sent: Vec<String> = pc.since(mark).1.into_iter().filter(|r| !r.starts_with("PROPFIND ") && !r.starts_with("GET ")).collect();
    pc.check(sent.is_empty(), &format!("this PC has nothing to send: {sent:?}"));
    let told: Vec<String> = crate::ui_api::state().problems.into_iter().map(|p| p.title).collect();
    pc.check(told.is_empty(), &format!("and nothing to tell: {told:?}"));

    pc.show_both();
    pc.wait(10, "nothing waits any more", || pc.waiting() == 0);
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn stuck_renames_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    server.put("from/a.txt", b"mine\n");
    server.put("to/there.txt", b"there\n");
    let pc = Pc::began(&server, &["from", "to"]);
    println!("== a folder gets its name at the moment it is made on the server");
    let (from, to) = (pc.path("New folder"), pc.path("Project"));
    server.before_answer("MKCOL", "New folder", move || {
        act(&["rename", &from, &to]);
    });
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.settle(3);
    pc.check(server.has("Project") && pc.here("Project"), "it has its name on both sides");
    pc.check(!server.has("New folder") && !pc.here("New folder"), "and no second folder is left on the server");

    println!("== a file goes to a folder where another device has that name, and its old folder is deleted");
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("from/a.txt"), &pc.path("to/a.txt")]);
    pc.does(&["delete", &pc.path("from")]);
    server.put("to/a.txt", b"another device's\n");
    ok(Cmd::Resume);
    pc.settle(4);
    pc.show_both();
    let all = super::review::texts(&server, "");
    pc.check(["mine\n", "another device's\n"].iter().all(|t| all.iter().any(|a| a == t)), &format!("both files are on the server: {all:?}"));
    for rel in server.paths().iter().filter(|p| !p.ends_with('/')) {
        pc.check(pc.here(rel) && act(&["read", &pc.path(rel)]).starts_with("ok"), &format!("{rel} of the server is here and opens"));
    }
    pc.wait(10, "nothing waits any more", || pc.waiting() == 0);
    pc.end();
}

/// Deletes that the server refuses while their folder has a new name, folders that change places online, a folder that a
/// program still has open when it is deleted.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn deletes_of_the_right_item_on_this_pc() {
    end_after(10);
    let server = Fake::start();
    for f in ["d/x", "d/y", "one/in-one", "two/in-two", "wipe/a", "wipe/b", "held/in"] {
        server.put(&format!("{f}.txt"), format!("{f}\n").as_bytes());
    }
    let pc = Pc::began(&server, &["d", "one", "two", "wipe", "held"]);
    pc.idle(20);
    println!("== a folder is deleted for good, and another device has changed a file in it");
    server.put("wipe/a.txt", b"changed by another device\n");
    pc.does(&["delete", &pc.path("wipe")]);
    pc.settle(3);
    pc.check(text(&server, "wipe/a.txt").as_deref() == Some("changed by another device\n"), "the server keeps the version that this PC never had");
    act(&["list", &pc.path("wipe")]);
    pc.check(pc.shows("wipe/a.txt").contains("changed by another device"), "and it comes back here");
    pc.check(!server.has("wipe/b.txt") && !pc.here("wipe/b.txt"), "the other file in it is deleted");
    println!("== a deleted file that another device changed, in a folder with a new name");
    ok(Cmd::Pause { minutes: None });
    pc.does(&["delete", &pc.path("d/x.txt")]);
    pc.does(&["rename", &pc.path("d"), &pc.path("d2")]);
    server.put("d/x.txt", b"changed by another device\n");
    ok(Cmd::Resume);
    pc.settle(3);
    pc.check(text(&server, "d2/x.txt").as_deref() == Some("changed by another device\n"), "the server keeps it, in the renamed folder");
    pc.check(pc.here("d2/x.txt"), "and it comes back in it");
    println!("== a folder is deleted while a program has it open");
    {
        let open = open_placeholder(&pc.local("held")).unwrap();
        let r = act(&["delete", &pc.path("held")]);
        thread::sleep(Duration::from_secs(3));
        println!("  PROBE {r}; here {}, server {}", pc.here("held"), server.has("held"));
        drop(open);
    }
    pc.settle(2);
    pc.check(!pc.here("held") && !server.has("held"), &format!("it is gone on both sides: here {}, server {}", pc.here("held"), server.has("held")));
    println!("== another device lets two folders change names, and this PC deletes one");
    server.rename("one", "tmp");
    server.rename("two", "one");
    server.rename("tmp", "two");
    pc.settle(3);
    pc.show_both();
    pc.does(&["delete", &pc.path("one")]);
    pc.settle(3);
    pc.check(server.has("two/in-one.txt") && pc.here("two/in-one.txt"), "the other folder is not touched");
    pc.check(server.has("one") == pc.here("one"), &format!("both sides agree on the deleted one: here {}, server {}", pc.here("one"), server.has("one")));
    pc.show_both();
    pc.wait(10, "nothing waits any more", || pc.waiting() == 0);
    pc.end();
}
