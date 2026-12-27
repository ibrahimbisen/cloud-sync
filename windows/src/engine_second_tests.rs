//! Second review: probes for the new rename code.
use super::{review::{app_quit, app_start, text, texts}, window::ok, *};
use crate::ui_api::Command as Cmd;

fn begin(files: &[&str], dirs: &[&str]) -> (Fake, Pc) {
    end_after(9);
    let server = Fake::start();
    for f in files {
        server.put(f, format!("this is {f}\n").as_bytes());
    }
    let pc = Pc::began(&server, dirs);
    pc.idle(20);
    (server, pc)
}
fn end(server: &Fake, pc: Pc) {
    println!("  requests: {:?}", server.requests().into_iter().filter(|r| !r.starts_with("PROPFIND") && !r.starts_with("GET")).collect::<Vec<_>>());
    pc.end();
}

/// Something that is only online goes out of Cloud Sync, inside a new folder the server never had, or by itself.
fn out(folder: bool, wrapped: bool, paused: bool, bin: bool) {
    let (server, pc) = begin(&["w/doc.txt", "w/D/in.txt", "w/k.txt"], &["w", "w/D"]);
    if paused {
        ok(Cmd::Pause { minutes: None });
    }
    let (what, name) = if folder { ("w/D", "D") } else { ("w/doc.txt", "doc.txt") };
    let outside = pc.base.join("outside");
    let mut said = String::new();
    if wrapped {
        pc.does(&["mkdir", &pc.path("New folder")]);
        pc.does(&["rename", &pc.path(what), &pc.path(&format!("New folder/{name}"))]);
        if bin {
            said = act(&["recycle", &pc.path("New folder")]);
        } else {
            said = act(&["rename", &pc.path("New folder"), &outside.join("New folder").display().to_string()]);
        }
    } else {
        said = act(&["rename", &pc.path(what), &outside.join(name).display().to_string()]);
    }
    println!("  out: {said}");
    thread::sleep(Duration::from_secs(1));
    if paused {
        ok(Cmd::Resume);
    }
    pc.settle(3);
    thread::sleep(Duration::from_secs(20));
    pc.settle(3);
    let text_ = if folder { "this is w/D/in.txt\n" } else { "this is w/doc.txt\n" };
    let at = if wrapped { outside.join("New folder").join(name) } else { outside.join(name) };
    let at = if folder { at.join("in.txt") } else { at };
    let got = act(&["read", &at.display().to_string()]);
    let there = texts(&server, "").iter().any(|t| t == text_);
    println!("  outside: {got}; on the server: {there}: {:?}; {}", server.paths(), crate::ui_api::state().title);
    pc.check(there || got.contains(text_.trim()), &format!("the text is somewhere: server {there}, outside {got}"));
    end(&server, pc);
}
macro_rules! probe {
    ($n:ident, $e:expr) => {
        #[test]
        #[ignore = "probe"]
        fn $n() {
            $e
        }
    };
}
probe!(out_file_plain, out(false, false, false, false));
probe!(out_file_wrapped, out(false, true, false, false));
probe!(out_file_wrapped_paused, out(false, true, true, false));
probe!(out_folder_wrapped_paused, out(true, true, true, false));
probe!(out_folder_plain_paused, out(true, false, true, false));

/// D/x goes into a new folder, N gets another name, D is deleted, and then the new folder is called N.
fn between_and_deleted(closed: bool, wait: u64) {
    let (server, mut pc) = begin(&["D/x.txt", "D/y.txt", "N/n.txt", "w/k.txt"], &["D", "N", "w"]);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["mkdir", &pc.path("Tmp")]);
    pc.does(&["rename", &pc.path("D/x.txt"), &pc.path("Tmp/x.txt")]);
    pc.does(&["rename", &pc.path("N"), &pc.path("M")]);
    thread::sleep(Duration::from_millis(wait));
    if closed {
        pc.does(&["delete", &pc.path("D")]);
        thread::sleep(Duration::from_millis(1500));
        app_quit(&mut pc);
        pc.does(&["rename", &pc.path("Tmp"), &pc.path("N")]);
        app_start(&mut pc);
    } else {
        pc.does(&["rename", &pc.path("Tmp"), &pc.path("N")]);
        if wait > 2000 { thread::sleep(Duration::from_millis(wait)); }
        pc.does(&["delete", &pc.path("D")]);
    }
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.settle(5);
    pc.show_both();
    pc.check(text(&server, "N/x.txt").as_deref() == Some("this is D/x.txt\n"), &format!("the server has N/x.txt: {:?}", server.paths()));
    pc.check(text(&server, "M/n.txt").as_deref() == Some("this is N/n.txt\n"), "and M/n.txt");
    let got = pc.shows("N/x.txt");
    pc.check(got.contains("this is D/x.txt"), &format!("it opens here: {got}"));
    end(&server, pc);
}
probe!(between_deleted_closed, between_and_deleted(true, 800));
probe!(between_deleted_open, between_and_deleted(false, 800));
probe!(between_deleted_fast, between_and_deleted(false, 0));

/// Finding 1 in more shapes. 0: the folder of the old name is made again with a file of that name in it; 1: the moved item is in a
/// folder nobody told of; 2: two folders deep, the upper one renamed twice; 3: with a restart in between; 4: the app is closed.
fn finding_one(shape: u8) {
    let (server, mut pc) = begin(&["w/doc.txt", "w/Sub/x.txt", "w/Sub/T/z.txt"], &["w", "w/Sub", "w/Sub/T"]);
    if shape == 4 { app_quit(&mut pc); } else { ok(Cmd::Pause { minutes: None }); }
    let mut want = vec![("w/doc.txt", "a new document")];
    match shape {
        1 => {
            pc.does(&["mkdir", &pc.path("New")]);
            pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("New/doc.txt")]);
            pc.does(&["write", &pc.path("w/doc.txt"), "a new document"]);
            pc.does(&["rename", &pc.path("New"), &pc.path("w/Real")]);
            want.push(("w/Real/doc.txt", "this is w/doc.txt\n"));
        }
        2 => {
            pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/Sub/T/doc.txt")]);
            pc.does(&["write", &pc.path("w/doc.txt"), "a new document"]);
            pc.does(&["rename", &pc.path("w/Sub"), &pc.path("w/Sub2")]);
            pc.does(&["rename", &pc.path("w/Sub2/T"), &pc.path("T")]);
            pc.does(&["rename", &pc.path("w/Sub2"), &pc.path("Sub3")]);
            want.push(("T/doc.txt", "this is w/doc.txt\n"));
            want.push(("Sub3/x.txt", "this is w/Sub/x.txt\n"));
        }
        _ => {
            pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/Sub/doc.txt")]);
            pc.does(&["write", &pc.path("w/doc.txt"), "a new document"]);
            pc.does(&["rename", &pc.path("w/Sub"), &pc.path("w/Sub2")]);
            want.push(("w/Sub2/doc.txt", "this is w/doc.txt\n"));
            if shape == 0 {
                pc.does(&["mkdir", &pc.path("w/Sub")]);
                pc.does(&["write", &pc.path("w/Sub/doc.txt"), "another one"]);
                want.push(("w/Sub/doc.txt", "another one"));
            }
        }
    }
    thread::sleep(Duration::from_secs(1));
    if shape == 3 { pc.quit_and_start(); }
    if shape == 4 { app_start(&mut pc); } else { ok(Cmd::Resume); }
    pc.settle(5);
    pc.show_both();
    for (rel, t) in want {
        pc.check(text(&server, rel).as_deref() == Some(t), &format!("the server has {rel}: {:?}", text(&server, rel)));
        let got = pc.shows(rel);
        pc.check(got.contains(t.trim()), &format!("{rel} opens: {got}"));
    }
    end(&server, pc);
}
probe!(one_made_again, finding_one(0));
probe!(one_silent_folder, finding_one(1));
probe!(one_deep, finding_one(2));
probe!(one_restart, finding_one(3));
probe!(one_closed, finding_one(4));

/// Out of Cloud Sync and a new file with the old name; and a helper that goes with the wrong item.
probe!(saved_as_helper_then_kept, {
    // A program gives the file a helper name, writes nothing, and the user finds it under that name and moves it to another folder.
    let (server, pc) = begin(&["w/doc.txt", "w/k.txt", "v/z.txt"], &["w", "v"]);
    act(&["read", &pc.path("w/doc.txt")]);
    pc.idle(20);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("w/~WRL0001.tmp")]);
    pc.does(&["rename", &pc.path("w"), &pc.path("w2")]);
    pc.does(&["rename", &pc.path("w2/~WRL0001.tmp"), &pc.path("v/doc.txt")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.settle(5);
    pc.check(text(&server, "v/doc.txt").as_deref() == Some("this is w/doc.txt\n"), &format!("{:?}", server.paths()));
    end(&server, pc);
});

probe!(between_deleted_slow, between_and_deleted(false, 4000));

/// Not paused, the server is only slow to take the change.
probe!(out_file_wrapped_offline, {
    let (server, pc) = begin(&["w/doc.txt", "w/k.txt"], &["w"]);
    server.down(true);
    pc.does(&["mkdir", &pc.path("New folder")]);
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("New folder/doc.txt")]);
    let outside = pc.base.join("outside").join("New folder");
    pc.does(&["rename", &pc.path("New folder"), &outside.display().to_string()]);
    thread::sleep(Duration::from_secs(2));
    server.down(false);
    pc.settle(5);
    let got = act(&["read", &outside.join("doc.txt").display().to_string()]);
    let there = server.has("w/doc.txt") || server.has("New folder/doc.txt");
    pc.check(there || got.contains("this is w/doc.txt"), &format!("the text is somewhere: server {there}, outside {got}"));
    end(&server, pc);
});

/// A move into a folder where this account may only read, and the folder it came from is deleted.
probe!(refused_and_its_folder_deleted, {
    let (server, pc) = begin(&["D/x.txt", "D/y.txt", "E/e.txt"], &["D", "E"]);
    server.read_only("E", true);
    ok(Cmd::Pause { minutes: None });
    pc.does(&["rename", &pc.path("D/x.txt"), &pc.path("E/x.txt")]);
    pc.does(&["delete", &pc.path("D")]);
    thread::sleep(Duration::from_secs(1));
    ok(Cmd::Resume);
    pc.settle(5);
    pc.show_both();
    println!("  waiting {}: {}", pc.waiting(), crate::ui_api::state().title);
    pc.check(texts(&server, "").iter().any(|t| t == "this is D/x.txt\n"), &format!("the text is on the server: {:?}", server.paths()));
    pc.check(pc.waiting() == 0, "nothing waits for ever");
    end(&server, pc);
});

/// A file listed a moment ago (its NTFS id is not known yet) is renamed; a new one with its name is saved and deleted.
probe!(just_listed, {
    end_after(9);
    let server = Fake::start();
    server.put("w/doc.txt", b"this is w/doc.txt\n");
    server.put("w/k.txt", b"k");
    let pc = Pc::began(&server, &[]);
    ok(Cmd::Pause { minutes: None });
    act(&["list", &pc.path("w")]);
    pc.does(&["mkdir", &pc.path("New")]);
    pc.does(&["rename", &pc.path("w/doc.txt"), &pc.path("New/doc.txt")]);
    pc.does(&["rename", &pc.path("New"), &pc.path("Real")]);
    pc.does(&["write", &pc.path("w/doc.txt"), "a try"]);
    thread::sleep(Duration::from_secs(2));
    pc.does(&["replace", &pc.path("w/doc.txt"), "a second try"]);
    pc.does(&["delete", &pc.path("w/doc.txt")]);
    thread::sleep(Duration::from_secs(12));
    ok(Cmd::Resume);
    pc.settle(5);
    pc.check(text(&server, "Real/doc.txt").as_deref() == Some("this is w/doc.txt\n"), &format!("{:?}", server.paths()));
    let got = pc.shows("Real/doc.txt");
    pc.check(got.contains("this is w/doc.txt"), &got);
    end(&server, pc);
});

/// Out in a new folder to the Recycle Bin: what is in the bin.
probe!(out_file_wrapped_bin, out(false, true, true, true));
