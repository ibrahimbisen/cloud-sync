//! What the Windows app and the Mac app agreed on, on a real Windows with the stand-in server (see engine_tests.rs): names that
//! differ only in capitals, names that Windows can't show, names that are not synced, folders with hidden files in them, and files
//! that are renamed on one side while they are changed on the other. "The Mac" is the exact requests of the Mac app (the headers as
//! in Shared/WebDAV.swift). What the block list matches is tested in blocklist.rs, for both apps with the same cases.

use super::{
    review::{app_quit, app_start, text},
    window::{ok, state},
    *,
};
use crate::ui_api::Command as Cmd;
use std::io::{BufRead, BufReader, Read, Write};

/// One request as the Mac app sends it. The status.
fn mac(server: &Fake, method: &str, rel: &str, headers: &[(&str, String)], body: &[u8]) -> u16 {
    let mut s = std::net::TcpStream::connect(server.url.trim_start_matches("http://")).unwrap();
    let mut head = format!("{method} /remote.php/dav/files/uid{} HTTP/1.1\r\nHost: x\r\nUser-Agent: CloudSync/1.0 (macOS)\r\nAuthorization: {}\r\nContent-Length: {}\r\n", dav::encode_path(rel), dav::basic("u", "p"), body.len());
    for (k, v) in headers {
        head += &format!("{k}: {v}\r\n");
    }
    s.write_all((head + "\r\n").as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let mut len = 0;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).unwrap() == 0 || h == "\r\n" {
            break;
        }
        if let Some(n) = h.strip_prefix("Content-Length: ") {
            len = n.trim().parse().unwrap();
        }
    }
    r.read_exact(&mut vec![0; len]).unwrap();
    let status = line.split(' ').nth(1).unwrap().parse().unwrap();
    println!("  mac: {method} {rel:?} -> {status}");
    status
}

fn mac_new(server: &Fake, rel: &str, body: &str) {
    let r = mac(server, "PUT", rel, &[("OC-Total-Length", body.len().to_string()), ("X-OC-Mtime", "1780000100".into()), ("If-None-Match", "*".into())], body.as_bytes());
    assert_eq!(r, 201, "the Mac makes {rel}");
}
fn mac_edit(server: &Fake, rel: &str, body: &str) {
    let etag = server.dav().stat(rel).unwrap().etag;
    let r = mac(server, "PUT", rel, &[("OC-Total-Length", body.len().to_string()), ("X-OC-Mtime", "1780000200".into()), ("If-Match", format!("\"{etag}\""))], body.as_bytes());
    assert_eq!(r, 204, "the Mac saves {rel}");
}
fn mac_move(server: &Fake, from: &str, to: &str) {
    let r = mac(server, "MOVE", from, &[("Destination", format!("{}/remote.php/dav/files/uid{}", server.url, dav::encode_path(to))), ("Overwrite", "F".into())], b"");
    assert_eq!(r, 201, "the Mac renames {from} to {to}");
}
fn mac_folder(server: &Fake, rel: &str) {
    assert_eq!(mac(server, "MKCOL", rel, &[], b""), 201, "the Mac makes the folder {rel}");
}

fn begin(files: &[&str], dirs: &[&str]) -> (Fake, Pc) {
    end_after(12);
    let server = Fake::start();
    for f in files {
        server.put(f, content(f).as_bytes());
    }
    let pc = Pc::began(&server, dirs);
    pc.idle(20);
    (server, pc)
}

fn content(f: &str) -> String {
    format!("this is {f}\n")
}

/// What the PC asked the server to do since `from`, with nothing that only reads.
fn asked(server: &Fake, from: usize) -> Vec<String> {
    server.requests()[from..].iter().filter(|r| !r.starts_with("PROPFIND") && !r.starts_with("GET")).cloned().collect()
}

/// The problem of the window whose text or title has all of this.
fn told(pc: &Pc, parts: &[&str]) {
    let all: Vec<(String, String)> = state().problems.into_iter().map(|p| (p.title, p.text)).collect();
    let hit = all.iter().any(|(title, text)| parts.iter().all(|p| title.contains(p) || text.contains(p)));
    pc.check(hit, &format!("the window says {parts:?}: {all:?}"));
}

fn finish(server: &Fake, pc: Pc) {
    pc.show_both();
    println!("  requests: {:?}", asked(server, 0));
    pc.wait(40, "nothing waits any more", || pc.waiting() == 0);
    // Nothing goes on for ever: two checks later the server was only asked for lists.
    let n = server.requests().len();
    pc.settle(2);
    let more = asked(server, n);
    pc.check(more.is_empty(), &format!("and nothing is sent again and again: {more:?}"));
    pc.check(server.requests().len() - n < 60, &format!("nor asked: {} requests", server.requests().len() - n));
    pc.end();
}

/// 6: the same name in other capitals, made on both sides at the same time.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_case_twins_on_this_pc() {
    let (server, pc) = begin(&["w/k.txt"], &["w"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("w/Photos")]);
    pc.does(&["mkdir", &pc.path("w/Photos/Sub")]);
    pc.does(&["write", &pc.path("w/Photos/win.txt"), "from windows"]);
    pc.does(&["write", &pc.path("w/Photos/Sub/deep.txt"), "deep, from windows"]);
    pc.does(&["write", &pc.path("w/Notes.txt"), "notes of windows"]);
    pc.does(&["write", &pc.path("w/Same.txt"), "the same"]);
    pc.does(&["write", &pc.path("w/Thing"), "a file here"]);
    mac_folder(&server, "w/photos");
    mac_new(&server, "w/photos/mac.txt", "from the mac");
    mac_folder(&server, "w/photos/sub");
    mac_new(&server, "w/photos/sub/deep.txt", "deep, from the mac");
    mac_new(&server, "w/notes.txt", "notes of the mac");
    mac_new(&server, "w/same.txt", "the same");
    mac_folder(&server, "w/thing");
    ok(Cmd::Resume);
    pc.settle(5);
    for d in ["w", "w/photos", "w/photos/sub", "w/thing"] {
        act(&["list", &pc.path(d)]);
    }
    pc.settle(1);
    pc.check(pc.shows("w/photos/mac.txt").contains("from the mac"), "what the Mac put into the folder is here");
    pc.check(text(&server, "w/photos/win.txt").as_deref() == Some("from windows"), "and what this PC put into it is there");
    let paths = server.paths();
    pc.check(!paths.iter().any(|p| p.starts_with("w/Photos") || p.starts_with("w/photos/Sub")), "one folder, at every level");
    pc.check(!server.has("w/Notes.txt") && !server.has("w/Same.txt") && !server.has("w/Thing"), "no name that differs only in capitals");
    let all: Vec<String> = paths.iter().filter_map(|p| text(&server, p)).collect();
    for t in ["notes of windows", "notes of the mac", "deep, from windows", "deep, from the mac", "a file here"] {
        pc.check(all.iter().filter(|a| *a == t).count() == 1, &format!("the server has {t:?} once"));
        let here = paths.iter().any(|p| text(&server, p).as_deref() == Some(t) && pc.shows(p).contains(t));
        pc.check(here, &format!("and it opens here: {t:?}"));
    }
    pc.check(all.iter().filter(|a| *a == "the same").count() == 1, "the same content is one file");

    println!("== two that are there already: one is hidden, and the window names it");
    mac_new(&server, "w/K.txt", "the Mac's other k");
    pc.settle(2);
    told(&pc, &["w/K.txt", "can\u{2019}t be shown"]);
    pc.reads("w/k.txt", &content("w/k.txt"));
    finish(&server, pc);
}

/// 7: the Mac gives an item that is here a name that Windows can't show.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_forbidden_names_on_this_pc() {
    let (server, mut pc) = begin(&["Project/a.txt", "Project/b.txt", "Project/in/c.txt", "Q.txt", "calm.txt", "del.txt", "D/x.txt", "ren.txt"], &["Project", "Project/in", "D"]);
    pc.reads("Project/a.txt", &content("Project/a.txt"));
    pc.reads("calm.txt", &content("calm.txt"));
    ok(Cmd::Pause { minutes: None });
    pc.does(&["write", &pc.path("Project/a.txt"), "a, edited on windows"]);
    pc.does(&["write", &pc.path("Project/new.txt"), "new on windows"]);
    for (from, to) in [("Project", "Project: final"), ("Q.txt", "Q?.txt"), ("calm.txt", "calm 12:30.txt"), ("del.txt", "del|.txt"), ("D", "D*"), ("ren.txt", "ren<1>.txt")] {
        mac_move(&server, from, to);
    }
    ok(Cmd::Resume);
    pc.settle(4);
    pc.check(!server.has("Project"), "one project on the server");
    pc.check(text(&server, "Project: final/a.txt").as_deref() == Some("a, edited on windows"), "with the edit");
    pc.check(text(&server, "Project: final/new.txt").as_deref() == Some("new on windows"), "and the new file");
    for f in ["Q.txt", "calm.txt", "Project/b.txt", "D/x.txt"] {
        pc.reads(f, &content(f));
    }
    told(&pc, &["Project: final", "Q?.txt", "keeps its old name here"]);
    pc.check(server.lost().is_empty() && !server.has("Q.txt") && !server.has("calm.txt"), "nothing was made again");

    println!("== after a restart everything goes on under the two names");
    app_quit(&mut pc);
    server.put("Project: final/b.txt", b"b, by another device");
    pc.does(&["write", &pc.path("Project/in/while closed.txt"), "made while closed"]);
    app_start(&mut pc);
    pc.settle(3);
    pc.check(text(&server, "Project: final/in/while closed.txt").as_deref() == Some("made while closed"), "a new file deep in it arrives");
    pc.reads("Project/b.txt", "b, by another device");
    pc.does(&["write", &pc.path("Q.txt"), "Q, edited"]);
    pc.does(&["delete", &pc.path("del.txt")]);
    pc.does(&["delete", &pc.path("D")]);
    pc.does(&["rename", &pc.path("ren.txt"), &pc.path("ren 2.txt")]);
    pc.does(&["rename", &pc.path("Project/b.txt"), &pc.path("Project/b2.txt")]);
    pc.settle(3);
    pc.check(text(&server, "Q?.txt").as_deref() == Some("Q, edited") && !server.has("Q.txt"), "an edit goes to the server's file");
    pc.check(!server.has("del|.txt") && !server.has("D*"), "a delete too");
    pc.check(server.has("ren 2.txt") && !server.has("ren<1>.txt"), "a new name given here is one for both sides");
    pc.check(server.has("Project: final/b2.txt") && !server.has("Project: final/b.txt"), "a rename in the folder");
    pc.reads("ren 2.txt", &content("ren.txt"));

    println!("== the Mac gives it a name that Windows can show; and another item gets the old name");
    mac_move(&server, "Project: final", "Project 2");
    mac_new(&server, "calm.txt", "another calm");
    pc.settle(4);
    pc.check(!pc.here("Project") && pc.shows("Project 2/a.txt").contains("a, edited on windows"), "the folder has its new name here");
    pc.check(pc.shows("calm.txt").contains("another calm"), "the server's file of that name is here");
    pc.check(text(&server, "calm 12:30.txt").as_deref() == Some(content("calm.txt").as_str()), "and the other one still there");
    pc.check(state().problems.iter().any(|p| p.text.contains("calm 12:30.txt") && !p.text.contains("Project: final")), "the list is up to date");
    finish(&server, pc);
}

/// 10: a folder is deleted here, and the server has something in it that this PC does not show.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_folder_with_hidden_items_on_this_pc() {
    let (server, pc) = begin(&["Old/a.txt", "Old2/a.txt", "Old3/a.txt", "Old4/a.txt", "Old5/a.txt", "Old5/._a.txt"], &["Old", "Old2", "Old3", "Old4"]);
    for d in ["Old", "Old2", "Old4"] {
        pc.reads(&format!("{d}/a.txt"), &content(&format!("{d}/a.txt")));
    }
    mac_new(&server, "Old/Why?.txt", "from the mac");
    for n in ["desktop.ini", "Thumbs.db", ".DS_Store", "._a.txt"] {
        mac_new(&server, &format!("Old2/{n}"), "a helper");
    }
    mac_new(&server, "Old3/Icon\r", "");
    mac_new(&server, "Old4/run.log", "a log of the mac");
    pc.settle(2);
    told(&pc, &["Old/Why?.txt"]);
    // (File Explorer moves the folder as a whole; "delete" does it file by file. Old5 was never opened.)
    let why = |d: &str| {
        let e = pc.core.st().get(d).unwrap().unwrap().e;
        pc.core.folder_delete_refusal(d, &e.id).unwrap().unwrap_err().plain()
    };
    pc.check(why("Old").contains("Why?.txt") && why("Old4").contains("run.log"), &format!("the reason has the name: {} / {}", why("Old"), why("Old4")));
    for d in ["Old", "Old2", "Old4"] {
        pc.does(&["recycle", &pc.path(d)]);
    }
    for d in ["Old3", "Old5"] {
        pc.does(&["delete", &pc.path(d)]);
    }
    pc.settle(2);
    for d in ["Old2", "Old3", "Old5"] {
        pc.check(!pc.here(d) && !server.has(d), &format!("{d} is deleted for good: what is hidden in it does not count"));
    }
    for (d, f) in [("Old", "Why?.txt"), ("Old4", "run.log")] {
        pc.check(pc.here(d) && server.has(&format!("{d}/{f}")) && server.has(&format!("{d}/a.txt")), &format!("{d} is kept"));
        pc.reads(&format!("{d}/a.txt"), &content(&format!("{d}/a.txt")));
    }
    pc.check(state().problems.iter().any(|p| p.title.contains("not deleted online")), "the window says that they are still online");
    finish(&server, pc);
}

fn put_ordinary(pc: &Pc, rel: &str) {
    let s = local_state(&pc.local(rel));
    pc.check(s.starts_with("plain"), &format!("{rel} is an ordinary item of this PC: {s}"));
}

/// 2: an item gets a name of the block list here.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_rename_to_blocked_on_this_pc() {
    let files = ["w/notes.txt", "w/online.txt", "w/site/i.txt", "w/site/deep/never.txt", "w/site/deep/er/n.txt", "w/unopened/u.txt", "w/part.txt", "node_modules/m.txt"];
    let (server, mut pc) = begin(&files, &["w", "w/site"]);
    pc.reads("w/notes.txt", &content("w/notes.txt"));
    pc.reads("w/site/i.txt", &content("w/site/i.txt"));
    pc.idle(20);
    let n = server.requests().len();
    pc.does(&["mkdir", &pc.path("w/node_modules")]);
    for (a, b) in [("w/notes.txt", "w/notes.log"), ("w/online.txt", "w/node_modules/online.txt"), ("w/site", "w/build"), ("w/unopened", "w/dist"), ("w/part.txt", "w/part.txt.part")] {
        pc.does(&["rename", &pc.path(a), &pc.path(b)]);
    }
    pc.settle(8);
    let sent = asked(&server, n);
    pc.check(sent.is_empty(), &format!("nothing is sent: {sent:?}"));
    for f in files {
        pc.check(server.has(f), &format!("the server has {f} under its old name"));
        if f != "node_modules/m.txt" {
            act(&["list", &pc.path(parent_of(f))]);
            pc.reads(f, &content(f));
        }
    }
    let both = [("w/notes.log", "w/notes.txt"), ("w/node_modules/online.txt", "w/online.txt"), ("w/build/i.txt", "w/site/i.txt"), ("w/build/deep/never.txt", "w/site/deep/never.txt"), ("w/build/deep/er/n.txt", "w/site/deep/er/n.txt"), ("w/dist/u.txt", "w/unopened/u.txt"), ("w/part.txt.part", "w/part.txt")];
    server.down(true);
    for (new, old) in both {
        put_ordinary(&pc, new);
        pc.reads(new, &content(old));
    }
    server.down(false);
    put_ordinary(&pc, "w/build/deep");
    told(&pc, &["only on this device", "w/notes.log"]);

    println!("== from now on the two have nothing to do with each other");
    let n = server.requests().len();
    pc.does(&["write", &pc.path("w/notes.log"), "edited after the rename"]);
    pc.does(&["write", &pc.path("w/build/later.txt"), "made after the rename"]);
    pc.does(&["delete", &pc.path("w/dist")]);
    pc.does(&["recycle", &pc.path("w/part.txt.part")]);
    app_quit(&mut pc);
    app_start(&mut pc);
    pc.settle(2);
    let sent = asked(&server, n);
    pc.check(sent.is_empty() && server.has("w/unopened/u.txt") && server.has("w/part.txt"), &format!("still nothing is sent: {sent:?}"));
    pc.does(&["write", &pc.path("w/notes.txt"), "the server's, edited"]);
    pc.settle(1);
    pc.check(text(&server, "w/notes.txt").as_deref() == Some("the server's, edited"), "the synced one goes on");
    pc.does(&["rename", &pc.path("w/notes.log"), &pc.path("w/notes 2.txt")]);
    pc.settle(2);
    pc.check(text(&server, "w/notes 2.txt").as_deref() == Some("edited after the rename"), "with a name that is synced it goes up as a new file");
    pc.check(!state().problems.iter().any(|p| p.text.contains("notes.log")), "and is not in the list any more");
    finish(&server, pc);
}

/// 2: the same while nothing can be sent, with more renames after it, and over a restart.
fn blocked_in_a_pause(restart: bool) {
    let files = ["w/site/i.txt", "w/site/j.txt", "w/site/in/k.txt", "w/back.txt", "w/round.txt", "w/gone.txt", "w/x.txt", "w/edit.txt"];
    let (server, mut pc) = begin(&files, &["w", "w/site", "w/site/in"]);
    pc.reads("w/edit.txt", &content("w/edit.txt"));
    pc.idle(10);
    ok(Cmd::Pause { minutes: None });
    let n = server.requests().len();
    let does = |a: &str, b: &str| pc.does(&["rename", &pc.path(a), &pc.path(b)]);
    does("w/site", "w/build");
    does("w/build/i.txt", "w/i out.txt"); // out of it again
    does("w/build/j.txt", "w/build/j2.txt"); // within it
    does("w/x.txt", "w/build/x.txt"); // into it
    does("w/back.txt", "w/back.log");
    does("w/back.log", "w/back 2.txt"); // yet another name, one that is synced
    does("w/round.txt", "w/round.log");
    does("w/round.log", "w/round.txt"); // there and back
    pc.does(&["write", &pc.path("w/edit.txt"), "edited, then renamed"]);
    does("w/edit.txt", "w/edit.log");
    if restart {
        thread::sleep(Duration::from_secs(1));
        app_quit(&mut pc);
        app_start(&mut pc);
    }
    ok(Cmd::Resume);
    pc.settle(9);
    for d in ["w", "w/site", "w/site/in"] {
        act(&["list", &pc.path(d)]);
    }
    let sent = asked(&server, n);
    pc.check(!sent.iter().any(|r| r.starts_with("DELETE")), &format!("nothing is deleted: {sent:?}"));
    pc.check(!server.paths().iter().any(|p| p.contains("build") || p.ends_with(".log")), "the server has none of the blocked names");
    for f in ["w/site/j.txt", "w/site/in/k.txt", "w/round.txt", "w/x.txt", "w/gone.txt", "w/edit.txt"] {
        pc.check(text(&server, f) == Some(content(f)), &format!("the server has {f} as it was"));
        pc.reads(f, &content(f));
    }
    for (new, old) in [("w/i out.txt", "w/site/i.txt"), ("w/back 2.txt", "w/back.txt")] {
        pc.check(text(&server, new) == Some(content(old)), &format!("{new} is on the server"));
        pc.check(!server.has(old), &format!("and not {old} besides"));
    }
    for (new, old) in [("w/build/j2.txt", "w/site/j.txt"), ("w/build/in/k.txt", "w/site/in/k.txt"), ("w/build/x.txt", "w/x.txt")] {
        put_ordinary(&pc, new);
        pc.reads(new, &content(old));
    }
    pc.reads("w/edit.log", "edited, then renamed");
    finish(&server, pc);
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_rename_to_blocked_in_a_pause_on_this_pc() {
    blocked_in_a_pause(false);
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_rename_to_blocked_with_a_restart_on_this_pc() {
    blocked_in_a_pause(true);
}

/// 2: what can't be downloaded gets its old name back, and other files go on meanwhile. And a new version of a file that is
/// renamed before it was sent.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_rename_to_blocked_not_whole_on_this_pc() {
    let (server, pc) = begin(&["w/online.txt", "w/other.txt", "w/doc.txt", "w/slow.txt"], &["w"]);
    pc.reads("w/doc.txt", &content("w/doc.txt"));
    println!("== the server does not give the content");
    server.fail_times("GET", "w/online.txt", 404, 1000);
    pc.does(&["rename", &pc.path("w/online.txt"), &pc.path("w/online.log")]);
    pc.does(&["write", &pc.path("w/other.txt"), "goes on"]);
    pc.wait(30, "another file does not wait for it", || text(&server, "w/other.txt").as_deref() == Some("goes on"));
    pc.wait(90, "it has its old name again", || pc.here("w/online.txt") && !pc.here("w/online.log"));
    told(&pc, &["online.txt was not renamed online", "could not be downloaded"]);
    server.heal();
    pc.settle(1);
    pc.reads("w/online.txt", &content("w/online.txt"));

    println!("== no connection: it waits");
    server.down(true);
    pc.does(&["rename", &pc.path("w/slow.txt"), &pc.path("w/slow.log")]);
    thread::sleep(Duration::from_secs(20));
    pc.check(pc.here("w/slow.log") && !pc.here("w/slow.txt"), "it keeps the new name meanwhile");
    server.down(false);
    pc.wait(90, "then it is only here, with its content", || local_state(&pc.local("w/slow.log")).starts_with("plain"));
    pc.sync_until(40, "and the server's comes back", || pc.here("w/slow.txt"));
    pc.reads("w/slow.log", &content("w/slow.txt"));

    println!("== a new version that was not sent gets such a name");
    server.fail_times("PUT", "w/doc.txt", 500, 1000);
    pc.does(&["replace", &pc.path("w/doc.txt"), "a new version"]);
    thread::sleep(Duration::from_secs(3));
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/doc.log")]);
    thread::sleep(Duration::from_secs(15));
    server.heal();
    pc.settle(3);
    pc.check(text(&server, "w/doc.txt") == Some(content("w/doc.txt")), "the server's is not deleted");
    pc.reads("w/doc.txt", &content("w/doc.txt"));
    pc.reads("w/doc.log", "a new version");
    finish(&server, pc);
}

/// 11: names that the server takes and never lists.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_part_files_on_this_pc() {
    let (server, pc) = begin(&["w/k.txt"], &["w"]);
    server.hide_parts();
    let n = server.requests().len();
    pc.does(&["write", &pc.path("w/model.part"), "a 3D part"]);
    pc.does(&["write", &pc.path("w/Film.FilePart"), "half a film"]);
    pc.settle(3);
    pc.check(!server.requests()[n..].iter().any(|r| r.to_lowercase().contains("part")), "the server is not asked for it at all");
    pc.reads("w/model.part", "a 3D part");
    pc.check(pc.waiting() == 0, "nothing waits");
    pc.does(&["rename", &pc.path("w/model.part"), &pc.path("w/model.stl")]);
    pc.settle(2);
    pc.check(text(&server, "w/model.stl").as_deref() == Some("a 3D part"), "with its real name it goes up");
    pc.check(!server.has("w/model.part"), "and nothing that nobody sees is on the server");
    finish(&server, pc);
}

/// 5: the Mac renames and moves files that were changed here and are not sent yet.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_edited_here_renamed_there_on_this_pc() {
    let files = ["w/a.txt", "w/c.txt", "w/m.txt", "w/n.txt", "w/r.txt", "w/gone.txt", "w/d/x.txt", "far/away/y.txt", "P/in.txt", "Q/q.txt"];
    for first in ["the check", "the upload"] {
        println!("==== {first} comes first");
        let (server, pc) = begin(&files, &["w", "w/d", "P"]);
        let edited = ["w/a.txt", "w/c.txt", "w/m.txt", "w/n.txt", "w/r.txt", "w/gone.txt", "P/in.txt"];
        edited.iter().for_each(|f| drop(pc.reads(f, &content(f))));
        pc.idle(20);
        server.down(true);
        for f in edited {
            pc.does(&[if f == "w/r.txt" { "replace" } else { "write" }, &pc.path(f), &format!("{f} edited on windows")]);
        }
        thread::sleep(Duration::from_secs(2));
        if first == "the check" {
            ok(Cmd::Pause { minutes: None });
        }
        server.down(false);
        mac_move(&server, "w/a.txt", "w/b.txt");
        mac_move(&server, "w/m.txt", "w/d/m.txt");
        mac_move(&server, "w/n.txt", "far/away/n.txt");
        mac_move(&server, "w/r.txt", "w/r2.txt");
        mac_move(&server, "w/c.txt", "w/c2.txt");
        mac_edit(&server, "w/c2.txt", "edited on the mac");
        mac_move(&server, "P", "Q/P2");
        server.remove("w/gone.txt");
        if first == "the check" {
            ok(Cmd::Resume);
        }
        pc.settle(6);
        for d in ["w/d", "far", "far/away", "Q", "Q/P2"] {
            act(&["list", &pc.path(d)]);
        }
        for (old, new) in [("w/a.txt", "w/b.txt"), ("w/m.txt", "w/d/m.txt"), ("w/n.txt", "far/away/n.txt"), ("w/r.txt", "w/r2.txt"), ("P/in.txt", "Q/P2/in.txt")] {
            let want = format!("{old} edited on windows");
            pc.check(!server.has(old) && text(&server, new).as_ref() == Some(&want), &format!("{old} is one file, {new}, with the edit"));
            pc.check(pc.shows(new).contains(&want) && !pc.here(old), &format!("and here: {new}"));
        }
        pc.check(!server.has("P"), "the folder was not made again");
        pc.check(text(&server, "w/c2.txt").as_deref() == Some("edited on the mac") && !server.has("w/c.txt"), "changed on both sides: the Mac's version has the name");
        let copy = server.paths().into_iter().find(|p| text(&server, p).as_deref() == Some("w/c.txt edited on windows"));
        pc.check(copy.as_ref().is_some_and(|c| c.starts_with("w/c2 (") && pc.here(c)), &format!("and this PC's is beside it, with the new name: {copy:?}"));
        pc.check(text(&server, "w/gone.txt").as_deref() == Some("w/gone.txt edited on windows"), "deleted there, edited here: the edit wins");
        finish(&server, pc);
    }
}

/// 5: the server is checked in the very moment in which the file here gets its new name. It is one file, with the edit.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_checked_while_a_file_follows_on_this_pc() {
    let (server, pc) = begin(&["w/r.txt", "w/k.txt"], &["w"]);
    pc.reads("w/r.txt", &content("w/r.txt"));
    pc.idle(20);
    let core = pc.core.clone();
    let (ran, seen) = std::sync::mpsc::channel();
    safety::at_the_moment("follows", "w/r2.txt", move || {
        thread::spawn(move || println!("  the check in between: {:?}", core.poll().map_err(|e| e.to_string())));
        thread::sleep(Duration::from_secs(2));
        ran.send(()).unwrap();
    });
    mac_move(&server, "w/r.txt", "w/r2.txt");
    pc.does(&["replace", &pc.path("w/r.txt"), "edited on windows"]);
    pc.check(seen.recv_timeout(Duration::from_secs(40)).is_ok(), "the upload finds the new name");
    pc.settle(3);
    pc.check(text(&server, "w/r2.txt").as_deref() == Some("edited on windows"), "the edit is under the new name");
    let files: Vec<String> = server.paths().into_iter().filter(|p| !p.ends_with('/')).collect();
    pc.check(files == ["w/k.txt", "w/r2.txt"], &format!("and there is no other file: {files:?}"));
    finish(&server, pc);
}

/// 5: the search has an end, and nothing waits for it.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_the_search_has_an_end_on_this_pc() {
    let (server, pc) = begin(&["w/a.txt", "w/b.txt", "w/c.txt", "z/k.txt"], &["w"]);
    for f in ["w/a.txt", "w/b.txt", "w/c.txt"] {
        pc.reads(f, &content(f));
    }
    pc.idle(20);
    ok(Cmd::Pause { minutes: None });
    for f in ["w/a.txt", "w/b.txt", "w/c.txt"] {
        pc.does(&["write", &pc.path(f), &format!("{f} edited")]);
    }
    pc.does(&["write", &pc.path("other.txt"), "goes on"]);
    // 600 folders that this PC does not know, and the files are gone.
    for i in 0..600 {
        server.mkdir(&format!("big/{i}"));
    }
    for f in ["w/a.txt", "w/b.txt", "w/c.txt"] {
        server.remove(f);
    }
    let n = server.requests().len();
    ok(Cmd::Resume);
    pc.wait(20, "another file goes up at once", || server.has("other.txt"));
    pc.wait(60, "the edits go up as new files", || ["w/a.txt", "w/b.txt", "w/c.txt"].iter().all(|f| text(&server, f) == Some(format!("{f} edited"))));
    let lists = server.requests()[n..].iter().filter(|r| r.starts_with("PROPFIND big/")).count();
    pc.check(lists <= 2 * FILE_SEARCH, &format!("one search for all of them, with an end: {lists} lists"));
    finish(&server, pc);
}

/// 15: links are not synced, and the window says so.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_links_are_told_on_this_pc() {
    let (server, mut pc) = begin(&["w/k.txt"], &["w"]);
    let outside = pc.base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("o.txt"), "outside").unwrap();
    let link = |pc: &Pc, rel: &str| {
        let made = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(pc.local(rel)).arg(&outside).output().unwrap();
        let said = String::from_utf8_lossy(&made.stderr).into_owned() + &String::from_utf8_lossy(&made.stdout);
        pc.check(made.status.success(), &format!("the link {rel} is made: {}", said.trim()));
    };
    link(&pc, "w/shortcut");
    link(&pc, "w/build"); // on the block list: not told
    pc.settle(2);
    told(&pc, &["w/shortcut", "link"]);
    pc.check(!server.paths().iter().any(|p| p.contains("shortcut")), "nothing of it is sent");
    app_quit(&mut pc);
    link(&pc, "second");
    app_start(&mut pc);
    pc.settle(2);
    told(&pc, &["2 links are not synced", "second", "w/shortcut"]);
    fs::remove_dir(pc.local("second")).unwrap();
    fs::remove_dir(pc.local("w/shortcut")).unwrap();
    server.put("w/new.txt", b"x");
    pc.settle(2);
    pc.check(!state().problems.iter().any(|p| p.title.contains("link")), "gone, when the links are gone");
    pc.check(outside.join("o.txt").exists(), "what they led to is as it was");
    finish(&server, pc);
}

/// The same size and the same second, with another content; and a page that both write. Nothing of it was a disagreement.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_same_size_and_time_on_this_pc() {
    let (server, pc) = begin(&["w/doc.live"], &["w"]);
    pc.reads("w/doc.live", &content("w/doc.live"));
    ok(Cmd::Pause { minutes: None });
    pc.does(&["write", &pc.path("w/vault.hc"), "AAAA windows"]);
    pc.does(&["set-time", &pc.path("w/vault.hc"), "1780000100"]);
    mac_new(&server, "w/vault.hc", "BBBB the mac");
    pc.does(&["write", &pc.path("w/doc.live"), "page edited on windows"]);
    mac_edit(&server, "w/doc.live", "data typed on the mac");
    ok(Cmd::Resume);
    pc.settle(3);
    let all: Vec<String> = server.paths().iter().filter_map(|p| text(&server, p)).collect();
    for t in ["AAAA windows", "BBBB the mac", "page edited on windows", "data typed on the mac"] {
        pc.check(all.iter().any(|a| a == t), &format!("the server has {t:?}"));
    }
    finish(&server, pc);
}

/// The Mac makes a path that is longer than old Windows programs take; and the server is emptied.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_long_path_and_server_emptied_on_this_pc() {
    let names: Vec<String> = (0..12).map(|i| format!("e/f{i}.txt")).chain(["w/k.txt".to_string()]).collect();
    let (server, pc) = begin(&names.iter().map(String::as_str).collect::<Vec<_>>(), &["w", "e"]);
    let mut dir = String::from("w");
    for i in 0..8 {
        dir = format!("{dir}/a long folder name from the mac number {i}");
        mac_folder(&server, &dir);
    }
    let f = format!("{dir}/file.txt");
    mac_new(&server, &f, "deep");
    pc.settle(2);
    let mut at = String::new();
    for part in dir.split('/') {
        at = join(&at, part);
        act(&["list", &pc.path(&at)]);
    }
    pc.check(pc.shows(&f).contains("deep"), "it opens here");
    pc.does(&["write", &pc.path(&f), "deep, edited"]);
    pc.settle(2);
    pc.check(text(&server, &f).as_deref() == Some("deep, edited"), "an edit goes up");
    pc.reads("e/f1.txt", &content("e/f1.txt"));
    server.remove("e");
    server.remove("w");
    pc.settle(3);
    pc.check(pc.here("e/f1.txt"), "of a server that is suddenly empty nothing is carried over without a question");
    finish(&server, pc);
}

/// The Mac gives a file a name that Windows can't show, and saves it, before this PC looks: it stays here, with the new content.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn agree_forbidden_name_and_new_content_on_this_pc() {
    let (server, pc) = begin(&["calm.txt", "W/in.txt"], &["W"]);
    pc.reads("calm.txt", &content("calm.txt"));
    for (from, to) in [("calm.txt", "calm 12:30.txt"), ("W/in.txt", "W/in?.txt")] {
        mac_move(&server, from, to);
        server.put(to, format!("{to}, saved on the mac").as_bytes());
    }
    pc.poll();
    pc.check(pc.here("calm.txt") && pc.here("W/in.txt"), "they are here after the first look");
    pc.settle(4);
    pc.reads("calm.txt", "calm 12:30.txt, saved on the mac");
    pc.reads("W/in.txt", "W/in?.txt, saved on the mac");
    pc.does(&["write", &pc.path("calm.txt"), "edited on windows"]);
    pc.settle(3);
    pc.check(text(&server, "calm 12:30.txt").as_deref() == Some("edited on windows") && !server.has("calm.txt"), &format!("an edit goes to it: {:?}", server.paths()));
    finish(&server, pc);
}
