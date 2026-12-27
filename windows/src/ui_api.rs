//! What the window shows and does. The window's code knows nothing of the engine: it asks `state` twice a second and
//! hands over a `Command` for every button.
//!
//! `state` only copies what the threads of the engine have written down: it takes no lock of the database, and asks
//! neither the server nor the folder. `command` returns at once; what takes time runs on a thread of its own.
//! Nothing in here hands out a password, a token or the address of a sign-in page.
#![allow(dead_code)] // (called by the window)

use std::{
    path::{Component, Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    thread,
};

use serde::{Deserialize, Serialize};

use crate::{
    app::{self, Phase},
    blocklist,
    config::{self, VERSION},
    plain::plain,
    engine::{Behind, Core, WaitsFor},
    feed::{self, size_text},
    logf, prefs,
    progress::Way,
    startup, update, updater,
};
#[cfg(not(test))]
use crate::tray;

const MOST_TRANSFERS: usize = 20;
const MOST_NAMES: usize = 200;
/// The longest pause with an end.
const LONGEST_PAUSE: f64 = 366.0 * 24.0 * 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PhaseName {
    SignedOut,
    SigningIn,
    Starting,
    Running,
    SigningOut,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    UpToDate,
    Syncing,
    Checking,
    Paused,
    Offline,
    Attention,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub phase: PhaseName,
    pub status: Status,
    /// The sign-in is being renewed: Cloud Sync waits for the browser, and goes on running (the phase stays "running").
    pub signing_in_again: bool,
    pub title: String,
    pub subtitle: String,
    pub account: Option<Account>,
    /// The name of the server, also when signed out.
    pub server: String,
    pub folder: String,
    pub version: &'static str,
    pub last_check: Option<i64>,
    pub pause: Pause,
    pub progress: Progress,
    pub transfers: Vec<Transfer>,
    pub waiting: Vec<Waiting>,
    pub waiting_count: usize,
    pub recent: Vec<Recent>,
    pub problems: Vec<Problem>,
    pub settings: Settings,
    pub update: Update,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub user: String,
    pub display_name: Option<String>,
    pub server: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pause {
    pub on: bool,
    pub until: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub files_left: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub up_bps: u64,
    pub down_bps: u64,
    pub seconds_left: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    pub id: String,
    pub name: String,
    pub path: String,
    pub direction: &'static str,
    pub done: u64,
    pub total: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Waiting {
    pub name: String,
    pub path: String,
    pub kind: &'static str,
    pub since: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recent {
    pub name: String,
    pub path: String,
    pub kind: &'static str,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    pub id: String,
    pub kind: &'static str,
    pub title: String,
    pub text: String,
    pub at: i64,
    pub path: Option<String>,
    pub count: Option<u64>,
    pub action: &'static str,
    pub can_dismiss: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub start_at_login: bool,
    pub auto_update: bool,
    pub upload_limit: u64,
    pub download_limit: u64,
    pub blocked: Vec<Blocked>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Blocked {
    pub pattern: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    pub state: updater::State,
    pub version: Option<String>,
    pub checked_at: Option<i64>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
pub enum Command {
    SignIn,
    CancelSignIn,
    SignInAgain,
    SignOut { confirmed: bool },
    SyncNow,
    /// None: until it is resumed.
    Pause { minutes: Option<f64> },
    Resume,
    OpenFolder,
    OpenWeb,
    OpenLog,
    OpenBlocklistFile,
    ShowItem { path: String },
    Retry { id: String },
    Dismiss { id: String },
    HeldRemovals,
    ApproveRemovals { token: String },
    SetStartAtLogin { on: bool },
    SetAutoUpdate { on: bool },
    SetLimits { upload: u64, download: u64 },
    AddBlocked { pattern: String },
    RemoveBlocked { pattern: String },
    CheckUpdate,
    OpenReleaseNotes,
    Quit,
}

// MARK: - State

/// A path as the user knows it, from the sync folder on.
fn shown(rel: &str) -> String {
    rel.replace('/', "\\")
}

fn name(rel: &str) -> String {
    feed::name_of(rel).to_string()
}

fn count(n: usize, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{} {one}s", feed::thousands(n)) }
}

fn clock(at: i64) -> String {
    let Some(t) = chrono::DateTime::from_timestamp(at, 0) else { return String::new() };
    let t = t.with_timezone(&chrono::Local);
    let today = t.date_naive() == chrono::Local::now().date_naive();
    t.format(if today { "%-I:%M %p" } else { "%b %-d, %-I:%M %p" }).to_string()
}

pub fn state() -> State {
    // (The lock of the phase is let go before anything else is asked.)
    let (phase, core, failed) = match &*app::phase() {
        Phase::Starting => (PhaseName::Starting, None, None),
        Phase::SigningIn { .. } => (PhaseName::SigningIn, None, None),
        Phase::SigningOut => (PhaseName::SigningOut, None, None),
        Phase::SignedOut => (PhaseName::SignedOut, None, None),
        Phase::Failed(e) => (PhaseName::Error, None, Some(e.clone())),
        Phase::Running { core, .. } => (PhaseName::Running, Some(core.clone()), None),
    };
    let saved = prefs::get();
    let until = match &core {
        Some(c) => c.dav.control.paused_until(),
        None => saved.pause(),
    };
    let update = updater::status();
    let mut s = State {
        phase,
        status: Status::Checking,
        signing_in_again: false,
        title: String::new(),
        subtitle: String::new(),
        account: app::account().map(|a| Account {
            display_name: core.as_ref().and_then(|c| c.owner()).filter(|n| !n.is_empty()),
            user: a.user,
            server: Some(config::HOST.into()),
        }),
        server: config::HOST.into(),
        folder: config::sync_root().display().to_string(),
        version: VERSION,
        last_check: None,
        pause: Pause { on: until.is_some(), until: until.flatten() },
        progress: Progress::default(),
        transfers: Vec::new(),
        waiting: Vec::new(),
        waiting_count: 0,
        recent: Vec::new(),
        problems: Vec::new(),
        settings: Settings {
            start_at_login: startup::is_on(),
            auto_update: !saved.ask_before_update,
            upload_limit: saved.upload_limit,
            download_limit: saved.download_limit,
            blocked: blocklist::listed().into_iter().map(|(pattern, is_default)| Blocked { pattern, is_default }).collect(),
        },
        update: Update { state: update.state, version: update.version, checked_at: update.checked_at, text: update.text },
    };
    let (status, title, subtitle) = match phase {
        PhaseName::Starting => (Status::Checking, "Starting\u{2026}", String::new()),
        PhaseName::SigningIn => (Status::Checking, "Sign in in your browser", "Waiting for your approval there.".into()),
        PhaseName::SigningOut => (Status::Checking, "Signing out\u{2026}", String::new()),
        PhaseName::SignedOut => (Status::Attention, "Signed out", "Sign in to see your files in File Explorer.".into()),
        PhaseName::Error => (Status::Attention, "Something went wrong", failed.unwrap_or_default()),
        PhaseName::Running => (Status::UpToDate, "", String::new()),
    };
    (s.status, s.title, s.subtitle) = (status, title.into(), subtitle);
    if let Some(core) = core {
        fill(&mut s, &core);
    }
    s
}

/// Changes made online that are not here yet, though the server was checked: which, and why.
fn behind(all: &[(String, Behind)]) -> Option<(String, String)> {
    let some = |why: Behind| -> Vec<&str> { all.iter().filter(|(_, w)| *w == why).map(|(r, _)| r.as_str()).collect() };
    let named = |items: &[&str]| match items {
        [one] => format!("\u{201c}{}\u{201d}", name(one)),
        [first, rest @ ..] => format!("\u{201c}{}\u{201d} and {} more", name(first), feed::thousands(rest.len())),
        [] => String::new(),
    };
    let (open, unclear, later) = (some(Behind::InUse), some(Behind::Unclear), some(Behind::Later));
    let waits = |n: usize| if n == 1 { "1 change from online waits".to_string() } else { format!("{} changes from online wait", feed::thousands(n)) };
    if !open.is_empty() {
        let (are, they) = if open.len() == 1 { ("is", "it is") } else { ("are", "they are") };
        return Some((waits(open.len()), format!("{} {are} open in a program, or changed here a moment ago. The online version arrives when {they} closed.", named(&open))));
    }
    if !unclear.is_empty() {
        return Some((waits(unclear.len()), format!("The server gives no details of {}. Cloud Sync asks again by itself.", named(&unclear))));
    }
    (!later.is_empty()).then(|| ("Changes from online wait".into(), "Cloud Sync tries again by itself in a moment.".into()))
}

/// What the running engine knows.
fn fill(s: &mut State, core: &Core) {
    let st = &core.status;
    let last = st.last_poll.load(Ordering::Relaxed);
    s.last_check = (last > 0).then_some(last);

    let (board, sum) = (core.board(), core.transfers.sum());
    let (up, down) = (core.dav.control.up.speed(), core.dav.control.down.speed());
    let total = sum.total + board.bytes;
    let left = total.saturating_sub(sum.done);
    s.progress = Progress {
        files_left: board.files + sum.running,
        bytes_done: sum.done.min(total),
        bytes_total: total,
        up_bps: up,
        down_bps: down,
        seconds_left: (left > 0 && up + down > 0).then(|| left.div_ceil((up + down).max(1))),
    };
    let transfer = |t: Arc<crate::progress::Transfer>| Transfer {
        id: t.id.to_string(),
        name: name(&t.rel),
        path: shown(&t.rel),
        direction: if t.way == Way::Up { "up" } else { "down" },
        done: t.done().min(t.total),
        total: Some(t.total),
    };
    s.transfers = core.transfers.list(MOST_TRANSFERS).into_iter().map(transfer).collect();
    s.waiting_count = board.count;
    s.waiting = board
        .first
        .into_iter()
        .map(|w| Waiting {
            name: name(&w.rel),
            path: shown(&w.rel),
            kind: match w.what {
                WaitsFor::Upload => "upload",
                WaitsFor::Delete => "delete",
                WaitsFor::Rename => "rename",
            },
            since: w.since,
        })
        .collect();
    s.recent = core
        .feed
        .events()
        .into_iter()
        .map(|e| Recent {
            name: name(&e.rel),
            path: shown(&e.rel),
            kind: match e.did {
                feed::Did::Uploaded => "uploaded",
                feed::Did::Downloaded => "downloaded",
                feed::Did::Deleted => "deleted",
                feed::Did::Renamed => "renamed",
                feed::Did::Conflict => "conflict",
            },
            at: e.at,
        })
        .collect();
    let sign_in_error = app::sign_in_error();
    s.problems = core.feed.problems().into_iter().map(|p| problem(p, sign_in_error.as_deref())).collect();

    let checking = st.checking.load(Ordering::Relaxed);
    let waits = board.files + board.changes;
    s.signing_in_again = app::signing_in_url().is_some();
    (s.status, s.title, s.subtitle) = if s.signing_in_again {
        (Status::Attention, "Sign in in your browser".into(), "Waiting for your approval there.".into())
    } else if let Some(first) = s.problems.first() {
        match s.problems.len() {
            1 => (Status::Attention, first.title.clone(), first.text.clone()),
            n => (Status::Attention, format!("{n} things need your attention"), first.title.clone()),
        }
    } else if s.pause.on {
        let mut text = s.pause.until.map_or("Until you resume".to_string(), |u| format!("Until {}", clock(u)));
        if s.waiting_count > 0 {
            text += &format!(" \u{b7} {} waiting", count(s.waiting_count, "change"));
        }
        (Status::Paused, "Paused".into(), text)
    } else if st.offline.load(Ordering::Relaxed) {
        (Status::Offline, "Offline".into(), "The server can\u{2019}t be reached. Changes are sent as soon as it can.".into())
    } else if sum.running > 0 || waits > 0 {
        let title = if s.progress.files_left > 0 {
            format!("Syncing {}", count(s.progress.files_left, "file"))
        } else {
            format!("Sending {}", count(board.changes, "change"))
        };
        let text = if total > 0 { format!("{} of {}", size_text(s.progress.bytes_done), size_text(total)) } else { String::new() };
        (Status::Syncing, title, text)
    } else if s.waiting_count > 0 || board.unfinished {
        // What failed waits for its next try, also when the user does not want to see the problem any more.
        (Status::Syncing, format!("{} waiting", count(s.waiting_count.max(1), "change")), "Not on the server yet. Cloud Sync tries again by itself.".into())
    } else if let Some((title, text)) = behind(&core.behind()) {
        (Status::Syncing, title, text)
    } else if checking >= 10 || last == 0 {
        // (Fewer: files that were just opened or closed.)
        let text = if checking >= 10 { format!("Looking at {}", count(checking, "item")) } else { String::new() };
        (Status::Checking, "Checking for changes".into(), text)
    } else {
        let mut text = format!("Checked {}", clock(last));
        let hidden = st.skipped_names.load(Ordering::Relaxed);
        if hidden > 0 {
            // (Which ones: in the log.) Before, nothing in the windows said why such a file is missing here.
            text += &format!(" \u{b7} {} with a name that Windows can\u{2019}t show", count(hidden, "item"));
        }
        (Status::UpToDate, "Up to date".into(), text)
    };
}

fn problem(p: feed::Problem, sign_in_error: Option<&str>) -> Problem {
    let (kind, action) = match p.kind {
        feed::Kind::SignIn => ("signIn", "signInAgain"),
        feed::Kind::Conflict => ("conflict", "showBoth"),
        feed::Kind::UploadFailed => ("uploadFailed", "retry"),
        feed::Kind::HeldRemovals => ("heldRemovals", "reviewRemovals"),
        feed::Kind::Error => ("error", if p.rel.is_some() { "retry" } else { "showLog" }),
    };
    let text = match sign_in_error {
        Some(e) if p.kind == feed::Kind::SignIn => format!("{} The last try did not work: {e}", p.text),
        _ => p.text,
    };
    Problem {
        id: p.id.to_string(),
        kind,
        title: p.title,
        text,
        at: p.at,
        // (Of two versions the copy, which lies beside the file.)
        path: p.other.as_deref().or(p.rel.as_deref()).map(shown),
        count: p.count,
        action,
        can_dismiss: feed::can_dismiss(p.kind),
    }
}

// MARK: - Commands

type Answer = Result<Option<String>, String>;

const NOT_RUNNING: &str = "Cloud Sync is not signed in.";

fn running() -> Result<Arc<Core>, String> {
    app::running().ok_or_else(|| NOT_RUNNING.into())
}

/// What went wrong with a setting, in plain words. The details are in the log.
fn failed(what: &str) -> impl Fn(anyhow::Error) -> String + '_ {
    move |e| {
        logf!("{what} {e:#}");
        format!("{what} {}", plain(&e))
    }
}

pub fn command(cmd: Command) -> Answer {
    match cmd {
        Command::SignIn => {
            if let Some(page) = app::signing_in_url() {
                open(page); // once more
            } else if app::is_signed_out() {
                app::sign_in();
            } else {
                return Err("Cloud Sync is signed in, or still busy with the last sign-in or sign-out.".into());
            }
        }
        Command::CancelSignIn => {
            if !app::cancel_sign_in() {
                return Err("No sign-in is waiting.".into());
            }
        }
        Command::SignInAgain => match app::signing_in_url() {
            Some(page) => open(page),
            None => {
                running()?;
                app::sign_in_again();
            }
        },
        Command::SignOut { confirmed } => {
            if !app::can_sign_out() {
                return Err(NOT_RUNNING.into());
            }
            if !confirmed {
                return Ok(Some(sign_out_warning(app::unsent())));
            }
            thread::spawn(app::sign_out);
        }
        Command::SyncNow => {
            if running()?.is_paused() {
                return Err("Cloud Sync is paused. Resume it to sync.".into());
            }
            app::sync_now();
        }
        Command::Pause { minutes } => {
            let seconds = match minutes {
                None => None,
                Some(m) if m.is_finite() && m > 0.0 => Some((m.min(LONGEST_PAUSE) * 60.0).ceil() as u64),
                Some(_) => return Err("The pause needs a time that is still to come.".into()),
            };
            app::pause(seconds).map_err(failed("The pause could not be saved."))?;
        }
        Command::Resume => app::resume().map_err(failed("Cloud Sync could not be resumed."))?,
        Command::OpenFolder => open(config::sync_root().display().to_string()),
        Command::OpenWeb => open(format!("{}/apps/files", config::server_url())),
        Command::OpenLog => open(config::data_dir().join("log.txt").display().to_string()),
        Command::OpenBlocklistFile => open(config::data_dir().join("blocklist.txt").display().to_string()),
        Command::ShowItem { path } => show_item(item(&config::sync_root(), &path)?),
        Command::Retry { id } => {
            let core = running()?;
            if !id.parse().is_ok_and(|id| core.retry(id)) {
                return Err("There is nothing to try again: this is settled.".into());
            }
            if core.is_paused() {
                return Ok(Some("Cloud Sync is paused. It tries again when you resume.".into()));
            }
        }
        Command::Dismiss { id } => {
            let core = running()?;
            let id = id.parse().map_err(|_| "This is settled already.".to_string())?;
            if core.feed.get(id).is_some_and(|p| !feed::can_dismiss(p.kind)) {
                return Err("This goes away when you have answered it.".into());
            }
            core.feed.dismiss(id); // (already gone: just as well)
        }
        Command::HeldRemovals => {
            let (items, token) = running()?.held_list().ok_or_else(nothing_held)?;
            let mut names: Vec<&str> = items.iter().map(|(rel, _)| rel.as_str()).collect();
            names.sort_unstable();
            let names: Vec<String> = names.into_iter().take(MOST_NAMES).map(shown).collect();
            return Ok(Some(serde_json::json!({ "count": items.len(), "names": names, "token": token }).to_string()));
        }
        Command::ApproveRemovals { token } => {
            let core = running()?;
            let (items, now) = core.held_list().ok_or_else(nothing_held)?;
            if token != now {
                return Err("The list has changed since you looked at it. Please look at it again.".into());
            }
            app::approve_removals(items);
            if core.is_paused() {
                return Ok(Some("Cloud Sync is paused. The items are removed from this PC when you resume.".into()));
            }
        }
        Command::SetStartAtLogin { on } => startup::set(on).map_err(failed("Windows did not accept the change."))?,
        Command::SetAutoUpdate { on } => drop(prefs::change(|p| p.ask_before_update = !on).map_err(failed("The setting could not be saved."))?),
        Command::SetLimits { upload, download } => app::set_limits(upload, download).map_err(failed("The limits could not be saved."))?,
        Command::AddBlocked { pattern } => blocklist::add(&pattern)?,
        Command::RemoveBlocked { pattern } => {
            blocklist::remove(&pattern)?;
            if let Some(core) = app::running() {
                core.list_changed(); // what it kept on this PC only is uploaded now
            }
        }
        Command::CheckUpdate => updater::check_for_window(),
        // (The list, the newest first. A page for this very version is there only when it was published.)
        Command::OpenReleaseNotes => open(format!("https://github.com/{}/releases", update::REPOSITORY)),
        Command::Quit => quit(),
    }
    Ok(None)
}

fn nothing_held() -> String {
    "No removals are waiting for you right now. If Cloud Sync has just started, wait until it has checked the server.".into()
}

fn sign_out_warning(unsent: usize) -> String {
    let mut text = String::from("Sign out of Cloud Sync on this PC?\n\n");
    if unsent > 0 {
        text += &format!(
            "Cloud Sync has not finished: up to {} may not be on the server yet. If you sign out now they are not sent. Files stay on this PC, in a folder that is set aside when you sign in again; renames and deletes that were not sent are lost.\n\n",
            count(unsent, "change")
        );
    }
    text += "Files that are only in the cloud disappear from the Cloud Sync folder. ";
    text + if unsent > 0 { "Everything that was sent stays on the server." } else { "Everything stays on the server." }
}

/// The place of an item in the sync folder; `path` begins at the folder, or is the whole path. Nothing outside it.
fn item(root: &Path, path: &str) -> Result<PathBuf, String> {
    let outside = || "That is not in the Cloud Sync folder.".to_string();
    let path = path.replace('/', "\\");
    let top = root.display().to_string();
    let inside = match (path.get(..top.len()), path.get(top.len()..)) {
        (Some(a), Some(b)) if a.to_lowercase() == top.to_lowercase() && (b.is_empty() || b.starts_with('\\')) => b.trim_start_matches('\\'),
        _ => path.as_str(),
    };
    let normal = Path::new(inside).components().all(|c| matches!(c, Component::Normal(_)));
    // (A colon: a drive, or a second stream of a file. A quote would end the path on the command line.)
    if !normal || inside.contains([':', '"', '*', '?', '<', '>', '|']) || inside.chars().any(char::is_control) {
        return Err(outside());
    }
    Ok(root.join(inside))
}

#[cfg(not(test))]
fn open(what: String) {
    thread::spawn(move || tray::open_url(&what));
}

/// Selects the item in File Explorer. When it is gone, the folder it was in is shown.
#[cfg(not(test))]
fn show_item(path: PathBuf) {
    use std::os::windows::process::CommandExt;
    thread::spawn(move || {
        if std::fs::symlink_metadata(&path).is_ok() {
            let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
        } else if let Some(folder) = path.ancestors().skip(1).find(|p| p.is_dir()) {
            tray::open_path(folder);
        }
    });
}

#[cfg(not(test))]
fn quit() {
    tray::request_quit(tray::Why::User);
}

/// Tests open nothing on the screen: what would have been opened.
#[cfg(test)]
static OPENED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
#[cfg(test)]
fn open(what: String) {
    OPENED.lock().unwrap().push(what);
}
#[cfg(test)]
fn show_item(path: PathBuf) {
    open(format!("select {}", path.display()));
}
#[cfg(test)]
fn quit() {
    open("quit".into());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Command {
        serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}"))
    }

    #[test]
    fn every_command_of_the_contract_is_understood() {
        for (json, cmd) in [
            (r#"{"cmd":"signIn"}"#, Command::SignIn),
            (r#"{"cmd":"cancelSignIn"}"#, Command::CancelSignIn),
            (r#"{"cmd":"signInAgain"}"#, Command::SignInAgain),
            (r#"{"cmd":"signOut","confirmed":false}"#, Command::SignOut { confirmed: false }),
            (r#"{"cmd":"syncNow"}"#, Command::SyncNow),
            (r#"{"cmd":"pause","minutes":60}"#, Command::Pause { minutes: Some(60.0) }),
            (r#"{"cmd":"pause","minutes":null}"#, Command::Pause { minutes: None }),
            (r#"{"cmd":"pause"}"#, Command::Pause { minutes: None }),
            (r#"{"cmd":"resume"}"#, Command::Resume),
            (r#"{"cmd":"openFolder"}"#, Command::OpenFolder),
            (r#"{"cmd":"openWeb"}"#, Command::OpenWeb),
            (r#"{"cmd":"openLog"}"#, Command::OpenLog),
            (r#"{"cmd":"openBlocklistFile"}"#, Command::OpenBlocklistFile),
            (r#"{"cmd":"showItem","path":"a\\b.txt"}"#, Command::ShowItem { path: "a\\b.txt".into() }),
            (r#"{"cmd":"retry","id":"3"}"#, Command::Retry { id: "3".into() }),
            (r#"{"cmd":"dismiss","id":"3"}"#, Command::Dismiss { id: "3".into() }),
            (r#"{"cmd":"heldRemovals"}"#, Command::HeldRemovals),
            (r#"{"cmd":"approveRemovals","token":"x"}"#, Command::ApproveRemovals { token: "x".into() }),
            (r#"{"cmd":"setStartAtLogin","on":true}"#, Command::SetStartAtLogin { on: true }),
            (r#"{"cmd":"setAutoUpdate","on":false}"#, Command::SetAutoUpdate { on: false }),
            (r#"{"cmd":"setLimits","upload":1000000,"download":0}"#, Command::SetLimits { upload: 1_000_000, download: 0 }),
            (r#"{"cmd":"addBlocked","pattern":"*.raw"}"#, Command::AddBlocked { pattern: "*.raw".into() }),
            (r#"{"cmd":"removeBlocked","pattern":"*.raw"}"#, Command::RemoveBlocked { pattern: "*.raw".into() }),
            (r#"{"cmd":"checkUpdate"}"#, Command::CheckUpdate),
            (r#"{"cmd":"openReleaseNotes"}"#, Command::OpenReleaseNotes),
            (r#"{"cmd":"quit"}"#, Command::Quit),
        ] {
            assert_eq!(parse(json), cmd, "{json}");
        }
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"format"}"#).is_err());
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"signOut"}"#).is_err(), "never without the answer to the question");
    }

    #[test]
    fn only_items_of_the_sync_folder_are_shown() {
        let root = Path::new(r"C:\Users\Ann\Cloud Sync");
        for (path, is) in [
            (r"docs\a.txt", r"docs\a.txt"),
            ("docs/a.txt", r"docs\a.txt"),
            (r"c:\users\ann\cloud sync\docs\a.txt", r"docs\a.txt"),
        ] {
            assert_eq!(item(root, path), Ok(root.join(is)), "{path}");
        }
        for path in [r"..\x", r"docs\..\..\x", r"C:\Windows\x", r"C:\Users\Ann\Cloud Sync 2\x", r"\\server\share", r"\x", "C:x", r#"a" /root,"C:\"#, "a.txt:stream", "a\nb"] {
            assert!(item(root, path).is_err(), "{path}");
        }
    }

    #[test]
    fn settings_and_answers_without_an_account() {
        let _one = app::tests::ONE.lock().unwrap_or_else(|e| e.into_inner());
        let _reg = startup::tests::ONE.lock().unwrap_or_else(|e| e.into_inner());
        let _clean = startup::tests::Clean;
        app::quit();
        assert_eq!((state().phase, state().status), (PhaseName::SignedOut, Status::Attention));
        for c in [Command::SyncNow, Command::SignInAgain, Command::SignOut { confirmed: true }, Command::HeldRemovals, Command::Retry { id: "1".into() }] {
            assert_eq!(command(c.clone()), Err(NOT_RUNNING.into()), "{c:?}");
        }
        assert_eq!(command(Command::SetStartAtLogin { on: true }), Ok(None));
        assert!(state().settings.start_at_login);
        assert_eq!(command(Command::SetStartAtLogin { on: false }), Ok(None));
        assert!(!state().settings.start_at_login && startup::tests::choice() == Some(0));

        // On until the user turns it off, and that stays.
        assert!(state().settings.auto_update);
        assert_eq!(command(Command::SetAutoUpdate { on: false }), Ok(None));
        prefs::forget();
        assert!(!state().settings.auto_update);
        assert_eq!(command(Command::SetAutoUpdate { on: true }), Ok(None));
        assert!(state().settings.auto_update);

        // Also with no engine: kept in the file for the next start. A limit too low to work is raised.
        assert_eq!(command(Command::SetLimits { upload: 5, download: 1_000_000 }), Ok(None));
        assert_eq!(command(Command::Pause { minutes: Some(90.0) }), Ok(None));
        prefs::forget();
        let s = state();
        assert_eq!((s.settings.upload_limit, s.settings.download_limit), (16 * 1024, 1_000_000));
        let left = s.pause.until.unwrap() - chrono::Utc::now().timestamp();
        assert!(s.pause.on && (5390..=5400).contains(&left), "{left}");
        assert!(command(Command::Pause { minutes: Some(f64::NAN) }).is_err());
        assert_eq!(command(Command::Resume), Ok(None));
        assert_eq!(state().pause, Pause::default());
        assert_eq!(command(Command::SetLimits { upload: 0, download: 0 }), Ok(None));

        // The list of blocked files, with a note in it.
        let file = config::data_dir().join("blocklist.txt");
        std::fs::write(&file, "# my own\r\n*.tmp\r\n*.raw\r\n").unwrap();
        assert_eq!(command(Command::AddBlocked { pattern: " private/ ".into() }), Ok(None));
        assert!(command(Command::AddBlocked { pattern: "private/".into() }).is_err(), "there already");
        assert_eq!(command(Command::RemoveBlocked { pattern: "*.raw".into() }), Ok(None));
        assert!(command(Command::RemoveBlocked { pattern: "*.raw".into() }).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "# my own\r\n*.tmp\r\nprivate/\r\n");
        let list: Vec<(String, bool)> = state().settings.blocked.into_iter().map(|b| (b.pattern, b.is_default)).collect();
        assert_eq!(list, [("*.tmp".to_string(), true), ("private/".to_string(), false)]);
        let _ = std::fs::remove_file(&file);

        // What is opened. (A test only writes it down.)
        OPENED.lock().unwrap().clear();
        for c in [Command::OpenWeb, Command::OpenReleaseNotes, Command::ShowItem { path: "a/b.txt".into() }] {
            assert_eq!(command(c), Ok(None));
        }
        assert!(command(Command::ShowItem { path: r"C:\Windows".into() }).is_err());
        let opened = std::mem::take(&mut *OPENED.lock().unwrap());
        assert_eq!(opened.len(), 3);
        assert!(opened[0].ends_with("/apps/files") && opened[1].ends_with("/releases") && opened[2].ends_with(r"Cloud Sync\a\b.txt"), "{opened:?}");
    }

    #[test]
    fn signing_out_says_what_is_lost() {
        assert!(sign_out_warning(0).ends_with("Everything stays on the server."));
        let w = sign_out_warning(1);
        assert!(w.contains("up to 1 change may not") && w.contains("not sent are lost"), "{w}");
    }
}
