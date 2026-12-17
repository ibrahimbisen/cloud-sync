//! App lifecycle: sign-in (browser), registering "Cloud Sync" in File Explorer, starting and
//! stopping the sync engine. The tray (tray.rs) reads `App` to show status.

use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};

use anyhow::Context;
use cloud_filter::{
    filter::{StateWatchEvent, SyncFilter},
    root::{HydrationPolicy, HydrationType, PopulationType, SecurityId, Session, SyncRootId, SyncRootIdBuilder, SyncRootInfo},
};

use crate::{
    config::{self, Settings, APP_NAME, PROVIDER_NAME, VERSION},
    dav::{self, Dav},
    engine::{self, canonical_path, Core, Filter},
    logf,
    store::Store,
};

pub enum Phase {
    Starting,
    SigningIn { url: String },
    Running { core: Arc<Core>, poll: Sender<()>, stop: Sender<()> },
    SignedOut,
    Failed(String),
}

pub struct App {
    pub phase: Mutex<Phase>,
}

pub static APP: OnceLock<Arc<App>> = OnceLock::new();

pub fn app() -> &'static Arc<App> {
    APP.get_or_init(|| Arc::new(App { phase: Mutex::new(Phase::Starting) }))
}

fn set_phase(p: Phase) {
    *app().phase.lock().unwrap() = p;
}

pub fn sync_root_id(user_id: &str) -> anyhow::Result<SyncRootId> {
    Ok(SyncRootIdBuilder::new(PROVIDER_NAME)
        .user_security_id(SecurityId::current_user()?)
        .account_name(user_id)
        .build())
}

/// A start is under way (see `start`).
static STARTING: AtomicBool = AtomicBool::new(false);

/// Sign in if needed, then start syncing. Runs on a background thread.
///
/// One start at a time. Until the server answers, the menu still shows "Sign In…": before, a second click
/// started a second sign-in beside the first (two pages in the browser), and when both were approved, two engines
/// on the one folder.
pub fn start() {
    if STARTING.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::Builder::new()
        .name("start".into())
        .spawn(|| {
            if let Err(e) = sign_in_and_run() {
                logf!("start failed: {e:#}");
                set_phase(Phase::Failed(format!("{e:#}")));
            }
            STARTING.store(false, Ordering::SeqCst);
        })
        .unwrap();
}

fn sign_in_and_run() -> anyhow::Result<()> {
    let mut s = Settings::load();
    if !s.signed_in() {
        let flow = dav::login_start().context("could not reach the server to sign in")?;
        set_phase(Phase::SigningIn { url: flow.login_url.clone() });
        crate::tray::open_url(&flow.login_url);
        logf!("waiting for sign-in in the browser");
        // The server's login link lives 20 minutes; a dropped connection meanwhile must not end the sign-in.
        let deadline = std::time::Instant::now() + Duration::from_secs(20 * 60);
        let (user, pw) = loop {
            thread::sleep(Duration::from_secs(2));
            match dav::login_poll(&flow) {
                Ok(Some(r)) => break r,
                Ok(None) => {}
                Err(dav::DavError::Unreachable(_) | dav::DavError::Http(_)) => {}
                Err(e) => return Err(e.into()),
            }
            if std::time::Instant::now() > deadline {
                anyhow::bail!("the sign-in link expired; choose Sign In again");
            }
            if !matches!(*app().phase.lock().unwrap(), Phase::SigningIn { .. }) {
                return Ok(()); // quit or cancelled
            }
        };
        let id = dav::whoami(&user, &pw).context("checking the new sign-in")?;
        config::set_password(&user, &pw)?;
        s = Settings { user, user_id: id };
        s.save()?;
        logf!("signed in as {}", s.user);
    }
    run(&s)
}

fn run(s: &Settings) -> anyhow::Result<()> {
    let password = config::password().context("no saved password")?;
    let root = config::sync_root();
    let id = sync_root_id(&s.user_id)?;
    let fresh = register_root(&id, &root, s)?;
    let root = canonical_path(&root)?;

    let store = Store::open()?;
    // Rows of another account, or of a folder that Windows had to register anew (it is empty then, whatever the
    // rows say), must not stay: the start fails when they can't be removed.
    if fresh || store.meta("account").as_deref() != Some(s.user_id.as_str()) {
        store.clear().context("could not reset the database for this account")?;
        store.set_meta("account", &s.user_id)?;
    }
    let core = Core::new(root.clone(), Dav::new(&s.user, &s.user_id, &password), store);
    engine::start_worker(core.clone());
    // Before Windows is connected: what was renamed or deleted in the folder while Cloud Sync was not running.
    if let Err(e) = core.census() {
        logf!("the look at the folder before the start failed; nothing was concluded from it: {e:#}");
    }

    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<anyhow::Result<()>>();
    let c2 = core.clone();
    let root2 = root.clone();
    // The connection lives on this thread; dropping it disconnects.
    thread::Builder::new()
        .name("connection".into())
        .spawn(move || {
            match Session::new().connect(&root2, Filter::new(c2)) {
                Ok(conn) => {
                    let _ = ready_tx.send(Ok(()));
                    // Pick up edits made while Cloud Sync wasn't running.
                    conn.filter().state_changed(StateWatchEvent::Changed(vec![root2.clone()]));
                    let _ = stop_rx.recv();
                    drop(conn);
                    logf!("disconnected");
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(anyhow::anyhow!("connect sync root: {e}")));
                }
            }
        })
        .unwrap();
    if let Err(e) = ready_rx.recv().context("connection thread").and_then(|r| r) {
        // No engine comes of this start: its worker must not live on (with what the look at the folder queued,
        // and the password in memory) beside the one of the next start.
        core.stop_worker();
        return Err(e);
    }
    let poll = engine::start_poller(core.clone());
    crate::updater::start(core.clone());
    logf!("running: {} -> {}", root.display(), config::server_url());
    set_phase(Phase::Running { core, poll, stop: stop_tx });
    Ok(())
}

/// How Windows treats the folder: files download when opened, may be freed again, can be kept ("pinned"), and a
/// folder is listed when it is first opened. (Also used by the engine's tests, so they run under the same rules.)
pub(crate) fn root_policies(info: SyncRootInfo) -> SyncRootInfo {
    info.with_hydration_type(HydrationType::Full)
        .with_hydration_policy(HydrationPolicy::AutoDehydrationAllowed)
        .with_allow_pinning(true)
        .with_population_type(PopulationType::Full)
}

fn root_info(path: &Path, s: &Settings) -> anyhow::Result<SyncRootInfo> {
    let exe = std::env::current_exe()?.display().to_string();
    Ok(root_policies(SyncRootInfo::default())
        .with_display_name(APP_NAME)
        .with_icon(format!("{exe},0"))
        .with_version(VERSION)
        .with_blob(format!("{}\0{}", config::HOST, s.user_id).as_bytes())
        .with_path(path)?)
}

/// Registers %USERPROFILE%\Cloud Sync with Windows (shows it in File Explorer's sidebar).
/// Ok(true): it was registered now, so the folder is a new, empty one. Ok(false): it was registered already.
fn register_root(id: &SyncRootId, root: &Path, s: &Settings) -> anyhow::Result<bool> {
    let blob = format!("{}\0{}", config::HOST, s.user_id).into_bytes();
    if id.is_registered()? {
        let info = id.info()?;
        if canonical_path(&info.path()).ok() == canonical_path(root).ok() && info.blob() == blob {
            return Ok(false);
        }
        id.unregister()?;
    }
    // A new registration needs an empty folder: move anything already there aside.
    if root.exists() && fs::read_dir(root)?.next().is_some() {
        let aside = root.with_file_name(format!(
            "{APP_NAME} (old {})",
            chrono::Local::now().format("%Y-%m-%d %H%M")
        ));
        fs::rename(root, &aside).context("moving the old Cloud Sync folder aside")?;
        logf!("moved old folder to {}", aside.display());
    }
    fs::create_dir_all(root)?;
    id.register(root_info(&canonical_path(root)?, s)?)?;
    logf!("registered {}", root.display());
    Ok(true)
}

pub fn sync_now() {
    if let Phase::Running { poll, core, .. } = &*app().phase.lock().unwrap() {
        let _ = poll.send(());
        core.enqueue(engine::Work::Sync(core.root.clone()));
    }
}

fn stop_engine() {
    let mut p = app().phase.lock().unwrap();
    if let Phase::Running { stop, core, .. } = &*p {
        let _ = stop.send(());
        // The poller ends with its sender (it goes with this phase). The worker and the updater have their own.
        core.stop_worker();
        crate::updater::stop();
    }
    *p = Phase::SignedOut;
}

/// Removes the account from this PC: files only in the cloud disappear from the folder; the server keeps everything.
pub fn sign_out() {
    stop_engine();
    thread::sleep(Duration::from_millis(500));
    let s = Settings::load();
    if let Ok(id) = sync_root_id(&s.user_id) {
        if id.is_registered().unwrap_or(false) {
            if let Err(e) = id.unregister() {
                logf!("unregister: {e}");
            }
        }
    }
    config::clear_password();
    let _ = Settings::default().save();
    match Store::open().map_err(anyhow::Error::from).and_then(|st| Ok(st.clear()?)) {
        Ok(()) => {}
        Err(e) => logf!("sign out: the database was not emptied: {e:#}"),
    }
    logf!("signed out");
}

pub fn quit() {
    stop_engine();
}

/// For the uninstaller: `cloudsync.exe --unregister`.
pub fn unregister_all() {
    sign_out();
}

pub fn status_lines() -> (String, String) {
    let p = app().phase.lock().unwrap();
    match &*p {
        Phase::Starting => ("Starting…".into(), String::new()),
        Phase::SigningIn { .. } => ("Sign in in your browser".into(), "Waiting for approval…".into()),
        Phase::SignedOut => ("Signed out".into(), String::new()),
        Phase::Failed(e) => ("Something went wrong".into(), short(e)),
        Phase::Running { core, .. } => {
            let st = &core.status;
            let up = st.uploading.load(Ordering::Relaxed);
            let down = st.downloading.load(Ordering::Relaxed);
            let queued = st.queued.load(Ordering::Relaxed);
            let title = if st.auth_failed.load(Ordering::Relaxed) {
                "Sign-in needed (choose Sign Out, then sign in)".to_string()
            } else if st.offline.load(Ordering::Relaxed) {
                "Offline: server unreachable".to_string()
            } else if up > 0 || down > 0 {
                match (up, down) {
                    (u, 0) => format!("Uploading {u} file{}", plural(u)),
                    (0, d) => format!("Downloading {d} file{}", plural(d)),
                    (u, d) => format!("Uploading {u}, downloading {d}"),
                }
            } else if queued > 0 {
                format!("{queued} change{} waiting", plural(queued))
            } else {
                "Up to date".to_string()
            };
            let last = st.last_poll.load(Ordering::Relaxed);
            let mut sub = if last > 0 {
                chrono::DateTime::from_timestamp(last, 0)
                    .map(|t| format!("Checked {}", t.with_timezone(&chrono::Local).format("%-I:%M %p")))
                    .unwrap_or_default()
            } else {
                "Not checked yet".into()
            };
            let skipped = st.skipped_names.load(Ordering::Relaxed);
            if skipped > 0 {
                sub += &format!(" · {skipped} name{} not allowed on Windows", plural(skipped));
            }
            if let Some(e) = st.poll_error.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                sub = format!("Server check failed: {}", short(e));
            }
            if let Some(e) = st.last_error.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                sub = format!("Retrying: {}", short(e));
            }
            (title, sub)
        }
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn short(s: &str) -> String {
    let s = s.lines().next().unwrap_or("");
    if s.chars().count() > 70 { s.chars().take(69).collect::<String>() + "…" } else { s.to_string() }
}

pub fn signing_in_url() -> Option<String> {
    match &*app().phase.lock().unwrap() {
        Phase::SigningIn { url } => Some(url.clone()),
        _ => None,
    }
}

pub fn is_signed_out() -> bool {
    matches!(*app().phase.lock().unwrap(), Phase::SignedOut | Phase::Failed(_))
}
