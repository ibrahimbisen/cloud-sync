//! Which waiting file or folder is synced next, and how many at once.
//!
//! There are two lanes. The upload lane looks at what changed here and sends it (up to `UPLOADS_AT_ONCE` at a time);
//! the download lane fetches files that are kept on this device (up to `DOWNLOADS_AT_ONCE`). Neither waits for the
//! other. The rules, for both together:
//!
//! - One path is never worked on twice at the same time. A path that changes again while it is worked on waits, and
//!   is looked at once more after that.
//! - Two paths of which one is inside the other are never worked on at the same time: a new folder is made on the
//!   server before what is in it goes up. A folder that the server has already is no part of this: nothing in it
//!   waits for it, and it waits for nothing in it.
//! - Deletes and renames (queue.rs) wait for the work on the paths they have to do with, and the other way round.
//!   They do not wait for anything else.
//! - A path that failed waits 30 s. When the server as a whole can't be reached or refuses the sign-in, one path at
//!   a time is tried, after longer and longer waits.
//!
//! Before, there was one line: a big upload held back every other upload, every delete and rename, and a big file
//! to keep on this device held back all of them.
//!
//! No Windows call in here, so it is tested on every OS.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    names::next_wait,
    queue::{key, related},
};

/// As many as Cloud Sync 1.0.1 sent.
pub const UPLOADS_AT_ONCE: usize = 8;
/// Of these, at most this many big files (sent in pieces of 16 MB): the small ones pass them.
pub const LARGE_UPLOADS_AT_ONCE: usize = 2;
pub const DOWNLOADS_AT_ONCE: usize = 2;

/// How long a path waits after a failure of its own.
const AFTER_FAILURE: Duration = Duration::from_secs(30);
/// The longest wait of a path that fails for a reason that takes the user to change (see `Outcome::Failed`).
const LONGEST: Duration = Duration::from_secs(32 * 60);
/// How often the new version of a file that is open in a program is tried to be put in place, a second apart.
/// After that the regular check of the server sees to it.
const REFRESH_TRIES: u8 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Upload,
    Download,
}

/// What there is to do for a path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Todo {
    /// Look at it, and send what changed here.
    pub sync: bool,
    /// Its version here is known to be out of date: get the server's.
    pub refresh: bool,
    /// Download it ("Always keep on this device").
    pub download: bool,
    /// It is a folder that the server has already.
    pub known_folder: bool,
}

impl Todo {
    pub const SYNC: Todo = Todo { sync: true, refresh: false, download: false, known_folder: false };
    pub const REFRESH: Todo = Todo { sync: false, refresh: true, download: false, known_folder: false };
    pub const KNOWN_FOLDER: Todo = Todo { sync: true, refresh: false, download: false, known_folder: true };

    fn lane(self) -> Lane {
        if self.sync || self.refresh { Lane::Upload } else { Lane::Download }
    }
}

#[derive(Debug)]
pub struct Job {
    pub path: PathBuf,
    pub todo: Todo,
    key: String,
}

/// What became of a job.
#[derive(Debug)]
pub enum Outcome {
    Done,
    /// It is synced, and its content (so many bytes) is still to be downloaded (it is kept on this device).
    Download(u64),
    /// Not yet (open in a program, a rename on its way): again after this time.
    Later(Duration),
    /// `server_down`: for a reason that is the same for every path (no connection, sign-in refused). `slow`: trying
    /// again soon is of no use (the server is full): the waits get longer.
    Failed { why: String, server_down: bool, slow: bool },
}

struct Waiting {
    path: PathBuf,
    todo: Todo,
    due: Instant,
    refresh_tries: u8,
    /// It was worked on before: there is something to do for it, not only something to look at.
    seen: bool,
    known: Known,
    /// Its place in `Lanes::known`.
    place: u64,
}

/// What a file is like: its size and the time of its last change. Another one: it was changed since.
pub type Stamp = (u64, i64);

/// What is known of the work for a path.
#[derive(Debug, Clone, Copy)]
struct Known {
    /// So many bytes are to be sent or downloaded. None: nobody knows yet whether there is anything to do.
    bytes: Option<u64>,
    since: Instant,
    /// The last try failed, and not because of the server as a whole.
    failed: bool,
    stamp: Option<Stamp>,
}

/// A change that waits, for the window.
#[derive(Debug, Clone)]
pub struct Shown {
    pub path: PathBuf,
    pub since: Instant,
}

struct Running {
    lane: Lane,
    refresh_tries: u8,
    known_folder: bool,
    known: Known,
}

/// Every waiting path is in `waiting`, and its key is in `held` or in the line of its lane. (A key may also be left
/// over in a line it no longer belongs to: `take` drops it.)
#[derive(Default)]
pub struct Lanes {
    waiting: HashMap<String, Waiting>,
    /// Looked at again at the next `tick`.
    held: Vec<String>,
    uploads: VecDeque<String>,
    downloads: VecDeque<String>,
    /// What is worked on now, by its key.
    running: HashMap<String, Running>,
    /// How many of the waiting are not `seen`.
    unseen: usize,
    /// The files that are to be sent or downloaded for certain, in the order in which they came. Like the sums below it
    /// is kept up with each change: nothing here is counted anew when somebody asks.
    known: BTreeMap<u64, String>,
    last_place: u64,
    /// How many of them did not fail, and their bytes.
    files: usize,
    bytes: u64,
    /// How many of the waiting are to get the server's version.
    refreshes: usize,
    /// The last failure of each path, until it works, how often it failed, and what the file was like then.
    errors: HashMap<String, (String, u32, Option<Stamp>)>,
    down_wait: Duration,
    down_until: Option<Instant>,
}

impl Lanes {
    pub fn new() -> Lanes {
        Lanes::default()
    }

    /// Something is to be done for `path`, from the next `tick` on.
    pub fn add(&mut self, path: PathBuf, todo: Todo, now: Instant) {
        self.add_file(path, todo, None, now);
    }

    /// The same for a file of which so many bytes are to be sent.
    pub fn add_file(&mut self, path: PathBuf, todo: Todo, bytes: Option<u64>, now: Instant) {
        self.put(key(&path.to_string_lossy()), path, todo, now, 0, false, Known { bytes, since: now, failed: false, stamp: None });
    }

    /// The same for a file that has something to send: so many bytes. One that failed and was changed since does not wait
    /// for the next try. (A folder is looked through again whenever something in it changes: that a file is seen again
    /// says nothing by itself.)
    ///
    /// Before, the file that had been too large for the server, and was made smaller, waited up to half an hour more.
    pub fn add_changed(&mut self, path: PathBuf, bytes: u64, stamp: Stamp, now: Instant) {
        self.put(key(&path.to_string_lossy()), path, Todo::SYNC, now, 0, false, Known { bytes: Some(bytes), since: now, failed: false, stamp: Some(stamp) });
    }

    /// Adds a waiting path to the sums, or takes it out of them.
    fn count(&mut self, key: &str, more: bool) {
        let Some(w) = self.waiting.get(key) else { return };
        let one = |n: usize| if more { n + 1 } else { n - 1 };
        if w.todo.refresh {
            self.refreshes = one(self.refreshes);
        }
        let Some(bytes) = w.known.bytes else { return };
        if more {
            self.known.insert(w.place, key.to_string());
        } else {
            self.known.remove(&w.place);
        }
        if !w.known.failed {
            self.files = one(self.files);
            self.bytes = if more { self.bytes + bytes } else { self.bytes - bytes };
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn put(&mut self, key: String, path: PathBuf, todo: Todo, due: Instant, refresh_tries: u8, seen: bool, known: Known) {
        self.count(&key, false);
        if let Some(w) = self.waiting.get_mut(&key) {
            // (Of what is new and what a job gives back, the new one counts.)
            let bytes = if seen { w.known.bytes.or(known.bytes) } else { known.bytes.or(w.known.bytes) };
            let failed = w.known.failed || known.failed;
            // What the file is like now, and what it was like when it failed.
            let (now, then) = if seen { (w.known.stamp, known.stamp) } else { (known.stamp, self.errors.get(&key).and_then(|e| e.2)) };
            let changed = now.is_some() && now != then && self.errors.contains_key(&key);
            w.known = Known { bytes, since: w.known.since.min(known.since), failed: failed && !changed, stamp: now.or(then) };
            if seen && !w.seen {
                w.seen = true;
                self.unseen -= 1;
            }
            let lane = w.todo.lane();
            w.path = path; // (the letter case may have changed)
            w.todo = Todo {
                sync: w.todo.sync || todo.sync,
                refresh: w.todo.refresh || todo.refresh,
                download: w.todo.download || todo.download,
                known_folder: w.todo.known_folder && todo.known_folder,
            };
            if changed {
                self.errors.remove(&key);
                w.due = if seen { w.due } else { due };
            } else {
                w.due = w.due.max(due);
            }
            let moved = w.todo.lane() != lane;
            self.count(&key, true);
            if moved {
                self.held.push(key);
            }
            return;
        }
        self.unseen += !seen as usize;
        self.last_place += 1;
        self.waiting.insert(key.clone(), Waiting { path, todo, due, refresh_tries, seen, known, place: self.last_place });
        self.count(&key, true);
        self.held.push(key);
    }

    /// The user asks for it: tried at the next `tick`, however long it was to wait.
    pub fn retry(&mut self, path: PathBuf, now: Instant) {
        let key = key(&path.to_string_lossy());
        self.errors.remove(&key);
        match self.waiting.get_mut(&key) {
            Some(w) => w.due = now,
            None => self.add(path, Todo::SYNC, now),
        }
    }

    /// While Cloud Sync is paused only this is done: a file that a program tries to open gets the version that the
    /// server has now. What else there is to do for it waits.
    pub fn take_refresh(&mut self, now: Instant) -> Option<Job> {
        if self.refreshes == 0 || self.down_until.is_some_and(|t| now < t) || self.running.len() >= UPLOADS_AT_ONCE {
            return None;
        }
        let ready = |(k, w): &(&String, &Waiting)| w.todo.refresh && w.due <= now && !self.in_the_way(k, w.todo);
        let key = self.waiting.iter().find(ready)?.0.clone();
        self.count(&key, false);
        let w = self.waiting.get_mut(&key)?;
        w.todo.refresh = false;
        let (path, refresh_tries, known) = (w.path.clone(), w.refresh_tries, Known { bytes: None, ..w.known });
        if w.todo.sync || w.todo.download {
            self.count(&key, true);
            self.held.push(key.clone());
        } else {
            self.unseen -= !w.seen as usize;
            self.waiting.remove(&key);
        }
        self.running.insert(key.clone(), Running { lane: Lane::Upload, refresh_tries, known_folder: false, known });
        Some(Job { path, todo: Todo::REFRESH, key })
    }

    /// Twice a second: what was held back may be tried again, and what is new is taken up.
    pub fn tick(&mut self, now: Instant) {
        for key in std::mem::take(&mut self.held) {
            match self.waiting.get(&key) {
                None => {}
                Some(w) if w.due > now => self.held.push(key),
                Some(w) => match w.todo.lane() {
                    Lane::Upload => self.uploads.push_back(key),
                    Lane::Download => self.downloads.push_back(key),
                },
            }
        }
    }

    /// The next job of the lane, or None. `blocked`: a delete or rename that waits has to do with the path.
    /// The caller gives it back with `done`.
    pub fn take(&mut self, lane: Lane, now: Instant, blocked: impl Fn(&Path) -> bool) -> Option<Job> {
        let limit = match (lane, self.down_until) {
            (_, Some(until)) if now < until || !self.running.is_empty() => return None,
            (Lane::Upload, _) => UPLOADS_AT_ONCE,
            (Lane::Download, _) => DOWNLOADS_AT_ONCE,
        };
        if self.running.values().filter(|r| r.lane == lane).count() >= limit {
            return None;
        }
        loop {
            let line = match lane {
                Lane::Upload => &mut self.uploads,
                Lane::Download => &mut self.downloads,
            };
            let key = line.pop_front()?;
            let Some(w) = self.waiting.get(&key).filter(|w| w.todo.lane() == lane) else { continue };
            if w.due > now || self.folder_waits(&key, now) || self.in_the_way(&key, w.todo) || blocked(&w.path) {
                self.held.push(key);
                continue;
            }
            self.count(&key, false);
            let w = self.waiting.remove(&key)?;
            self.unseen -= !w.seen as usize;
            self.running.insert(key.clone(), Running { lane, refresh_tries: w.refresh_tries, known_folder: w.todo.known_folder, known: w.known });
            return Some(Job { path: w.path, todo: w.todo, key });
        }
    }

    /// The path itself is worked on right now, or one that must not be at the same time.
    ///
    /// Before, a folder counted like a file here: while a long upload ran in it, the folder waited (each new file
    /// makes Windows report the folder too), and every small file in it waited for the folder.
    fn in_the_way(&self, key: &str, todo: Todo) -> bool {
        let one = [key.to_string()];
        self.running.iter().any(|(k, r)| k == key || !(r.known_folder || todo.known_folder) && related(std::slice::from_ref(k), &one))
    }

    /// A folder above `key` waits to be made on the server, and could be right now: it goes first.
    fn folder_waits(&self, key: &str, now: Instant) -> bool {
        let inner = &key[..key.len().saturating_sub(1)];
        inner.match_indices('\\').any(|(i, _)| self.waiting.get(&key[..=i]).is_some_and(|w| w.todo.sync && !w.todo.known_folder && w.due <= now))
    }

    /// Something that has to do with one of these paths (as `queue::key` gives them) is worked on right now.
    pub fn busy(&self, keys: &[String]) -> bool {
        self.running.keys().any(|r| related(std::slice::from_ref(r), keys))
    }

    /// The job is over. Returns why it failed when that is news (to log and to show).
    pub fn done(&mut self, job: Job, outcome: Outcome, now: Instant) -> Option<String> {
        let (tries, known) = match self.running.remove(&job.key) {
            Some(r) => (r.refresh_tries, r.known),
            None => (0, Known { bytes: None, since: now, failed: false, stamp: None }),
        };
        let Job { path, mut todo, key } = job;
        match outcome {
            Outcome::Done => {
                self.errors.remove(&key);
                None
            }
            Outcome::Download(bytes) => {
                self.errors.remove(&key);
                self.put(key, path, Todo { download: true, ..Todo::default() }, now, 0, true, Known { bytes: Some(bytes), since: now, failed: false, stamp: None });
                None
            }
            Outcome::Later(wait) => {
                if todo.refresh && tries >= REFRESH_TRIES {
                    todo.refresh = false;
                }
                if todo.sync || todo.refresh || todo.download {
                    self.put(key, path, todo, now + wait, tries.saturating_add(1), true, known);
                }
                None
            }
            Outcome::Failed { why, server_down, slow } => {
                // (What ran beside the first that failed tells nothing new. Before, each of them doubled the wait: one short
                // break in the line with eight uploads on their way held everything back for half a minute.)
                if server_down && self.down_until.is_none_or(|t| now >= t) {
                    self.down_wait = next_wait(self.down_wait);
                    self.down_until = Some(now + self.down_wait);
                }
                let before = self.errors.get(&key);
                let news = before.is_none_or(|(w, ..)| *w != why);
                let times = before.map_or(0, |(_, n, _)| *n);
                self.errors.insert(key.clone(), (why.clone(), times + 1, known.stamp));
                let wait = if slow { (AFTER_FAILURE * 2u32.pow(times.min(6))).min(LONGEST) } else { AFTER_FAILURE };
                self.put(key, path, todo, now + wait, tries, true, Known { failed: !server_down, ..known });
                news.then_some(why)
            }
        }
    }

    /// The server answers: no path waits for the others any more.
    pub fn server_ok(&mut self) {
        (self.down_wait, self.down_until) = (Duration::ZERO, None);
    }

    /// How many paths wait or are worked on.
    pub fn len(&self) -> usize {
        self.waiting.len() + self.running.len()
    }

    /// How many files are to be sent or downloaded, as far as is known, and their bytes. Without those that run, and
    /// those that failed.
    pub fn files(&self) -> (usize, u64) {
        (self.files, self.bytes)
    }

    /// How many files wait to be sent or downloaded, also after a failure; the first `most` of them.
    pub fn shown(&self, most: usize) -> (usize, Vec<Shown>) {
        let first = self.known.values().take(most).filter_map(|k| self.waiting.get(k));
        (self.known.len(), first.map(|w| Shown { path: w.path.clone(), since: w.known.since }).collect())
    }

    /// A file is to be sent or downloaded for certain: it waits, or is worked on. Or something failed, and is tried again.
    pub fn unfinished(&self) -> bool {
        !self.known.is_empty() || !self.errors.is_empty() || self.running.values().any(|r| r.known.bytes.is_some())
    }

    /// There is no such file any more. (It is still looked at in its turn.)
    pub fn not_there(&mut self, path: &Path) {
        let key = key(&path.to_string_lossy());
        self.count(&key, false);
        if let Some(w) = self.waiting.get_mut(&key) {
            w.known.bytes = None;
            self.errors.remove(&key);
        }
        self.count(&key, true);
    }

    /// How many of these nobody has looked at yet: files that were opened, folders that were listed, new files.
    pub fn unseen(&self) -> usize {
        self.unseen
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bench {
        lanes: Lanes,
        start: Instant,
    }

    impl Bench {
        fn new() -> Bench {
            Bench { lanes: Lanes::new(), start: Instant::now() }
        }

        fn at(&self, secs: u64) -> Instant {
            self.start + Duration::from_secs(secs)
        }

        fn add(&mut self, path: &str, at: u64) {
            self.lanes.add(PathBuf::from(path), Todo::SYNC, self.at(at));
        }

        /// Everything the lane gives out at second `at`.
        fn start(&mut self, lane: Lane, at: u64) -> Vec<Job> {
            let now = self.at(at);
            self.lanes.tick(now);
            std::iter::from_fn(|| self.lanes.take(lane, now, |_| false)).collect()
        }

        fn uploads(&mut self, at: u64) -> Vec<Job> {
            self.start(Lane::Upload, at)
        }

        fn end(&mut self, job: Job, outcome: Outcome, at: u64) -> Option<String> {
            self.lanes.done(job, outcome, self.at(at))
        }
    }

    fn names(jobs: &[Job]) -> Vec<&str> {
        let mut n: Vec<&str> = jobs.iter().map(|j| j.path.to_str().unwrap().rsplit('\\').next().unwrap()).collect();
        n.sort();
        n
    }

    fn refused() -> Outcome {
        Outcome::Failed { why: "HTTP 500".into(), server_down: false, slow: false }
    }

    fn down() -> Outcome {
        Outcome::Failed { why: "server unreachable".into(), server_down: true, slow: false }
    }

    #[test]
    fn a_file_that_was_changed_does_not_wait_for_the_next_try() {
        let mut b = Bench::new();
        let slow = || Outcome::Failed { why: "too large".into(), server_down: false, slow: true };
        let add = |b: &mut Bench, stamp: Stamp, at: u64| {
            let at = b.at(at);
            b.lanes.add_changed(PathBuf::from(r"c:\r\big"), stamp.0, stamp, at);
        };
        let take = |b: &mut Bench, at: u64| {
            let at = b.at(at);
            b.lanes.tick(at);
            b.lanes.take(Lane::Upload, at, |_| false)
        };
        add(&mut b, (900, 1), 0);
        for at in [0, 30] {
            let job = take(&mut b, at).unwrap();
            assert!(b.lanes.unfinished());
            b.lanes.done(job, slow(), b.at(at));
        }
        assert!(b.lanes.unfinished() && b.lanes.files().0 == 0);
        // Seen again as it was (something else in the folder changed): it waits its minute.
        add(&mut b, (900, 1), 35);
        assert!(take(&mut b, 36).is_none());
        add(&mut b, (5, 2), 40);
        let job = take(&mut b, 41).expect("changed: at once");
        // Changed once more while it is sent, and that fails: the new one does not wait for the old one's delay.
        add(&mut b, (6, 3), 42);
        assert!(take(&mut b, 42).is_none(), "never twice at the same time");
        b.lanes.done(job, slow(), b.at(43));
        let job = take(&mut b, 44).expect("the newer one");
        b.lanes.done(job, slow(), b.at(44));
        assert!(take(&mut b, 60).is_none() && take(&mut b, 75).is_some(), "and its waits begin anew");
    }

    #[test]
    fn the_sums_are_right_at_any_moment() {
        let mut b = Bench::new();
        let path = |i: usize| PathBuf::from(format!(r"C:\root\f{i}.bin"));
        for i in 0..12 {
            b.lanes.add_file(path(i), Todo::SYNC, Some(100), b.at(i as u64));
        }
        b.add(r"C:\root\opened.txt", 0); // (only to be looked at)
        assert_eq!((b.lanes.files(), b.lanes.shown(3).0), ((12, 1200), 12));
        assert_eq!(b.lanes.shown(3).1.iter().map(|s| s.path.clone()).collect::<Vec<_>>(), [path(0), path(1), path(2)]);
        b.lanes.add_file(path(0), Todo::SYNC, Some(150), b.at(1)); // it grew
        b.lanes.add(path(1), Todo::SYNC, b.at(1)); // it was closed
        assert_eq!(b.lanes.files(), (12, 1250));
        let mut jobs = b.uploads(20);
        jobs.sort_by_key(|j| j.path.clone());
        assert_eq!(b.lanes.files().0 + jobs.iter().filter(|j| !j.path.ends_with("opened.txt")).count(), 12);
        let mut waits = b.lanes.files().0;
        let mut next = || jobs.remove(0);
        b.end(next(), Outcome::Done, 21);
        b.end(next(), refused(), 21); // it waits, and is not among what is left
        assert_eq!((b.lanes.files().0, b.lanes.shown(99).0), (waits, waits + 1));
        b.end(next(), Outcome::Later(Duration::ZERO), 21);
        b.end(next(), Outcome::Download(7), 21);
        b.end(next(), down(), 21);
        waits += 3;
        assert_eq!((b.lanes.files().0, b.lanes.shown(99).0), (waits, waits + 1));
        let gone = b.lanes.shown(1).1[0].path.clone();
        b.lanes.not_there(&gone);
        assert_eq!(b.lanes.shown(99).0, waits);
        // To the end: nothing is left in the sums.
        b.lanes.server_ok();
        jobs.into_iter().for_each(|j| assert!(b.lanes.done(j, Outcome::Done, b.start).is_none()));
        for at in 100..110 {
            for lane in [Lane::Upload, Lane::Download] {
                for j in b.start(lane, at) {
                    b.end(j, Outcome::Done, at);
                }
            }
        }
        assert!(b.lanes.is_empty());
        assert_eq!((b.lanes.files(), b.lanes.shown(9).0, b.lanes.refreshes, b.lanes.unseen()), ((0, 0), 0, 0, 0));
    }

    #[test]
    fn a_full_server_is_tried_less_and_less_often_and_at_once_when_the_user_asks() {
        let mut b = Bench::new();
        b.add(r"C:\root\a.txt", 0);
        let full = || Outcome::Failed { why: "full".into(), server_down: false, slow: true };
        let mut tries = vec![];
        for at in 0..7300 {
            for j in b.uploads(at) {
                tries.push(at);
                b.end(j, full(), at);
            }
        }
        assert_eq!(tries, [0, 30, 90, 210, 450, 930, 1890, 3810, 5730]);
        b.lanes.retry(PathBuf::from(r"C:\root\a.txt"), b.at(7300));
        assert_eq!(b.uploads(7300).len(), 1);
    }

    #[test]
    fn during_a_pause_only_new_versions_are_put_in_place() {
        let mut b = Bench::new();
        b.add(r"C:\root\edited.txt", 0);
        for p in [r"C:\root\edited.txt", r"C:\root\opened.txt"] {
            b.lanes.add(PathBuf::from(p), Todo::REFRESH, b.at(0));
        }
        b.lanes.tick(b.at(0));
        let now = b.at(0);
        let jobs: Vec<Job> = std::iter::from_fn(|| b.lanes.take_refresh(now)).collect();
        assert!(jobs.len() == 2 && jobs.iter().all(|j| j.todo == Todo::REFRESH));
        jobs.into_iter().for_each(|j| assert!(b.end(j, Outcome::Done, 1).is_none()));
        assert_eq!(b.lanes.len(), 1);
        // After it, the edit is sent, once.
        let after = b.uploads(2);
        assert!(names(&after) == ["edited.txt"] && after[0].todo == Todo::SYNC);
        after.into_iter().for_each(|j| assert!(b.end(j, Outcome::Done, 3).is_none()));
        assert!(b.lanes.is_empty() && b.lanes.unseen() == 0);
    }

    #[test]
    fn a_folder_the_server_has_holds_nothing_up() {
        let mut b = Bench::new();
        b.add(r"C:\root\docs\long.bin", 0);
        let long = b.uploads(0);
        assert_eq!(names(&long), ["long.bin"]);
        // A small file is saved beside it; Windows reports the folder too.
        b.lanes.add(PathBuf::from(r"C:\root\docs"), Todo::KNOWN_FOLDER, b.at(1));
        b.add(r"C:\root\docs\small.txt", 1);
        assert_eq!(names(&b.uploads(1)), ["docs", "small.txt"]);
        // For a delete or rename of the folder both still count.
        assert!(b.lanes.busy(&[key(r"C:\root\docs")]));
        // A folder the server does not have yet still goes first.
        b.lanes.add(PathBuf::from(r"C:\root\new"), Todo::KNOWN_FOLDER, b.at(2));
        b.add(r"C:\root\new", 2);
        b.add(r"C:\root\new\in.txt", 2);
        assert_eq!(names(&b.uploads(2)), ["new"]);
    }

    #[test]
    fn many_files_go_up_at_once_but_not_more_than_the_limit() {
        let mut b = Bench::new();
        for i in 0..20 {
            b.add(&format!(r"C:\root\f{i}.txt"), 0);
        }
        let mut jobs = b.uploads(0);
        assert_eq!(jobs.len(), UPLOADS_AT_ONCE);
        assert!(b.uploads(1).is_empty());
        // One ends: one more starts, in the same moment.
        b.end(jobs.pop().unwrap(), Outcome::Done, 1);
        assert_eq!(b.uploads(1).len(), 1);
        assert_eq!(b.lanes.len(), 19);
    }

    #[test]
    fn a_path_is_never_worked_on_twice_at_once() {
        let mut b = Bench::new();
        b.add(r"C:\root\a.txt", 0);
        b.add(r"C:\root\a.txt", 0); // twice in the line is once
        let mut jobs = b.uploads(0);
        assert_eq!(jobs.len(), 1);
        // Saved again (Windows may say it in another letter case) while its upload runs: after it, once more.
        b.add(r"C:\root\A.TXT", 1);
        assert!(b.uploads(2).is_empty());
        b.end(jobs.pop().unwrap(), Outcome::Done, 3);
        let again = b.uploads(3);
        assert_eq!(names(&again), ["A.TXT"]);
        b.end(again.into_iter().next().unwrap(), Outcome::Done, 4);
        assert!(b.lanes.is_empty() && b.uploads(5).is_empty());
    }

    #[test]
    fn a_folder_goes_before_what_is_in_it_and_never_at_the_same_time() {
        let mut b = Bench::new();
        for p in [r"C:\root\new\a.txt", r"C:\root\new\sub\b.txt", r"C:\root\other.txt", r"C:\root\new\sub", r"C:\root\new", r"C:\root\new-2.txt"] {
            b.add(p, 0);
        }
        let first = b.uploads(0);
        assert_eq!(names(&first), ["new", "new-2.txt", "other.txt"]);
        for j in first {
            b.end(j, Outcome::Done, 1);
        }
        let second = b.uploads(1);
        assert_eq!(names(&second), ["a.txt", "sub"]);
        // The folder is to be looked at again (pinned): it waits for what runs in it, and nothing new starts in it.
        b.add(r"C:\root\new", 2);
        b.add(r"C:\root\new\c.txt", 2);
        assert!(b.uploads(2).is_empty());
        for j in second {
            b.end(j, Outcome::Done, 3);
        }
        assert_eq!(names(&b.uploads(3)), ["new"]);
    }

    #[test]
    fn a_folder_that_failed_does_not_hold_back_its_files() {
        let mut b = Bench::new();
        b.add(r"C:\root\d", 0);
        b.add(r"C:\root\d\a.txt", 0);
        let mut jobs = b.uploads(0);
        assert_eq!(names(&jobs), ["d"]);
        assert_eq!(b.end(jobs.pop().unwrap(), refused(), 1).as_deref(), Some("HTTP 500"));
        assert_eq!(names(&b.uploads(1)), ["a.txt"]);
    }

    #[test]
    fn a_delete_or_rename_waits_only_for_the_work_it_has_to_do_with() {
        let mut b = Bench::new();
        b.add(r"C:\root\docs\big.bin", 0);
        let jobs = b.uploads(0);
        for (path, waits) in [
            (r"C:\root\docs\big.bin", true),
            (r"\\?\C:\Root\Docs", true),
            (r"C:\root\docs\big.bin\x", true),
            (r"C:\root\docs\big.bin2", false),
            (r"C:\root\docs\other.txt", false),
        ] {
            assert_eq!(b.lanes.busy(&[key(path)]), waits, "{path}");
        }
        for j in jobs {
            b.end(j, Outcome::Done, 1);
        }
        assert!(!b.lanes.busy(&[key(r"C:\root\docs")]));
        // And a path that a waiting rename has to do with does not start.
        b.add(r"C:\root\docs\x.txt", 1);
        b.add(r"C:\root\y.txt", 1);
        let now = b.at(1);
        b.lanes.tick(now);
        let renamed = |p: &Path| p.starts_with(r"C:\root\docs");
        let got: Vec<Job> = std::iter::from_fn(|| b.lanes.take(Lane::Upload, now, renamed)).collect();
        assert_eq!(names(&got), if cfg!(windows) { vec!["y.txt"] } else { vec!["x.txt", "y.txt"] });
    }

    #[test]
    fn downloads_have_a_lane_of_their_own() {
        let mut b = Bench::new();
        for i in 0..4 {
            b.add(&format!(r"C:\root\keep{i}.bin"), 0);
        }
        for j in b.uploads(0) {
            assert!(j.todo.sync);
            b.end(j, Outcome::Download(10), 0);
        }
        let kept = b.start(Lane::Download, 1);
        assert_eq!(kept.len(), DOWNLOADS_AT_ONCE);
        assert!(kept.iter().all(|j| j.todo == Todo { download: true, ..Todo::default() }));
        for i in 0..20 {
            b.add(&format!(r"C:\root\new{i}.txt"), 1);
        }
        assert_eq!(b.uploads(1).len(), UPLOADS_AT_ONCE);
        // A file that waits for its download is saved here: that goes up now, not after the downloads.
        let waiting = (0..4).map(|i| format!("keep{i}.bin")).find(|n| !names(&kept).contains(&n.as_str())).unwrap();
        let mut b2 = Bench::new();
        b2.add(&format!(r"C:\root\{waiting}"), 0);
        let j = b2.uploads(0).pop().unwrap();
        b2.end(j, Outcome::Download(10), 0);
        b2.lanes.tick(b2.at(1));
        b2.add(&format!(r"C:\root\{waiting}"), 1);
        let up = b2.uploads(2);
        assert_eq!(up.len(), 1);
        assert!(up[0].todo.sync && up[0].todo.download);
        assert!(b2.start(Lane::Download, 2).is_empty(), "never in both lanes");
    }

    #[test]
    fn a_failed_path_waits_and_its_failure_is_said_once() {
        let mut b = Bench::new();
        b.add(r"C:\root\a.txt", 0);
        let mut tries = 0;
        let mut said = 0;
        for at in 0..=90 {
            for j in b.uploads(at) {
                tries += 1;
                said += b.end(j, refused(), at).is_some() as usize;
            }
        }
        assert_eq!((tries, said), (4, 1)); // at 0, 30, 60 and 90 s
    }

    #[test]
    fn with_the_server_down_one_path_is_tried_at_a_time() {
        let mut b = Bench::new();
        for i in 0..500 {
            b.add(&format!(r"C:\root\f{i}.txt"), 0);
        }
        // What was on its way when the server went away fails; after that, one try after each wait.
        let mut tries = 0;
        for at in 0..120 {
            for j in b.uploads(at) {
                tries += 1;
                b.end(j, down(), at);
            }
        }
        assert!(tries <= UPLOADS_AT_ONCE + 6, "{tries} tries in two minutes");
        b.lanes.server_ok();
        assert_eq!(b.uploads(120).len(), UPLOADS_AT_ONCE);
    }

    #[test]
    fn one_short_break_is_one_failure_however_many_uploads_it_ended() {
        let mut b = Bench::new();
        for i in 0..20 {
            b.add(&format!(r"C:\root\f{i}.txt"), 0);
        }
        for j in b.uploads(0) {
            b.end(j, down(), 0);
        }
        assert!(b.uploads(1).is_empty());
        assert_eq!(b.uploads(2).len(), 1, "after two seconds one of the others is tried");
    }

    #[test]
    fn a_version_that_cannot_be_put_in_place_is_given_up_after_a_while() {
        let mut b = Bench::new();
        b.lanes.add(PathBuf::from(r"C:\root\open.docx"), Todo::REFRESH, b.at(0));
        assert_eq!((b.lanes.len(), b.lanes.unseen()), (1, 1));
        let mut tries = 0;
        for at in 0..200 {
            for j in b.uploads(at) {
                tries += 1;
                assert_eq!(b.lanes.unseen(), 0);
                b.end(j, Outcome::Later(Duration::from_secs(1)), at);
                assert_eq!(b.lanes.unseen(), 0, "it waits, and it is known what for");
            }
        }
        assert_eq!(tries, REFRESH_TRIES as usize + 1);
        assert!(b.lanes.is_empty());
    }
}
