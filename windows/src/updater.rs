//! Updates from the GitHub Releases of the public repository (update::REPOSITORY), read without a login.
//!
//! At start (after a minute) and every 30 minutes, and on "Check for Updates…", GitHub is asked for the newest release.
//! When it is newer, CloudSync-<version>-windows-setup.exe and its signed manifest are downloaded into
//! %LOCALAPPDATA%\CloudSync\Updates and checked: the manifest's ed25519 signature (public key built into
//! this app) and the installer's SHA-256 and size. Only then, and only while nothing transfers, a dialog asks
//! "Cloud Sync X is available. Update now?" [Update] [Later]. Later = not again for 24 hours (that version).
//! Update = run the installer silently (/S /RELAUNCH), quit; the installer replaces the app and starts it again.
//! Anything that fails a check is deleted and logged, never run. A check that fails (offline, GitHub's limit of
//! requests, no public release, a cut download) is logged; only a manual one shows it.

use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        atomic::Ordering,
        mpsc::{self, RecvTimeoutError, Sender},
        Mutex, OnceLock,
    },
    thread,
    time::Duration,
};

use anyhow::{bail, Context};

use crate::{
    app::{phase, Phase},
    config::{self, VERSION},
    github::Source,
    logf,
    ui::question,
    update::{self, Decision, Kind, Release, UpdateFile},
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
    s.get_or_insert_with(|| Status { checked_at: load_checked(), ..Status::default() }).clone()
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
    save(&load_snoozed(), Some(now));
}

/// Starts the checker, once for the life of the process. It needs no sign-in and holds no login, so it goes on
/// after Sign Out: a version that can't sign in can still be updated.
pub fn start() {
    let (tx, rx) = mpsc::channel();
    if TRIGGER.set(Mutex::new(tx)).is_err() {
        return;
    }
    thread::Builder::new()
        .name("updater".into())
        .spawn(move || {
            let mut source = Source::new();
            let mut wait = Duration::from_secs(60);
            loop {
                let by = match rx.recv_timeout(wait) {
                    Ok(by) => by,
                    Err(RecvTimeoutError::Timeout) => By::Clock,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                wait = Duration::from_secs(match check(&mut source, by) {
                    Next::Normal => update::CHECK_INTERVAL_SECS,
                    Next::Soon => update::BUSY_RETRY_SECS,
                });
            }
        })
        .unwrap();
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

enum Next {
    Normal,
    Soon,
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

// MARK: - State (%LOCALAPPDATA%\CloudSync\update.json)

fn state_path() -> PathBuf {
    config::data_dir().join("update.json")
}

fn load_snoozed() -> HashMap<String, i64> {
    fs::read(state_path())
        .ok()
        .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
        .and_then(|v| serde_json::from_value(v["snoozed"].clone()).ok())
        .unwrap_or_default()
}

fn load_checked() -> Option<i64> {
    serde_json::from_slice::<serde_json::Value>(&fs::read(state_path()).ok()?).ok()?["checked"].as_i64()
}

fn save_snoozed(m: &HashMap<String, i64>) {
    save(m, load_checked());
}

fn save(snoozed: &HashMap<String, i64>, checked: Option<i64>) {
    let _ = fs::write(state_path(), serde_json::json!({ "snoozed": snoozed, "checked": checked }).to_string());
}

fn updates_dir() -> PathBuf {
    let d = config::data_dir().join("Updates");
    let _ = fs::create_dir_all(&d);
    d
}

// MARK: - Check

fn check(source: &mut Source, by: By) -> Next {
    say(State::Checking, None, None);
    match try_check(source, by) {
        Ok(n) => n,
        Err(e) => {
            logf!("update check failed: {e:#}");
            // (Everything else that fails here is an update that is not as its signature says.)
            let why = crate::plain::known(&e).unwrap_or_else(|| "The update did not pass its check, and was not installed.".into());
            say(State::Failed, None, Some(why.clone()));
            if by == By::Menu {
                info(&format!("Cloud Sync could not be updated.\n\n{why}\n\nCloud Sync looks again by itself every 30 minutes."));
            }
            Next::Normal
        }
    }
}

fn try_check(source: &mut Source, by: By) -> anyhow::Result<Next> {
    let manual = by != By::Clock;
    let current = update::Version::parse(VERSION).context("own version")?;
    let now = chrono::Utc::now().timestamp();
    let release = source.latest(now, manual)?;
    let names = release.offer(Kind::Windows, &current)?;
    checked(now);
    let (file, wait) = match update::decide(&names, Kind::Windows, &current, &load_snoozed(), now, busy(), manual) {
        Decision::UpToDate => {
            logf!("update check: {VERSION} is up to date");
            say(State::UpToDate, None, None);
            if by == By::Menu {
                info(&format!("Cloud Sync {VERSION} is up to date."));
            }
            return Ok(Next::Normal);
        }
        Decision::Snoozed { file, until } => {
            logf!("update {} available; Later until {}", file.version_text, until);
            say(State::Waiting, Some(&file.version_text), Some("You chose Later. Cloud Sync asks again within a day; Check now asks at once.".into()));
            return Ok(Next::Normal);
        }
        Decision::WaitUntilIdle(file) => (file, true),
        Decision::Ask(file) => (file, false),
    };
    say(State::Downloading, Some(&file.version_text), None);
    let (exe, sha) = prepare(source, &release, &file)?;
    if wait || (!manual && busy()) {
        logf!("update {} available; waiting until no files transfer", file.version_text);
        say(State::Waiting, Some(&file.version_text), Some("It is offered as soon as no files are moving.".into()));
        return Ok(Next::Soon);
    }
    say(State::Waiting, Some(&file.version_text), Some("Cloud Sync asks whether to install it now.".into()));
    if ask(&file) {
        logf!("Update chosen for {}", file.version_text);
        install(&exe, &sha, &file)?;
    } else {
        let m = update::snooze(&load_snoozed(), &file.version_text, chrono::Utc::now().timestamp());
        save_snoozed(&m);
        say(State::Waiting, Some(&file.version_text), Some("You chose Later. Cloud Sync asks again within a day; Check now asks at once.".into()));
        logf!("Later chosen for {}: asking again in 24 hours", file.version_text);
    }
    Ok(Next::Normal)
}

/// Downloads the installer and its manifest (if not already here) and checks them. Returns the installer's path
/// and its SHA-256 (from the signed manifest).
fn prepare(source: &Source, release: &Release, file: &UpdateFile) -> anyhow::Result<(PathBuf, String)> {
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
    let manifest = update::verify_manifest(&mdata, update::TRUSTED_KEYS, Some(&file.version_text))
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

// MARK: - Install

/// Runs the installer silently and quits. The installer waits until this process is gone, replaces CloudSync.exe and
/// starts it again (/RELAUNCH). The file was checked against the signed manifest just before.
fn install(exe: &PathBuf, want_sha: &str, file: &UpdateFile) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    // Check again right before running: nothing may have changed the file while the question was open.
    let (sha, _) = update::sha256_hex(fs::File::open(exe)?)?;
    if sha != want_sha {
        let _ = fs::remove_file(exe);
        bail!("refused {}: the file changed after it was checked", file.name);
    }
    logf!("starting the installer for {} (sha256 {sha}, as signed)", file.version_text);
    std::process::Command::new(exe)
        .args(["/S", "/RELAUNCH"])
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    crate::tray::request_quit(crate::tray::Why::Update);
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
    use super::*;

    #[test]
    fn a_file_that_the_server_never_takes_does_not_hold_back_an_update() {
        assert!(moving(1, 0, false) && moving(0, 3, false) && moving(1, 0, true));
        assert!(!moving(0, 0, false) && !moving(0, 3, true));
    }

    #[test]
    fn the_window_sees_how_a_check_goes() {
        say(State::Downloading, Some("9.9.9"), None);
        let s = status();
        assert_eq!((s.state, s.version.as_deref()), (State::Downloading, Some("9.9.9")));
        // The time of the last answer stays through every state, and beside the "Later" of the user in the file.
        save_snoozed(&HashMap::from([("9.9.9".to_string(), 77)]));
        checked(1_800_000_000);
        say(State::Failed, None, Some("no connection".into()));
        let s = status();
        assert_eq!((s.checked_at, s.version, s.text.as_deref()), (Some(1_800_000_000), None, Some("no connection")));
        assert_eq!((load_checked(), load_snoozed().get("9.9.9")), (Some(1_800_000_000), Some(&77)));
        save_snoozed(&HashMap::new());
        assert_eq!(load_checked(), Some(1_800_000_000));
        let json = |s: State| serde_json::to_value(s).unwrap();
        assert_eq!((json(State::UpToDate), json(State::Waiting)), ("upToDate".into(), "waiting".into()));
        // The checker does not run here: nothing says "checking" for ever.
        check_for_window();
        assert_eq!(status().state, State::Failed);
    }
}
