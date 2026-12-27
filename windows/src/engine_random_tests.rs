//! Random changes on both sides, on a real Windows with the stand-in server (see engine_tests.rs): renames, moves, new files,
//! saves, deletes and folders that get other names, in a pause, with no server, over a restart, while the app is closed, and
//! with a second device. At the end both sides have to be equal, every file opens, and no text is gone but what was
//! deleted or replaced on purpose.
//!
//! What is done is weighted towards what went wrong before: an item gets another name or place, a new one gets its old name,
//! and then the folder above gets another name too.
//!
//! While Cloud Sync starts, and while files go up over a slow line, more of the same is done. (These have dice of their own: a
//! seed does what it did before there were any, and more.)
//!
//! What is only in the cloud stays so until after the last round. Items also leave Cloud Sync, alone or in a new folder that the
//! server never had, and a folder is deleted right after something was moved out of it. The stand-in server ends the test when
//! the last copy of a text goes that something here still needs (`needed_here`).
//!
//! `CLOUDSYNC_SEED` (1), `CLOUDSYNC_ROUNDS` (4). The seed is in the output, and a run with the same one does the same things
//! (the moments at which Windows and the server answer are not the same).

use super::{
    review::{app_quit, app_start, text},
    safety::at_the_moment,
    window::ok,
    *,
};
use crate::ui_api::Command as Cmd;

struct Dice(u64);
impl Dice {
    fn roll(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n.max(1)
    }
    fn pick<T: Clone>(&mut self, all: &[T]) -> Option<T> {
        (!all.is_empty()).then(|| all[self.roll(all.len())].clone())
    }
}

const FILES: [&str; 5] = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"];
const DIRS: [&str; 6] = ["P", "Q", "R", "S", "T", "New folder"];

/// What the user has on this disk by names alone (nothing is opened by it): the files and the folders.
fn on_disk(root: &Path) -> (Vec<String>, Vec<String>) {
    let (mut files, mut dirs, mut todo) = (vec![], vec![], vec![String::new()]);
    while let Some(d) = todo.pop() {
        let here = d.split('/').filter(|s| !s.is_empty()).fold(root.to_owned(), |p, s| p.join(s));
        for e in fs::read_dir(here).into_iter().flatten().flatten() {
            let rel = join(&d, &e.file_name().to_string_lossy());
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(rel.clone());
                todo.push(rel);
            } else {
                files.push(rel);
            }
        }
    }
    files.sort();
    dirs.sort();
    (files, dirs)
}

/// The texts, each of which is made once. One that was deleted or replaced on purpose may be gone.
#[derive(Default)]
struct Texts {
    last: usize,
    /// Text -> where it was made.
    made: BTreeMap<String, String>,
    may_go: BTreeMap<String, String>,
    /// What this PC has at a path, as the user knows it. (A copy made by the app is not in it.)
    here: BTreeMap<String, String>,
}

impl Texts {
    fn new_one(&mut self, whence: String) -> String {
        self.last += 1;
        // (Each has a length of its own: the size is a part of what is compared.)
        let t = format!("text {:04} {}", self.last, "x".repeat(self.last));
        self.made.insert(t.clone(), whence);
        t
    }
    fn goes(&mut self, text: Option<String>, why: String) {
        if let Some(t) = text {
            self.may_go.entry(t).or_insert(why);
        }
    }
    fn moved(&mut self, from: &str, to: &str) {
        let all: Vec<String> = self.here.keys().filter(|k| *k == from || k.starts_with(&format!("{from}/"))).cloned().collect();
        for k in all {
            if let Some(t) = self.here.remove(&k) {
                self.here.insert(format!("{to}{}", &k[from.len()..]), t);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// Everything runs.
    Live,
    Paused,
    /// The server answers nothing but 503.
    Offline,
    /// Paused, and Cloud Sync is started again in between.
    Restarted,
    /// Cloud Sync does not run.
    Closed,
}

struct Run {
    pc: Pc,
    server: Fake,
    dice: Dice,
    /// For what is done at the wrong moments.
    more: Dice,
    texts: Texts,
    did: Vec<String>,
    round: usize,
    /// How many items left Cloud Sync.
    out: usize,
}

impl Run {
    fn act(&mut self, args: &[&str]) -> bool {
        let full: Vec<String> = args.iter().enumerate().map(|(i, a)| if i == 0 || i == 2 && !["rename"].contains(&args[0]) { a.to_string() } else { self.pc.path(a) }).collect();
        let said = act(&full.iter().map(String::as_str).collect::<Vec<_>>());
        let short: Vec<String> = args.iter().map(|a| a.chars().take(24).collect()).collect();
        self.did.push(format!("here {}: {}", short.join(" "), said.chars().take(160).collect::<String>()));
        said.starts_with("ok ")
    }

    /// The text of the file here that the user is about to delete or replace.
    fn text_here(&self, rel: &str) -> Option<String> {
        self.texts.here.get(rel).cloned()
    }

    /// What this PC shows at `rel` right now, by its length (each text has its own). While everything runs, the version of
    /// another device can have come since the round began: the user sees it, and replaces or deletes that one.
    fn shown(&self, rel: &str) -> Option<String> {
        let size = std::fs::symlink_metadata(self.pc.local(rel)).ok().filter(|m| m.is_file())?.len();
        self.texts.made.keys().find(|t| t.len() as u64 == size).cloned()
    }

    fn rename(&mut self, from: &str, to: &str) -> bool {
        if from == to || self.pc.here(to) || to.starts_with(&format!("{from}/")) {
            return false;
        }
        let done = self.act(&["rename", from, to]);
        if done {
            self.texts.moved(from, to);
        }
        done
    }

    fn write(&mut self, how: &str, rel: &str) {
        let t = self.texts.new_one(format!("round {}: {how} {rel}", self.round));
        let (old, shown, mark) = (self.text_here(rel), self.shown(rel), self.pc.mark());
        if self.act(&[how, rel, &t]) {
            self.texts.goes(old, format!("{how} {rel}"));
            self.texts.goes(shown, format!("{how} {rel}, as it was shown"));
            // (It can have come back from the server in this very moment: Windows says which version the program opened.)
            let opened = format!("fetch_data <root>\\{} 0..", rel.replace('/', "\\"));
            let sizes = self.pc.since(mark).0.into_iter().filter_map(|l| l.strip_prefix(&opened)?.split(' ').next()?.parse::<usize>().ok());
            for size in sizes.collect::<Vec<_>>() {
                self.texts.goes(self.texts.made.keys().find(|t| t.len() == size).cloned(), format!("{how} {rel}, as it was opened"));
            }
            self.texts.here.insert(rel.into(), t);
        } else {
            // (A program that fails in the middle can have written it, or a part.)
            self.texts.goes(Some(t), "not saved".into());
        }
    }

    fn delete(&mut self, how: &str, rel: &str) {
        let below: Vec<String> = self.texts.here.keys().filter(|k| *k == rel || k.starts_with(&format!("{rel}/"))).cloned().collect();
        // (Only what is there: one that went before says nothing about this delete.)
        let below: Vec<String> = below.into_iter().filter(|k| self.pc.here(k)).collect();
        let shown: Vec<(String, Option<String>)> =
            on_disk(&self.pc.root).0.into_iter().filter(|k| k == rel || k.starts_with(&format!("{rel}/"))).map(|k| (k.clone(), self.shown(&k))).collect();
        let done = self.act(&[how, rel]);
        // Of a folder a part can be gone. That counts as deleted only when Windows says that it broke off in the middle ("The cloud
        // provider failed to acknowledge a message before the time-out expired", on a PC that is very busy).
        let whole = !self.pc.here(rel);
        // (ERROR_CLOUD_FILE_REQUEST_TIMEOUT)
        let broken_off = !done && self.did.last().is_some_and(|d| d.contains("(os error 426)"));
        if !whole && !broken_off {
            return;
        }
        for k in below.into_iter().filter(|k| whole || !self.pc.here(k)).collect::<Vec<_>>() {
            let t = self.texts.here.remove(&k);
            self.texts.goes(t, format!("{how} {rel}"));
        }
        for (_, t) in shown.into_iter().filter(|(k, _)| whole || !self.pc.here(k)) {
            self.texts.goes(t, format!("{how} {rel}, as it was shown"));
        }
    }

    /// The item leaves Cloud Sync, to another folder of the drive.
    fn leaves(&mut self, rel: &str) {
        self.out += 1;
        let to = self.pc.base.join("outside").join(format!("{} {}", self.out, rel.rsplit('/').next().unwrap_or(rel)));
        let said = act(&["rename", &self.pc.path(rel), &to.display().to_string()]);
        self.did.push(format!("here {rel} LEAVES: {}", said.chars().take(160).collect::<String>()));
        if said.starts_with("ok ") {
            // (Each text has to be there now, or on the server: see `wrong`.)
            self.texts.here.retain(|k, _| k != rel && !k.starts_with(&format!("{rel}/")));
        }
    }

    /// Something goes out, alone or in a new folder, or out of a folder that is deleted at once.
    fn out_of(&mut self) {
        std::mem::swap(&mut self.dice, &mut self.more);
        self.out_of_here();
        std::mem::swap(&mut self.dice, &mut self.more);
    }

    fn out_of_here(&mut self) {
        let (files, dirs) = on_disk(&self.pc.root);
        let what = if self.dice.roll(4) == 0 { self.dice.pick(&dirs) } else { self.dice.pick(&files) };
        let Some(what) = what.filter(|w| w != "New folder" && !w.starts_with("New folder/")) else { return };
        let name = what.rsplit('/').next().unwrap_or(&what).to_string();
        let kind = self.dice.roll(6);
        if kind == 0 {
            return self.leaves(&what);
        }
        if self.pc.here("New folder") || !self.act(&["mkdir", "New folder"]) || !self.rename(&what, &format!("New folder/{name}")) {
            return;
        }
        self.short_wait();
        let up = parent_of(&what).to_string();
        match kind {
            1 | 2 => self.leaves("New folder"),
            3 => self.delete("recycle", "New folder"),
            // The new folder gets the name that another one had, and the folder that the item came from goes.
            _ => {
                let free = self.free_dir_name(&[]);
                let other = self.dice.pick(&dirs).filter(|o| *o != up && *o != what && !o.starts_with(&format!("{what}/")) && !up.starts_with(&format!("{o}/")));
                if let (Some(other), Some(free), true) = (other, free, kind == 4) {
                    if self.rename(&other, &free) {
                        self.short_wait();
                        self.rename("New folder", &other);
                    }
                }
                self.short_wait();
                if !up.is_empty() && self.pc.here(&up) {
                    let how = if self.dice.roll(2) == 0 { "delete" } else { "recycle" };
                    self.delete(how, &up);
                }
            }
        }
    }

    fn free_dir_name(&mut self, dirs: &[String]) -> Option<String> {
        let name = self.dice.pick(&DIRS)?;
        let up = if self.dice.roll(3) == 0 { self.dice.pick(dirs)? } else { String::new() };
        let to = join(&up, name);
        (to.matches('/').count() < 3 && !self.pc.here(&to)).then_some(to)
    }

    fn short_wait(&mut self) {
        if self.dice.roll(3) == 0 {
            thread::sleep(Duration::from_millis(100 + self.dice.roll(900) as u64));
        }
    }

    /// One or two things more, by the other dice.
    fn amid(&mut self, when: &str) {
        self.did.push(when.to_string());
        std::mem::swap(&mut self.dice, &mut self.more);
        for _ in 0..1 + self.dice.roll(2) {
            self.here();
        }
        std::mem::swap(&mut self.dice, &mut self.more);
    }

    /// The next files go up slowly: programs can change them meanwhile.
    fn slow_line(&mut self) {
        self.server.line("PUT", "*", crate::fake::Line::SlowUpload(6, Duration::from_millis(250)), 6);
    }

    /// Cloud Sync starts, and the user goes on working: before Windows is connected, while the folder is looked through, or
    /// right after that.
    fn start(&mut self) {
        if self.more.roll(3) == 0 {
            return app_start(&mut self.pc);
        }
        let [begin, first, look, end] = [600, 600, 2500, 800].map(|n| Duration::from_millis(self.more.roll(n) as u64));
        at_the_moment("connected", "", move || thread::sleep(look));
        at_the_moment("looked through", "", move || thread::sleep(end));
        let pc = &mut self.pc;
        pc.core = Core::new(pc.root.clone(), pc.server.dav(), Store::open().unwrap());
        prefs::get().apply(&pc.core.dav.control);
        start_worker(pc.core.clone());
        let traced = Traced { inner: Filter::new(pc.core.clone()), trace: pc.trace.clone(), root: pc.root.clone() };
        let (core, root) = (pc.core.clone(), pc.root.clone());
        let starts = thread::spawn(move || {
            thread::sleep(begin);
            let conn = connect(&core, || Session::new().connect(&root, traced)).expect("connect the sync root");
            conn.filter().inner.state_changed(StateWatchEvent::Changed(vec![root.clone()]));
            conn
        });
        thread::sleep(first);
        self.amid("WHILE IT STARTS");
        self.pc.conn = Some(starts.join().unwrap());
        self.pc.show_in_app();
    }

    /// One thing that the user does, or a few that belong together.
    fn here(&mut self) {
        let (files, dirs) = on_disk(&self.pc.root);
        let some_file = |d: &mut Dice| d.pick(&files);
        match self.dice.roll(20) {
            // An item goes elsewhere, a new one gets its old name, and the folder of one of them gets another name.
            0..=5 => {
                let (Some(from), Some(dir), Some(name)) = (some_file(&mut self.dice), self.dice.pick(&dirs), self.dice.pick(&FILES)) else { return };
                let to = if self.dice.roll(2) == 0 { join(parent_of(&from), name) } else { join(&dir, name) };
                if !self.rename(&from, &to) {
                    return;
                }
                self.short_wait();
                match self.dice.roll(4) {
                    0 | 1 => self.write("write", &from),
                    2 => {
                        self.write("write", &from);
                        self.short_wait();
                        self.delete("delete", &from);
                    }
                    _ => {}
                }
                self.short_wait();
                if self.dice.roll(3) > 0 {
                    let of = if self.dice.roll(3) > 0 { parent_of(&to) } else { parent_of(&from) }.to_string();
                    if let Some(new) = self.free_dir_name(&[]).filter(|_| !of.is_empty()) {
                        self.rename(&of, &new);
                    }
                } else if let Some(third) = self.dice.pick(&FILES) {
                    self.rename(&to, &join(parent_of(&to), third));
                }
            }
            6 | 7 => {
                let (Some(d), Some(new)) = (self.dice.pick(&dirs), self.free_dir_name(&dirs)) else { return };
                self.rename(&d, &new);
            }
            // "New folder", something is moved into it, and it gets its real name.
            8 | 9 => {
                if self.pc.here("New folder") || !self.act(&["mkdir", "New folder"]) {
                    return;
                }
                let what = if self.dice.roll(3) == 0 { self.dice.pick(&dirs) } else { some_file(&mut self.dice) };
                if let Some(what) = what.filter(|w| w != "New folder") {
                    let to = join("New folder", what.rsplit('/').next().unwrap_or(&what));
                    self.rename(&what, &to);
                }
                self.short_wait();
                if let Some(new) = self.free_dir_name(&[]) {
                    self.rename("New folder", &new);
                }
            }
            10 | 11 => {
                let (Some(d), Some(name)) = (self.dice.pick(&dirs), self.dice.pick(&FILES)) else { return };
                self.write("write", &join(&d, name));
            }
            12..=14 => {
                let (Some(f), Some(how)) = (some_file(&mut self.dice), self.dice.pick(&["replace", "word-save", "replace-file", "resave"])) else { return };
                self.write(how, &f);
                if self.dice.roll(4) == 0 {
                    self.short_wait();
                    self.delete("delete", &f);
                }
            }
            15 | 16 => {
                let (Some(f), Some(how)) = (some_file(&mut self.dice), self.dice.pick(&["delete", "recycle"])) else { return };
                self.delete(how, &f);
            }
            17 if dirs.len() > 3 => {
                let Some(d) = self.dice.pick(&dirs) else { return };
                // (Only a folder that was opened here: what is in another one the user has not seen.)
                self.delete("recycle", &d);
            }
            18 => {
                let Some(new) = self.free_dir_name(&dirs) else { return };
                self.act(&["mkdir", &new]);
            }
            _ => {
                let Some(f) = some_file(&mut self.dice) else { return };
                self.act(&["read", &f]);
            }
        }
    }

    /// Another device does something, by what the server has.
    fn there(&mut self) {
        let all = self.server.paths();
        let files: Vec<String> = all.iter().filter(|p| !p.ends_with('/')).cloned().collect();
        let dirs: Vec<String> = all.iter().filter(|p| p.ends_with('/') && p.len() > 1).map(|p| p.trim_end_matches('/').to_string()).collect();
        let what = match self.dice.roll(6) {
            0 | 1 => {
                let Some(f) = self.dice.pick(&files) else { return };
                let old = text(&self.server, &f);
                self.texts.goes(old, format!("another device saves {f}"));
                let t = self.texts.new_one(format!("round {}: another device saves {f}", self.round));
                self.server.put(&f, t.as_bytes());
                format!("saves {f}")
            }
            2 => {
                let (Some(d), Some(n)) = (self.dice.pick(&dirs), self.dice.pick(&FILES)) else { return };
                let f = join(&d, n);
                if self.server.has(&f) {
                    return;
                }
                let t = self.texts.new_one(format!("round {}: another device makes {f}", self.round));
                self.server.put(&f, t.as_bytes());
                format!("makes {f}")
            }
            3 => {
                let (Some(f), Some(d), Some(n)) = (self.dice.pick(&files), self.dice.pick(&dirs), self.dice.pick(&FILES)) else { return };
                let to = join(&d, n);
                if self.server.has(&to) || !self.server.rename(&f, &to) {
                    return;
                }
                format!("renames {f} to {to}")
            }
            4 => {
                let (Some(d), Some(n)) = (self.dice.pick(&dirs), self.dice.pick(&DIRS)) else { return };
                if self.server.has(n) || !self.server.rename(&d, n) {
                    return;
                }
                format!("renames the folder {d} to {n}")
            }
            _ => {
                let Some(f) = self.dice.pick(&files) else { return };
                let old = text(&self.server, &f);
                self.texts.goes(old, format!("another device deletes {f}"));
                self.server.remove(&f);
                format!("deletes {f}")
            }
        };
        self.did.push(format!("ANOTHER DEVICE {what}"));
    }

    /// What is wrong after everything had its time; nothing when all is well.
    fn wrong(&self) -> Vec<String> {
        for d in self.server.paths().iter().filter(|p| p.ends_with('/') && p.len() > 1) {
            if self.pc.here(d.trim_end_matches('/')) {
                act(&["list", &self.pc.path(d.trim_end_matches('/'))]);
            }
        }
        let (files, dirs) = on_disk(&self.pc.root);
        let here: BTreeSet<String> = files.iter().cloned().chain(dirs.iter().map(|d| format!("{d}/"))).collect();
        let there: BTreeSet<String> = self.server.paths().into_iter().filter(|p| p.len() > 1).collect();
        let mut wrong: Vec<String> = here.difference(&there).map(|p| format!("{p} is here and not on the server")).collect();
        wrong.extend(there.difference(&here).map(|p| format!("{p} is on the server and not here")));
        let texts: BTreeMap<String, String> = there.iter().filter(|p| !p.ends_with('/')).filter_map(|p| Some((p.clone(), text(&self.server, p)?))).collect();
        let mut kept: BTreeSet<String> = texts.values().cloned().collect();
        let outside = self.pc.base.join("outside");
        kept.extend(on_disk(&outside).0.iter().filter_map(|f| std::fs::read_to_string(f.split('/').fold(outside.clone(), |p, n| p.join(n))).ok()));
        wrong.extend(self.server.lost().into_iter().map(|l| format!("LAST COPY {l}")));
        for (t, whence) in self.texts.made.iter().filter(|(t, _)| !kept.contains(*t) && !self.texts.may_go.contains_key(*t)) {
            wrong.push(format!("LOST {:?} ({whence})", &t[..9]));
        }
        if self.pc.waiting() > 0 {
            wrong.push(format!("{} changes still wait", self.pc.waiting()));
        }
        wrong
    }

    /// Every file opens, with the text that the server has.
    fn opens(&self) -> Vec<String> {
        let files: Vec<String> = self.server.paths().into_iter().filter(|p| !p.ends_with('/')).collect();
        let bad = |f: &String| {
            let (want, got) = (text(&self.server, f)?, act(&["read", &self.pc.path(f)]));
            let first: String = want.chars().take(120).collect();
            (got != format!("ok {} bytes: {first:?}", want.len())).then(|| format!("{f} does not open with {:?}: {}", &want[..9.min(want.len())], got.chars().take(90).collect::<String>()))
        };
        files.iter().filter_map(bad).collect()
    }
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it with some seeds"]
fn random_changes_on_this_pc() {
    let number = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let (seed, rounds) = (number("CLOUDSYNC_SEED", 1), number("CLOUDSYNC_ROUNDS", 4) as usize);
    println!("SEED {seed}, {rounds} rounds");
    end_after(10 + 4 * rounds as u64);
    let server = Fake::start();
    ONLY_INSIDE.store(true, Ordering::Relaxed);
    let mut texts = Texts::default();
    for dir in ["P", "Q", "P/R"] {
        for f in &FILES[..3] {
            let t = texts.new_one("the start".into());
            server.put(&join(dir, f), t.as_bytes());
        }
    }
    let pc = Pc::began(&server, &["P", "Q", "P/R"]);
    let mut run = Run { pc, server: server.clone(), dice: Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1), more: Dice(seed.wrapping_mul(0xD6E8_FEB8_6659_FD93) | 1), texts, did: vec![], round: 0, out: 0 };
    for round in 1..=rounds {
        run.round = round;
        run.did.clear();
        run.texts.here = server.paths().into_iter().filter(|p| !p.ends_with('/')).filter_map(|p| Some((p.clone(), text(&server, &p)?))).collect();
        let mode = [Mode::Live, Mode::Paused, Mode::Paused, Mode::Offline, Mode::Restarted, Mode::Closed][run.dice.roll(6)];
        println!("== seed {seed}, round {round}: {mode:?}");
        match mode {
            Mode::Paused | Mode::Restarted => drop(ok(Cmd::Pause { minutes: None })),
            Mode::Offline => server.down(true),
            Mode::Closed => app_quit(&mut run.pc),
            Mode::Live => {}
        }
        if mode == Mode::Live && run.more.roll(2) == 0 {
            run.did.push("A SLOW LINE".into());
            run.slow_line();
        }
        for step in 0..2 + run.dice.roll(4) {
            // (With everything running a second device is a matter of luck, and its changes are not lost but unseen.)
            if mode != Mode::Live && run.dice.roll(4) == 0 {
                run.there();
            } else {
                run.here();
            }
            if run.more.roll(3) == 0 {
                run.out_of();
            }
            run.short_wait();
            if mode == Mode::Restarted && (step == 1 || run.dice.roll(5) == 0) {
                thread::sleep(Duration::from_millis(900));
                app_quit(&mut run.pc);
                run.did.push("RESTART".into());
                run.start();
            }
        }
        thread::sleep(Duration::from_millis(run.dice.roll(1200) as u64));
        match mode {
            Mode::Paused | Mode::Restarted => drop(ok(Cmd::Resume)),
            Mode::Offline => server.down(false),
            Mode::Closed => run.start(),
            Mode::Live => {}
        }
        if run.more.roll(3) == 0 {
            run.slow_line();
            thread::sleep(Duration::from_millis(run.more.roll(1500) as u64));
            run.amid("WHILE IT IS SENT OVER A SLOW LINE");
        }
        let mut wrong = vec![];
        for wait in [2, 3, 3, 15, 35] {
            run.pc.settle(2);
            wrong = run.wrong();
            if wrong.is_empty() || !server.lost().is_empty() {
                break;
            }
            thread::sleep(Duration::from_secs(wait));
        }
        // (Only now: what was opened is on this disk, and can't be lost by a mistake any more.)
        if wrong.is_empty() && round == rounds {
            wrong = run.opens();
        }
        if !wrong.is_empty() {
            run.pc.show_both();
            run.did.iter().for_each(|d| println!("RANDOM seed {seed} round {round} {mode:?}: {d}"));
            wrong.iter().for_each(|w| println!("RANDOM-WRONG seed {seed} round {round} {mode:?}: {w}"));
            run.pc.check(false, &format!("seed {seed}, round {round} ({mode:?}) ends well"));
            break;
        }
    }
    println!("SEED {seed}: done");
    run.pc.end();
}
