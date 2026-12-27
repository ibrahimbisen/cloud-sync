//! Updates from the GitHub Releases of the public repository (update::REPOSITORY), read without a login.
//!
//! At start (after a minute) and every 30 minutes, and on "Check for Updates…", GitHub is asked for the newest release.
//! When it is newer, CloudSync-<version>-windows-setup.exe and its signed manifest are downloaded into
//! %LOCALAPPDATA%\CloudSync\Updates and checked: the manifest's ed25519 signature (public key built into
//! this app) and the installer's SHA-256 and size. Then it is installed without a question, at the first good moment: when
//! that is, and when Cloud Sync gives up on a version, is in auto_update.rs. The installer runs silently (/S /RELAUNCH), asks
//! the app to quit, replaces it and starts it again.
//!
//! With "Install updates automatically" turned off, a dialog asks "Cloud Sync X is available. Update now?" [Update]
//! [Later], only while nothing transfers. Later = not again for 24 hours (that version).
//!
//! Anything that fails a check is deleted and logged, never run. A check that fails (offline, GitHub's limit of
//! requests, no public release, a cut download) is logged; only a manual one shows it.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::Ordering,
        mpsc::{self, RecvTimeoutError, Sender},
        Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context};
use serde::{Deserialize, Serialize};

use crate::{
    app::{self, phase, Phase},
    auto_update::{self, again, begun, still_ahead, Again, AllTries, Moment, Step, Wait},
    config::{self, VERSION},
    github::Source,
    logf, prefs, tray,
    ui::question,
    update::{self, Decision, Kind, Problem, Release, UpdateFile, Version},
};

/// Who asks for a check.
#[derive(Debug, Clone, Copy, PartialEq)]
enum By {
    /// The time for it has come.
    Clock,
    /// The menu: the result comes in a box.
    Menu,
    /// The window shows the result itself.
    Window,
}

static TRIGGER: OnceLock<Mutex<Sender<By>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Downloading,
    Waiting,
    Installing,
    /// Its installer ran, or could not run, and this is still the old version.
    NotInstalled,
    Failed,
}

/// What is known about updates, for the window.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub state: State,
    /// The newer version.
    pub version: Option<String>,
    /// When GitHub last answered (Unix seconds).
    pub checked_at: Option<i64>,
    pub text: Option<String>,
}

static STATUS: Mutex<Option<Status>> = Mutex::new(None);

pub fn status() -> Status {
    let mut s = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    s.get_or_insert_with(|| Status { checked_at: load().checked, ..Status::default() }).clone()
}

fn say(state: State, version: Option<&str>, text: Option<String>) {
    let checked_at = status().checked_at;
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Status { state, version: version.map(str::to_string), checked_at, text });
}

fn checked(now: i64) {
    status();
    if let Some(s) = STATUS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        s.checked_at = Some(now);
    }
    let _ = change(|s| s.checked = Some(now));
}

/// Starts the checker, once for the life of the process. It needs no sign-in and holds no login, so it goes on
/// after Sign Out: a version that can't sign in can still be updated. `after_update`: the installer has started the app.
pub fn start(after_update: bool) {
    let (tx, rx) = mpsc::channel();
    if TRIGGER.set(Mutex::new(tx)).is_err() {
        return;
    }
    after_start(VERSION);
    if after_update {
        // (When the icon is there. Signed out, it has something else to say.)
        thread::spawn(|| {
            thread::sleep(Duration::from_secs(5));
            if !app::is_signed_out() {
                tray::news(&format!("Updated to {VERSION}"), "Cloud Sync runs again.");
            }
        });
    }
    let run = move || {
        let mut u = Updater::new(Source::new(), update::TRUSTED_KEYS, VERSION, Box::new(TheApp));
        u.next_check = Instant::now() + Duration::from_secs(60);
        while !u.over {
            match rx.recv_timeout(u.next().saturating_duration_since(Instant::now())) {
                Ok(by) => u.check(by),
                Err(RecvTimeoutError::Timeout) => u.go_on(),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    };
    thread::Builder::new().name("updater".into()).spawn(run).unwrap();
}

/// "Check for Updates…": check now and show the result.
pub fn check_now() {
    ask_for(By::Menu);
}

/// The same for the window, which shows the result (`status`). Only the question "Update now?" comes in a box.
pub fn check_for_window() {
    ask_for(By::Window);
}

fn ask_for(by: By) -> bool {
    TRIGGER.get().is_some_and(|t| t.lock().unwrap_or_else(|e| e.into_inner()).send(by).is_ok())
}

/// Something is moving, or will be in a moment. What can't be sent now does not count: a file that fails again and again,
/// or all of them with the server away or the sign-in expired. It waits on after the update, and the update may be what
/// mends it. Before, one file that the server never takes kept every update from being offered.
fn moving(running: usize, waiting: usize, server_down: bool) -> bool {
    running > 0 || waiting > 0 && !server_down
}

/// Files transfer or wait for it, or a sign-in is going on in the browser: don't interrupt with a question.
fn busy() -> bool {
    match &*phase() {
        // (During a pause, changes can wait for hours. They wait on after the update, too.)
        Phase::Running { core, .. } if core.is_paused() => {
            core.status.uploading.load(Ordering::Relaxed) + core.status.downloading.load(Ordering::Relaxed) > 0
        }
        Phase::Running { core, .. } => {
            let s = &core.status;
            let running = s.uploading.load(Ordering::Relaxed) + s.downloading.load(Ordering::Relaxed);
            // (Files that failed are not in `files`. Deletes and renames are written down, and go on after the update.)
            let waiting = core.board().files + s.checking.load(Ordering::Relaxed);
            moving(running, waiting, s.offline.load(Ordering::Relaxed) || s.auth_failed.load(Ordering::Relaxed))
        }
        Phase::Starting | Phase::SigningIn { .. } | Phase::SigningOut => true,
        Phase::SignedOut | Phase::Failed(_) => false,
    }
}

/// What goes on now, for an update that is installed without a question.
pub(crate) fn moment() -> Moment {
    // (No lock is held while the tray's thread is asked: it may wait for the same one.)
    let mut m = Moment { signing_in: app::signing_in(), ..Moment::default() };
    if let Some(core) = app::running() {
        let s = &core.status;
        let ago = chrono::Utc::now().timestamp() - s.last_asked.load(Ordering::Relaxed);
        m.moving = s.uploading.load(Ordering::Relaxed) + s.downloading.load(Ordering::Relaxed) + usize::from((0..auto_update::QUIET_SECS).contains(&ago));
        m.working = s.working.load(Ordering::Relaxed) > 0;
        // (In a pause, or with the server away, nothing in the line can move: it waits on after the update.)
        if !core.is_paused() && !s.offline.load(Ordering::Relaxed) && !s.auth_failed.load(Ordering::Relaxed) {
            let b = core.board();
            m.queued = b.files + b.changes + s.checking.load(Ordering::Relaxed);
        }
        m.queued += usize::from(core.has_answer());
    }
    match tray::in_use() {
        Some(u) => (m.question, m.typing, m.window) = (u.question, u.typing, u.window),
        None => m.ending = true,
    }
    m.ending |= tray::is_ending();
    m
}

// MARK: - State (%LOCALAPPDATA%\CloudSync\update.json)

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// "Later": version -> until when.
    snoozed: HashMap<String, i64>,
    /// When GitHub last answered.
    checked: Option<i64>,
    /// The installs that were begun, of versions newer than this one.
    tries: AllTries,
    /// The version whose installer was started last. The next start finds out what came of it.
    trying: Option<String>,
}

fn state_path() -> PathBuf {
    config::data_dir().join("update.json")
}

fn load() -> Saved {
    fs::read(state_path()).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
}

fn change(what: impl FnOnce(&mut Saved)) -> anyhow::Result<()> {
    let mut s = load();
    what(&mut s);
    let tmp = state_path().with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(&s)?)?;
    Ok(fs::rename(&tmp, state_path())?)
}

/// What came of the update before this start.
fn after_start(current: &str) {
    let Some(now) = Version::parse(current) else { return };
    let saved = load();
    let ahead = still_ahead(&saved.tries, &now);
    if let Some(v) = &saved.trying {
        if Version::parse(v).is_some_and(|v| v > now) {
            logf!("the update to {v} did not happen: this is still {current}");
            not_installed(v, current, true, &ahead);
        } else {
            logf!("updated to {current}");
        }
    }
    if saved.trying.is_some() || ahead != saved.tries {
        let _ = change(|s| (s.trying, s.tries) = (None, ahead));
    }
}

fn not_installed(version: &str, current: &str, auto: bool, tries: &AllTries) {
    let next = match again(tries.get(version), chrono::Utc::now().timestamp()) {
        Again::At(t) if auto => {
            let day = chrono::DateTime::from_timestamp(t, 0).map(|t| t.with_timezone(&chrono::Local).format("%b %-d").to_string()).unwrap_or_default();
            format!("Cloud Sync tries again by itself on {day}. Check now tries at once.")
        }
        Again::Never if auto => "Cloud Sync does not try this version again by itself. Check now does.".into(),
        _ => "Check now tries again.".into(),
    };
    say(State::NotInstalled, Some(version), Some(format!("You still have version {current}. {next}")));
}

fn updates_dir() -> PathBuf {
    let d = config::data_dir().join("Updates");
    let _ = fs::create_dir_all(&d);
    d
}

// MARK: - Check

/// What the updater needs of the app. (Tests have one of their own.)
trait Around {
    fn moment(&self) -> Moment;
    /// For the question, when updates are not installed by themselves.
    fn busy(&self) -> bool;
    /// "Install updates automatically".
    fn auto(&self) -> bool;
    fn ask(&self, file: &UpdateFile) -> bool;
    fn info(&self, text: String);
    /// Runs the installer. Ok: the app quits now. Err: nothing was installed, and the app goes on.
    fn install(&self, exe: &Path) -> anyhow::Result<()>;
}

struct TheApp;
impl Around for TheApp {
    fn moment(&self) -> Moment {
        moment()
    }
    fn busy(&self) -> bool {
        busy()
    }
    fn auto(&self) -> bool {
        !prefs::get().ask_before_update
    }
    fn ask(&self, file: &UpdateFile) -> bool {
        ask(file)
    }
    /// (On a thread of its own: a box that nobody closes must not keep the next check from coming.)
    fn info(&self, text: String) {
        thread::spawn(move || info(&text));
    }
    fn install(&self, exe: &Path) -> anyhow::Result<()> {
        run_installer(exe)
    }
}

/// An update that is downloaded and checked, and waits for a good moment.
#[derive(Clone)]
struct Ready {
    file: UpdateFile,
    exe: PathBuf,
    /// From the signed manifest.
    sha: String,
    /// The user asked for it.
    by_user: bool,
    /// Unix seconds.
    since: i64,
    /// When GitHub last said that this is the newest release.
    confirmed: i64,
}

struct Updater {
    source: Source,
    keys: &'static [&'static str],
    current: &'static str,
    app: Box<dyn Around>,
    ready: Option<Ready>,
    next_check: Instant,
    /// When something is `ready`.
    next_look: Instant,
    /// The installer runs, and the app quits.
    over: bool,
}

fn unix() -> i64 {
    chrono::Utc::now().timestamp()
}

fn in_secs(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}

impl Updater {
    fn new(source: Source, keys: &'static [&'static str], current: &'static str, app: Box<dyn Around>) -> Updater {
        let now = Instant::now();
        Updater { source, keys, current, app, ready: None, next_check: now, next_look: now, over: false }
    }

    fn next(&self) -> Instant {
        if self.ready.is_some() { self.next_check.min(self.next_look) } else { self.next_check }
    }

    /// The time for a check, or for another look, has come.
    fn go_on(&mut self) {
        if Instant::now() >= self.next_check {
            self.check(By::Clock);
        } else if self.ready.is_some() && Instant::now() >= self.next_look {
            self.look(false);
        }
    }

    fn check(&mut self, by: By) {
        self.next_check = in_secs(update::CHECK_INTERVAL_SECS);
        // What this check finds takes the place of what an earlier one left waiting.
        let before = self.ready.take();
        say(State::Checking, None, None);
        if let Err(e) = self.try_check(by, before.as_ref()) {
            logf!("update check failed: {e:#}");
            // (Everything else that fails here is an update that is not as its signature says.)
            let why = crate::plain::known(&e).unwrap_or_else(|| "The update did not pass its check, and was not installed.".into());
            say(State::Failed, None, Some(why.clone()));
            if by == By::Menu {
                self.app.info(format!("Cloud Sync could not be updated.\n\n{why}\n\nCloud Sync looks again by itself every 30 minutes."));
            }
            // No answer says nothing about the update that waits. (Before it is installed, GitHub has to confirm it.)
            if matches!(e.downcast_ref(), Some(Problem::Offline(_) | Problem::RateLimited { .. })) {
                self.ready = before;
                self.next_look = in_secs(update::BUSY_RETRY_SECS);
            }
        }
        if let (By::Menu, Some(r), false) = (by, &self.ready, self.over) {
            if status().state == State::Waiting {
                self.app.info(format!("Cloud Sync {} is ready.\n\n{}", r.file.version_text, status().text.unwrap_or_default()));
            }
        }
    }

    fn try_check(&mut self, by: By, before: Option<&Ready>) -> anyhow::Result<()> {
        let manual = by != By::Clock;
        let current = Version::parse(self.current).context("own version")?;
        let now = unix();
        let release = self.source.latest(now, manual)?;
        let names = release.offer(Kind::Windows, &current)?;
        checked(now);
        let saved = load();
        let found = update::decide(&names, Kind::Windows, &current, &saved.snoozed, now, self.app.busy(), manual);
        // (Whether it is a good moment is asked when the update is here.)
        let file = match auto_update::step(found, self.app.auto(), manual, true, &saved.tries, &Moment::default(), 0, now) {
            Step::Nothing => {
                logf!("update check: {} is up to date", self.current);
                say(State::UpToDate, None, None);
                if by == By::Menu {
                    self.app.info(format!("Cloud Sync {} is up to date.", self.current));
                }
                return Ok(());
            }
            Step::Later { file, until } => {
                logf!("update {} available; Later until {until}", file.version_text);
                say_later(&file);
                return Ok(());
            }
            Step::HeldBack { file, .. } => {
                logf!("update {} available; it did not install before, and is not tried by itself now", file.version_text);
                not_installed(&file.version_text, self.current, true, &saved.tries);
                return Ok(());
            }
            Step::AskWhenIdle(file) => return self.ask_first(&release, file, true, manual),
            Step::Ask(file) => return self.ask_first(&release, file, false, manual),
            Step::Install(file) | Step::Wait { file, .. } => file,
        };
        say(State::Downloading, Some(&file.version_text), None);
        let (exe, sha) = prepare(&self.source, self.keys, &release, &file)?;
        let same = before.filter(|b| b.file == file);
        let (by_user, since) = (manual || same.is_some_and(|b| b.by_user), same.map_or(now, |b| b.since));
        self.ready = Some(Ready { file, exe, sha, by_user, since, confirmed: now });
        self.look(by == By::Window);
        Ok(())
    }

    /// Updates are not installed by themselves: the user is asked, when nothing moves.
    fn ask_first(&mut self, release: &Release, file: UpdateFile, wait: bool, manual: bool) -> anyhow::Result<()> {
        let v = &file.version_text;
        say(State::Downloading, Some(v), None);
        let (exe, sha) = prepare(&self.source, self.keys, release, &file)?;
        if wait || (!manual && self.app.busy()) {
            logf!("update {v} available; waiting until no files transfer");
            say(State::Waiting, Some(v), Some("It is offered as soon as no files are moving.".into()));
            self.next_check = in_secs(update::BUSY_RETRY_SECS);
            return Ok(());
        }
        say(State::Waiting, Some(v), Some("Cloud Sync asks whether to install it now.".into()));
        if self.app.ask(&file) {
            logf!("Update chosen for {v}");
            let now = unix();
            let ready = Ready { file, exe, sha, by_user: true, since: now, confirmed: now };
            self.begin(&ready, |_| true);
        } else {
            let m = update::snooze(&load().snoozed, v, unix());
            let _ = change(|s| s.snoozed = m);
            say_later(&file);
            logf!("Later chosen for {v}: asking again in 24 hours");
        }
        Ok(())
    }

    /// Is it a good moment for the update that is ready? `asked`: the user has just clicked "Check now".
    fn look(&mut self, asked: bool) {
        let Some(r) = self.ready.clone() else { return };
        self.next_look = in_secs(auto_update::LOOK_AGAIN_SECS);
        let v = &r.file.version_text;
        match self.step(&r, asked) {
            Step::Install(_) => {}
            Step::Wait { what, .. } => return say_waiting(v, what),
            Step::HeldBack { .. } => {
                self.ready = None;
                return not_installed(v, self.current, true, &load().tries);
            }
            // The setting was turned off meanwhile.
            _ => {
                self.ready = None;
                self.next_check = Instant::now();
                return;
            }
        }
        if !(0..=auto_update::ANSWER_GOOD_SECS).contains(&(unix() - r.confirmed)) {
            match self.still_newest(&r) {
                Ok(true) => {}
                Ok(false) => {
                    logf!("update {v}: it is not the newest release any more");
                    self.ready = None;
                    self.next_check = Instant::now();
                    return;
                }
                Err(e) => {
                    logf!("update {v}: not installed now, GitHub does not confirm it ({e})");
                    self.next_look = in_secs(update::BUSY_RETRY_SECS);
                    return;
                }
            }
            if let Some(r) = &mut self.ready {
                r.confirmed = unix();
            }
        }
        self.begin(&r, |u| match u.step(&r, asked) {
            Step::Install(_) => true,
            Step::Wait { what, .. } => {
                say_waiting(v, what);
                false
            }
            _ => false,
        });
    }

    fn step(&self, r: &Ready, asked: bool) -> Step {
        let now = unix();
        auto_update::step(Decision::Ask(r.file.clone()), self.app.auto(), r.by_user, asked, &load().tries, &self.app.moment(), now - r.since, now)
    }

    /// Err: GitHub gave no answer. A release that is gone, or not whole any more, is not the newest one.
    fn still_newest(&mut self, r: &Ready) -> Result<bool, Problem> {
        match self.source.latest(unix(), true) {
            Ok(release) => Ok(release.version == r.file.version && release.asset(&r.file.name).is_some()),
            Err(Problem::NotPublished | Problem::NotFinal(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    // MARK: - Install

    /// Runs the installer, when `now_too` says that this is still a good moment, right before.
    fn begin(&mut self, r: &Ready, now_too: impl Fn(&Updater) -> bool) {
        let v = &r.file.version_text;
        match self.try_begin(r, now_too) {
            Ok(begun) => self.over = begun,
            Err(e) => {
                logf!("update {v} was not installed: {e:#}");
                let _ = change(|s| s.trying = None);
                self.ready = None;
                not_installed(v, self.current, self.app.auto(), &load().tries);
            }
        }
    }

    fn try_begin(&self, r: &Ready, now_too: impl Fn(&Updater) -> bool) -> anyhow::Result<bool> {
        use std::os::windows::fs::OpenOptionsExt;
        let v = &r.file.version_text;
        // Check again right before running. Nobody can change or replace the file while this handle is open.
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&r.exe).with_context(|| format!("opening {}", r.exe.display()))?;
        let (sha, _) = update::sha256_hex(&held)?;
        if sha != r.sha {
            drop(held);
            let _ = fs::remove_file(&r.exe);
            bail!("refused {}: the file changed after it was checked", r.file.name);
        }
        if !now_too(self) {
            return Ok(false);
        }
        // Written down first. When that is not possible, nothing would end a series of installs that fail: then there is none.
        let tries = begun(&load().tries, v, unix());
        change(|s| (s.tries, s.trying) = (tries.clone(), Some(v.clone()))).context("the try can't be written down")?;
        ensure!(load().tries == tries, "the try was not written down");
        logf!("starting the installer for {v} (sha256 {sha}, as signed; {})", if self.app.auto() { "nothing goes on, no question asked" } else { "the user chose Update" });
        say(State::Installing, Some(v), None);
        self.app.install(&r.exe)?;
        Ok(true)
    }
}

fn say_later(file: &UpdateFile) {
    say(State::Waiting, Some(&file.version_text), Some("You chose Later. Cloud Sync asks again within a day; Check now asks at once.".into()));
}

fn say_waiting(version: &str, what: Wait) {
    let text = match what {
        Wait::Ending | Wait::Transfer | Wait::Engine | Wait::Queue => "It is installed by itself as soon as no files are moving.",
        Wait::SignIn => "It is installed by itself when the sign-in is over.",
        Wait::Question => "It is installed by itself when you have answered the question that is open.",
        Wait::Typing | Wait::Window => "It is installed by itself when you close this window.",
    };
    let before = status();
    if before.state != State::Waiting || before.text.as_deref() != Some(text) {
        logf!("update {version} is ready; it waits ({what:?})");
        say(State::Waiting, Some(version), Some(text.into()));
    }
}

/// Downloads the installer and its manifest (if not already here) and checks them. Returns the installer's path
/// and its SHA-256 (from the signed manifest).
fn prepare(source: &Source, keys: &[&str], release: &Release, file: &UpdateFile) -> anyhow::Result<(PathBuf, String)> {
    let dir = updates_dir();
    for old in fs::read_dir(&dir)?.flatten() {
        if old.file_name().to_string_lossy() != file.name {
            let _ = fs::remove_file(old.path());
        }
    }
    let mname = update::manifest_name(&file.version_text);
    let msize = release.asset(&mname).with_context(|| format!("{} has no signed manifest ({mname})", file.name))?.size;
    if msize > update::MAX_MANIFEST_BYTES {
        bail!("refused {}: {mname} is {msize} bytes, no manifest is that big", file.name);
    }
    let mut mdata = Vec::new();
    source.download(release, &mname, msize, &mut mdata)?;
    let manifest = update::verify_manifest(&mdata, keys, Some(&file.version_text))
        .map_err(|e| anyhow::anyhow!("refused {}: {e}", file.name))?;
    let want = manifest.file(&file.name).with_context(|| format!("refused: the manifest does not list {}", file.name))?;

    let dest = dir.join(&file.name);
    let have = fs::metadata(&dest).map(|m| m.len() == want.size).unwrap_or(false);
    if !have {
        let part = dir.join(format!("{}.part", file.name));
        let mut out = fs::File::create(&part)?;
        let done = source.download(release, &file.name, want.size, &mut out).and_then(|_| Ok(out.sync_all()?));
        drop(out);
        if let Err(e) = done {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        let _ = fs::remove_file(&dest);
        fs::rename(&part, &dest)?;
        logf!("downloaded {} ({} bytes) from GitHub", file.name, want.size);
    }
    let (sha, size) = update::sha256_hex(fs::File::open(&dest)?)?;
    if size != want.size || sha != want.sha256 {
        let _ = fs::remove_file(&dest);
        bail!("refused {}: SHA-256 {sha} / {size} bytes do not match the signed manifest", file.name);
    }
    logf!("update {}: manifest signature OK, SHA-256 matches", file.version_text);
    Ok((dest, sha))
}

/// So long the installer has to begin.
const BEGINS_WITHIN: Duration = Duration::from_secs(30);

/// Runs the installer silently. It asks the app to quit (app.nsh, as `tray::request_quit` does), waits until this process is
/// gone, replaces CloudSync.exe and starts it again (/RELAUNCH).
///
/// Before, the app quit as soon as the installer was started. One that was stopped at once, by a virus scanner for example, left
/// this PC without Cloud Sync, and now nobody would sit in front of it.
fn run_installer(exe: &Path) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut installer = std::process::Command::new(exe)
        .args(["/S", "/RELAUNCH"])
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    let end = Instant::now() + BEGINS_WITHIN;
    while Instant::now() < end {
        if tray::is_ending() {
            return Ok(());
        }
        if let Some(status) = installer.try_wait()? {
            // (It may have asked in this very moment.)
            thread::sleep(Duration::from_millis(500));
            ensure!(tray::is_ending(), "the installer ended before it began ({status})");
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    tray::request_quit(tray::Why::Update);
    Ok(())
}

// MARK: - Dialogs

fn info(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK};
    let first = text.lines().next().unwrap_or_default();
    question::show(text, "Cloud Sync", MB_OK | MB_ICONINFORMATION, None, ("The update check has ended", first));
}

/// "Cloud Sync X is available. Update now?" with the buttons Update / Later. True = Update.
fn ask(file: &UpdateFile) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONINFORMATION, MB_YESNO};
    let v = &file.version_text;
    let text = format!("Cloud Sync {v} is available. Update now?\n\nYou have {VERSION}. Cloud Sync quits, installs the new version and starts again.");
    let title = format!("Cloud Sync {v} is available");
    let notice = (title.as_str(), "Click here to update now or later.");
    question::show(&text, "Cloud Sync", MB_YESNO | MB_ICONINFORMATION, Some(["Update", "Later"]), notice) == IDYES
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use base64::Engine;
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::github::stand_in::{Reply, Server};

    /// One test at a time uses update.json, the folder of the download and the status.
    static ONE: Mutex<()> = Mutex::new(());

    #[test]
    fn a_file_that_the_server_never_takes_does_not_hold_back_an_update() {
        assert!(moving(1, 0, false) && moving(0, 3, false) && moving(1, 0, true));
        assert!(!moving(0, 0, false) && !moving(0, 3, true));
    }

    #[test]
    fn the_window_sees_how_a_check_goes() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        say(State::Downloading, Some("9.9.9"), None);
        let s = status();
        assert_eq!((s.state, s.version.as_deref()), (State::Downloading, Some("9.9.9")));
        // The time of the last answer stays through every state, and beside the "Later" of the user in the file.
        change(|s| *s = Saved { snoozed: HashMap::from([("9.9.9".to_string(), 77)]), ..Saved::default() }).unwrap();
        checked(1_800_000_000);
        say(State::Failed, None, Some("no connection".into()));
        let s = status();
        assert_eq!((s.checked_at, s.version, s.text.as_deref()), (Some(1_800_000_000), None, Some("no connection")));
        assert_eq!((load().checked, load().snoozed.get("9.9.9")), (Some(1_800_000_000), Some(&77)));
        // A file of 4.6 is read as it is.
        fs::write(state_path(), r#"{"snoozed":{"9.9.9":78},"checked":5}"#).unwrap();
        assert_eq!(load(), Saved { snoozed: HashMap::from([("9.9.9".to_string(), 78)]), checked: Some(5), ..Saved::default() });
        change(|s| *s = Saved::default()).unwrap();
        let json = |s: State| serde_json::to_value(s).unwrap();
        assert_eq!((json(State::UpToDate), json(State::NotInstalled)), ("upToDate".into(), "notInstalled".into()));
        // The checker does not run here: nothing says "checking" for ever.
        check_for_window();
        assert_eq!(status().state, State::Failed);
    }

    #[derive(Default)]
    struct Pretend {
        /// One after the other; the last one stays.
        moments: Vec<Moment>,
        ask_first: bool,
        answer: bool,
        installer_fails: bool,
        asked: usize,
        installed: Vec<String>,
        told: Vec<String>,
    }
    struct Fake(Rc<RefCell<Pretend>>);
    impl Around for Fake {
        fn moment(&self) -> Moment {
            let mut p = self.0.borrow_mut();
            if p.moments.len() > 1 { p.moments.remove(0) } else { p.moments.first().copied().unwrap_or_default() }
        }
        fn busy(&self) -> bool {
            self.0.borrow().moments.first().is_some_and(|m| m.moving > 0)
        }
        fn auto(&self) -> bool {
            !self.0.borrow().ask_first
        }
        fn ask(&self, _: &UpdateFile) -> bool {
            self.0.borrow_mut().asked += 1;
            self.0.borrow().answer
        }
        fn info(&self, text: String) {
            self.0.borrow_mut().told.push(text);
        }
        fn install(&self, exe: &Path) -> anyhow::Result<()> {
            let what = fs::read_to_string(exe).unwrap();
            assert!(fs::write(exe, "another").is_err() && fs::remove_file(exe).is_err(), "nobody can change it now");
            self.0.borrow_mut().installed.push(what);
            ensure!(!self.0.borrow().installer_fails, "made by the test");
            Ok(())
        }
    }

    const BUSY: Moment = Moment { ending: false, signing_in: false, moving: 1, working: false, queued: 0, question: false, typing: false, window: false };

    /// GitHub, a key of its own, and an app that is not there.
    struct Bench {
        server: Server,
        app: Rc<RefCell<Pretend>>,
        keys: &'static [&'static str],
        _one: std::sync::MutexGuard<'static, ()>,
    }
    impl Bench {
        fn new() -> Bench {
            let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
            let _ = fs::remove_file(state_path());
            let _ = fs::remove_dir_all(updates_dir());
            let b64 = base64::engine::general_purpose::STANDARD;
            let key: &'static str = b64.encode(Self::key().verifying_key().to_bytes()).leak();
            let b = Bench { server: Server::start(), app: Rc::default(), keys: vec![key].leak(), _one: one };
            b.publish("4.7.1", "the installer");
            b
        }
        fn key() -> SigningKey {
            SigningKey::from_bytes(&[7; 32])
        }
        fn publish(&self, v: &str, content: &str) {
            self.publish_signed(v, content, content);
        }
        fn publish_signed(&self, v: &str, content: &str, signed: &str) {
            let b64 = base64::engine::general_purpose::STANDARD;
            let name = format!("CloudSync-{v}-windows-setup.exe");
            let (sha, size) = update::sha256_hex(signed.as_bytes()).unwrap();
            let payload = serde_json::json!({ "type": "cloudsync-release-manifest", "version": v, "files": [{ "name": name, "size": size, "sha256": sha }] }).to_string();
            let signature = b64.encode(Self::key().sign(payload.as_bytes()).to_bytes());
            let manifest = serde_json::json!({ "format": 1, "payload": b64.encode(&payload), "signature": signature }).to_string();
            self.server.publish(v, &[(name, content.as_bytes()), (update::manifest_name(v), manifest.as_bytes())]);
        }
        /// The app is started: what is in update.json stays.
        fn start(&self) -> Updater {
            after_start("4.7.0");
            Updater::new(self.server.source(), self.keys, "4.7.0", Box::new(Fake(self.app.clone())))
        }
        fn moments(&self, m: &[Moment]) {
            self.app.borrow_mut().moments = m.to_vec();
        }
        fn installed(&self) -> usize {
            self.app.borrow().installed.len()
        }
    }

    #[test]
    fn an_update_is_installed_without_a_question() {
        let b = Bench::new();
        let mut u = b.start();
        u.check(By::Clock);
        assert!(u.over);
        assert_eq!((b.app.borrow().installed.clone(), b.app.borrow().asked), (vec!["the installer".to_string()], 0));
        assert_eq!((load().trying.as_deref(), load().tries["4.7.1"].count), (Some("4.7.1"), 1));
        // The new version starts: nothing is left of it.
        after_start("4.7.1");
        assert!(load().trying.is_none() && load().tries.is_empty());
    }

    #[test]
    fn it_waits_and_looks_again_and_a_transfer_that_begins_in_between_is_seen() {
        let b = Bench::new();
        let mut u = b.start();
        b.moments(&[BUSY]);
        u.check(By::Clock);
        assert!(u.ready.is_some() && b.installed() == 0 && status().state == State::Waiting);
        assert!(u.next() < in_secs(auto_update::LOOK_AGAIN_SECS + 1), "it looks again soon");
        let asked = b.server.requests.lock().unwrap().len();
        u.next_look = Instant::now();
        u.go_on();
        assert_eq!((b.installed(), b.server.requests.lock().unwrap().len()), (0, asked), "GitHub is not asked for a look");
        // Nothing goes on when it looks, and a file moves right before the installer would run.
        b.moments(&[Moment::default(), BUSY]);
        u.look(false);
        assert!(b.installed() == 0 && !u.over && u.ready.is_some());
        assert!(load().tries.is_empty(), "that was no try");
        b.moments(&[Moment::default()]);
        u.look(false);
        assert!(b.installed() == 1 && u.over);
    }

    #[test]
    fn a_release_that_was_taken_back_or_replaced_while_it_waited() {
        let b = Bench::new();
        let mut u = b.start();
        b.moments(&[BUSY]);
        u.check(By::Clock);
        b.moments(&[Moment::default()]);
        // The answer is old, and GitHub does not answer: not now, and it stays.
        u.ready.as_mut().unwrap().confirmed -= 3600;
        b.server.set_latest(Reply::status(502));
        u.look(false);
        assert!(b.installed() == 0 && u.ready.is_some());
        // Taken back.
        b.server.set_latest(Reply::status(404));
        u.look(false);
        assert!(b.installed() == 0 && u.ready.is_none());
        // An older one is the newest now.
        b.publish("4.6.0", "old");
        u.check(By::Clock);
        assert!(b.installed() == 0 && status().state == State::UpToDate);
        // Taken back, and the regular check sees it.
        b.publish("4.7.1", "the installer");
        b.moments(&[BUSY]);
        u.check(By::Window);
        assert!(u.ready.is_some());
        b.server.set_latest(Reply::status(404));
        u.check(By::Window);
        assert!(u.ready.is_none());
        // A newer one takes its place.
        b.publish("4.7.1", "the installer");
        u.check(By::Window);
        b.moments(&[Moment::default()]);
        b.publish("4.7.2", "the newer one");
        u.ready.as_mut().unwrap().confirmed -= 3600;
        u.look(false);
        assert_eq!(b.installed(), 0);
        u.next_check = Instant::now();
        u.go_on();
        assert_eq!(b.app.borrow().installed, ["the newer one"]);
    }

    #[test]
    fn an_install_that_fails_is_not_begun_again_and_again() {
        let b = Bench::new();
        // The installer can't run: the app goes on, and says so.
        b.app.borrow_mut().installer_fails = true;
        let mut u = b.start();
        for _ in 0..3 {
            u.check(By::Clock);
            let s = status();
            assert!(!u.over && u.ready.is_none() && s.state == State::NotInstalled && s.version.as_deref() == Some("4.7.1"), "{s:?}");
        }
        assert_eq!(b.installed(), 1);
        // It runs, and the old version starts again.
        b.app.borrow_mut().installer_fails = false;
        u.check(By::Window);
        assert!(u.over && b.installed() == 2, "the button works");
        for _ in 0..3 {
            let mut u = b.start();
            assert_eq!(status().state, State::NotInstalled);
            u.check(By::Clock);
            assert!(status().text.unwrap().contains("You still have version 4.7.0. Cloud Sync tries again by itself on"));
            assert!(!u.over && b.installed() == 2 && load().tries["4.7.1"].count == 2 && load().trying.is_none());
        }
        // Days later once more, then it is over with this version.
        change(|s| s.tries.get_mut("4.7.1").unwrap().last -= 4 * 24 * 3600).unwrap();
        b.start().check(By::Clock);
        assert_eq!(b.installed(), 3);
        change(|s| s.tries.get_mut("4.7.1").unwrap().last -= 400 * 24 * 3600).unwrap();
        b.start().check(By::Clock);
        assert!(b.installed() == 3 && status().text.unwrap().contains("does not try this version again"));
        b.start().check(By::Window);
        assert_eq!(b.installed(), 4);
        b.publish("4.7.2", "the newer one");
        b.start().check(By::Clock);
        assert_eq!(b.app.borrow().installed.last().unwrap(), "the newer one");
    }

    #[test]
    fn a_try_that_can_not_be_written_down_is_none() {
        let b = Bench::new();
        let mut u = b.start();
        fs::create_dir_all(state_path().with_extension("json.tmp")).unwrap(); // (in the way)
        u.check(By::Clock);
        fs::remove_dir(state_path().with_extension("json.tmp")).unwrap();
        assert!(b.installed() == 0 && !u.over && status().state == State::NotInstalled);
    }

    #[test]
    fn what_is_not_as_signed_is_never_run() {
        let b = Bench::new();
        b.publish_signed("4.7.1", "the inst4ller", "the installer");
        let mut u = b.start();
        u.check(By::Clock);
        assert!(b.installed() == 0 && u.ready.is_none() && status().state == State::Failed);
        assert!(!updates_dir().join("CloudSync-4.7.1-windows-setup.exe").exists());
        // Another key.
        b.publish("4.7.1", "the installer");
        u.keys = update::TRUSTED_KEYS;
        u.check(By::Clock);
        assert!(b.installed() == 0 && u.ready.is_none() && status().state == State::Failed);
        // Changed on this disk while it waited.
        u.keys = b.keys;
        b.moments(&[BUSY]);
        u.check(By::Window);
        fs::write(&u.ready.as_ref().unwrap().exe, "the inst4ller").unwrap();
        b.moments(&[Moment::default()]);
        u.look(false);
        assert!(b.installed() == 0 && !u.over && u.ready.is_none());
    }

    #[test]
    fn with_the_setting_off_it_asks() {
        let b = Bench::new();
        b.app.borrow_mut().ask_first = true;
        let mut u = b.start();
        b.moments(&[BUSY]);
        u.check(By::Clock);
        assert!(b.app.borrow().asked == 0 && u.next() < in_secs(update::BUSY_RETRY_SECS + 1));
        b.moments(&[Moment::default()]);
        u.check(By::Clock);
        u.check(By::Clock);
        assert_eq!((b.app.borrow().asked, b.installed()), (1, 0), "Later");
        b.app.borrow_mut().answer = true;
        u.check(By::Window);
        assert_eq!((b.app.borrow().asked, b.installed(), u.over), (2, 1, true));
        // Turned off while an update waits.
        change(|s| *s = Saved::default()).unwrap();
        b.app.borrow_mut().ask_first = false;
        b.moments(&[BUSY]);
        let mut u = b.start();
        u.check(By::Clock);
        b.app.borrow_mut().ask_first = true;
        b.moments(&[Moment::default()]);
        u.look(false);
        assert!(u.ready.is_none() && b.installed() == 1);
        u.go_on();
        assert_eq!((b.app.borrow().asked, b.installed()), (3, 2));
    }

    #[test]
    fn the_menu_says_what_an_update_waits_for() {
        let b = Bench::new();
        let mut u = b.start();
        b.moments(&[BUSY]);
        u.check(By::Menu);
        let told = b.app.borrow().told.clone();
        assert!(told.len() == 1 && told[0].contains("4.7.1 is ready") && told[0].contains("no files are moving"), "{told:?}");
        // The window that is in front does not count for the one who has just asked in it, and only then.
        let window = Moment { window: true, ..Moment::default() };
        b.moments(&[window]);
        u.look(false);
        assert_eq!(b.installed(), 0);
        u.check(By::Window);
        assert_eq!(b.installed(), 1);
    }
}
