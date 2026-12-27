//! What this app removes on this PC itself is no delete by the user (`RemovedHere`), and a move into a folder that the server has in
//! other capitals. On a real Windows with the stand-in server (see engine_tests.rs).

use super::{safety::at_the_moment, *};

/// What was asked for, but for what only reads.
fn asked(server: &Fake, from: usize) -> Vec<String> {
    server.requests()[from..].iter().filter(|r| !r.starts_with("PROPFIND") && !r.starts_with("GET") && !r.starts_with("HEAD")).cloned().collect()
}

/// Another device moves a folder; the removal here takes longer than 10 s.
fn slow_removal(moved: bool) {
    end_after(8);
    let server = Fake::start();
    for f in ["A/a1.txt", "A/a2.txt", "A/a3.txt", "A/z.txt", "B/other.txt"] {
        server.put(f, f.as_bytes());
    }
    let pc = Pc::began(&server, &["A"]);
    pc.idle(20);
    let from = server.requests().len();
    if moved {
        server.rename("A", "B/A");
    } else {
        server.remove("A");
    }
    at_the_moment("before the disk removal", "z.txt", || {
        println!("== the removal is slow here");
        thread::sleep(Duration::from_secs(30));
        println!("== and goes on");
    });
    pc.poll();
    pc.idle(40);
    println!("== asked: {:?}", asked(&server, from));
    println!("== server: {:?}", server.paths());
    if moved {
        for f in ["B/A/a1.txt", "B/A/a2.txt", "B/A/a3.txt", "B/A/z.txt"] {
            pc.check(server.has(f), &format!("the server still has {f}"));
        }
    }
    pc.check(!asked(&server, from).iter().any(|r| r.starts_with("DELETE")), "no delete was sent");
    pc.end();
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn removed_here_moved_online_slowly_on_this_pc() {
    slow_removal(true);
}

#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn removed_here_deleted_online_slowly_on_this_pc() {
    slow_removal(false);
}

/// A new folder in other capitals than the server's (which is not shown here yet), and a synced file moved into it.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn removed_here_moved_into_a_twin_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    server.put("x.txt", b"x\n");
    server.put("k.txt", b"k\n");
    let pc = Pc::began(&server, &[]);
    pc.idle(20);
    pc.reads("x.txt", "x\n");
    server.put("sub/old.txt", b"old\n");
    pc.does(&["mkdir", &pc.path("SUB")]);
    pc.does(&["rename", &pc.path("x.txt"), &pc.path("SUB/x.txt")]);
    pc.settle(4);
    pc.show_both();
    println!("== server: {:?}", server.paths());
    let tops: Vec<String> = server.paths().into_iter().filter(|p| p.eq_ignore_ascii_case("sub/")).collect();
    pc.check(tops.len() == 1, &format!("one folder on the server: {tops:?}"));
    pc.check(server.has("sub/x.txt") && !server.has("x.txt") && pc.waiting() == 0, "the move arrived in it");
    println!("== and something new under the old name");
    pc.does(&["write", &pc.path("SUB/new.txt"), "new"]);
    pc.does(&["rename", &pc.path("k.txt"), &pc.path("SUB/k.txt")]);
    pc.settle(3);
    pc.check(server.has("sub/new.txt") && server.has("sub/k.txt") && pc.waiting() == 0, &format!("arrive too: {:?}", server.paths()));
    pc.end();
}

/// Another device gives a folder a new name beside the old one; the removal here is slow.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn removed_here_renamed_online_slowly_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    for f in ["A/a1.txt", "A/a2.txt", "A/z.txt", "B/other.txt"] {
        server.put(f, f.as_bytes());
    }
    let pc = Pc::began(&server, &["A"]);
    pc.idle(20);
    let from = server.requests().len();
    server.rename("A", "C");
    at_the_moment("before the disk removal", "z.txt", || {
        println!("== slow");
        thread::sleep(Duration::from_secs(30));
    });
    pc.poll();
    pc.idle(40);
    println!("== asked: {:?}", asked(&server, from));
    println!("== server: {:?}", server.paths());
    pc.check(!asked(&server, from).iter().any(|r| r.starts_with("DELETE")), "no delete was sent");
    pc.end();
}

/// The same with nothing slowed down: some files, and a folder with many below it.
#[test]
#[ignore = "by hand: R6_DIRS folders with 2,000 files each, takes minutes"]
fn by_hand_a_very_large_folder_moved_online() {
    end_after(20);
    let dirs: usize = std::env::var("R6_DIRS").ok().and_then(|n| n.parse().ok()).unwrap_or(20);
    let server = Fake::start();
    for i in 0..5 {
        server.put(&format!("A/a{i}.txt"), format!("loose {i}").as_bytes());
    }
    for d in 0..dirs {
        for i in 0..2000 {
            server.put(&format!("A/big/d{d:02}/f{i:04}.txt"), b"x");
        }
    }
    server.put("B/other.txt", b"x");
    let t = Instant::now();
    let pc = Pc::began(&server, &["A", "A/big"]);
    for d in 0..dirs {
        act(&["list", &pc.path(&format!("A/big/d{d:02}"))]);
    }
    pc.idle(120);
    println!("== ready after {:?}, rows {}", t.elapsed(), pc.core.st().count().unwrap());
    let from = server.requests().len();
    server.rename("A", "B/A");
    let t = Instant::now();
    pc.poll();
    println!("== the check took {:?}", t.elapsed());
    pc.idle(60);
    println!("== asked: {:?}", asked(&server, from).into_iter().take(20).collect::<Vec<_>>());
    for i in 0..5 {
        pc.check(server.has(&format!("B/A/a{i}.txt")), &format!("the server still has a{i}.txt"));
    }
    pc.end();
}

/// A file that this app removed is back with the next check, and the user deletes it then, without Windows telling so: that one
/// counts. And while the app removes a folder, nothing else that the user deletes is lost sight of.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn removed_here_and_deleted_by_the_user_later_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    for f in ["A/a1.txt", "A/z.txt", "B/other.txt", "C/mine.txt"] {
        server.put(f, f.as_bytes());
    }
    let pc = Pc::began(&server, &["A", "B", "C"]);
    pc.idle(20);
    server.rename("A/a1.txt", "B/a1.txt");
    pc.poll();
    pc.wait(20, "it is here at its new place", || pc.here("B/a1.txt") && !pc.here("A/a1.txt"));
    pc.idle(20);
    // The user's delete in the middle of a slow removal.
    let mine = pc.path("C/mine.txt");
    at_the_moment("before the disk removal", "z.txt", move || {
        act(&["delete", &mine]);
        thread::sleep(Duration::from_secs(15));
    });
    server.remove("A");
    pc.poll();
    // Written beside, replaced, deleted: Windows tells nothing of the old file.
    pc.does(&["replace", &pc.path("B/a1.txt"), "new version"]);
    pc.does(&["delete", &pc.path("B/a1.txt")]);
    pc.settle(4);
    pc.check(!server.has("C/mine.txt"), "the delete by the user arrived");
    pc.check(!server.has("B/a1.txt") && !pc.here("B/a1.txt"), &format!("and the one of the file that was moved: {:?}", server.paths()));
    pc.check(server.has("B/other.txt"), "nothing else went");
    pc.end();
}

/// The second lock: a file is nowhere here, no program was seen to delete it, and another device has moved its folder meanwhile. The
/// server keeps it at its new place, and it comes back here.
#[test]
#[ignore = "registers a sync root on this PC; the Windows workflow runs it"]
fn removed_here_a_guess_deletes_nothing_at_another_place_on_this_pc() {
    end_after(8);
    let server = Fake::start();
    for f in ["W/f.txt", "W/g.txt", "V/h.txt"] {
        server.put(f, f.as_bytes());
    }
    let pc = Pc::began(&server, &["W", "V"]);
    pc.idle(20);
    server.rename("W", "W2");
    let from = server.requests().len();
    for (f, folder) in [("W/f.txt", "W"), ("V/h.txt", "V")] {
        let row = pc.row(f).unwrap();
        // As `send_nowhere` does it.
        fs::remove_file(pc.local(f)).unwrap();
        pc.core.delete_remote(f, &row.e.id, row.local_id, true).unwrap();
        println!("== {folder}: {:?}", asked(&server, from));
    }
    pc.check(!asked(&server, from).iter().any(|r| r.starts_with("DELETE") && r.contains("f.txt")), "no delete was sent for the one that was moved");
    pc.check(!server.has("V/h.txt"), "the other one, which is where this PC had it, is deleted");
    pc.check(server.has("W2/f.txt"), &format!("the moved one stays: {:?}", server.paths()));
    pc.end();
}
