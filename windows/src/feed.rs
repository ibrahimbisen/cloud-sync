//! What happened lately, and what needs the user: conflicts, uploads that fail, an expired sign-in, removals that wait
//! for an answer.
//!
//! Both lists are held here and written to the database by the worker, a few times a second and all at once: an upload
//! does not wait for it, and neither does the window. A problem goes away by itself when what it is about is solved.
//!
//! No Windows call in here, so it is tested on every OS.

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{dav::DavError, plain::plain};

/// How many events are kept.
pub const MOST_RECENT: usize = 50;
/// How many problems are kept. (More of them say nothing new; a file that still fails is noted when there is room.)
pub const MOST_PROBLEMS: usize = 200;
/// Something that may pass by itself (a file that is open in a program, one error of the server) is a problem only when
/// it lasts this long.
pub const PATIENCE: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(120) };

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Did {
    Uploaded,
    Downloaded,
    Deleted,
    Renamed,
    Conflict,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub did: Did,
    /// The server path.
    pub rel: String,
    /// Unix seconds.
    pub at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    SignIn,
    Conflict,
    UploadFailed,
    HeldRemovals,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Problem {
    #[serde(default)]
    pub id: i64,
    /// What it is about: there is one problem for each key.
    pub key: String,
    pub kind: Kind,
    pub title: String,
    pub text: String,
    #[serde(default)]
    pub at: i64,
    pub rel: Option<String>,
    /// The conflict copy.
    #[serde(default)]
    pub other: Option<String>,
    #[serde(default)]
    pub count: Option<u64>,
    /// The items it is about, when they are several of one folder (see `Feed::kept`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
    /// The user does not want to see it. It stays known until it is solved, so that it does not come back.
    #[serde(default)]
    pub dismissed: bool,
}

pub const SIGN_IN: &str = "signIn";
pub const HELD: &str = "held";
pub const CHECK: &str = "check";
pub const CHANGES: &str = "changes";
pub const WATCHER: &str = "watcher";
pub const UNCLEAR: &str = "unclear";
/// Lists of names (see `Feed::names`): what is online and not shown here,
pub const HIDDEN: &str = "names:hidden";
/// the links in the folder, which are not synced,
pub const LINKS: &str = "names:links";
/// and what got a name here that is not synced.
pub const ONLY_HERE: &str = "names:onlyHere";
const NAMES: &str = "names:";

/// What the server refused, before the path of the folder that it is in. Deleted here, and still online:
const KEPT: &str = "kept:";
/// It has its old name again:
const NOT_RENAMED: &str = "renamed:";
/// It is in its old folder again:
const NOT_MOVED: &str = "moved:";
/// So many items of one folder are remembered.
const MOST_ITEMS: usize = 500;
const KEPT_ONLINE: &str = "Nothing is lost: what is still online comes back on this PC.";
const OLD_NAME: &str = "Nothing is lost: on this PC it has its old name again, or one with \u{201c}conflict\u{201d} in it.";
const OLD_PLACE: &str = "Nothing is lost: on this PC it is in its old folder again, or has \u{201c}conflict\u{201d} in its name.";
const SEVERAL: &str = "There are several reasons, and the log in Settings has them.";

/// The key of such a line: what was refused, and the folder.
fn refused_key(key: &str) -> Option<(&'static str, &str)> {
    [KEPT, NOT_RENAMED, NOT_MOVED].into_iter().find_map(|what| Some((what, key.strip_prefix(what)?)))
}

pub fn up_key(rel: &str) -> String {
    format!("up:{rel}")
}

pub fn down_key(rel: &str) -> String {
    format!("down:{rel}")
}

impl Problem {
    fn new(key: &str, kind: Kind, title: String, text: String) -> Problem {
        Problem { id: 0, key: key.into(), kind, title, text, at: 0, rel: None, other: None, count: None, items: vec![], dismissed: false }
    }

    pub fn sign_in() -> Problem {
        Problem::new(SIGN_IN, Kind::SignIn, "Your sign-in has expired".into(), "Syncing has stopped until you sign in. Your files on this PC are safe.".into())
    }

    pub fn held(n: usize) -> Problem {
        let (title, them) = if n == 1 { ("1 item was deleted online".into(), "it") } else { (format!("{} items were deleted online", thousands(n)), "them") };
        let text = format!("The server no longer has {them}. Nothing is removed from this PC until you decide.");
        Problem { count: Some(n as u64), ..Problem::new(HELD, Kind::HeldRemovals, title, text) }
    }

    pub fn conflict(rel: &str, copy: &str) -> Problem {
        let text = format!("It was changed here and online at the same time, so both were kept. The version from this PC is \u{201c}{}\u{201d}.", name_of(copy));
        let p = Problem::new(&format!("conflict:{copy}"), Kind::Conflict, format!("Two versions of {}", name_of(rel)), text);
        Problem { rel: Some(rel.into()), other: Some(copy.into()), ..p }
    }

    pub fn upload(rel: &str, text: String) -> Problem {
        let p = Problem::new(&up_key(rel), Kind::UploadFailed, format!("{} didn\u{2019}t upload", name_of(rel)), text);
        Problem { rel: Some(rel.into()), ..p }
    }

    pub fn download(rel: &str, why: &str) -> Problem {
        let text = format!("It is to be kept on this PC, and Cloud Sync tries again by itself. The reason: {why}");
        let p = Problem::new(&down_key(rel), Kind::Error, format!("{} didn\u{2019}t download", name_of(rel)), text);
        Problem { rel: Some(rel.into()), ..p }
    }

    pub fn check(why: &str) -> Problem {
        Problem::new(CHECK, Kind::Error, "Changes made online don\u{2019}t arrive".into(), format!("The last checks of the server failed. Cloud Sync tries again by itself. The reason: {why}"))
    }

    /// The server lists `n` items and gives no details of them; `first` is one of them.
    pub fn unclear(first: &str, n: usize) -> Problem {
        let title = if n == 1 { format!("{} can\u{2019}t be checked online", name_of(first)) } else { format!("{} items can\u{2019}t be checked online", thousands(n)) };
        let text = "The server has it, but gives no details of it. Nothing is changed or removed on this PC because of that, and everything else goes on. Cloud Sync asks again by itself.";
        Problem { other: Some(first.into()), ..Problem::new(UNCLEAR, Kind::Error, title, text.into()) }
    }

    pub fn change(why: &str) -> Problem {
        Problem::new(CHANGES, Kind::Error, "A deletion or new name didn\u{2019}t reach the server".into(), format!("Cloud Sync tries again by itself. The reason: {why}"))
    }

    /// One of the lists of names. `count` can be more than `items`.
    fn names(key: &str, items: Vec<String>, count: usize) -> Problem {
        let one = (count == 1).then(|| name_of(&items[0]).replace(char::is_control, "?"));
        let what = |many: &str| one.as_ref().map_or_else(|| format!("{} {many}", thousands(count)), |n| format!("\u{201c}{n}\u{201d}"));
        let mut some = items.iter().take(5).map(|i| format!("\u{201c}{}\u{201d}", i.replace(char::is_control, "?"))).collect::<Vec<_>>().join(", ");
        if count > 5 {
            some += &format!(" and {} more", thousands(count - 5));
        }
        let (title, text) = match key {
            HIDDEN => (
                format!("{} can\u{2019}t be shown on this PC", what("names")),
                format!("Windows does not allow such a name, or has another item here whose name differs only in capital letters. Online and on your other devices everything is as it was, and what was on this PC already keeps its old name here. Give it another name there, and it shows up. Online: {some}."),
            ),
            LINKS => (
                format!("{} not synced", if count == 1 { format!("{} is a link and is", what("links")) } else { format!("{} are", what("links")) }),
                format!("Cloud Sync doesn\u{2019}t sync links to other files or folders. They stay on this PC: {some}."),
            ),
            _ => (
                format!("{} {} only on this device", what("items"), if count == 1 { "is" } else { "are" }),
                format!("Items with such a name are not synced (Settings has the list of blocked files). What was online before keeps its old name there and on your devices, this one too. Only here: {some}."),
            ),
        };
        Problem { items, ..Problem::new(key, Kind::Error, title, text) }
    }

    /// These items of the folder `folder` were deleted, renamed or moved here (`what`), and the server refuses that. (`other`
    /// and not `rel`: there is nothing to try again, and the window can still say where it is.)
    fn refused(what: &str, folder: &str, items: Vec<String>, why: String) -> Problem {
        let done = match what {
            KEPT => "deleted",
            NOT_RENAMED => "renamed",
            _ => "moved",
        };
        let whose = if folder.is_empty() { "your Cloud Sync folder".to_string() } else { format!("\u{201c}{}\u{201d}", name_of(folder)) };
        let (title, other) = match items.as_slice() {
            [one] => (format!("{} was not {done} online", name_of(one)), one.clone()),
            many if many.len() >= MOST_ITEMS => (format!("Many items in {whose} were not {done} online"), folder.to_string()),
            many => (format!("{} items in {whose} were not {done} online", thousands(many.len())), folder.to_string()),
        };
        Problem { other: Some(other), items, ..Problem::new(&format!("{what}{folder}"), Kind::Error, title, why) }
    }

    /// It is shown again whenever it is so, and more important lines may take its place.
    fn is_minor(&self) -> bool {
        self.kind == Kind::UploadFailed || refused_key(&self.key).is_some()
    }

    pub fn watcher() -> Problem {
        Problem::new(WATCHER, Kind::Error, "Changes on this PC are not noticed".into(), "Cloud Sync tries again by itself. If this stays, quit it and start it again: then everything that changed is found and uploaded.".into())
    }
}

pub fn name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

pub fn thousands(n: usize) -> String {
    let d = n.to_string();
    let mut out = String::new();
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "840 MB", as File Explorer counts.
pub fn size_text(n: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let (mut v, mut u) = (n as f64, 0);
    while v >= 1000.0 && u + 1 < UNITS.len() {
        (v, u) = (v / 1024.0, u + 1);
    }
    if u == 0 || v >= 10.0 { format!("{} {}", v.round(), UNITS[u]) } else { format!("{v:.1} {}", UNITS[u]) }
}

/// Why an upload failed, for the user.
#[derive(Debug, PartialEq)]
pub struct Reason {
    pub text: String,
    /// It may pass by itself: shown only when it lasts.
    pub may_pass: bool,
    /// Trying again soon is of no use, and may send the whole file each time: longer and longer waits.
    pub slow: bool,
}

/// None: nothing to tell (the file was changed again meanwhile; the next try sends it).
pub fn reason(e: &anyhow::Error, size: Option<u64>) -> Option<Reason> {
    let lasting = |text: String| Some(Reason { text, may_pass: false, slow: true });
    let passing = |text: String| Some(Reason { text, may_pass: true, slow: false });
    let this = size.filter(|n| *n > 0).map_or("This file".to_string(), |n| format!("This file ({})", size_text(n)));
    if let Some(d) = e.downcast_ref::<DavError>() {
        return match d {
            DavError::Http(507) => lasting(format!("Your online storage is full. {this} does not fit. Make some space, then try again.")),
            DavError::Http(413) => lasting(format!("{this} is larger than the server accepts.")),
            DavError::Http(400) => lasting("The server does not allow this file name. Give the file another name, and it uploads by itself.".into()),
            DavError::Forbidden => lasting("You don\u{2019}t have permission to save in this folder online. Move the file to another folder, or ask the owner for access.".into()),
            DavError::Http(423) => passing("The file is locked online, probably because somebody has it open. Cloud Sync tries again by itself.".into()),
            DavError::Changed => return None,
            DavError::InUse => passing("Another program has the file open. Close it there, and it uploads by itself.".into()),
            DavError::Local(_) => passing("Cloud Sync can\u{2019}t read the file on this PC. It tries again by itself.".into()),
            DavError::Paused | DavError::Unauthorized | DavError::Unreachable(_) => None,
            _ => passing(format!("The server did not take it. Cloud Sync tries again by itself. The reason: {}", plain(e))),
        };
    }
    if let Some(io) = e.downcast_ref::<std::io::Error>() {
        match (io.kind(), io.raw_os_error()) {
            (std::io::ErrorKind::NotFound, _) => return None,
            // Windows: sharing violation, lock violation.
            (_, Some(32 | 33)) => return passing("Another program has the file open. Close it there, and it uploads by itself.".into()),
            (std::io::ErrorKind::PermissionDenied, _) => return lasting("Windows does not let Cloud Sync read the file. Check its permissions.".into()),
            _ => {}
        }
    }
    let text = format!("{e:#}");
    if text.contains("file changed during upload") {
        return None;
    }
    passing(format!("Cloud Sync tries again by itself. The reason: {}", plain(e)))
}

/// What is still to be written to the database.
#[derive(Debug, Default)]
pub struct Unsaved {
    pub events: Vec<Event>,
    /// None: the problem with this id is gone.
    pub problems: Vec<(i64, Option<Problem>)>,
}

impl Unsaved {
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.problems.is_empty()
    }
}

#[derive(Default)]
struct Inner {
    /// The newest first.
    events: VecDeque<Event>,
    problems: Vec<Problem>,
    last_id: i64,
    /// Since when something fails that may pass by itself.
    waiting: HashMap<String, Instant>,
    unsaved: Unsaved,
}

impl Inner {
    /// `what` was refused for the item `rel`. `why` and `now`: the sentences for the user.
    fn refused(&mut self, what: &str, rel: &str, why: &str, now: &str) {
        let folder = crate::store::parent_of(rel);
        let key = format!("{what}{folder}");
        let before = self.problems.iter().find(|p| p.key == key).filter(|p| !p.dismissed).cloned();
        let (mut items, mut text) = (vec![], format!("{why} {now}"));
        if let Some(b) = before {
            if b.items != [rel] && b.text != text {
                text = format!("{SEVERAL} {now}");
            }
            items = b.items;
        }
        if !items.iter().any(|i| i == rel) && items.len() < MOST_ITEMS {
            items.push(rel.into());
        }
        // (`put` leaves a line as it is that says the same; this one may be dismissed, and is news.)
        let new = Problem::refused(what, folder, items, text);
        if let Some(p) = self.problems.iter_mut().find(|p| p.key == new.key && p.dismissed) {
            p.text.clear();
        }
        self.put(new);
    }

    fn drop_where(&mut self, gone: impl Fn(&Problem) -> bool) {
        let unsaved = &mut self.unsaved.problems;
        self.problems.retain(|p| {
            let goes = gone(p);
            if goes {
                unsaved.push((p.id, None));
            }
            !goes
        });
    }

    /// Makes room for `new`. false: there is none.
    fn room(&mut self, new: &Problem) -> bool {
        if self.problems.len() < MOST_PROBLEMS {
            return true;
        }
        // A conflict is told once, a failed upload again at each try: so that one goes first.
        let oldest = |f: &dyn Fn(&Problem) -> bool| self.problems.iter().filter(|p| f(p)).min_by_key(|p| p.id).map(|p| p.id);
        let goes = oldest(&|p| p.dismissed && p.kind == Kind::Conflict)
            .or_else(|| (!new.is_minor()).then(|| oldest(&|p| p.is_minor()).or_else(|| oldest(&|p| p.kind == Kind::Conflict))).flatten());
        let Some(id) = goes else { return false };
        self.drop_where(|p| p.id == id);
        true
    }

    fn put(&mut self, mut new: Problem) {
        if let Some(p) = self.problems.iter_mut().find(|p| p.key == new.key) {
            if p.text == new.text && p.title == new.title {
                return; // known, and nothing new about it
            }
            // Of a list that grows, the time is that of its beginning.
            new.at = if new.kind == Kind::HeldRemovals { p.at } else { chrono::Utc::now().timestamp() };
            new.id = p.id;
            *p = new.clone();
        } else {
            if !self.room(&new) {
                return;
            }
            self.last_id += 1;
            (new.id, new.at) = (self.last_id, chrono::Utc::now().timestamp());
            self.problems.push(new.clone());
        }
        self.unsaved.problems.push((new.id, Some(new)));
    }
}

#[derive(Default)]
pub struct Feed(Mutex<Inner>);

fn at_or_below(rel: &str, top: &str) -> bool {
    rel.strip_prefix(top).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

impl Feed {
    /// As the database has it: the newest event first.
    pub fn new(events: Vec<Event>, problems: Vec<Problem>) -> Feed {
        let last_id = problems.iter().map(|p| p.id).max().unwrap_or(0);
        Feed(Mutex::new(Inner { events: events.into(), problems, last_id, ..Inner::default() }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn did(&self, did: Did, rel: &str) {
        let mut s = self.lock();
        let e = Event { did, rel: rel.into(), at: chrono::Utc::now().timestamp() };
        // The same once more within a minute (a program that saves again and again): one event.
        if let Some(i) = s.events.iter().take(10).position(|o| o.did == did && o.rel == rel && e.at - o.at < 60) {
            s.events.remove(i);
        }
        s.events.push_front(e.clone());
        s.events.truncate(MOST_RECENT);
        s.unsaved.events.push(e);
        if s.unsaved.events.len() > MOST_RECENT {
            s.unsaved.events.remove(0);
        }
    }

    pub fn problem(&self, p: Problem) {
        self.lock().put(p);
    }

    /// The same for something that may pass by itself: a problem only when it still fails after `PATIENCE`.
    pub fn may_pass(&self, p: Problem) {
        let mut s = self.lock();
        let since = *s.waiting.entry(p.key.clone()).or_insert_with(Instant::now);
        if since.elapsed() >= PATIENCE || s.problems.iter().any(|o| o.key == p.key) {
            s.put(p);
        }
    }

    pub fn solved(&self, key: &str) {
        let mut s = self.lock();
        s.waiting.remove(key);
        s.drop_where(|p| p.key == key);
    }

    /// Nothing is at this path any more (deleted, or it has another name now): what was said about it, or about what
    /// was in it, is settled. Of two versions only one is left.
    pub fn gone(&self, rel: &str) {
        let mut s = self.lock();
        let was = |r: &Option<String>| r.as_deref().is_some_and(|r| at_or_below(r, rel));
        // (A list of names is kept up to date by the engine.)
        s.drop_where(|p| !p.key.starts_with(NAMES) && (was(&p.rel) || was(&p.other)));
        // Of several items in one line, some are gone now.
        let less: Vec<(Problem, Vec<String>)> = s.problems.iter().filter(|p| !p.key.starts_with(NAMES) && p.items.iter().any(|i| at_or_below(i, rel))).map(|p| (p.clone(), p.items.iter().filter(|i| !at_or_below(i, rel)).cloned().collect())).collect();
        for (p, left) in less {
            if left.is_empty() {
                s.drop_where(|o| o.id == p.id);
            } else if let Some((what, folder)) = refused_key(&p.key) {
                s.put(Problem { dismissed: p.dismissed, ..Problem::refused(what, folder, left, p.text) });
            }
        }
    }

    /// The item `rel` was deleted here, and stays on the server. `why`: a sentence for the user. There is one line for each
    /// folder, however many of its items it is about, and one for a whole folder that was deleted.
    ///
    /// Before, only the log said so: the item came back, and nobody knew why.
    pub fn kept(&self, rel: &str, is_dir: bool, why: &str) {
        let mut s = self.lock();
        if is_dir {
            // (What is in it was refused before it.)
            s.drop_where(|p| p.key.strip_prefix(KEPT).is_some_and(|folder| at_or_below(folder, rel)));
        }
        s.refused(KEPT, rel, why, KEPT_ONLINE);
    }

    /// The item `rel` was renamed here, or moved to another folder, and the server refuses it: it has this name and place
    /// again. Told in the same way as `kept`.
    pub fn not_renamed(&self, rel: &str, moved: bool, why: &str) {
        let (what, now) = if moved { (NOT_MOVED, OLD_PLACE) } else { (NOT_RENAMED, OLD_NAME) };
        self.lock().refused(what, rel, why, now);
    }

    /// All that belongs into one of the lists of names (`HIDDEN`, `LINKS`, `ONLY_HERE`) right now. One that the user has
    /// dismissed comes back when there is a new name in it.
    pub fn names(&self, key: &str, all: &std::collections::BTreeSet<String>) {
        let mut s = self.lock();
        if all.is_empty() {
            return s.drop_where(|p| p.key == key);
        }
        let mut new = Problem::names(key, all.iter().take(MOST_ITEMS).cloned().collect(), all.len());
        if let Some(old) = s.problems.iter_mut().find(|p| p.key == key) {
            if old.items == new.items && old.title == new.title {
                return;
            }
            let known: std::collections::HashSet<&String> = old.items.iter().collect();
            new.dismissed = old.dismissed && new.items.iter().all(|i| known.contains(i));
            old.text.clear(); // (`put` leaves a line as it is that says the same)
        }
        s.put(new);
    }

    pub fn dismiss(&self, id: i64) -> bool {
        let mut s = self.lock();
        let Some(p) = s.problems.iter_mut().find(|p| p.id == id && can_dismiss(p.kind)) else { return false };
        p.dismissed = true;
        let p = p.clone();
        s.unsaved.problems.push((id, Some(p)));
        true
    }

    /// What the user is to see, the newest first.
    pub fn problems(&self) -> Vec<Problem> {
        let mut all: Vec<Problem> = self.lock().problems.iter().filter(|p| !p.dismissed).cloned().collect();
        all.sort_by_key(|p| (!matches!(p.kind, Kind::SignIn | Kind::HeldRemovals), -p.at, -p.id));
        all
    }

    pub fn get(&self, id: i64) -> Option<Problem> {
        self.lock().problems.iter().find(|p| p.id == id).cloned()
    }

    /// Also the dismissed ones.
    pub fn all(&self) -> Vec<Problem> {
        self.lock().problems.clone()
    }

    pub fn events(&self) -> Vec<Event> {
        self.lock().events.iter().cloned().collect()
    }

    pub fn unsaved(&self) -> Unsaved {
        std::mem::take(&mut self.lock().unsaved)
    }
}

/// A sign-in that expired and removals that wait hold up work: they go when they are answered.
pub fn can_dismiss(k: Kind) -> bool {
    !matches!(k, Kind::SignIn | Kind::HeldRemovals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_is_there_until_it_is_solved() {
        let f = Feed::default();
        f.problem(Problem::upload("a/b.bin", "full".into()));
        f.problem(Problem::upload("a/b.bin", "full".into())); // tried again
        f.problem(Problem::conflict("c.txt", "c (conflict).txt"));
        assert_eq!(f.problems().len(), 2);
        let b = f.problems().into_iter().find(|p| p.kind == Kind::UploadFailed).unwrap();
        assert_eq!((b.title.as_str(), b.rel.as_deref()), ("b.bin didn\u{2019}t upload", Some("a/b.bin")));
        // Dismissed, it does not come back with the next try; with another reason it does.
        assert!(f.dismiss(b.id));
        f.problem(Problem::upload("a/b.bin", "full".into()));
        assert_eq!(f.problems().len(), 1);
        f.problem(Problem::upload("a/b.bin", "too large".into()));
        assert_eq!(f.problems().len(), 2);
        f.solved(&up_key("a/b.bin"));
        assert_eq!(f.problems().len(), 1);
        // One of the two versions goes, also with its folder.
        f.gone("c");
        assert_eq!(f.problems().len(), 1, "another item whose name begins the same");
        f.gone("c (conflict).txt");
        assert!(f.problems().is_empty());
        f.problem(Problem::conflict("d/c.txt", "d/c (conflict).txt"));
        f.gone("d");
        assert!(f.problems().is_empty());
        f.problem(Problem::sign_in());
        assert!(!f.dismiss(f.problems()[0].id), "this one waits for the user");
    }

    #[test]
    fn a_list_of_names_is_one_line() {
        let f = Feed::default();
        let set = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<std::collections::BTreeSet<_>>();
        f.names(HIDDEN, &set(&["Q?.txt"]));
        let p = f.problems().remove(0);
        assert!(p.title.contains("\u{201c}Q?.txt\u{201d}") && p.text.contains("Q?.txt") && p.rel.is_none(), "{p:?}");
        f.names(HIDDEN, &set(&["Q?.txt", "a/b:c"]));
        assert_eq!((f.problems().len(), f.problems()[0].items.len()), (1, 2));
        f.gone("a");
        assert_eq!(f.problems()[0].items.len(), 2, "the engine says when one is gone");
        // Dismissed: a shorter list stays so, a new name shows it again.
        assert!(f.dismiss(f.problems()[0].id));
        f.names(HIDDEN, &set(&["a/b:c"]));
        assert!(f.problems().is_empty() && f.all().len() == 1);
        f.names(HIDDEN, &set(&["a/b:c", "x|y"]));
        assert_eq!(f.problems().len(), 1);
        f.names(HIDDEN, &set(&[]));
        assert!(f.all().is_empty());
        let many: std::collections::BTreeSet<String> = (0..2000).map(|i| format!("l{i}")).collect();
        f.names(LINKS, &many);
        let p = f.problems().remove(0);
        assert!(p.title.starts_with("2,000 links are not synced") && p.items.len() == MOST_ITEMS && p.text.len() < 400, "{p:?}");
        f.names(ONLY_HERE, &set(&["w/notes.log"]));
        assert_eq!(f.problems().len(), 2);
    }

    #[test]
    fn what_may_pass_is_a_problem_only_when_it_lasts() {
        let f = Feed::default();
        let p = || Problem::upload("open.docx", "open".into());
        f.may_pass(p());
        assert!(f.problems().is_empty());
        std::thread::sleep(PATIENCE + Duration::from_millis(50));
        f.may_pass(p());
        assert_eq!(f.problems().len(), 1);
        f.solved(&up_key("open.docx"));
        f.may_pass(p());
        assert!(f.problems().is_empty(), "it begins anew");
    }

    #[test]
    fn the_lists_have_a_limit() {
        let f = Feed::default();
        for i in 0..500 {
            f.did(Did::Uploaded, &format!("f{i}"));
            f.problem(Problem::upload(&format!("f{i}"), "full".into()));
        }
        assert_eq!((f.events().len(), f.events()[0].rel.as_str()), (MOST_RECENT, "f499"));
        assert_eq!(f.problems().len(), MOST_PROBLEMS);
        assert!(f.unsaved().events.len() <= MOST_RECENT);
        f.problem(Problem::conflict("c.txt", "c2.txt"));
        f.problem(Problem::sign_in());
        assert!(f.problems().len() == MOST_PROBLEMS && f.problems()[0].kind == Kind::SignIn);
        assert!(f.problems().iter().any(|p| p.kind == Kind::Conflict), "a conflict is not left out");
        // The same event again and again is one.
        f.did(Did::Uploaded, "often");
        f.did(Did::Uploaded, "often");
        assert_eq!(f.events().iter().filter(|e| e.rel == "often").count(), 1);
    }

    #[test]
    fn what_the_server_keeps_is_one_line_for_a_folder() {
        let f = Feed::default();
        let lines = || f.problems().into_iter().map(|p| p.title).collect::<Vec<_>>();
        f.kept("a/x.txt", false, "Not allowed.");
        assert_eq!(lines(), ["x.txt was not deleted online"]);
        let p = &f.problems()[0];
        assert!(p.kind == Kind::Error && p.rel.is_none() && p.other.as_deref() == Some("a/x.txt") && p.text.starts_with("Not allowed. "));
        for i in 0..1200 {
            f.kept(&format!("a/f{i}"), false, "Not allowed.");
            if i == 298 {
                assert_eq!(lines(), ["300 items in \u{201c}a\u{201d} were not deleted online"]);
            }
        }
        assert_eq!(lines(), ["Many items in \u{201c}a\u{201d} were not deleted online"]);
        f.kept("a/s/y.txt", false, "Not allowed.");
        f.kept("ab/z.txt", false, "Not allowed.");
        assert_eq!(lines().len(), 3);
        // The folder itself, after what is in it: one line instead of theirs.
        f.kept("a", true, "Not allowed.");
        assert_eq!(f.problems().iter().map(|p| p.key.as_str()).collect::<Vec<_>>(), ["kept:", "kept:ab"]);
        // It works later, or the item goes in another way: the line goes.
        f.gone("a");
        f.kept("ab/z2.txt", false, "Changed.");
        assert!(f.problems()[0].title.starts_with("2 items in") && f.problems()[0].text.contains("several reasons"));
        f.gone("ab/z.txt");
        assert_eq!(lines(), ["z2.txt was not deleted online"]);
        // Dismissed, it comes back when it is refused again.
        assert!(f.dismiss(f.problems()[0].id) && lines().is_empty());
        f.kept("ab/z2.txt", false, "Changed.");
        assert_eq!((lines().len(), f.problems()[0].items.len()), (1, 1));
        f.gone("ab");
        assert!(f.all().is_empty());
        // Many of them never push out a conflict.
        f.problem(Problem::conflict("c.txt", "c2.txt"));
        for i in 0..2 * MOST_PROBLEMS {
            f.kept(&format!("d{i}/x"), false, "Not allowed.");
        }
        assert!(f.problems().len() == MOST_PROBLEMS && f.problems().iter().any(|p| p.kind == Kind::Conflict));
        f.problem(Problem::sign_in());
        assert!(f.problems()[0].kind == Kind::SignIn && f.problems().iter().any(|p| p.kind == Kind::Conflict));
    }

    #[test]
    fn refused_names_have_lines_of_their_own() {
        let f = Feed::default();
        let lines = || f.problems().into_iter().map(|p| p.title).collect::<Vec<_>>();
        f.kept("a/x", false, "Not allowed.");
        f.not_renamed("a/x", false, "Not allowed.");
        f.not_renamed("a/x", true, "Not allowed.");
        let mut all = lines();
        all.sort();
        assert_eq!(all, ["x was not deleted online", "x was not moved online", "x was not renamed online"]);
        f.not_renamed("a/y", false, "Taken.");
        assert!(lines().contains(&"2 items in \u{201c}a\u{201d} were not renamed online".to_string()));
        // One of them got its new name after all; then the folder goes.
        f.gone("a/x");
        assert_eq!(lines(), ["y was not renamed online"]);
        assert!(f.problems()[0].key == "renamed:a" && f.problems()[0].items == ["a/y"]);
        f.gone("a");
        assert!(f.all().is_empty());
    }

    #[test]
    fn reasons_are_plain() {
        let why = |e: DavError| reason(&anyhow::Error::from(e).context("upload"), Some(840 * 1024 * 1024));
        let full = why(DavError::Http(507)).unwrap();
        assert!(full.text.contains("storage is full") && full.text.contains("840 MB") && full.slow && !full.may_pass);
        assert!(why(DavError::Http(413)).unwrap().text.contains("larger than the server accepts"));
        assert!(why(DavError::Http(400)).unwrap().text.contains("does not allow this file name"));
        assert!(why(DavError::Forbidden).unwrap().text.contains("permission"));
        assert!(why(DavError::Http(423)).unwrap().may_pass);
        assert!(why(DavError::Unreachable("x".into())).is_none() && why(DavError::Paused).is_none());
        let open = reason(&anyhow::Error::from(std::io::Error::from_raw_os_error(32)).context("upload"), None).unwrap();
        assert!(!cfg!(windows) || open.text.contains("Another program") && open.may_pass);
        assert!(reason(&anyhow::anyhow!("file changed during upload"), None).is_none());
        assert_eq!((size_text(12), size_text(1_500_000), size_text(3 << 30)), ("12 bytes".into(), "1.4 MB".into(), "3.0 GB".into()));
        assert_eq!(Problem::held(1284).title, "1,284 items were deleted online");
    }
}
