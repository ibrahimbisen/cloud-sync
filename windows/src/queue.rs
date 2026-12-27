//! The changes made on this PC that the server must be told: deletes, renames, items moved out of the folder.
//!
//! They go to the server in the order they were made, as far as the order matters: a change waits for every
//! change before it that has to do with the same item, or with a folder above or below it. A change that has
//! nothing to do with the ones that still wait is sent at once.
//!
//! Before, the changes were one line. The first one that failed (a delete the server refuses, a folder that is
//! still open in a program) held back every delete and rename made after it, until the app was started again.
//!
//! No Windows call in here, so it is tested on every OS.

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// A round begins no new change after this time: uploads are given out between the rounds.
const ROUND: Duration = Duration::from_secs(1);

use crate::names::{next_wait, plain_path};

/// What became of one try to send a change.
pub enum Tried {
    /// Sent, or nothing to send: it leaves the queue.
    Done,
    /// Not yet (the item is still open, Windows has not moved it yet): looked at again in the next round.
    NotYet,
    /// It failed. `why` is for the log, `told` for the user. `server_down`: for a reason that is the same for every change
    /// (no connection, sign-in refused).
    Failed { why: String, told: String, server_down: bool },
}

struct Change<W> {
    work: W,
    /// Its paths in one form: lower case, `\` between the parts and at the end.
    keys: Vec<String>,
    /// How long it waited after its last failure (see `next_wait`).
    wait: Duration,
    due: Instant,
    since: Instant,
    error: Option<String>,
    /// The same for the user.
    told: String,
}

/// In one round at most this many changes are tried and stay. (Each try can take a while.)
const MAX_IN_FRONT: usize = 64;

/// The paths of the changes that stay in front, to see quickly whether a later one has to do with them (as `related`
/// does).
#[derive(Default)]
struct Front(BTreeSet<String>);

impl Front {
    fn has_to_do_with(&self, keys: &[String]) -> bool {
        let above = |k: &String| k.match_indices('\\').any(|(i, _)| self.0.contains(&k[..=i]));
        let below = |k: &String| self.0.range(k.clone()..).next().is_some_and(|f| f.starts_with(k.as_str()));
        keys.iter().any(|k| above(k) || below(k))
    }
}

pub struct Changes<W> {
    queue: Vec<Change<W>>,
    /// The server as a whole failed: nothing is tried before `down_until` (2 s, 4 s, ... 30 s).
    down_wait: Duration,
    down_until: Option<Instant>,
    /// The last round ended because of its time, not because nothing was left to try.
    cut: bool,
}

/// A path in the form in which paths are compared here: lower case, `\` between the parts and at the end.
pub(crate) fn key(path: &str) -> String {
    plain_path(path) + "\\"
}

/// One of `a` is one of `b`, or inside it, or the other way round.
pub(crate) fn related(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| b.iter().any(|y| x.starts_with(y.as_str()) || y.starts_with(x.as_str())))
}

impl<W: std::fmt::Debug> Changes<W> {
    pub fn new() -> Self {
        Changes { queue: Vec::new(), down_wait: Duration::ZERO, down_until: None, cut: false }
    }

    /// Adds a change at the end. `paths`: every full path it has to do with (the old and the new one of a rename).
    pub fn push(&mut self, work: W, paths: &[String], now: Instant) {
        let keys = paths.iter().map(|p| key(p)).collect();
        self.queue.push(Change { work, keys, wait: Duration::ZERO, due: now, since: now, error: None, told: String::new() });
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// The last round had no time for every change it could have tried: the next one need not wait.
    pub fn was_cut(&self) -> bool {
        self.cut
    }

    /// The changes that still wait, the oldest first.
    pub fn works(&self) -> impl Iterator<Item = &W> {
        self.queue.iter().map(|c| &c.work)
    }

    /// The same, with since when each waits.
    pub fn waiting(&self) -> impl Iterator<Item = (&W, Instant)> {
        self.queue.iter().map(|c| (&c.work, c.since))
    }

    /// Some changes have to do with other paths now (None: with the same ones).
    pub fn new_paths(&mut self, of: impl Fn(&W) -> Option<Vec<String>>) {
        for c in &mut self.queue {
            if let Some(paths) = of(&c.work) {
                c.keys = paths.iter().map(|p| key(p)).collect();
            }
        }
    }

    /// Why the oldest change that fails does, for the user. (Not when the whole server does.)
    pub fn failing(&self) -> Option<&str> {
        self.queue.iter().find(|c| c.error.is_some() && !c.wait.is_zero()).map(|c| c.told.as_str())
    }

    /// One round: each change that waits for no change before it, and whose wait after a failure is over, is
    /// tried with `send`. Returns (the change, why) for each failure that is new, to log and to show.
    ///
    /// A failure of one change makes that change wait (2 s, 4 s, 8 s, 16 s, then 30 s each time). A failure of the
    /// server as a whole ends the round, and the next round starts after the same kind of wait.
    ///
    /// A round is over after about `ROUND`. Before, it went on until every change was sent: while 200 deletes went to
    /// the server, no new file was uploaded.
    ///
    /// Changes that wait after a failure do not count for `MAX_IN_FRONT`. Before, 64 that the server refused each time
    /// held back every later one, whatever it had to do with.
    pub fn round(&mut self, now: &dyn Fn() -> Instant, mut send: impl FnMut(&W) -> Tried) -> Vec<(String, String)> {
        let mut news = Vec::new();
        self.cut = false;
        let end = now() + ROUND;
        if self.down_until.is_some_and(|t| now() < t) {
            return news;
        }
        let mut in_front = Front::default();
        let mut tried = 0;
        let mut i = 0;
        while i < self.queue.len() && tried < MAX_IN_FRONT {
            if now() < self.queue[i].due || in_front.has_to_do_with(&self.queue[i].keys) {
                in_front.0.extend(self.queue[i].keys.iter().cloned());
                i += 1;
                continue;
            }
            if now() >= end {
                self.cut = true;
                break;
            }
            match send(&self.queue[i].work) {
                Tried::Done => {
                    self.queue.remove(i);
                    (self.down_wait, self.down_until) = (Duration::ZERO, None);
                }
                Tried::NotYet => {
                    in_front.0.extend(self.queue[i].keys.iter().cloned());
                    tried += 1;
                    i += 1;
                }
                Tried::Failed { why, told, server_down } => {
                    let c = &mut self.queue[i];
                    c.told = told;
                    if c.error.as_deref() != Some(why.as_str()) {
                        news.push((format!("{:?}", c.work), why.clone()));
                        c.error = Some(why);
                    }
                    if server_down {
                        self.down_wait = next_wait(self.down_wait);
                        self.down_until = Some(now() + self.down_wait);
                        break;
                    }
                    (self.down_wait, self.down_until) = (Duration::ZERO, None);
                    c.wait = next_wait(c.wait);
                    c.due = now() + c.wait;
                    in_front.0.extend(c.keys.iter().cloned());
                    tried += 1;
                    i += 1;
                }
            }
        }
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// A queue of named changes, a clock that the test moves, and what `send` answers for each name.
    struct Bench {
        q: Changes<&'static str>,
        start: Instant,
        at: Cell<u64>,
        sent: RefCell<Vec<&'static str>>,
    }

    impl Bench {
        fn new() -> Bench {
            Bench { q: Changes::new(), start: Instant::now(), at: Cell::new(0), sent: RefCell::default() }
        }

        fn push(&mut self, name: &'static str, paths: &[&str]) {
            let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            self.q.push(name, &paths, self.start + Duration::from_secs(self.at.get()));
        }

        /// One round at second `at`. Returns what was tried in it, and the new failures.
        fn round(&mut self, at: u64, answer: impl Fn(&str) -> Tried) -> (Vec<&'static str>, Vec<(String, String)>) {
            self.at.set(at);
            self.sent.borrow_mut().clear();
            let (start, at, sent) = (self.start, &self.at, &self.sent);
            let news = self.q.round(&|| start + Duration::from_secs(at.get()), |w| {
                sent.borrow_mut().push(*w);
                answer(w)
            });
            (self.sent.borrow().clone(), news)
        }

        fn left(&self) -> Vec<&'static str> {
            self.q.works().copied().collect()
        }
    }

    fn refused(why: &str) -> Tried {
        Tried::Failed { why: why.into(), told: why.into(), server_down: false }
    }

    fn down() -> Tried {
        Tried::Failed { why: "server unreachable".into(), told: String::new(), server_down: true }
    }

    #[test]
    fn a_change_that_fails_holds_back_only_what_has_to_do_with_it() {
        let mut b = Bench::new();
        b.push("delete a.txt", &[r"C:\root\docs\a.txt"]);
        b.push("rename b -> c", &[r"C:\root\docs\b.txt", r"C:\root\docs\c.txt"]);
        b.push("delete other", &[r"C:\root\other\x.txt"]);
        // Before: the refused delete stayed at the front and nothing after it was sent.
        let (tried, news) = b.round(0, |w| if w == "delete a.txt" { refused("no permission (403)") } else { Tried::Done });
        assert_eq!(tried, ["delete a.txt", "rename b -> c", "delete other"]);
        assert_eq!(b.left(), ["delete a.txt"]);
        assert_eq!(news, [("\"delete a.txt\"".to_string(), "no permission (403)".to_string())]);
    }

    #[test]
    fn changes_of_one_item_keep_their_order() {
        let mut b = Bench::new();
        b.push("rename a -> b", &[r"C:\root\a", r"C:\root\b"]);
        b.push("rename b -> c", &[r"C:\root\B", r"C:\root\c"]); // Windows names: any letter case
        b.push("delete in c", &[r"C:\root\c\inside.txt"]); // inside a folder of a change that waits
        b.push("delete top", &[r"C:\root"]); // above every one of them
        b.push("delete beside", &[r"C:\root-2\b"]); // a name that only starts the same
        let (tried, _) = b.round(0, |w| if w == "rename a -> b" { Tried::NotYet } else { Tried::Done });
        assert_eq!(tried, ["rename a -> b", "delete beside"]);
        assert_eq!(b.left(), ["rename a -> b", "rename b -> c", "delete in c", "delete top"]);
        // The first one goes through: the others follow in their order, in the same round.
        let (tried, _) = b.round(1, |_| Tried::Done);
        assert_eq!(tried, ["rename a -> b", "rename b -> c", "delete in c", "delete top"]);
        assert!(b.q.is_empty());
    }

    #[test]
    fn a_failed_change_is_tried_again_after_longer_and_longer_waits() {
        let mut b = Bench::new();
        b.push("delete a", &[r"C:\root\a"]);
        let mut tries = Vec::new();
        let mut said = 0;
        for at in 0..100 {
            let (tried, news) = b.round(at, |_| refused("HTTP 500"));
            if !tried.is_empty() {
                tries.push(at);
            }
            said += news.len();
        }
        // After 2 s, 4 s, 8 s, 16 s, then every 30 s. The failure is reported once, not each time.
        assert_eq!(tries, [0, 2, 6, 14, 30, 60, 90]);
        assert_eq!(said, 1);
        // A change made meanwhile does not wait with it.
        b.push("delete b", &[r"C:\root\b"]);
        let (tried, _) = b.round(100, |_| Tried::Done);
        assert_eq!((tried, b.left()), (vec!["delete b"], vec!["delete a"]));
        // Another failure of the same change is news again.
        let (_, news) = b.round(120, |_| refused("locked on the server (HTTP 423)"));
        assert_eq!(news.len(), 1);
    }

    #[test]
    fn with_the_server_down_one_change_is_tried_not_all_of_them() {
        let mut b = Bench::new();
        for (name, path) in [("delete a", r"C:\root\a"), ("delete b", r"C:\root\b"), ("delete c", r"C:\root\c")] {
            b.push(name, &[path]);
        }
        let mut requests = 0;
        for at in 0..60 {
            requests += b.round(at, |_| down()).0.len();
        }
        // 0, 2, 6, 14, 30 s: five requests in a minute, whatever the number of changes that wait. (Each change
        // waiting for itself would have made three times as many, and a thousand changes a thousand times.)
        assert_eq!(requests, 5);
        assert_eq!(b.left().len(), 3);
        // The server is back: all of them go at once, and the wait starts small again.
        let (tried, _) = b.round(60, |_| Tried::Done);
        assert_eq!(tried.len(), 3);
        b.push("delete d", &[r"C:\root\d"]);
        assert_eq!(b.round(61, |_| down()).0.len(), 1);
        assert_eq!(b.round(62, |_| down()).0.len(), 0);
        assert_eq!(b.round(63, |_| Tried::Done).0.len(), 1);
    }

    #[test]
    fn a_round_ends_after_a_second_and_the_order_stays() {
        let mut b = Bench::new();
        b.push("rename a -> b", &[r"C:\root\a", r"C:\root\b"]);
        b.push("delete x", &[r"C:\root\x"]);
        b.push("delete in b", &[r"C:\root\b\1"]);
        // Each request takes a second.
        let tried = RefCell::new(Vec::new());
        let start = b.start;
        for _ in 0..3 {
            let at = &b.at;
            b.q.round(&|| start + Duration::from_secs(at.get()), |w| {
                at.set(at.get() + 1);
                tried.borrow_mut().push(*w);
                Tried::Done
            });
            tried.borrow_mut().push("|");
            assert_eq!(b.q.was_cut(), !b.q.is_empty());
        }
        assert_eq!(*tried.borrow(), ["rename a -> b", "|", "delete x", "|", "delete in b", "|"]);
    }

    #[test]
    fn many_waiting_changes_do_not_make_a_round_endless() {
        let mut b = Bench::new();
        let names: Vec<&'static str> = (0..300).map(|i| &*Box::leak(format!("c{i}").into_boxed_str())).collect();
        for n in &names {
            let path = format!(r"C:\root\{n}");
            b.push(n, &[path.as_str()]);
        }
        // None can be sent yet: a round looks at 64 of them, not at all 300 against each other.
        let (tried, _) = b.round(0, |_| Tried::NotYet);
        assert_eq!(tried.len(), MAX_IN_FRONT);
        // The server refuses the first hundred each time: the others go all the same, and what has to do with one waits.
        let bad = |w: &str| w.strip_prefix('c').is_some_and(|n| n.parse::<usize>().is_ok_and(|n| n < 100));
        b.push("in c5", &[r"C:\root\C5\x"]);
        for at in 1..5 {
            b.round(at, |w| if bad(w) { refused("HTTP 500") } else { Tried::Done });
        }
        assert_eq!((b.left().len(), b.left().last().copied()), (101, Some("in c5")));
        // When they can go, the round sends all of them.
        let (tried, _) = b.round(100, |_| Tried::Done);
        assert_eq!(tried.len(), 101);
    }
}
