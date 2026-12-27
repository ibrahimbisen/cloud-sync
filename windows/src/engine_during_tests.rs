//! What is done at the wrong moment, on a real Windows with the stand-in server (see engine_tests.rs): while Cloud Sync starts,
//! while a file is being sent, while the server gives no details of an item, and while the watcher of the folder is lost.

use super::{
    review::{app_quit, app_start, text},
    safety::at_the_moment,
    *,
};
use crate::{fake::Line, ui_api::state};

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

fn files_of(server: &Fake) -> Vec<String> {
    server.paths().into_iter().filter(|p| !p.ends_with('/')).collect()
}

/// These files and no others, with these texts, on the server and here.
fn ends_with(server: &Fake, pc: &Pc, want: &[(&str, &str)]) {
    let mut names: Vec<&str> = want.iter().map(|w| w.0).collect();
    names.sort();
    let done = || files_of(server) == names && pc.waiting() == 0 && want.iter().all(|w| text(server, w.0).as_deref() == Some(w.1));
    for _ in 0..15 {
        pc.settle(1);
        if done() {
            break;
        }
    }
    pc.settle(1);
    pc.show_both();
    pc.check(files_of(server) == names, &format!("the server has {names:?}: {:?}", files_of(server)));
    pc.check(pc.waiting() == 0, "nothing waits");
    for (rel, t) in want {
        pc.check(text(server, rel).as_deref() == Some(*t), &format!("on the server {rel} is {:?}", &t[..t.len().min(30)]));
        let got = pc.shows(rel);
        pc.check(got.contains(t[..t.len().min(100)].trim()), &format!("here {rel} opens with it: {}", &got[..got.len().min(90)]));
    }
}

// MARK: - The start

/// What is done in the last moment before Windows is connected, with files that are only in the cloud: another name, and a new
/// file or folder of the old name.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn during_the_moment_before_the_connection_on_this_pc() {
    let (server, mut pc) = begin(&["k/a.txt", "k/b.txt", "k/gone.txt", "dir/in.txt"], &["k", "dir"]);
    pc.reads("k/b.txt", "this is k/b.txt\n");
    pc.reads("k/gone.txt", "this is k/gone.txt\n");
    pc.quit_and_start(); // (the NTFS ids are known after this)
    pc.idle(20);
    app_quit(&mut pc);
    let (p, root) = (|r: &str| pc.path(r), pc.root.clone());
    let acts: Vec<Vec<String>> = vec![
        vec!["rename".into(), p("k/a.txt"), p("k/a-old.txt")],
        vec!["write".into(), p("k/a.txt"), "a new a".into()],
        vec!["rename".into(), p("k/b.txt"), p("k/b-old.txt")],
        vec!["rename".into(), p("dir"), p("dir-old")],
        vec!["mkdir".into(), p("dir")],
        vec!["write".into(), p("dir/in.txt"), "a new in".into()],
        vec!["recycle".into(), p("k/gone.txt")],
    ];
    pc.core = Core::new(pc.root.clone(), pc.server.dav(), Store::open().unwrap());
    prefs::get().apply(&pc.core.dav.control);
    start_worker(pc.core.clone());
    let traced = Traced { inner: Filter::new(pc.core.clone()), trace: pc.trace.clone(), root: pc.root.clone() };
    let conn = connect(&pc.core, || {
        for a in &acts {
            assert!(act(&a.iter().map(String::as_str).collect::<Vec<_>>()).starts_with("ok "));
        }
        Session::new().connect(&root, traced)
    });
    let conn = conn.unwrap();
    conn.filter().inner.state_changed(StateWatchEvent::Changed(vec![pc.root.clone()]));
    pc.conn = Some(conn);
    pc.show_in_app();
    let was = |f: &str| format!("this is {f}\n");
    ends_with(&server, &pc, &[("k/a.txt", "a new a"), ("k/a-old.txt", &was("k/a.txt")), ("k/b-old.txt", &was("k/b.txt")), ("dir/in.txt", "a new in"), ("dir-old/in.txt", &was("dir/in.txt"))]);
    pc.end();
}

/// The same while the folder is looked through: Windows is connected by then, and what is done waits for the end of the look.
/// `point`: before the look, or right after it.
fn in_the_look(point: &'static str) {
    let (server, mut pc) = begin(&["k/a.txt", "k/b.txt", "k/gone.txt", "k/bin.txt", "dir/in.txt", "never/x.txt"], &["k", "dir"]);
    pc.reads("k/b.txt", "this is k/b.txt\n");
    pc.reads("k/gone.txt", "this is k/gone.txt\n");
    pc.reads("k/bin.txt", "this is k/bin.txt\n");
    pc.quit_and_start();
    pc.idle(20);
    app_quit(&mut pc);
    let p = |r: &str| pc.path(r);
    let groups: Vec<Vec<Vec<String>>> = vec![
        vec![vec!["rename".into(), p("k/a.txt"), p("k/a-old.txt")], vec!["write".into(), p("k/a.txt"), "a new a".into()]],
        vec![vec!["rename".into(), p("k/b.txt"), p("k/b-old.txt")]],
        vec![vec!["delete".into(), p("k/gone.txt")]],
        vec![vec!["recycle".into(), p("k/bin.txt")]],
        vec![vec!["rename".into(), p("dir"), p("dir-old")], vec!["mkdir".into(), p("dir")], vec!["write".into(), p("dir/in.txt"), "a new in".into()]],
        vec![vec!["list".into(), p("never")]],
        vec![vec!["write".into(), p("k/new.txt"), "all new".into()]],
    ];
    let n: usize = groups.iter().map(Vec::len).sum();
    let (tell, said) = mpsc::channel();
    let log = pc.server.clone();
    at_the_moment(point, "", move || {
        for g in groups {
            let tell = tell.clone();
            thread::spawn(move || {
                for a in g {
                    tell.send(act(&a.iter().map(String::as_str).collect::<Vec<_>>())).unwrap();
                }
            });
        }
        thread::sleep(Duration::from_secs(5));
        let sent = log.requests().into_iter().filter(|r| !["PROPFIND", "GET"].iter().any(|m| r.starts_with(m))).count();
        tell.send(format!("ok before the end of the look {sent} changes were sent")).unwrap();
    });
    let before = server.requests().into_iter().filter(|r| !["PROPFIND", "GET"].iter().any(|m| r.starts_with(m))).count();
    app_start(&mut pc);
    for _ in 0..=n {
        let r = said.recv_timeout(Duration::from_secs(60)).unwrap();
        pc.check(r.starts_with("ok"), &format!("it works: {r}"));
        if r.contains("were sent") {
            pc.check(r.contains(&format!("look {before} ")), &format!("nothing is sent before the look is over: {r}, and {before} before the start"));
        }
    }
    let was = |f: &str| format!("this is {f}\n");
    ends_with(
        &server,
        &pc,
        &[("k/a.txt", "a new a"), ("k/a-old.txt", &was("k/a.txt")), ("k/b-old.txt", &was("k/b.txt")), ("k/new.txt", "all new"), ("dir/in.txt", "a new in"), ("dir-old/in.txt", &was("dir/in.txt")), ("never/x.txt", &was("never/x.txt"))],
    );
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn during_the_look_at_the_start_on_this_pc() {
    in_the_look("connected");
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn during_the_end_of_the_look_on_this_pc() {
    in_the_look("looked through");
}

/// A folder that goes to the Recycle Bin while Cloud Sync is closed, and a new one of its name: made while it is closed, or
/// while it starts. What the server has in the old one is not deleted without a word, and it is not missing here either.
#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn during_the_start_a_folder_is_made_anew_on_this_pc() {
    let (server, mut pc) = begin(&["one/sub/x.txt", "one/y.txt", "two/sub/x.txt", "two/y.txt", "three/y.txt", "k/z.txt"], &["one", "one/sub", "two", "two/sub", "three", "k"]);
    pc.quit_and_start();
    pc.idle(20);
    app_quit(&mut pc);
    for d in ["one", "two", "three"] {
        pc.does(&["recycle", &pc.path(d)]);
    }
    pc.does(&["mkdir", &pc.path("one")]);
    pc.does(&["write", &pc.path("one/new.txt"), "new one"]);
    pc.does(&["mkdir", &pc.path("three")]);
    pc.does(&["rename", &pc.path("k/z.txt"), &pc.path("three/z.txt")]);
    let (two, new) = (pc.path("two"), pc.path("two/new.txt"));
    at_the_moment("connected", "", move || {
        assert!(act(&["mkdir", &two]).starts_with("ok"));
        assert!(act(&["write", &new, "new two"]).starts_with("ok"));
    });
    app_start(&mut pc);
    for d in ["one", "two"] {
        pc.wait(60, "the folder in it is back", || pc.here(&format!("{d}/sub")));
        pc.does(&["list", &pc.path(&format!("{d}/sub"))]); // (its list comes when it is opened)
    }
    let was = |f: &str| format!("this is {f}\n");
    let old: Vec<(&str, String)> = ["one/sub/x.txt", "one/y.txt", "two/sub/x.txt", "two/y.txt", "three/y.txt"].map(|f| (f, was(f))).into();
    let mut want: Vec<(&str, &str)> = old.iter().map(|(f, t)| (*f, t.as_str())).collect();
    want.extend([("one/new.txt", "new one"), ("two/new.txt", "new two"), ("three/z.txt", "this is k/z.txt\n")]); // (a file moved into it)
    ends_with(&server, &pc, &want);
    pc.end();
}

/// Whatever the reason: a rename that Windows did not tell. The new file of the old name does not replace the server's.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn during_a_rename_that_nobody_told_on_this_pc() {
    let (server, mut pc) = begin(&["k/a.txt", "dir/in.txt"], &["k", "dir"]);
    pc.quit_and_start();
    pc.idle(20);
    pc.conn = None; // (the worker goes on)
    thread::sleep(Duration::from_secs(1));
    pc.does(&["rename", &pc.path("k/a.txt"), &pc.path("k/a-old.txt")]);
    pc.does(&["write", &pc.path("k/a.txt"), "a new a"]);
    pc.does(&["rename", &pc.path("dir"), &pc.path("dir-old")]);
    pc.does(&["mkdir", &pc.path("dir")]);
    pc.does(&["write", &pc.path("dir/in.txt"), "a new in"]);
    pc.core.enqueue(Work::Sync(pc.local("dir")));
    pc.core.enqueue(Work::Sync(pc.local("k/a.txt")));
    pc.wait(40, "both new files are sent", || text(&server, "k/a.txt").as_deref() == Some("a new a") && {
        pc.core.enqueue(Work::Sync(pc.local("dir/in.txt")));
        text(&server, "dir/in.txt").as_deref() == Some("a new in")
    });
    pc.idle(20);
    pc.show_both();
    for (old, new) in [("k/a.txt", "k/a-old.txt"), ("dir/in.txt", "dir-old/in.txt")] {
        pc.check(text(&server, new).as_deref() == Some(&format!("this is {old}\n")), &format!("the server has the old one as {new}: {:?}", text(&server, new)));
    }
    pc.end();
}

// MARK: - The watcher

/// So much happens at once that Windows can't keep it, and one folder can't be read: the library's watcher ends then.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn during_the_loss_of_the_watcher_on_this_pc() {
    let (server, pc) = begin(&["k/a.txt", "k/b.txt"], &["k"]);
    let user = format!("{}\\{}", std::env::var("USERDOMAIN").unwrap(), std::env::var("USERNAME").unwrap());
    pc.does(&["mkdir", &pc.path("shut")]);
    pc.does(&["mkdir", &pc.path("many")]);
    pc.idle(20);
    let icacls = |args: &[&str]| assert!(Command::new("icacls").arg(pc.local("shut")).args(args).stdout(Stdio::null()).status().unwrap().success());
    icacls(&["/deny", &format!("{user}:(RD)")]);
    let (go_on, wait) = mpsc::channel::<()>();
    at_the_moment("events", "", move || drop(wait.recv_timeout(Duration::from_secs(60))));
    pc.does(&["write", &pc.path("k/first.txt"), "first"]);
    thread::sleep(Duration::from_secs(1));
    pc.does(&["fill", &pc.path("many"), "400", "one of many "]);
    pc.does(&["fill", &pc.path("many"), "400", "one of many, saved again "]);
    go_on.send(()).unwrap();
    pc.wait(30, "the watcher of the library has ended", || pc.log().contains("the folder is not watched any more"));
    pc.wait(90, "everything is sent", || (0..400).all(|i| text(&server, &format!("many/f{i:04}.txt")).is_some_and(|t| t == format!("one of many, saved again {i}"))));
    // And from now on.
    pc.does(&["write", &pc.path("k/later.txt"), "later"]);
    pc.does(&["write", &pc.path("many/later.txt"), "later"]);
    pc.wait(20, "what is made later is sent too", || server.has("k/later.txt") && server.has("many/later.txt"));
    pc.does(&["replace", &pc.path("k/a.txt"), "saved later"]);
    pc.wait(20, "and what is saved", || text(&server, "k/a.txt").as_deref() == Some("saved later"));
    pc.settle(1);
    pc.check(state().problems.is_empty() && state().title == "Up to date", &format!("all is well again: {:?} {:?}", state().title, state().problems.first().map(|p| p.title.clone())));
    icacls(&["/remove:d", &user]);
    pc.end();
}

// MARK: - The server

/// The server lists items and gives no details of them. Nothing of them is touched, everything else goes on, and the window
/// says so. Later they are what they were.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn during_a_list_without_details_on_this_pc() {
    let (server, pc) = begin(&["k/a.txt", "k/b.txt", "k/dir/x.txt", "del/known.txt", "other/o.txt"], &["k", "k/dir", "del", "other"]);
    pc.reads("k/a.txt", "this is k/a.txt\n");
    pc.reads("k/dir/x.txt", "this is k/dir/x.txt\n");
    pc.does(&["write", &pc.path("k/dir/mine.txt"), "mine"]);
    pc.idle(20);
    server.bare("k/a.txt", 404);
    server.bare("k/dir", 503);
    // In the same folder, and elsewhere.
    server.put("k/new.txt", b"new from there\n");
    server.remove("k/b.txt");
    server.put("other/o.txt", b"another version\n");
    pc.sync_until(20, "everything else arrives", || pc.here("k/new.txt") && !pc.here("k/b.txt") && fs::metadata(pc.local("other/o.txt")).is_ok_and(|m| m.len() == 16));
    pc.settle(2);
    pc.check(pc.here("k/a.txt") && pc.here("k/dir/x.txt") && pc.here("k/dir/mine.txt"), "what the server lists stays here");
    pc.reads("k/a.txt", "this is k/a.txt\n");
    let s = state();
    pc.check(s.title == "2 items can\u{2019}t be checked online" && s.problems.len() == 1 && s.problems[0].text.contains("gives no details"), &format!("the window says so: {:?} {:?}", s.title, s.subtitle));
    // New ones in a folder that is deleted here: nobody here has ever seen it.
    server.put("del/secret.txt", b"of another device\n");
    server.bare("del/secret.txt", 503);
    pc.does(&["delete", &pc.path("del")]);
    pc.settle(3);
    // (The known file goes: the program deleted it by itself first, and the user has seen it.)
    pc.check(server.has("del/secret.txt"), "a folder with something unknown in it stays on the server");
    pc.check(state().problems.iter().any(|p| p.title == "del was not deleted online"), "and the window says why");
    for f in ["k/a.txt", "k/dir", "del/secret.txt"] {
        server.bare(f, 0);
    }
    pc.sync_until(60, "the folder is back here, with what is in it", || {
        act(&["list", &pc.path("del")]);
        pc.here("del/secret.txt")
    });
    pc.settle(2);
    pc.check(!state().problems.iter().any(|p| p.title.contains("checked online")), "the line about it goes");
    pc.reads("k/a.txt", "this is k/a.txt\n");
    pc.reads("k/dir/x.txt", "this is k/dir/x.txt\n");
    pc.end();
}

/// A change of the server waits for a file that is open here: the window says that, and for which file.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn during_an_open_file_on_this_pc() {
    let (server, pc) = begin(&["k/open.txt", "k/x/in.txt"], &["k", "k/x"]);
    pc.reads("k/open.txt", "this is k/open.txt\n");
    pc.idle(20);
    pc.settle(1);
    pc.check(state().title == "Up to date", &format!("at first all is well: {:?}", state().title));
    let open = File::open(pc.local("k/open.txt")).unwrap();
    server.put("k/open.txt", b"second, by another device\n");
    pc.settle(2);
    let s = state();
    pc.check(s.title == "1 change from online waits" && s.subtitle.contains("open.txt"), &format!("it waits, and for which file: {:?} {:?}", s.title, s.subtitle));
    pc.check(s.problems.is_empty() && pc.log().matches("k/open.txt: changed on the server; it waits here").count() == 1, "the log has it, once");
    let gone = File::open(pc.local("k/x/in.txt")).unwrap();
    server.remove("k/x/in.txt");
    pc.settle(2);
    let s = state();
    pc.check(s.title == "2 changes from online wait" && s.subtitle.contains("and 1 more"), &format!("two of them: {:?} {:?}", s.title, s.subtitle));
    drop((open, gone));
    pc.sync_until(20, "both arrive", || !pc.here("k/x/in.txt") && fs::metadata(pc.local("k/open.txt")).is_ok_and(|m| m.len() == 26));
    pc.settle(1);
    pc.check(state().title == "Up to date", &format!("then it says so: {:?}", state().title));
    pc.end();
}

// MARK: - A file is being sent

/// Programs save, replace, rename and delete files that are on their way over a slow line.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn during_an_upload_on_this_pc() {
    const HOW: [&str; 5] = ["write", "word-save", "replace", "replace-file", "resave"];
    let known: Vec<String> = HOW.iter().map(|h| format!("k/{h}.txt")).chain(["k/ren.txt".into(), "k/del.txt".into(), "d/in.txt".into()]).collect();
    let (server, pc) = begin(&known.iter().map(String::as_str).collect::<Vec<_>>(), &["k", "d"]);
    known.iter().for_each(|f| drop(act(&["read", &pc.path(f)])));
    pc.idle(20);
    let long = "x".repeat(20_000);
    // Each takes 10 s, and the second step comes in the middle of it.
    let slow = |rel: &str| server.line("PUT", rel, Line::SlowUpload(1000, Duration::from_millis(500)), 1);
    let begun = |rel: &str| {
        let rel = rel.to_string();
        pc.wait(20, &format!("{rel} is on its way"), || pc.core.transfers.list(20).iter().any(|t| t.rel == rel));
        thread::sleep(Duration::from_secs(1));
    };
    for how in HOW {
        let rel = format!("k/{how}.txt");
        slow(&rel);
        pc.does(&["write", &pc.path(&rel), &long]);
        begun(&rel);
        pc.does(&[how, &pc.path(&rel), &format!("{how}, the second save")]);
        pc.idle(40);
    }
    println!("== other names, and deletes; of files that the server has, and of new ones");
    for (rel, new) in [("k/ren.txt", "k/ren2.txt"), ("k/new-ren.txt", "k/new-ren2.txt"), ("k/new-move.txt", "d/new-move.txt")] {
        slow(rel);
        pc.does(&["write", &pc.path(rel), &long]);
        begun(rel);
        pc.does(&["rename", &pc.path(rel), &pc.path(new)]);
        pc.idle(40);
    }
    for rel in ["k/del.txt", "k/new-del.txt"] {
        slow(rel);
        pc.does(&["write", &pc.path(rel), &long]);
        begun(rel);
        pc.does(&["delete", &pc.path(rel)]);
        pc.idle(40);
    }
    println!("== the folder of the file gets another name: one that the server has, and a new one");
    slow("d/in.txt");
    pc.does(&["write", &pc.path("d/in.txt"), &long]);
    begun("d/in.txt");
    pc.does(&["rename", &pc.path("d"), &pc.path("d2")]);
    pc.idle(40);
    slow("New folder/in.txt");
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["write", &pc.path("New folder/in.txt"), &long]);
    begun("New folder/in.txt");
    pc.does(&["rename", &pc.path("New folder"), &pc.path("Real")]);
    pc.idle(40);
    let mut want: Vec<(String, String)> = HOW.iter().map(|h| (format!("k/{h}.txt"), format!("{h}, the second save"))).collect();
    want.extend(["k/ren2.txt", "k/new-ren2.txt", "d2/new-move.txt", "d2/in.txt", "Real/in.txt"].map(|f| (f.to_string(), long.clone())));
    ends_with(&server, &pc, &want.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>());
    pc.check(!server.has("New folder") && !server.has("d") && !pc.here("New folder"), "no folder has two names");
    pc.end();
}

/// The numbers in the first and the last bytes of a file ("mark"): different ones are a mixture of two versions.
fn marks(d: &[u8]) -> (String, String) {
    (String::from_utf8_lossy(&d[..4]).into(), String::from_utf8_lossy(&d[d.len() - 4..]).into())
}

/// A file that is too large to be read at once is changed in place while it is sent. The server never has a mixture.
fn changed_in_place(size: usize, piece: usize) {
    let (server, pc) = begin(&["k/a.txt"], &["k"]);
    let path = pc.path("k/big.bin");
    pc.does(&["write-big", &pc.path("big.tmp"), &size.to_string()]);
    pc.idle(60);
    // What the server has at each moment.
    let (seen, stop) = (Arc::new(Mutex::new(BTreeSet::new())), Arc::new(AtomicBool::new(false)));
    let watch = {
        let (server, seen, stop) = (server.clone(), seen.clone(), stop.clone());
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Some(d) = server.get("k/big.bin") {
                    seen.lock().unwrap().insert(marks(&d));
                }
                thread::sleep(Duration::from_millis(100));
            }
        })
    };
    let marks_now = || server.get("k/big.bin").map(|d| marks(&d));
    let is = |n: &str| marks_now() == Some((n.into(), n.into()));
    let slow = |rel: &str| server.line("PUT", rel, Line::SlowUpload(piece, Duration::from_millis(500)), 1);
    println!("== a new file");
    slow("k/big.bin");
    pc.does(&["mark", &pc.path("big.tmp"), "0001"]);
    pc.idle(60);
    pc.does(&["rename", &pc.path("big.tmp"), &path]);
    pc.wait(90, "it is on the server", || is("0001"));
    pc.idle(60);
    let started = |what: &str| {
        pc.wait(30, &format!("{what}: it is on its way"), || pc.core.transfers.list(5).iter().any(|t| t.done() > 0));
        thread::sleep(Duration::from_millis(700));
    };
    println!("== it is changed while it is sent");
    slow("k/big.bin");
    pc.does(&["mark", &path, "0002"]);
    started("0002");
    pc.does(&["mark", &path, "0003"]);
    pc.wait(120, "the last version arrives", || is("0003"));
    pc.idle(60);
    println!("== with the old time put back");
    slow("k/big.bin");
    pc.does(&["mark", &path, "0004"]);
    started("0004");
    pc.does(&["mark", &path, "0005", "quiet"]);
    pc.wait(120, "the last version arrives", || is("0005"));
    pc.idle(60);
    println!("== through the memory, by a program that has closed the file since");
    slow("k/big.bin");
    pc.does(&["mark", &path, "0006"]);
    started("0006");
    let script = format!(
        "$m=[IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile('{path}'); $v=$m.CreateViewAccessor(); $b=[Text.Encoding]::ASCII.GetBytes('0007'); $v.WriteArray(0,$b,0,4); $v.WriteArray({},$b,0,4); $v.Dispose(); $m.Dispose()",
        size - 4
    );
    assert!(Command::new("powershell").args(["-NoProfile", "-Command", &script]).status().unwrap().success());
    pc.wait(180, "the last version arrives", || is("0007"));
    pc.idle(60);
    println!("== a program has it open to write all the time, and writes at last");
    // ("half" at both ends is what this program has saved when it closes the file.)
    slow("k/big.bin");
    pc.does(&["mark", &path, "0008"]);
    started("0008");
    let mut open = fs::OpenOptions::new().write(true).open(pc.local("k/big.bin")).unwrap();
    std::io::Write::write_all(&mut open, b"half").unwrap();
    thread::sleep(Duration::from_secs(8));
    std::io::Seek::seek(&mut open, std::io::SeekFrom::End(-4)).unwrap();
    std::io::Write::write_all(&mut open, b"half").unwrap();
    drop(open);
    pc.does(&["mark", &path, "0009"]);
    pc.wait(120, "the last version arrives", || is("0009"));
    pc.idle(60); // (the app has the file open for a moment at the end of an upload)
    println!("== it gets another name meanwhile");
    slow("k/big.bin");
    pc.does(&["mark", &path, "0010"]);
    started("0010");
    pc.does(&["rename", &path, &pc.path("k/other.bin")]);
    pc.wait(120, "it arrives under the new name", || server.get("k/other.bin").is_some_and(|d| marks(&d) == ("0010".into(), "0010".into())) && !server.has("k/big.bin"));
    pc.idle(60);
    stop.store(true, Ordering::Relaxed);
    watch.join().unwrap();
    let seen: Vec<(String, String)> = seen.lock().unwrap().iter().cloned().collect();
    pc.check(seen.iter().all(|(a, b)| a == b), &format!("each version that the server ever had is a whole one: {seen:?}"));
    pc.settle(1);
    pc.check(files_of(&server) == ["k/a.txt", "k/other.bin"] && server.pieces() == 0, &format!("nothing else is on the server: {:?}, {} pieces", files_of(&server), server.pieces()));
    pc.check(fs::read(pc.local("k/other.bin")).unwrap() == server.get("k/other.bin").unwrap(), "both sides are the same");
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn during_the_upload_of_a_file_in_one_piece_on_this_pc() {
    changed_in_place(24 << 20, 3 << 20);
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn during_the_upload_of_a_file_in_many_pieces_on_this_pc() {
    changed_in_place(80 << 20, 8 << 20);
}
