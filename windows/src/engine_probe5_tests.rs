//! Probes of review 5. Made-up files, the stand-in server.
use super::{review::{app_quit, app_start, text}, window::state, *};

fn ps(script: &str) -> String {
    let o = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).output().unwrap();
    let r = format!("{} {}", String::from_utf8_lossy(&o.stdout).trim(), String::from_utf8_lossy(&o.stderr).trim());
    println!("  ps: {r}");
    r
}

fn outside_tree(p: &Path) {
    for e in fs::read_dir(p).into_iter().flatten().flatten() {
        println!("  outside {}: {}", e.path().display(), local_state(&e.path()));
        if e.path().is_dir() { outside_tree(&e.path()); }
    }
}

/// Folders moved out of the root to another folder of the drive.
#[test]
#[ignore]
fn p1_move_folder_out() {
    end_after(10);
    let server = Fake::start();
    for d in ["cloud", "never", "part", "nested", "nested/in", "gone503"] {
        for f in ["a", "b", "c"] { server.put(&format!("{d}/{f}.txt"), format!("{d} {f}\n").as_bytes()); }
    }
    let pc = Pc::began(&server, &["cloud", "part", "nested", "gone503"]);
    pc.reads("part/a.txt", "part a\n");
    pc.idle(20);
    let out = |d: &str| pc.base.join("outside").join(d);
    for d in ["cloud", "never", "part", "nested"] {
        println!("== {d}");
        let r = act(&["rename", &pc.path(d), &out(d).display().to_string()]);
        println!("  {r}");
        pc.settle(2);
        println!("  server still has it: {}", server.has(d));
        outside_tree(&out(d));
        for rel in ["a.txt", "b.txt", "c.txt", "in/a.txt"] {
            if rel.starts_with("in/") && d != "nested" { continue; }
            let want = if rel.starts_with("in/") { "nested/in a\n".to_string() } else { format!("{d} {}\n", &rel[..1]) };
            let p = rel.split('/').fold(out(d), |p, s| p.join(s));
            let got = act(&["read", &p.display().to_string()]);
            let safe = got.contains(want.trim()) || server.has(&format!("{d}/{rel}"));
            pc.check(safe, &format!("{d}/{rel} is somewhere: {got}"));
        }
    }
    println!("== a download fails in the middle of the move");
    server.fail_times("GET", "gone503/b.txt", 500, 1000);
    let r = act(&["rename", &pc.path("gone503"), &out("gone503").display().to_string()]);
    println!("  {r}");
    pc.settle(3);
    outside_tree(&out("gone503"));
    println!("  here {}, server {:?}", pc.here("gone503"), server.paths());
    for f in ["a", "b", "c"] {
        let got = act(&["read", &out("gone503").join(format!("{f}.txt")).display().to_string()]);
        pc.check(got.contains(&format!("gone503 {f}")) || server.has(&format!("gone503/{f}.txt")), &format!("gone503/{f} is somewhere: {got}"));
    }
    pc.end();
}

/// Writes through a memory map; a file made longer without a write; edits that keep size and time, while closed.
#[test]
#[ignore]
fn p2_quiet_edits() {
    end_after(10);
    let server = Fake::start();
    for f in ["map", "map-closed", "quiet", "quiet-closed", "len", "len-gone", "map-gone", "short-gone"] { server.put(&format!("q/{f}.bin"), b"0123456789\n"); }
    let mut pc = Pc::began(&server, &["q"]);
    let all = ["map", "map-closed", "quiet", "quiet-closed", "len", "len-gone", "map-gone", "short-gone"];
    for f in all { pc.reads(&format!("q/{f}.bin"), "0123456789\n"); }
    pc.idle(20);
    pc.settle(1);
    let p = |pc: &Pc, f: &str| pc.path(&format!("q/{f}.bin"));
    let map = |path: &str| ps(&format!("$i=(Get-Item '{path}'); $t=$i.LastWriteTimeUtc; $m=[IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile('{path}'); $v=$m.CreateViewAccessor(0,3); $v.Write(0,[byte]88); $v.Flush(); $v.Dispose(); $m.Dispose(); 'mapped'"));
    map(&p(&pc, "map"));
    println!("  {}", local_state(&pc.local("q/map.bin")));
    pc.does(&["edit-quietly", &p(&pc, "quiet"), "quiet"]);
    pc.does(&["set-len", &p(&pc, "len"), "20"]);
    println!("  {}", local_state(&pc.local("q/len.bin")));
    pc.settle(2);
    for (f, want) in [("map", "X123456789\n"), ("quiet", "quiet56789\n")] {
        pc.check(text(&server, &format!("q/{f}.bin")).as_deref() == Some(want), &format!("live {f}: {:?}, status {:?}", text(&server, &format!("q/{f}.bin")), state().title));
    }
    pc.check(server.get("q/len.bin").map(|d| d.len()) == Some(20), "live: a file made longer");
    // Unsent edits, and the server deletes the file.
    for f in ["len-gone", "map-gone", "short-gone"] { server.fail_times("PUT", &format!("q/{f}.bin"), 500, 1000); }
    pc.does(&["set-len", &p(&pc, "len-gone"), "20"]);
    pc.does(&["set-len", &p(&pc, "short-gone"), "4"]);
    map(&p(&pc, "map-gone"));
    for f in ["len-gone", "map-gone", "short-gone"] { println!("  {f} {}", local_state(&pc.local(&format!("q/{f}.bin")))); }
    pc.idle(10);
    for f in ["len-gone", "map-gone", "short-gone"] { server.remove(&format!("q/{f}.bin")); }
    pc.settle(2);
    for f in ["len-gone", "map-gone", "short-gone"] { pc.check(pc.here(&format!("q/{f}.bin")), &format!("{f}: an edit that is not sent stays: {}", local_state(&pc.local(&format!("q/{f}.bin"))))); }
    server.heal();
    app_quit(&mut pc);
    map(&p(&pc, "map-closed"));
    pc.does(&["edit-quietly", &p(&pc, "quiet-closed"), "quiet"]);
    for f in ["map-closed", "quiet-closed"] { println!("  {f} {}", local_state(&pc.local(&format!("q/{f}.bin")))); }
    app_start(&mut pc);
    pc.settle(2);
    for (f, want) in [("map-closed", "X123456789\n"), ("quiet-closed", "quiet56789\n")] {
        pc.check(text(&server, &format!("q/{f}.bin")).as_deref() == Some(want), &format!("closed {f}: {:?}, status {:?}", text(&server, &format!("q/{f}.bin")), state().title));
    }
    pc.end();
}

/// An item that the server lists, and whose properties it can't give.
#[test]
#[ignore]
fn p5_listed_without_properties() {
    end_after(10);
    let server = Fake::start();
    for f in ["a", "b", "c"] { server.put(&format!("k/{f}.txt"), format!("{f}\n").as_bytes()); }
    server.put("k/dir/x.txt", b"x\n");
    server.put("del/known.txt", b"known\n");
    let pc = Pc::began(&server, &["k", "k/dir", "del"]);
    pc.reads("k/a.txt", "a\n");
    pc.reads("k/dir/x.txt", "x\n");
    pc.idle(20);
    server.bare("k/a.txt", 404);
    server.bare("k/dir", 503);
    pc.settle(2);
    pc.check(pc.here("k/a.txt"), "a file that the server lists (404 for its properties) stays here");
    pc.check(pc.here("k/dir/x.txt"), "a folder that the server lists (503 for its properties) stays here");
    println!("  status {:?} {:?}", state().title, state().subtitle);
    // A folder delete with such an item in it.
    server.put("del/secret.txt", b"another device's, never seen here\n");
    server.bare("del/secret.txt", 503);
    act(&["delete", &pc.path("del")]);
    pc.settle(2);
    pc.check(server.has("del/secret.txt"), "a folder with an item that this PC can't see is not deleted on the server");
    pc.show_both();
    pc.end();
}

/// What the window says while a change of the server is not applied here.
#[test]
#[ignore]
fn p6_up_to_date() {
    end_after(10);
    let server = Fake::start();
    server.put("k/open.txt", b"first\n");
    server.put("k/x/in.txt", b"in\n");
    let pc = Pc::began(&server, &["k", "k/x"]);
    pc.reads("k/open.txt", "first\n");
    pc.idle(20);
    let open = File::open(pc.local("k/open.txt")).unwrap();
    server.put("k/open.txt", b"second, by another device\n");
    pc.settle(2);
    let s = state();
    println!("  open file: status {:?} {:?} {:?}, here {}", s.status, s.title, s.subtitle, local_state(&pc.local("k/open.txt")));
    pc.check(s.title != "Up to date", "not up to date while the server's new version is not here (file open)");
    drop(open);
    // A deleted file that is open here.
    let open = File::open(pc.local("k/x/in.txt")).unwrap();
    server.remove("k/x/in.txt");
    pc.settle(2);
    let s = state();
    println!("  deleted there, open here: {:?} {:?}; here {}", s.title, s.subtitle, pc.here("k/x/in.txt"));
    pc.check(s.title != "Up to date", "not up to date while a deleted file is still here");
    drop(open);
    pc.settle(1);
    // One folder that the server can't list.
    server.put("k/x/new.txt", b"new\n");
    server.fail_times("PROPFIND", "k/x", 500, 1000);
    pc.settle(2);
    let s = state();
    println!("  folder with 500: {:?} {:?}; here {}", s.title, s.subtitle, pc.here("k/x/new.txt"));
    pc.check(s.title != "Up to date", "not up to date while a folder can't be listed");
    pc.end();
}

/// Names that change only in letter case.
#[test]
#[ignore]
fn p8_case_only() {
    end_after(12);
    let server = Fake::start();
    for f in ["live", "cloud", "edit", "del", "offline", "closed", "closed-cloud", "twice"] { server.put(&format!("k/{f}.txt"), format!("{f}\n").as_bytes()); }
    for d in ["docs", "docs2", "docs3"] { server.put(&format!("{d}/in.txt"), format!("{d}\n").as_bytes()); server.put(&format!("{d}/c.txt"), format!("{d} c\n").as_bytes()); }
    let mut pc = Pc::began(&server, &["k", "docs", "docs2", "docs3"]);
    for f in ["live", "edit", "del", "offline", "closed", "twice"] { pc.reads(&format!("k/{f}.txt"), &format!("{f}\n")); }
    pc.idle(20);
    let up = |f: &str| f[..1].to_uppercase() + &f[1..];
    let ren = |pc: &Pc, f: &str| { pc.does(&["rename", &pc.path(&format!("k/{f}.txt")), &pc.path(&format!("k/{}.txt", up(f)))]) };
    for f in ["live", "cloud", "edit", "del", "twice"] { ren(&pc, f); }
    act(&["write", &pc.path("k/Edit.txt"), "edited"]);
    act(&["delete", &pc.path("k/Del.txt")]);
    act(&["rename", &pc.path("k/Twice.txt"), &pc.path("k/twice.txt")]);
    act(&["rename", &pc.path("docs"), &pc.path("DOCS")]);
    act(&["replace", &pc.path("DOCS/in.txt"), "saved in the renamed folder"]);
    pc.settle(3);
    pc.show_both();
    let is = |pc: &Pc, rel: &str, want: &str| { pc.check(text(&server, rel).as_deref() == Some(want), &format!("server {rel}: {:?}", text(&server, rel))); let g = pc.shows(rel); pc.check(g.contains(want.trim()), &format!("here {rel}: {g}")); };
    is(&pc, "k/Live.txt", "live\n"); is(&pc, "k/Cloud.txt", "cloud\n"); is(&pc, "k/Edit.txt", "edited"); is(&pc, "k/twice.txt", "twice\n");
    pc.check(!server.has("k/Del.txt") && !server.has("k/del.txt") && !pc.here("k/del.txt"), "deleted after a case rename");
    is(&pc, "DOCS/in.txt", "saved in the renamed folder"); is(&pc, "DOCS/c.txt", "docs c\n");
    println!("== offline");
    server.down(true);
    ren(&pc, "offline");
    act(&["word-save", &pc.path("k/Offline.txt"), "saved offline"]);
    act(&["rename", &pc.path("docs2"), &pc.path("Docs2")]);
    act(&["delete", &pc.path("Docs2/in.txt")]);
    thread::sleep(Duration::from_secs(12));
    server.down(false);
    pc.settle(4);
    pc.show_both();
    is(&pc, "k/Offline.txt", "saved offline"); is(&pc, "Docs2/c.txt", "docs2 c\n");
    pc.check(!server.has("Docs2/in.txt") && !pc.here("Docs2/in.txt"), "deleted offline in a folder with another case");
    println!("== closed");
    app_quit(&mut pc);
    ren(&pc, "closed"); ren(&pc, "closed-cloud");
    act(&["write", &pc.path("k/Closed.txt"), "edited while closed"]);
    act(&["rename", &pc.path("docs3"), &pc.path("Docs3")]);
    act(&["rename", &pc.path("Docs3/c.txt"), &pc.path("Docs3/C.txt")]);
    app_start(&mut pc);
    pc.settle(4);
    pc.show_both();
    is(&pc, "k/Closed.txt", "edited while closed"); is(&pc, "k/Closed-cloud.txt", "closed-cloud\n");
    is(&pc, "Docs3/in.txt", "docs3\n"); is(&pc, "Docs3/C.txt", "docs3 c\n");
    pc.check(server.paths().iter().all(|p| !p.contains("conflict")), "no conflict copies");
    pc.end();
}

/// Things done while the look at the folder at the start is over and Windows is not connected yet.
#[test]
#[ignore]
fn p11_between_census_and_connection() {
    end_after(10);
    let server = Fake::start();
    for f in ["ren", "ren-cloud", "del", "bin", "edit", "stay"] { server.put(&format!("k/{f}.txt"), format!("{f}\n").as_bytes()); }
    server.put("dir/in.txt", b"in\n");
    server.put("dir/in2.txt", b"in2\n");
    let mut pc = Pc::began(&server, &["k", "dir"]);
    for f in ["ren", "del", "bin", "edit", "stay"] { pc.reads(&format!("k/{f}.txt"), &format!("{f}\n")); }
    pc.idle(20);
    pc.quit_and_start();
    pc.idle(20);
    app_quit(&mut pc);
    pc.core = Core::new(pc.root.clone(), server.dav(), Store::open().unwrap());
    start_worker(pc.core.clone());
    let (p, done) = (|r: &str| pc.path(r), mpsc::channel::<String>());
    let acts = [
        ["rename".into(), p("k/ren.txt"), p("k/ren2.txt")],
        ["rename".into(), p("k/ren-cloud.txt"), p("k/ren-cloud2.txt")],
        ["delete".into(), p("k/del.txt"), String::new()],
        ["recycle".into(), p("k/bin.txt"), String::new()],
        ["rename".into(), p("dir"), p("dir2")],
    ];
    let n = acts.len();
    super::safety::at_the_moment("connected", "", move || {
        for a in acts {
            let tell = done.0.clone();
            thread::spawn(move || tell.send(act(&a.iter().map(String::as_str).filter(|s| !s.is_empty()).collect::<Vec<_>>())).unwrap());
        }
        thread::sleep(Duration::from_secs(4)); // they are all begun while the look has not
    });
    let traced = Traced { inner: Filter::new(pc.core.clone()), trace: pc.trace.clone(), root: pc.root.clone() };
    let conn = connect(&pc.core, || Session::new().connect(&pc.root, traced)).unwrap();
    conn.filter().inner.state_changed(StateWatchEvent::Changed(vec![pc.root.clone()]));
    pc.conn = Some(conn);
    pc.show_in_app();
    for _ in 0..n {
        let r = done.1.recv_timeout(Duration::from_secs(60)).unwrap();
        pc.check(r.starts_with("ok"), &format!("it is done after the look: {r}"));
    }
    pc.settle(3);
    println!("  status {:?} {:?}", state().title, state().problems.iter().map(|p| p.title.clone()).collect::<Vec<_>>());
    pc.show_both();
    let agree = |pc: &Pc, when: &str| {
        for rel in ["k/ren.txt", "k/ren2.txt", "k/ren-cloud.txt", "k/ren-cloud2.txt", "k/del.txt", "k/bin.txt", "dir/in.txt", "dir2/in.txt", "dir2/in2.txt"] {
            pc.check(server.has(rel) == pc.here(rel), &format!("{when}: {rel}: server {}, here {}; the window says {:?}", server.has(rel), pc.here(rel), state().title));
        }
        for rel in ["dir2/in.txt", "dir2/in2.txt", "k/ren-cloud2.txt", "k/ren2.txt"] { let g = pc.shows(rel); pc.check(g.starts_with("ok"), &format!("{when}: {rel} opens: {g}")); }
    };
    agree(&pc, "live");
    pc.quit_and_start();
    pc.settle(3);
    pc.show_both();
    agree(&pc, "after one more start");
    pc.end();
}

/// Moved in from outside, over a file of the server.
#[test]
#[ignore]
fn p43_moved_in_over() {
    end_after(10);
    let server = Fake::start();
    for f in ["a", "b", "c"] { server.put(&format!("k/{f}.txt"), format!("{f}\n").as_bytes()); }
    let pc = Pc::began(&server, &["k"]);
    pc.reads("k/a.txt", "a\n");
    pc.idle(10);
    for f in ["a", "b", "c"] {
        let o = pc.base.join("outside").join(f).display().to_string();
        act(&["write", &o, &format!("new {f}")]);
        if f == "c" { server.put("k/c.txt", b"c of another device\n"); }
        act(&["rename", &o, &pc.path(&format!("k/{f}.txt"))]);
    }
    pc.settle(3);
    pc.show_both();
    for f in ["a", "b"] { pc.check(text(&server, &format!("k/{f}.txt")) == Some(format!("new {f}")), f); }
    pc.check(super::review::texts(&server, "k/c") .len() == 2, "both versions of c");
    // Moved in, and deleted at once.
    let o = pc.base.join("outside").join("z").display().to_string();
    act(&["write", &o, "zz"]);
    act(&["renames", &o, &pc.path("k/a.txt")]);
    act(&["delete", &pc.path("k/a.txt")]);
    thread::sleep(Duration::from_secs(12));
    pc.settle(3);
    pc.check(server.has("k/a.txt") == pc.here("k/a.txt"), &format!("a: server {}, here {}, {:?}", server.has("k/a.txt"), pc.here("k/a.txt"), state().title));
    pc.end();
}

/// "Free up space" of a file that is saved in the same moment: does Windows refuse it?
#[test]
#[ignore]
fn p7_dehydrate_unsent() {
    end_after(5);
    let server = Fake::start();
    for f in ["a", "b"] { server.put(&format!("k/{f}.txt"), b"0123456789\n"); }
    let pc = Pc::began(&server, &["k"]);
    for f in ["a", "b"] { pc.reads(&format!("k/{f}.txt"), "0123456789\n"); server.fail_times("PUT", &format!("k/{f}.txt"), 500, 1000); }
    pc.idle(10);
    pc.does(&["edit-quietly", &pc.path("k/a.txt"), "quiet"]);
    let mut f = fs::OpenOptions::new().append(true).open(pc.local("k/b.txt")).unwrap();
    std::io::Write::write_all(&mut f, b"more").unwrap();
    drop(f);
    for n in ["a", "b"] {
        println!("  before {}", local_state(&pc.local(&format!("k/{n}.txt"))));
        // (By another program, as Windows does it. Windows does not ask the sync app about what that does itself: this test did it
        // before, and the app never got to refuse it.)
        println!("  dehydrate {n}: {}", act(&["dehydrate", &pc.path(&format!("k/{n}.txt"))]));
        println!("  after {}", local_state(&pc.local(&format!("k/{n}.txt"))));
    }
    pc.check(act(&["read", &pc.path("k/a.txt")]).contains("quiet"), "a keeps its edit");
    pc.check(act(&["read", &pc.path("k/b.txt")]).contains("more"), "b keeps its edit");
    pc.end();
}

/// Sign-out with edits that are not sent.
#[test]
#[ignore]
fn p12_sign_out_unsent() {
    end_after(5);
    let server = Fake::start();
    for f in ["edit", "repl", "ren", "inplace", "clean"] { server.put(&format!("k/{f}.txt"), b"0123456789\n"); }
    let mut pc = Pc::began(&server, &["k"]);
    for f in ["edit", "repl", "ren", "inplace", "clean"] { pc.reads(&format!("k/{f}.txt"), "0123456789\n"); }
    pc.idle(10);
    server.down(true);
    act(&["write", &pc.path("k/edit.txt"), "edited, not sent"]);
    act(&["edit-quietly", &pc.path("k/inplace.txt"), "quiet"]);
    act(&["replace", &pc.path("k/repl.txt"), "replaced, not sent"]);
    act(&["rename", &pc.path("k/ren.txt"), &pc.path("k/ren2.txt")]);
    act(&["write", &pc.path("k/new.txt"), "new, not sent"]);
    thread::sleep(Duration::from_secs(2));
    app_quit(&mut pc);
    println!("  unregister {:?}", pc.id.unregister());
    for (f, want) in [("edit", "edited, not sent"), ("inplace", "quiet56789"), ("repl", "replaced, not sent"), ("ren2", "0123456789"), ("new", "new, not sent"), ("clean", "0123456789")] {
        println!("  {f}: {}", local_state(&pc.local(&format!("k/{f}.txt"))));
        let g = act(&["read", &pc.path(&format!("k/{f}.txt"))]);
        pc.check(g.contains(want), &format!("{f}: {g}"));
    }
    pc.end();
}

/// Starts as the app does; `between` is done when the look at the folder is over and Windows is not connected yet.
fn start_with(pc: &mut Pc, between: impl FnOnce(&Pc)) {
    pc.core = Core::new(pc.root.clone(), pc.server.dav(), Store::open().unwrap());
    prefs::get().apply(&pc.core.dav.control);
    start_worker(pc.core.clone());
    let t = Instant::now();
    between(pc); // (the last moment before the connection)
    let traced = Traced { inner: Filter::new(pc.core.clone()), trace: pc.trace.clone(), root: pc.root.clone() };
    let conn = connect(&pc.core, || Session::new().connect(&pc.root, traced)).unwrap();
    println!("  the look at the folder took {:?}", t.elapsed());
    conn.filter().inner.state_changed(StateWatchEvent::Changed(vec![pc.root.clone()]));
    pc.conn = Some(conn);
    pc.show_in_app();
}

/// Renames in that moment: does it heal, and does anything get lost afterwards?
#[test]
#[ignore]
fn p11b_heals() {
    end_after(12);
    let server = Fake::start();
    for f in ["ren", "s1", "s2", "over", "newver", "save", "cloud1", "cloud2"] { server.put(&format!("k/{f}.txt"), format!("{f}\n").as_bytes()); }
    server.put("d/in.txt", b"in\n");
    let mut pc = Pc::began(&server, &["k", "d"]);
    for f in ["ren", "s1", "s2", "over", "newver", "save"] { pc.reads(&format!("k/{f}.txt"), &format!("{f}\n")); }
    pc.idle(20);
    pc.quit_and_start();
    pc.idle(20);
    app_quit(&mut pc);
    start_with(&mut pc, |pc| {
        let mv = |a: &str, b: &str| pc.does(&["rename", &pc.path(a), &pc.path(b)]);
        mv("k/ren.txt", "k/ren2.txt");
        mv("k/s1.txt", "k/t.txt"); mv("k/s2.txt", "k/s1.txt"); mv("k/t.txt", "k/s2.txt");
        mv("k/cloud1.txt", "k/t.txt"); mv("k/cloud2.txt", "k/cloud1.txt"); mv("k/t.txt", "k/cloud2.txt");
        mv("k/newver.txt", "k/newver-old.txt");
        pc.does(&["write", &pc.path("k/newver.txt"), "a new version"]);
        pc.does(&["word-save", &pc.path("k/save.txt"), "saved in the window"]);
        mv("d", "d2");
        pc.does(&["mkdir", &pc.path("d")]);
        pc.does(&["write", &pc.path("d/in.txt"), "another in"]);
    });
    let texts = |when: &str| {
        println!("== {when}: {:?}", state().title);
        pc_show(&server);
    };
    pc.settle(3);
    texts("live"); pc.show_both();
    for n in 0..3 { pc.quit_and_start(); pc.settle(2); texts(&format!("start {n}")); }
    pc.show_both();
    for (rel, want) in [("k/s1.txt", "s2"), ("k/s2.txt", "s1"), ("k/cloud1.txt", "cloud2"), ("k/cloud2.txt", "cloud1"), ("k/ren2.txt", "ren"), ("k/newver.txt", "a new version"), ("k/newver-old.txt", "newver"), ("k/save.txt", "saved in the window"), ("d/in.txt", "another in"), ("d2/in.txt", "in")] {
        let g = pc.shows(rel);
        pc.check(g.contains(want), &format!("here {rel}: {g}"));
        let s = text(&server, rel).unwrap_or_default();
        pc.check(s.contains(want), &format!("server {rel}: {s:?}"));
    }
    pc.check(server.has("k/ren.txt") == pc.here("k/ren.txt"), &format!("k/ren.txt after 3 starts: server {}, here {}; {:?}", server.has("k/ren.txt"), pc.here("k/ren.txt"), state().title));
    if server.has("k/ren.txt") {
        server.put("k/ren.txt", b"another device goes on with it\n");
        pc.settle(2);
        pc.check(pc.here("k/ren.txt"), &format!("another device's new version arrives; {:?}", state().title));
        server.remove("k/ren.txt");
        pc.settle(2);
        let g = pc.shows("k/ren2.txt");
        pc.check(g.contains("ren"), &format!("the renamed one stays: {g}"));
    }
    pc.end();
}

fn pc_show(server: &Fake) {
    println!("  server: {:?}", server.paths().iter().filter(|p| !p.ends_with('/')).map(|p| format!("{p}={:?}", text(server, p).unwrap_or_default())).collect::<Vec<_>>());
}

/// How long the moment is with many files.
#[test]
#[ignore]
fn p11c_how_long() {
    end_after(15);
    let server = Fake::start();
    let dirs: Vec<String> = (0..40).map(|d| format!("m{d}")).collect();
    for d in &dirs { for f in 0..150 { server.put(&format!("{d}/f{f}.txt"), b"x\n"); } }
    let refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    let mut pc = Pc::began(&server, &refs);
    pc.settle(2);
    app_quit(&mut pc);
    start_with(&mut pc, |_| ());
    pc.idle(60);
    app_quit(&mut pc);
    // Renamed by a person while the look at the folder still runs, as at every start of Windows.
    pc.core = Core::new(pc.root.clone(), pc.server.dav(), Store::open().unwrap());
    start_worker(pc.core.clone());
    let core = pc.core.clone();
    let traced = Traced { inner: Filter::new(pc.core.clone()), trace: pc.trace.clone(), root: pc.root.clone() };
    let root = pc.root.clone();
    let look = thread::spawn(move || { let t = Instant::now(); let c = connect(&core, || Session::new().connect(&root, traced)).unwrap(); (t.elapsed(), c) });
    thread::sleep(Duration::from_millis(150));
    let mut n = 0;
    while !look.is_finished() && n < 40 {
        fs::rename(pc.local(&format!("m{n}/f0.txt")), pc.local(&format!("m{n}/g0.txt"))).unwrap();
        n += 1;
        thread::sleep(Duration::from_millis(20));
    }
    let (took, conn) = look.join().unwrap();
    println!("  {n} renames while the look ran ({took:?})");
    conn.filter().inner.state_changed(StateWatchEvent::Changed(vec![pc.root.clone()]));
    pc.conn = Some(conn);
    pc.show_in_app();
    pc.settle(3);
    let twice = (0..n).filter(|i| server.has(&format!("m{i}/f0.txt")) && server.has(&format!("m{i}/g0.txt"))).count();
    let not_sent = (0..n).filter(|i| server.has(&format!("m{i}/f0.txt")) && !server.has(&format!("m{i}/g0.txt"))).count();
    pc.check(twice + not_sent == 0, &format!("of {n} renames: {twice} are two files on the server now, {not_sent} not sent; {:?}", state().title));
    pc.end();
}

/// The database is lost; a file has other content, and the size and time of the server's.
#[test]
#[ignore]
fn p26_lost_database() {
    end_after(8);
    let server = Fake::start();
    for f in ["old", "mine", "edited", "same"] { server.put(&format!("k/{f}.txt"), b"version A\n"); }
    let mut pc = Pc::began(&server, &["k"]);
    for f in ["old", "edited", "same"] { pc.reads(&format!("k/{f}.txt"), "version A\n"); }
    pc.idle(20);
    app_quit(&mut pc);
    for f in ["cloudsync.db", "cloudsync.db-wal", "cloudsync.db-shm"] { let _ = fs::remove_file(crate::config::data_dir().join(f)); }
    println!("  data: {:?}", fs::read_dir(crate::config::data_dir()).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>());
    for e in fs::read_dir(crate::config::data_dir()).unwrap().flatten() { let n = e.file_name().to_string_lossy().to_string(); if n.contains(".db") || n.contains("sqlite") { fs::remove_file(e.path()).unwrap(); } }
    // Another device: the same size and the same time, other content (the stand-in gives each put the same time).
    server.put("k/old.txt", b"version B\n");
    server.put("k/edited.txt", b"version B\n");
    // Here: a plain file with the same size and time (a copy made with its time, for example).
    act(&["delete", &pc.path("k/mine.txt")]);
    act(&["write", &pc.path("k/mine.txt"), "version C\n"]);
    act(&["set-time", &pc.path("k/mine.txt"), "1780000000"]);
    act(&["write", &pc.path("k/edited.txt"), "version C\n"]);
    act(&["set-time", &pc.path("k/edited.txt"), "1780000000"]);
    app_start(&mut pc);
    pc.settle(3);
    pc.show_both();
    for f in ["old", "mine", "edited", "same"] {
        let g = pc.shows(&format!("k/{f}.txt"));
        let s = text(&server, &format!("k/{f}.txt")).unwrap_or_default();
        pc.check(g.contains(s.trim()), &format!("{f}: server {s:?}, here {g}; {:?}", state().title));
    }
    let all: Vec<String> = server.paths().iter().filter_map(|p| text(&server, p)).collect();
    println!("  all versions on the server: {all:?}");
    let old = act(&["write", &pc.path("k/old.txt"), "version D\n"]);
    println!("  {old}");
    pc.settle(2);
    pc_show(&server);
    let b = server.paths().iter().filter_map(|p| text(&server, p)).filter(|t| t.contains("version B")).count();
    pc.check(b >= 2, &format!("both files of version B are still on the server after an edit here: {b}"));
    pc.end();
}

/// The server is set back to an old backup.
#[test]
#[ignore]
fn p23_restored_server() {
    end_after(8);
    let server = Fake::start();
    for f in ["a", "b"] { server.put(&format!("k/{f}.txt"), b"old\n"); }
    let pc = Pc::began(&server, &["k"]);
    let backup = server.backup();
    for f in ["a", "b"] { pc.reads(&format!("k/{f}.txt"), "old\n"); }
    pc.does(&["write", &pc.path("k/a.txt"), "a week of work"]);
    pc.does(&["write", &pc.path("k/new.txt"), "made after the backup"]);
    pc.settle(2);
    server.restore(backup);
    pc.settle(3);
    pc.show_both();
    println!("  {:?} {:?}", state().title, state().subtitle);
    let g = pc.shows("k/a.txt");
    pc.check(g.contains("a week of work") || pc.server.paths().iter().any(|p| text(&server, p).is_some_and(|t| t.contains("week"))), &format!("the newer version is somewhere: {g}"));
    let g = pc.shows("k/new.txt");
    pc.check(g.contains("made after"), &format!("the newer file is somewhere: {g}"));
    pc.end();
}

/// What a program gets that saves while the last save is still being sent over a slow line.
#[test]
#[ignore]
fn p50_save_during_upload() {
    end_after(8);
    let server = Fake::start();
    for f in ["write", "word-save", "replace", "replace-file"] { server.put(&format!("k/{f}.txt"), b"first\n"); }
    let pc = Pc::began(&server, &["k"]);
    for f in ["write", "word-save", "replace", "replace-file"] { pc.reads(&format!("k/{f}.txt"), "first\n"); }
    pc.idle(10);
    let long = "x".repeat(20_000);
    for how in ["write", "word-save", "replace", "replace-file"] {
        let rel = format!("k/{how}.txt");
        server.line("PUT", &rel, crate::fake::Line::SlowUpload(1000, Duration::from_millis(500)), 1);
        act(&["write", &pc.path(&rel), &long]);
        thread::sleep(Duration::from_secs(4));
        let r = act(&[how, &pc.path(&rel), "the second save"]);
        pc.check(r.starts_with("ok"), &format!("{how} during the upload of the last save: {}", &r[..r.len().min(120)]));
        pc.idle(30);
    }
    pc.settle(2);
    for how in ["write", "word-save", "replace", "replace-file"] {
        let (s, h) = (text(&server, &format!("k/{how}.txt")).unwrap_or_default(), fs::read_to_string(pc.local(&format!("k/{how}.txt"))).unwrap_or_default());
        pc.check(s == h, &format!("{how}: both sides equal, {} and {} bytes", s.len(), h.len()));
    }
    println!("  here: {:?}", fs::read_dir(pc.local("k")).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>());
    pc.end();
}

/// P7 again, the write by a program of the user (not by this process, which Windows takes for the sync app).
#[test]
#[ignore]
fn p7b_dehydrate_unsent_child() {
    end_after(5);
    let server = Fake::start();
    server.put("k/b.txt", b"0123456789\n");
    let pc = Pc::began(&server, &["k"]);
    pc.reads("k/b.txt", "0123456789\n");
    server.fail_times("PUT", "k/b.txt", 500, 1000);
    pc.idle(10);
    ps(&format!("$f=[IO.File]::Open('{}','Append'); $f.Write([byte[]](77,79,82,69),0,4); $f.Dispose(); 'appended'", pc.path("k/b.txt")));
    println!("  before {}", local_state(&pc.local("k/b.txt")));
    let f = fs::OpenOptions::new().access_mode(0).share_mode(0).open(pc.local("k/b.txt")).unwrap();
    println!("  dehydrate: {:?}", f.dehydrate(..));
    drop(f);
    let g = act(&["read", &pc.path("k/b.txt")]);
    pc.check(g.contains("MORE"), &format!("the edit is kept: {g}"));
    pc.end();
}

/// The moment before the connection, with a file that is only in the cloud: another name, and a new file with the old one.
#[test]
#[ignore]
fn p11d_cloud_only_renamed_and_made_anew() {
    end_after(8);
    let server = Fake::start();
    for f in ["a", "b", "c"] { server.put(&format!("k/{f}.txt"), format!("the only copy of {f}\n").as_bytes()); server.put(&format!("dir{f}/in.txt"), format!("the only copy of dir {f}\n").as_bytes()); }
    let mut pc = Pc::began(&server, &["k", "dira", "dirb", "dirc"]);
    pc.quit_and_start();
    pc.idle(20);
    app_quit(&mut pc);
    start_with(&mut pc, |pc| for f in ["a", "b", "c"] {
        pc.does(&["rename", &pc.path(&format!("k/{f}.txt")), &pc.path(&format!("k/{f}-old.txt"))]);
        pc.does(&["write", &pc.path(&format!("k/{f}.txt")), "new"]);
        pc.does(&["rename", &pc.path(&format!("dir{f}")), &pc.path(&format!("dir{f}-old"))]);
        pc.does(&["mkdir", &pc.path(&format!("dir{f}"))]);
        pc.does(&["write", &pc.path(&format!("dir{f}/in.txt")), "new"]);
    });
    pc.settle(3);
    println!("  {:?}", state().title);
    pc_show(&server);
    for f in ["a", "b", "c"] {
        for (rel, want) in [(format!("k/{f}-old.txt"), format!("the only copy of {f}")), (format!("dir{f}-old/in.txt"), format!("the only copy of dir {f}"))] {
            let g = pc.shows(&rel);
            pc.check(g.contains(&want) || server.paths().iter().any(|p| text(&server, p).is_some_and(|t| t.contains(&format!("{want}\n")))), &format!("{want:?} is somewhere: {g}"));
        }
    }
    pc.end();
}
