//! Updates from the shared release folder on the server (update::FOLDER, filled by tools/fetch-release.sh).
//!
//! At start (after a minute) and every 30 minutes, and on "Check for Updates…", the folder is listed over WebDAV.
//! When a newer CloudSync-<version>-windows-setup.exe is there, it and its signed manifest are downloaded over
//! WebDAV into %LOCALAPPDATA%\CloudSync\Updates and checked: the manifest's ed25519 signature (public key built into
//! this app) and the installer's SHA-256 and size. Only then, and only while nothing transfers, a dialog asks
//! "Cloud Sync X is available. Update now?" [Update] [Later]. Later = not again for 24 hours (that version).
//! Update = run the installer silently (/S /RELAUNCH), quit; the installer replaces the app and starts it again.
//! Anything that fails a check is deleted and logged, never run.

use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::PathBuf,
    sync::{
        atomic::Ordering,
        mpsc::{self, RecvTimeoutError, Sender},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};

use anyhow::{bail, Context};

use crate::{
    config::{self, VERSION},
    dav::Entry,
    engine::Core,
    logf,
    update::{self, Decision, Kind, UpdateFile},
};

static TRIGGER: OnceLock<Mutex<Sender<bool>>> = OnceLock::new();

/// Starts the checker for this engine (once per process; a later call after sign-in replaces the engine).
pub fn start(core: Arc<Core>) {
    if let Some(t) = TRIGGER.get() {
        let (tx, rx) = mpsc::channel();
        *t.lock().unwrap() = tx;
        spawn(core, rx, false);
        return;
    }
    let (tx, rx) = mpsc::channel();
    let _ = TRIGGER.set(Mutex::new(tx));
    spawn(core, rx, true);
}

/// Ends the checker of the engine that is stopped (Sign Out, Quit): its thread ends when its sender is gone.
///
/// Before, the sender stayed for the life of the process. After Sign Out the checker went on with the engine it
/// held, and with it the login that was signed out: it listed the release folder of that account every 30 minutes,
/// and "Check for Updates…" used that login too.
pub fn stop() {
    if let Some(t) = TRIGGER.get() {
        *t.lock().unwrap() = mpsc::channel().0;
    }
}

/// "Check for Updates…": check now and show the result.
pub fn check_now() {
    // No checker runs (never signed in, or signed out): nothing takes the message.
    let asked = TRIGGER.get().is_some_and(|t| t.lock().unwrap().send(true).is_ok());
    if !asked {
        info("Sign in first: updates come from your Cloud Sync server.");
    }
}

fn spawn(core: Arc<Core>, rx: mpsc::Receiver<bool>, first: bool) {
    thread::Builder::new()
        .name("updater".into())
        .spawn(move || {
            let mut wait = Duration::from_secs(if first { 60 } else { 120 });
            loop {
                let manual = match rx.recv_timeout(wait) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                wait = Duration::from_secs(match check(&core, manual) {
                    Next::Normal => update::CHECK_INTERVAL_SECS,
                    Next::Soon => update::BUSY_RETRY_SECS,
                });
            }
        })
        .unwrap();
}

enum Next {
    Normal,
    Soon,
}

fn busy(core: &Core) -> bool {
    let s = &core.status;
    s.uploading.load(Ordering::Relaxed) + s.downloading.load(Ordering::Relaxed) + s.queued.load(Ordering::Relaxed) > 0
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

fn check(core: &Core, manual: bool) -> Next {
    match try_check(core, manual) {
        Ok(n) => n,
        Err(e) => {
            logf!("update check failed: {e:#}");
            if manual {
                info(&format!("Could not check for updates.\n\n{e:#}"));
            }
            Next::Normal
        }
    }
}

fn try_check(core: &Core, manual: bool) -> anyhow::Result<Next> {
    let entries = core.dav.propfind(update::FOLDER, 1).with_context(|| format!("listing {}", update::FOLDER))?;
    let files: Vec<&Entry> = entries.iter().filter(|e| !e.is_dir).collect();
    let names: Vec<String> = files.iter().map(|e| name_of(e).to_string()).collect();
    let current = update::Version::parse(VERSION).context("own version")?;
    let now = chrono::Utc::now().timestamp();
    // The newest newer version that passes the checks. A file that fails is refused (logged, deleted) and the next
    // older one is tried, so a bad file dropped into the folder can't hide a good update.
    let mut candidates = names.clone();
    let mut refused: Vec<String> = vec![];
    for _ in 0..5 {
        let (file, wait) = match update::decide(&candidates, Kind::Windows, &current, &load_snoozed(), now, busy(core), manual) {
            Decision::UpToDate => break,
            Decision::Snoozed { file, until } => {
                logf!("update {} available; Later until {}", file.version_text, until);
                return Ok(Next::Normal);
            }
            Decision::WaitUntilIdle(file) => (file, true),
            Decision::Ask(file) => (file, false),
        };
        let (exe, sha) = match prepare(core, &file, &files) {
            Ok(r) => r,
            Err(e) => {
                logf!("update: {e:#}");
                refused.push(format!("{e:#}"));
                candidates.retain(|n| n != &file.name);
                continue;
            }
        };
        if wait || (!manual && busy(core)) {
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
        return Ok(Next::Normal);
    }
    if !refused.is_empty() {
        bail!("{}", refused.join("\n"));
    }
    logf!("update check: {VERSION} is up to date");
    if manual {
        info(&format!("Cloud Sync {VERSION} is up to date."));
    }
    Ok(Next::Normal)
}

fn name_of(e: &Entry) -> &str {
    e.path.rsplit('/').next().unwrap_or(&e.path)
}

/// Downloads the installer and its manifest (if not already here) and checks them. Returns the installer's path
/// and its SHA-256 (from the signed manifest).
fn prepare(core: &Core, file: &UpdateFile, files: &[&Entry]) -> anyhow::Result<(PathBuf, String)> {
    let dir = updates_dir();
    for old in fs::read_dir(&dir)?.flatten() {
        if old.file_name().to_string_lossy() != file.name {
            let _ = fs::remove_file(old.path());
        }
    }
    let mname = update::manifest_name(&file.version_text);
    let Some(mentry) = files.iter().find(|e| name_of(e) == mname) else {
        bail!("{} has no signed manifest ({mname}) yet; not installing it", file.name);
    };
    if mentry.size > update::MAX_MANIFEST_BYTES {
        bail!("refused {}: {mname} is {} bytes, no manifest is that big", file.name, mentry.size);
    }
    let mut mdata = Vec::new();
    core.dav.get_range(&mentry.path, 0, mentry.size, mentry.size, |d, _| {
        mdata.extend_from_slice(d);
        Ok(())
    })?;
    let manifest = update::verify_manifest(&mdata, update::TRUSTED_KEYS, Some(&file.version_text))
        .map_err(|e| anyhow::anyhow!("refused {}: {e}", file.name))?;
    let want = manifest.file(&file.name).with_context(|| format!("refused: the manifest does not list {}", file.name))?;

    let Some(entry) = files.iter().find(|e| name_of(e) == file.name) else { bail!("listing changed") };
    let dest = dir.join(&file.name);
    let have = fs::metadata(&dest).map(|m| m.len() == want.size).unwrap_or(false);
    if !have {
        let part = dir.join(format!("{}.part", file.name));
        let mut out = fs::File::create(&part)?;
        core.dav.get_range(&entry.path, 0, entry.size, entry.size, |d, _| Ok(out.write_all(d)?))?;
        out.sync_all()?;
        drop(out);
        let _ = fs::remove_file(&dest);
        fs::rename(&part, &dest)?;
        logf!("downloaded {} ({} bytes) over WebDAV", file.name, entry.size);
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
