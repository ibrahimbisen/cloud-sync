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
    app::{app, Phase},
    config::{self, VERSION},
    github::Source,
    logf,
    update::{self, Decision, Kind, Release, UpdateFile},
};

static TRIGGER: OnceLock<Mutex<Sender<bool>>> = OnceLock::new();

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
                let manual = match rx.recv_timeout(wait) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                wait = Duration::from_secs(match check(&mut source, manual) {
                    Next::Normal => update::CHECK_INTERVAL_SECS,
                    Next::Soon => update::BUSY_RETRY_SECS,
                });
            }
        })
        .unwrap();
}

/// "Check for Updates…": check now and show the result.
pub fn check_now() {
    if let Some(t) = TRIGGER.get() {
        let _ = t.lock().unwrap().send(true);
    }
}

enum Next {
    Normal,
    Soon,
}

/// Files transfer or wait for it, or a sign-in is going on in the browser: don't interrupt with a question.
fn busy() -> bool {
    match &*app().phase.lock().unwrap() {
        Phase::Running { core, .. } => {
            let s = &core.status;
            s.uploading.load(Ordering::Relaxed) + s.downloading.load(Ordering::Relaxed) + s.queued.load(Ordering::Relaxed) > 0
        }
        Phase::Starting | Phase::SigningIn { .. } => true,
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

fn save_snoozed(m: &HashMap<String, i64>) {
    let _ = fs::write(state_path(), serde_json::json!({ "snoozed": m }).to_string());
}

fn updates_dir() -> PathBuf {
    let d = config::data_dir().join("Updates");
    let _ = fs::create_dir_all(&d);
    d
}

// MARK: - Check

fn check(source: &mut Source, manual: bool) -> Next {
    match try_check(source, manual) {
        Ok(n) => n,
        Err(e) => {
            logf!("update check failed: {e:#}");
            if manual {
                info(&format!("Could not check for updates.\n\n{e:#}\n\nCloud Sync looks again by itself every 30 minutes."));
            }
            Next::Normal
        }
    }
}

fn try_check(source: &mut Source, manual: bool) -> anyhow::Result<Next> {
    let current = update::Version::parse(VERSION).context("own version")?;
    let now = chrono::Utc::now().timestamp();
    let release = source.latest(now, manual)?;
    let names = release.offer(Kind::Windows, &current)?;
    let (file, wait) = match update::decide(&names, Kind::Windows, &current, &load_snoozed(), now, busy(), manual) {
        Decision::UpToDate => {
            logf!("update check: {VERSION} is up to date");
            if manual {
                info(&format!("Cloud Sync {VERSION} is up to date."));
            }
            return Ok(Next::Normal);
        }
        Decision::Snoozed { file, until } => {
            logf!("update {} available; Later until {}", file.version_text, until);
            return Ok(Next::Normal);
        }
        Decision::WaitUntilIdle(file) => (file, true),
        Decision::Ask(file) => (file, false),
    };
    let (exe, sha) = prepare(source, &release, &file)?;
    if wait || (!manual && busy()) {
        logf!("update {} available; waiting until no files transfer", file.version_text);
        return Ok(Next::Soon);
    }
    if ask(&file) {
        logf!("Update chosen for {}", file.version_text);
        install(&exe, &sha, &file)?;
    } else {
        let m = update::snooze(&load_snoozed(), &file.version_text, chrono::Utc::now().timestamp());
        save_snoozed(&m);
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
    crate::tray::request_quit();
    Ok(())
}

// MARK: - Dialogs

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn info(text: &str) {
    use windows::{core::PCWSTR, Win32::UI::WindowsAndMessaging::*};
    let t = wide(text);
    unsafe {
        MessageBoxW(None, PCWSTR(t.as_ptr()), windows::core::w!("Cloud Sync"), MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST);
    }
}

/// "Cloud Sync X is available. Update now?" with the buttons renamed to Update / Later (a CBT hook on this thread
/// renames Yes / No when the message box is created). True = Update.
fn ask(file: &UpdateFile) -> bool {
    use windows::{
        core::{w, PCWSTR},
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, WPARAM},
            System::Threading::GetCurrentThreadId,
            UI::WindowsAndMessaging::*,
        },
    };
    static HOOK: Mutex<isize> = Mutex::new(0);
    unsafe extern "system" fn cbt(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HCBT_ACTIVATE as i32 {
            let dlg = HWND(wparam.0 as *mut _);
            let _ = SetDlgItemTextW(dlg, IDYES.0, w!("Update"));
            let _ = SetDlgItemTextW(dlg, IDNO.0, w!("Later"));
            let h = std::mem::take(&mut *HOOK.lock().unwrap());
            if h != 0 {
                let _ = UnhookWindowsHookEx(HHOOK(h as *mut _));
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
    let text = wide(&format!(
        "Cloud Sync {} is available. Update now?\n\nYou have {VERSION}. Cloud Sync quits, installs the new version and starts again.",
        file.version_text
    ));
    unsafe {
        if let Ok(h) = SetWindowsHookExW(WH_CBT, Some(cbt), None, GetCurrentThreadId()) {
            *HOOK.lock().unwrap() = h.0 as isize;
        }
        let r = MessageBoxW(None, PCWSTR(text.as_ptr()), w!("Cloud Sync"), MB_YESNO | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST);
        let h = std::mem::take(&mut *HOOK.lock().unwrap());
        if h != 0 {
            let _ = UnhookWindowsHookEx(HHOOK(h as *mut _));
        }
        r == IDYES
    }
}
