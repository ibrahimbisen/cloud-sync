//! App lifecycle: sign-in (browser), registering "Cloud Sync" in File Explorer, starting and
//! stopping the sync engine. The tray (tray.rs) reads `App` to show status.

use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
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
    plain::{plain, Told},
    dav::{self, Dav},
    engine::{self, canonical_path, Core, Filter},
    logf, prefs,
    store::Store,
};

pub enum Phase {
    Starting,
    SigningIn { url: String },
    /// `stop` ends the connection to Windows, and `connection` is the thread it lives on.
    Running { core: Arc<Core>, poll: Sender<()>, stop: Sender<()>, connection: thread::JoinHandle<()> },
    /// The account's folder and database are being let go: no sign-in before that is done.
    SigningOut,
    SignedOut,
    Failed(String),
}

pub struct App {
    pub phase: Mutex<Phase>,
    /// Signing in again to the account that is running (see `sign_in_again`).
    again: Mutex<Again>,
    /// The account that is signed in.
    account: Mutex<Option<Settings>>,
}

#[derive(Default)]
struct Again {
    /// The sign-in page, while it is waited for.
    url: Option<String>,
    /// Why the last try did not work.
    error: Option<String>,
}

pub static APP: OnceLock<Arc<App>> = OnceLock::new();

pub fn app() -> &'static Arc<App> {
    APP.get_or_init(|| Arc::new(App { phase: Mutex::new(Phase::Starting), again: Mutex::default(), account: Mutex::default() }))
}

/// The account that is signed in.
pub fn account() -> Option<Settings> {
    app().account.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn set_account(s: Option<Settings>) {
    *app().account.lock().unwrap_or_else(|e| e.into_inner()) = s;
}

/// The engine of the account, while it runs.
pub fn running() -> Option<Arc<Core>> {
    match &*phase() {
        Phase::Running { core, .. } => Some(core.clone()),
        _ => None,
    }
}

fn again() -> std::sync::MutexGuard<'static, Again> {
    app().again.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the app does now; also after a panic of a thread that held the lock (the tray asks every two seconds, and
/// would end with it).
pub fn phase() -> std::sync::MutexGuard<'static, Phase> {
    app().phase.lock().unwrap_or_else(|e| e.into_inner())
}

fn set_phase(p: Phase) {
    *phase() = p;
}

pub fn sync_root_id(user_id: &str) -> anyhow::Result<SyncRootId> {
    Ok(SyncRootIdBuilder::new(PROVIDER_NAME)
        .user_security_id(SecurityId::current_user()?)
        .account_name(user_id)
        .build())
}

/// A start is under way (see `start`).
static STARTING: AtomicBool = AtomicBool::new(false);
/// Goes up when the user cancels a sign-in: the one that waits for the browser then belongs to nobody.
static CANCELS: AtomicU64 = AtomicU64::new(0);
/// The user asked for a sign-in while a cancelled one still waited for an answer of the server.
static START_AGAIN: AtomicBool = AtomicBool::new(false);

/// The app has started this once.
static LAUNCHED: AtomicBool = AtomicBool::new(false);

/// The first time (the app starts): goes on with the saved account. Without one it stays signed out until the user
/// asks to sign in: a start opens no browser. Every later call is that wish (the menu).
pub fn start() {
    if !LAUNCHED.swap(true, Ordering::SeqCst) && !Settings::load().signed_in() {
        logf!("not signed in");
        set_phase(Phase::SignedOut);
        return;
    }
    sign_in();
}

/// Sign in if needed, then start syncing. Runs on a background thread.
///
/// One start at a time. Until the server answers, the menu still shows "Sign In…": before, a second click
/// started a second sign-in beside the first (two pages in the browser), and when both were approved, two engines
/// on the one folder.
///
/// And none while a sign-out still runs (it may wait some seconds for the server): it would go on with the old
/// account, and the end of the sign-out would then unregister its folder and empty its database.
pub fn sign_in() {
    LAUNCHED.store(true, Ordering::SeqCst);
    if !begin_start() {
        let mut now = phase();
        if matches!(*now, Phase::SignedOut) {
            START_AGAIN.store(true, Ordering::SeqCst);
            *now = Phase::Starting;
            drop(now);
            if begin_start() {
                run_start(); // (it had ended in between)
            }
        }
        return;
    }
    run_start();
}

/// The browser's page is no longer wanted. false: no sign-in waits for it.
pub fn cancel_sign_in() -> bool {
    {
        let mut now = phase();
        if matches!(*now, Phase::SigningIn { .. }) {
            CANCELS.fetch_add(1, Ordering::SeqCst);
            *now = Phase::SignedOut;
            logf!("the sign-in was cancelled");
            return true;
        }
    }
    let waits = again().url.take().is_some();
    if waits {
        CANCELS.fetch_add(1, Ordering::SeqCst);
        logf!("signing in again was cancelled");
    }
    waits
}

/// Counts the starts.
static STARTS: AtomicU64 = AtomicU64::new(0);
/// How many failed, one after the other.
static FAILED: AtomicU64 = AtomicU64::new(0);

/// A start that failed with a saved account is tried again by itself, after 5 s, 20 s, 80 s, then every 5 minutes: the
/// database was locked by a backup, the disk was full for a moment, Windows was not ready yet right after the sign-in to
/// it. Before, nothing was synced from then on until somebody noticed it and chose "Try Again".
fn next_try(failed: u64) -> Duration {
    let wait = Duration::from_secs((5 << (2 * failed.min(5))).min(300));
    if cfg!(test) { wait / 25 } else { wait }
}

fn run_start() {
    START_AGAIN.store(false, Ordering::SeqCst);
    let mine = STARTS.fetch_add(1, Ordering::SeqCst) + 1;
    thread::Builder::new()
        .name("start".into())
        .spawn(move || {
            let r = sign_in_and_run();
            if let Err(e) = &r {
                logf!("start failed: {e:#}");
                set_phase(Phase::Failed(plain(e)));
            }
            start_is_over();
            if r.is_ok() {
                return FAILED.store(0, Ordering::SeqCst);
            }
            thread::sleep(next_try(FAILED.fetch_add(1, Ordering::SeqCst)));
            // (Not when the user has started it since, or without the account: that would open the browser.)
            let still = STARTS.load(Ordering::SeqCst) == mine && matches!(*phase(), Phase::Failed(_));
            if still && Settings::load().signed_in() && begin_start() {
                run_start();
            }
        })
        .unwrap();
}

fn start_is_over() {
    STARTING.store(false, Ordering::SeqCst);
    if START_AGAIN.swap(false, Ordering::SeqCst) {
        sign_in();
    }
}

fn begin_start() -> bool {
    let now = phase();
    !matches!(*now, Phase::SigningOut) && !STARTING.swap(true, Ordering::SeqCst)
}

/// Opens the sign-in page in the browser and waits until the user approved it: (login name, app password).
/// None: no longer `wanted`.
fn sign_in_in_browser(show: impl FnOnce(&str), wanted: impl Fn() -> bool) -> anyhow::Result<Option<(String, String)>> {
    let cancels = CANCELS.load(Ordering::SeqCst);
    let wanted = || wanted() && CANCELS.load(Ordering::SeqCst) == cancels;
    let flow = dav::login_start().context("could not reach the server to sign in")?;
    show(&flow.login_url);
    #[cfg(not(test))]
    crate::tray::open_url(&flow.login_url);
    logf!("waiting for sign-in in the browser");
    // The server's login link lives 20 minutes; a dropped connection meanwhile must not end the sign-in.
    let deadline = std::time::Instant::now() + Duration::from_secs(20 * 60);
    loop {
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(100));
            if !wanted() {
                return Ok(None); // quit or cancelled
            }
        }
        match dav::login_poll(&flow) {
            // (Cancelled while the server was asked: the approval is not used.)
            Ok(Some(r)) => return Ok(wanted().then_some(r)),
            Ok(None) => {}
            Err(dav::DavError::Unreachable(_) | dav::DavError::Http(_)) => {}
            Err(_) if !wanted() => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        if std::time::Instant::now() > deadline {
            anyhow::bail!(Told("The sign-in page was open for too long. Please try again.".into()));
        }
    }
}

/// The sign-in has expired or was revoked: signs in again to the same account while Cloud Sync goes on running. The
/// folder, the database and every change that waits stay as they are.
///
/// Before, the only way was to sign out and in again. That emptied the database, moved the folder aside, and left
/// what had not been sent yet in the old folder.
pub fn sign_in_again() {
    if STARTING.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::Builder::new()
        .name("sign in again".into())
        .spawn(|| {
            again().error = None;
            let r = renew_sign_in();
            let mut a = again();
            a.url = None;
            if let Err(e) = r {
                logf!("signing in again failed: {e:#}");
                a.error = Some(plain(&e));
            }
            drop(a);
            start_is_over();
        })
        .unwrap();
}

fn renew_sign_in() -> anyhow::Result<()> {
    let running = || match &*phase() {
        Phase::Running { core, .. } => Some(core.clone()),
        _ => None,
    };
    let Some(core) = running() else { return Ok(()) };
    let same = || running().is_some_and(|now| Arc::ptr_eq(&now, &core));
    let Some((user, pw)) = sign_in_in_browser(|url| again().url = Some(url.into()), same)? else { return Ok(()) };
    let id = dav::whoami(&user, &pw).context("checking the new sign-in")?;
    // (Signed out while the server was asked: the new sign-in is not kept. The lock: no sign-out begins meanwhile.)
    if let Phase::Running { core: now, poll, .. } = &*phase() {
        if Arc::ptr_eq(now, &core) {
            accept_sign_in(&core, &Settings::load(), &user, &id, &pw)?;
            let _ = poll.send(());
        }
    }
    Ok(())
}

/// A new sign-in for the account `s` that is running. One to another account is refused: this folder and this
/// database are not that account's, and its files must not be mixed with them.
pub(crate) fn accept_sign_in(core: &Core, s: &Settings, user: &str, user_id: &str, password: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !s.user_id.is_empty() && user_id == s.user_id,
        Told(format!("You signed in as {user_id}, but this folder belongs to {}. Sign in as {}, or sign out first.", s.user_id, s.user_id))
    );
    config::set_password(user, password)?;
    Settings { user: user.into(), user_id: user_id.into() }.save()?;
    core.set_login(user, password);
    set_account(Some(Settings { user: user.into(), user_id: user_id.into() }));
    logf!("signed in again as {user}");
    Ok(())
}

fn sign_in_and_run() -> anyhow::Result<()> {
    let mut s = Settings::load();
    if !s.signed_in() {
        let wanted = || matches!(*phase(), Phase::Starting | Phase::SigningIn { .. });
        set_phase(Phase::Starting);
        let Some((user, pw)) = sign_in_in_browser(|url| set_phase(Phase::SigningIn { url: url.into() }), wanted)? else {
            return Ok(());
        };
        let id = dav::whoami(&user, &pw).context("checking the new sign-in")?;
        // (Cancelled or quit while the server was asked. From here on it can't be cancelled any more.)
        {
            let mut now = phase();
            if !matches!(*now, Phase::SigningIn { .. }) {
                return Ok(());
            }
            *now = Phase::Starting;
        }
        // Another account than the one whose password is missing: its folder is let go first, as at a sign-out.
        // (The same account goes on with its folder and database.)
        if !s.user_id.is_empty() && s.user_id != id {
            unregister(&s.user_id);
        }
        config::set_password(&user, &pw)?;
        s = Settings { user, user_id: id };
        s.save()?;
        logf!("signed in as {}", s.user);
    }
    set_account(Some(s.clone()));
    {
        let mut now = phase();
        if matches!(*now, Phase::Failed(_)) {
            *now = Phase::Starting;
        }
    }
    run(&s)
}

fn run(s: &Settings) -> anyhow::Result<()> {
    let password = config::password().context(Told("The saved sign-in can\u{2019}t be read from Windows.".into()))?;
    let root = config::sync_root();
    let id = sync_root_id(&s.user_id)?;
    let fresh = register_root(&id, &root, s)?;
    let root = canonical_path(&root)?;

    let store = Store::open()?;
    // Rows of another account, or of a folder that Windows had to register anew (it is empty then, whatever the
    // rows say), must not stay: the start fails when they can't be removed.
    // (An account that can't be read is an error of the start, not "another account".)
    if fresh || store.meta("account").context("could not read the database")?.as_deref() != Some(s.user_id.as_str()) {
        store.clear().context("could not reset the database for this account")?;
        store.set_meta("account", &s.user_id)?;
    }
    let core = Core::new(root.clone(), Dav::new(&s.user, &s.user_id, &password), store);
    prefs::get().apply(&core.dav.control);
    engine::start_worker(core.clone());
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<anyhow::Result<()>>();
    let c2 = core.clone();
    let root2 = root.clone();
    // The connection lives on this thread; dropping it disconnects.
    let connection = thread::Builder::new()
        .name("connection".into())
        .spawn(move || {
            // (With it: what was renamed or deleted in the folder while Cloud Sync was not running.)
            match engine::connect(&c2.clone(), || Session::new().connect(&root2, Filter::new(c2))) {
                Ok(conn) => {
                    let _ = ready_tx.send(Ok(()));
                    // Pick up edits made while Cloud Sync wasn't running.
                    conn.filter().state_changed(StateWatchEvent::Changed(vec![root2.clone()]));
                    let _ = stop_rx.recv();
                    drop(conn);
                    logf!("disconnected");
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(anyhow::Error::from(e).context("connect sync root")));
                }
            }
        })
        .unwrap();
    if let Err(e) = ready_rx.recv().context("connection thread").and_then(|r| r) {
        // No engine comes of this start: its worker must not live on (with what the look at the folder queued,
        // and the password in memory) beside the one of the next start.
        core.stop_worker();
        core.wait_stopped(STOP_WAIT);
        core.close_store();
        return Err(e);
    }
    let poll = engine::start_poller(core.clone());
    logf!("running: {} -> {}", root.display(), config::server_url());
    set_phase(Phase::Running { core, poll, stop: stop_tx, connection });
    Ok(())
}

/// How long a sign-out waits for the engine to end.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// How long it waits for the server to forget the password.
const REVOKE_WAIT: Duration = Duration::from_secs(4);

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
        fs::rename(root, &aside).context(Told("Cloud Sync can\u{2019}t move its old folder. Close all programs that use it.".into()))?;
        logf!("moved old folder to {}", aside.display());
    }
    fs::create_dir_all(root)?;
    id.register(root_info(&canonical_path(root)?, s)?)?;
    logf!("registered {}", root.display());
    Ok(true)
}

/// Changes wait from now on, for so many seconds or until `resume`. Also after a restart.
pub fn pause(seconds: Option<u64>) -> anyhow::Result<()> {
    let until = seconds.map(|s| chrono::Utc::now().timestamp().saturating_add_unsigned(s));
    prefs::change(|p| (p.paused, p.paused_until, p.paused_at) = (true, until, Some(chrono::Utc::now().timestamp())))?;
    if let Some(core) = running() {
        core.dav.control.pause(until);
    }
    logf!("paused {}", seconds.map_or("until it is resumed".into(), |s| format!("for {} minutes", s.div_ceil(60))));
    Ok(())
}

/// What waited is sent, and the server is checked at once.
pub fn resume() -> anyhow::Result<()> {
    prefs::end_pause();
    if let Some(core) = running() {
        core.dav.control.resume();
    }
    logf!("resumed");
    sync_now();
    Ok(())
}

/// Bytes per second for all transfers together, 0 for no limit.
pub fn set_limits(upload: u64, download: u64) -> anyhow::Result<()> {
    let raise = |n: u64| if n == 0 { 0 } else { n.max(crate::control::LOWEST_LIMIT) };
    let p = prefs::change(|p| (p.upload_limit, p.download_limit) = (raise(upload), raise(download)))?;
    if let Some(core) = running() {
        core.dav.control.up.set(p.upload_limit);
        core.dav.control.down.set(p.download_limit);
    }
    Ok(())
}

pub fn sync_now() {
    if let Phase::Running { poll, .. } = &*phase() {
        let _ = poll.send(());
    }
}

/// Tells the engine to end, and returns it with the thread of its connection to Windows. `next`: the phase after it.
fn stop_engine(next: Phase) -> Option<(Arc<Core>, thread::JoinHandle<()>)> {
    let before = std::mem::replace(&mut *phase(), next);
    let Phase::Running { stop, core, connection, .. } = before else { return None };
    core.stop_worker();
    let _ = stop.send(());
    // The poller ends with its sender, which goes here.
    Some((core, connection))
}

fn unregister(user_id: &str) {
    if let Ok(id) = sync_root_id(user_id) {
        if id.is_registered().unwrap_or(false) {
            if let Err(e) = id.unregister() {
                logf!("unregister: {e}");
            }
        }
    }
}

/// What may not be on the server yet: 0 when all is sent.
pub fn unsent() -> usize {
    match &*phase() {
        Phase::Running { core, .. } => core.status.queued.load(Ordering::Relaxed) + core.status.checking.load(Ordering::Relaxed),
        _ => 0,
    }
}

/// `items`: what the user was asked about.
pub fn approve_removals(items: Arc<engine::RemovedItems>) {
    if let Phase::Running { core, poll, .. } = &*phase() {
        core.approve_removals(items);
        let _ = poll.send(());
    }
}

/// Removes the account from this PC: files only in the cloud disappear from the folder; the server keeps everything.
pub fn sign_out() {
    /// Also when something in here fails badly: a sign-in must be possible again.
    struct Over;
    impl Drop for Over {
        fn drop(&mut self) {
            *phase() = Phase::SignedOut;
        }
    }
    let _over = Over;
    let engine = stop_engine(Phase::SigningOut);
    // (From here on no sign-in changes the password. With no engine it is the uninstaller, or the start had failed.)
    let login = engine.as_ref().map(|(core, _)| core.dav.clone()).or_else(saved_login);
    if let Some((core, connection)) = engine {
        // First the engine ends, then the folder and the database go. A thread that still waits for the server after
        // that can't write any more.
        if !core.wait_stopped(STOP_WAIT) {
            logf!("sign out: a request to the server is still open; going on without it");
        }
        core.close_store();
        let end = std::time::Instant::now() + STOP_WAIT;
        while !connection.is_finished() && std::time::Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
    }
    unregister(&Settings::load().user_id);
    config::clear_password();
    let _ = Settings::default().save();
    set_account(None);
    prefs::end_pause(); // the next account begins unpaused
    match Store::open().and_then(|st| Ok(st.clear()?)) {
        Ok(()) => {}
        Err(e) => logf!("sign out: the database was not emptied: {e:#}"),
    }
    // Last, when this PC has let go of the password: whatever comes of it, the sign-out is done.
    if let Some(login) = login {
        revoke(login);
    }
    logf!("signed out");
}

/// A client with the saved password. (Only the sign-out asks: a quit, an update and "Sign in again" revoke nothing.)
fn saved_login() -> Option<Dav> {
    let s = Settings::load();
    // (Tests never ask the real server.)
    #[cfg(test)]
    config::for_tests::server()?;
    config::password().filter(|_| !s.user.is_empty()).map(|p| Dav::new(&s.user, &s.user_id, &p))
}

/// The server is to forget the password. The sign-out waits for that a few seconds at most, because the uninstaller ends the
/// app right after it. With no connection the password stays valid, and the log says so.
fn revoke(login: Dav) {
    let (done, wait) = mpsc::channel::<()>();
    let ask = move || {
        match login.revoke_password() {
            Ok(()) => logf!("sign out: the server has forgotten this app's password"),
            Err(dav::DavError::Unauthorized) => logf!("sign out: the server did not know this app's password any more"),
            Err(e) => logf!("sign out: the server was not told to forget this app's password ({e}); it can be removed there, in the security settings of the account"),
        }
        let _ = done.send(());
    };
    if thread::Builder::new().name("revoke".into()).spawn(ask).is_ok() {
        let _ = wait.recv_timeout(REVOKE_WAIT);
    }
}

pub fn quit() {
    if let Some((core, _)) = stop_engine(Phase::SignedOut) {
        // The process ends right after this: what waits must be in the database.
        core.wait_saved(Duration::from_secs(2));
        prefs::follow(&core.dav.control);
    }
}

/// For the uninstaller: `cloudsync.exe --unregister`.
pub fn unregister_all() {
    sign_out();
}

pub fn signing_in_url() -> Option<String> {
    match &*phase() {
        Phase::SigningIn { url } => Some(url.clone()),
        Phase::Running { .. } => again().url.clone(),
        _ => None,
    }
}

/// Why signing in again did not work the last time.
pub fn sign_in_error() -> Option<String> {
    again().error.clone()
}

#[cfg(test)]
pub fn may_start() -> bool {
    let may = begin_start();
    if may {
        STARTING.store(false, Ordering::SeqCst);
    }
    may
}

pub fn is_signed_out() -> bool {
    matches!(*phase(), Phase::SignedOut | Phase::Failed(_))
}

/// A start, a sign-in (also "again", in the browser) or a sign-out is under way.
pub fn signing_in() -> bool {
    let now = matches!(*phase(), Phase::Starting | Phase::SigningIn { .. } | Phase::SigningOut);
    now || STARTING.load(Ordering::SeqCst) || signing_in_url().is_some()
}

/// An account is running, also while it signs in again.
pub fn can_sign_out() -> bool {
    matches!(*phase(), Phase::Running { .. })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        fake::{Fake, Line},
        ui_api::{command, state, Command, PhaseName},
    };

    /// One test at a time uses the app's phase.
    pub static ONE: Mutex<()> = Mutex::new(());

    fn wait(what: &str, done: impl Fn() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(std::time::Instant::now() < end, "{what}: not within 15 s");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_sign_in_is_cancelled_and_begun_again() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        quit();
        let server = Fake::start();
        config::for_tests::use_server(&server.url);
        let asked = |what: &str| server.requests().iter().filter(|r| **r == format!("POST /index.php/login/v2{what}")).count();
        let is = |p: PhaseName| state().phase == p;
        // The app starts, and nobody has signed in on this PC yet.
        LAUNCHED.store(false, Ordering::SeqCst);
        *phase() = Phase::Starting;
        start();
        assert!(is(PhaseName::SignedOut) && state().account.is_none() && state().server == config::HOST);
        thread::sleep(Duration::from_millis(300));
        assert!(is(PhaseName::SignedOut) && server.requests().is_empty(), "no page is opened by itself");
        assert_eq!(command(Command::SignIn), Ok(None));
        wait("the page is open", || is(PhaseName::SigningIn));
        assert_eq!(command(Command::SignIn), Ok(None));
        assert_eq!(asked(""), 1, "a second click shows the same page");
        let shown = serde_json::to_string(&state()).unwrap();
        assert!(!shown.contains("/signin/") && !shown.contains("secret-token"), "{shown}");

        assert_eq!(command(Command::CancelSignIn), Ok(None));
        assert!(is(PhaseName::SignedOut));
        assert!(command(Command::CancelSignIn).is_err(), "nothing is left to cancel");
        // At once again, while the cancelled one still ends.
        assert_eq!(command(Command::SignIn), Ok(None));
        assert!(is(PhaseName::Starting));
        wait("a new page is open", || is(PhaseName::SigningIn) && asked("") == 2);

        // Cancelled while the server's answer "approved" is on its way.
        server.line("POST", "*", Line::Late(Duration::from_millis(1500)), 1);
        server.approve("u", "p");
        let before = asked("/poll");
        wait("the server is asked", || asked("/poll") > before);
        assert_eq!(command(Command::CancelSignIn), Ok(None));
        wait("it has ended", || !STARTING.load(Ordering::SeqCst));
        assert!(is(PhaseName::SignedOut) && account().is_none() && config::password().is_none() && !Settings::load().signed_in());
        assert!(!config::data_dir().join("cloudsync.sqlite").exists(), "nothing was started");
    }

    #[test]
    fn a_start_that_fails_is_tried_again_by_itself() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!([0, 1, 2, 3, 9].map(|n| next_try(n).as_millis() * 25 / 1000), [5, 20, 80, 300, 300]);
        quit();
        let failures = || fs::read_to_string(config::data_dir().join("log.txt")).unwrap_or_default().matches("start failed").count();
        // The place of the folder is taken by a file: Windows is asked for nothing.
        let root = config::sync_root();
        let _ = fs::remove_dir_all(&root);
        fs::write(&root, "in the way").unwrap();
        let before = failures();
        *config::for_tests::PASSWORD.lock().unwrap() = Some("p".into());
        Settings { user: "u".into(), user_id: "u".into() }.save().unwrap();
        sign_in();
        wait("three tries", || failures() >= before + 3);
        // Without the account it ends: no sign-in page opens by itself.
        config::clear_password();
        Settings::default().save().unwrap();
        fs::remove_file(&root).unwrap();
        wait("the last try is over", || !STARTING.load(Ordering::SeqCst));
        let n = failures();
        thread::sleep(next_try(3) + Duration::from_millis(500));
        assert_eq!(failures(), n);
        assert!(signing_in_url().is_none());
        quit();
        set_account(None);
    }

    #[test]
    fn a_panic_that_held_the_phase_does_not_end_the_app() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let r = thread::spawn(|| {
            let _held = app().phase.lock();
            panic!("made by the test");
        })
        .join();
        assert!(r.is_err());
        // The tray asks for these every two seconds.
        let _ = (state(), is_signed_out(), unsent(), signing_in_url());
        quit();
        assert!(is_signed_out() && !can_sign_out());
    }
}
