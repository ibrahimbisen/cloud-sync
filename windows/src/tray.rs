//! Notification-area (tray) icon: the Windows counterpart of the Mac menu bar item. A left click opens the panel, a
//! right click a short menu. On a PC without WebView2 both show the full menu, which can do everything needed.

use std::{
    cell::{Cell, RefCell},
    sync::{
        atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering},
        Mutex, OnceLock, PoisonError,
    },
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
            Shell::{
                ShellExecuteW, Shell_NotifyIconGetRect, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP,
                NIIF_INFO, NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, NOTIFYICON_VERSION_4,
            },
            WindowsAndMessaging::*,
        },
    },
};

use crate::{
    config,
    ui::{self, icons, web, wide, Kind},
};

const TITLE: PCWSTR = w!("Cloud Sync"); // (the same in every version)
const WM_TRAY: u32 = WM_APP + 1;
/// Posted by `request_quit`, with the reason.
const WM_QUIT_NOW: u32 = WM_APP + 2;
/// Posted by a second start of the app.
const WM_OPEN: u32 = WM_APP + 3;
const WM_FULL_MENU: u32 = WM_APP + 4;
const WM_TICK: u32 = WM_APP + 5;
/// Posted by `notice`.
const WM_NOTICE: u32 = WM_APP + 6;
/// Asked by `in_use`.
const WM_IN_USE: u32 = WM_APP + 7;
/// The icon was chosen with the keyboard (NIN_SELECT | NINF_KEY).
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
/// The message at the icon was clicked (NIN_BALLOONUSERCLICK).
const NIN_MESSAGE_CLICK: u32 = WM_USER + 5;

pub const CLASS: PCWSTR = w!("CloudSyncTray");

/// How often the state is looked at: with a window open, and without.
const OFTEN: u32 = 500;
const SELDOM: u32 = 2000;

static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static ON_QUIT: OnceLock<fn()> = OnceLock::new();
static ON_CHECK: OnceLock<fn()> = OnceLock::new();
/// Title and text of the message at the icon, from another thread.
static NOTICE: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));
/// That message is only news: no sound, and not while Windows keeps messages back ("Do not disturb").
static ONLY_NEWS: AtomicBool = AtomicBool::new(false);
/// The app quits, or Windows shuts down.
static ENDING: AtomicBool = AtomicBool::new(false);
/// How many boxes and menus of the tray icon are open.
static BOXES: AtomicUsize = AtomicUsize::new(0);

struct Open;
impl Open {
    fn new() -> Open {
        BOXES.fetch_add(1, Ordering::SeqCst);
        Open
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        BOXES.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Tray {
    added: Cell<bool>,
    /// What the icon and the hover text show now.
    icon: Cell<Option<(icons::Icon, bool, u32)>>,
    tip: RefCell<String>,
    handle: Cell<HICON>,
    timer: Cell<u32>,
    double_click: Cell<Option<Instant>>,
    /// Where the icon was clicked; for the keyboard, where the icon is.
    clicked_at: Cell<Option<POINT>>,
    /// The sign-in window is offered once after the start, not again after a sign-out.
    offer_until: Cell<Option<Instant>>,
    /// Windows started the app when the user signed in to Windows (`startup::BY_WINDOWS`).
    by_windows: Cell<bool>,
    /// The sign-in window on its way was offered, not asked for: without it no menu opens under the user's hands.
    only_offered: Cell<bool>,
}

thread_local! {
    static TRAY: Tray = Tray {
        added: Cell::new(false),
        icon: Cell::new(None),
        tip: RefCell::default(),
        handle: Cell::default(),
        timer: Cell::new(0),
        double_click: Cell::new(None),
        clicked_at: Cell::new(None),
        offer_until: Cell::new(Some(Instant::now() + Duration::from_secs(60))),
        by_windows: Cell::new(false),
        only_offered: Cell::new(false),
    };
}

fn send(msg: u32, with: usize) -> bool {
    let h = TRAY_HWND.load(Ordering::SeqCst);
    h != 0 && unsafe { PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(with), LPARAM(0)).is_ok() }
}

/// Why the app quits, for the log.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Why {
    User,
    /// The installer runs and waits to replace CloudSync.exe.
    Update,
    /// Windows shuts down, or another program (the Task Manager, an installer) asks the app to end.
    Windows,
}

impl Why {
    fn text(self) -> &'static str {
        match self {
            Why::User => "quitting: the user chose Quit",
            Why::Update => "quitting for the update",
            Why::Windows => "quitting: Windows asked for it",
        }
    }
}

/// Quits the app from any thread (the updater, after starting the installer; the window's Quit).
pub fn request_quit(why: Why) {
    if !send(WM_QUIT_NOW, (why == Why::Update) as usize) {
        config::log(why.text());
        if let Some(f) = ON_QUIT.get() {
            f();
        }
        std::process::exit(0);
    }
}

/// The app quits already, or is about to.
pub fn is_ending() -> bool {
    ENDING.load(Ordering::SeqCst) || TRAY_HWND.load(Ordering::SeqCst) == 0
}

/// What the user has open of Cloud Sync.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct InUse {
    /// A box or a menu of the tray icon.
    pub question: bool,
    /// Something is typed in a window, or a question is open in it.
    pub typing: bool,
    /// A window is in front.
    pub window: bool,
}

/// Asks the thread of the tray icon, from another one. None: it does not answer.
pub fn in_use() -> Option<InUse> {
    let h = TRAY_HWND.load(Ordering::SeqCst);
    if h == 0 {
        return None;
    }
    let mut bits = 0usize;
    let r = unsafe { SendMessageTimeoutW(HWND(h as *mut _), WM_IN_USE, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 3000, Some(&mut bits)) };
    (r.0 != 0 && bits & 8 != 0).then_some(InUse { question: bits & 1 != 0, typing: bits & 2 != 0, window: bits & 4 != 0 })
}

/// The windows can't be shown after all.
pub fn show_full_menu() {
    send(WM_FULL_MENU, 0);
}

/// A window opened: look at the state more often from now on.
pub fn windows_changed() {
    send(WM_TICK, 0);
}

/// The window of the app that runs, and does not quit already.
pub fn running(class: PCWSTR) -> Option<HWND> {
    unsafe { FindWindowW(class, TITLE) }.ok()
}

/// Another start of the app (Start menu, desktop): the running one shows its folder, or the sign-in window.
pub fn open_running() -> bool {
    unsafe {
        let Some(h) = running(CLASS) else { return false };
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let _ = AllowSetForegroundWindow(pid);
        PostMessageW(Some(h), WM_OPEN, WPARAM(0), LPARAM(0)).is_ok()
    }
}

pub fn open_url(url: &str) {
    let u = wide(url);
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(u.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

pub fn open_path(path: &std::path::Path) {
    open_url(&path.display().to_string());
}

// ---- The icon

fn data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, uCallbackMessage: WM_TRAY, ..Default::default() }
}

fn tip(state: &Value) -> String {
    let text = |k: &str| ui::clean(state[k].as_str().unwrap_or_default());
    let (title, sub) = (short(&text("title"), 70), text("subtitle")); // (so that there is room for both)
    if sub.is_empty() { format!("Cloud Sync: {title}") } else { format!("Cloud Sync: {title}\n{sub}") }
}

/// At most `most` characters, on one line.
fn short(text: &str, most: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= most { line } else { line.chars().take(most - 1).chain(['\u{2026}']).collect() }
}

/// Text for a fixed field of Windows: cut to fit, never inside of a character.
fn cut(text: &str, field: &mut [u16]) {
    field.fill(0);
    let mut at = 0;
    for c in text.chars() {
        if at + c.len_utf16() >= field.len() {
            break;
        }
        at += c.encode_utf16(&mut field[at..]).len();
    }
}

/// Tells Windows about the icon and the hover text, but only what has changed.
fn show_icon(hwnd: HWND, state: &Value) {
    let text = |k: &str| state[k].as_str().unwrap_or_default().to_string();
    unsafe {
        let bar = FindWindowW(w!("Shell_TrayWnd"), None).unwrap_or(hwnd);
        let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(bar).max(96)) as u32;
        let icon = (icons::of(&text("phase"), &text("status")), ui::dark_taskbar(), size);
        let tip = tip(state);
        TRAY.with(|t| {
            let mut nid = data(hwnd);
            nid.uFlags = NIF_MESSAGE | NIF_SHOWTIP;
            let new_icon = t.icon.get() != Some(icon);
            if new_icon {
                if let Some(h) = icons::load(icon.0, icon.1, icon.2) {
                    let old = t.handle.replace(h);
                    if !old.is_invalid() {
                        let _ = DestroyIcon(old); // (Windows has a copy of its own)
                    }
                }
                t.icon.set(Some(icon));
            }
            let new_tip = *t.tip.borrow() != tip;
            if new_tip {
                *t.tip.borrow_mut() = tip;
            }
            if t.added.get() && !new_icon && !new_tip {
                return;
            }
            nid.uFlags |= NIF_ICON | NIF_TIP;
            nid.hIcon = t.handle.get();
            cut(&t.tip.borrow(), &mut nid.szTip);
            if t.added.get() {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            } else if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() || Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
                // (Windows says "TaskbarCreated" also when only the scaling changes. The icon is still there then, and
                // adding it fails: without the second try it would never change again.)
                // (Not added when the taskbar is not there yet, right after the sign-in to Windows: the next tick tries again.)
                t.added.set(true);
                nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
            }
        });
    }
}

fn icon_rect(hwnd: HWND) -> Option<RECT> {
    let id = NOTIFYICONIDENTIFIER { cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
    unsafe { Shell_NotifyIconGetRect(&id).ok() }
}

/// Every half second with a window open, every two seconds without.
fn tick(hwnd: HWND) {
    let state = ui::state();
    show_icon(hwnd, &state);
    offer_sign_in(hwnd, &state);
    let every = if web::tick(&state.to_string()) { OFTEN } else { SELDOM };
    if TRAY.with(|t| t.timer.replace(every)) != every {
        unsafe { SetTimer(Some(hwnd), 1, every, None) };
    }
}

/// Without windows nothing would show that the app waits for a sign-in: a message at the tray icon says so.
fn say_sign_in(hwnd: HWND) {
    say(hwnd, "Sign in to Cloud Sync", "Click the cloud icon to sign in.", false);
}

/// Shows a message at the tray icon, from any thread. Empty: the one that is shown goes. A click on it opens the box
/// that waits for an answer (`ui::question`).
pub fn notice(title: &str, text: &str) {
    show_notice(title, text, false);
}

/// The same for something that nobody has to do anything about.
pub fn news(title: &str, text: &str) {
    show_notice(title, text, true);
}

fn show_notice(title: &str, text: &str, only_news: bool) {
    let mut now = NOTICE.lock().unwrap_or_else(PoisonError::into_inner);
    *now = (title.into(), text.into());
    ONLY_NEWS.store(only_news, Ordering::SeqCst);
    drop(now);
    send(WM_NOTICE, 0);
}
#[cfg(test)]
pub fn noticed() -> (String, String) {
    NOTICE.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn say(hwnd: HWND, title: &str, text: &str, only_news: bool) {
    let mut nid = data(hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = if only_news { NIIF_INFO | NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME } else { NIIF_INFO };
    cut(title, &mut nid.szInfoTitle);
    cut(text, &mut nid.szInfo);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn offer_sign_in(hwnd: HWND, state: &Value) {
    let phase = state["phase"].as_str().unwrap_or_default();
    TRAY.with(|t| {
        let Some(until) = t.offer_until.get() else { return };
        let ask = matches!(phase, "signedOut" | "signingIn");
        if ask || phase == "running" || Instant::now() > until {
            t.offer_until.set(None);
        }
        // Nobody asked for the app when Windows started it: then a message says so, and no window opens. Before, the
        // welcome window came up at every sign-in to Windows for a user who stays signed out.
        if ask {
            t.only_offered.set(true);
            if t.by_windows.get() || !web::open(Kind::SignIn, None, None) {
                say_sign_in(hwnd);
            }
        }
    });
}

fn left_click(hwnd: HWND) {
    TRAY.with(|t| t.only_offered.set(false));
    let phase = ui::state()["phase"].as_str().unwrap_or_default().to_string();
    let shown = match phase.as_str() {
        "signedOut" | "signingIn" => web::open(Kind::SignIn, None, None),
        _ if web::just_hidden(Kind::Panel) => return, // this click has just closed it
        _ => web::open(Kind::Panel, None, icon_rect(hwnd)),
    };
    if shown {
        tick(hwnd);
    } else {
        menu(hwnd, true);
    }
}

// ---- The menu

#[derive(Clone, Copy, PartialEq, Debug)]
enum Do {
    Command(&'static str),
    Settings,
    /// The window for it.
    SignIn,
    Removals,
    SignOut,
}

/// One line of the menu. No action: only text. `None` in the list: a line between groups.
type Item = Option<(String, Option<Do>)>;

/// `full`: for a PC without WebView2.
fn items(state: &Value, full: bool) -> Vec<Item> {
    let phase = state["phase"].as_str().unwrap_or_default();
    let running = phase == "running";
    let paused = state["pause"]["on"] == true;
    let again = ui::signing_in_again(state);
    let line = |s: &str, d| Some((s.to_string(), Some(d)));
    let pause = if paused { line("Resume Syncing", Do::Command("resume")) } else { line("Pause Syncing", Do::Command("pause")) };
    let quit = line("Quit Cloud Sync", Do::Command("quit"));
    let mut all: Vec<Item> = Vec::new();
    if !full {
        if running {
            all.extend([line("Open Cloud Sync Folder", Do::Command("openFolder")), pause]);
        } else if ["signedOut", "signingIn"].contains(&phase) {
            all.push(line("Sign In…", Do::SignIn));
        }
        all.extend([line("Settings…", Do::Settings), None, quit]);
        return all;
    }
    for k in ["title", "subtitle"] {
        if let Some(s) = state[k].as_str().filter(|s| !s.is_empty()) {
            all.push(Some((short(&ui::clean(s), 60), None)));
        }
    }
    all.push(None);
    match phase {
        "signingIn" => all.extend([line("Open the Sign-In Page Again", Do::Command("signIn")), line("Cancel Sign-In", Do::Command("cancelSignIn"))]),
        "signedOut" => all.push(line("Sign In…", Do::Command("signIn"))),
        "error" => all.push(line("Try Again", Do::Command("signIn"))),
        "running" => {
            if again {
                all.extend([line("Open the Sign-In Page Again", Do::Command("signInAgain")), line("Cancel Sign-In", Do::Command("cancelSignIn"))]);
            }
            for p in state["problems"].as_array().into_iter().flatten() {
                match p["action"].as_str() {
                    Some("signInAgain") if again => {}
                    Some("signInAgain") => all.push(line("Sign In Again…", Do::Command("signInAgain"))),
                    Some("reviewRemovals") => all.push(line("Review Items Deleted on the Server…", Do::Removals)),
                    _ => {}
                }
            }
            all.extend([
                line("Open Cloud Sync Folder", Do::Command("openFolder")),
                line("Open in Browser", Do::Command("openWeb")),
                // (During a pause it is refused: gray, with "Resume Syncing" below it.)
                Some(("Sync Now".into(), (!paused).then_some(Do::Command("syncNow")))),
                pause,
            ]);
        }
        _ => {}
    }
    all.extend([
        None,
        line("Blocked Files…", Do::Command("openBlocklistFile")),
        line("Show Log", Do::Command("openLog")),
        line("Check for Updates…", Do::Command("checkUpdate")),
    ]);
    if running {
        all.push(line("Sign Out…", Do::SignOut));
    }
    all.push(quit);
    all
}

fn menu(hwnd: HWND, full: bool) {
    let all = items(&ui::state(), full || !web::available());
    let mut pt = POINT::default();
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, item) in all.iter().enumerate() {
            let _ = match item {
                None => AppendMenuW(menu, MF_SEPARATOR, 0, None),
                Some((text, what)) => {
                    // (In a menu "&" underlines the next letter; a file name means it as it is.)
                    let t = wide(&text.replace('&', "&&"));
                    AppendMenuW(menu, if what.is_some() { MF_STRING } else { MF_STRING | MF_GRAYED }, i + 1, PCWSTR(t.as_ptr()))
                }
            };
        }
        match TRAY.with(|t| t.clicked_at.take()) {
            Some(p) => pt = p,
            None => drop(GetCursorPos(&mut pt)),
        }
        let _ = SetForegroundWindow(hwnd);
        let _open = Open::new();
        let chosen = ui::track(menu, pt.x, pt.y, hwnd);
        let _ = DestroyMenu(menu);
        chosen
    };
    if let Some(Some((_, Some(what)))) = chosen.checked_sub(1).and_then(|i| all.get(i)) {
        act(hwnd, *what);
    }
}

fn act(hwnd: HWND, what: Do) {
    let result = match what {
        Do::Settings => {
            if !web::open(Kind::Settings, None, icon_rect(hwnd)) {
                show_full_menu();
            }
            Ok(None)
        }
        Do::SignIn => {
            left_click(hwnd);
            Ok(None)
        }
        Do::Command("quit") => return quit(hwnd, Why::User),
        // (The answer of the command shows in the settings window, which this menu stands in for.)
        Do::Command("checkUpdate") if ON_CHECK.get().is_some() => {
            ON_CHECK.get().unwrap()();
            Ok(None)
        }
        Do::Command("pause") => ui::command(json!({ "cmd": "pause", "minutes": null })),
        Do::Command(name) => ui::command(json!({ "cmd": name })),
        Do::SignOut => ui::command(json!({ "cmd": "signOut", "confirmed": false })).and_then(|text| {
            if ask(hwnd, &text.unwrap_or_else(|| "Sign out of Cloud Sync on this PC?".into())) {
                return ui::command(json!({ "cmd": "signOut", "confirmed": true }));
            }
            Ok(None)
        }),
        Do::Removals => match ui::command(json!({ "cmd": "heldRemovals" })) {
            // (The first check after a start has not ended yet: nothing is wrong.)
            Err(not_yet) => Ok(Some(not_yet)),
            Ok(held) => {
                let held: Value = serde_json::from_str(&held.unwrap_or_default()).unwrap_or_default();
                if held["token"].is_null() || !ask(hwnd, &removals_text(&held)) {
                    Ok(None)
                } else {
                    ui::command(json!({ "cmd": "approveRemovals", "token": held["token"] })) // these, whatever was added meanwhile
                }
            }
        },
    };
    let (text, sign) = match result {
        Err(e) => (e, MB_ICONWARNING),
        Ok(Some(note)) => (note, MB_ICONINFORMATION), // "it goes on when you resume"
        Ok(None) => return tick(hwnd),
    };
    message(hwnd, &text, MB_OK | sign);
    tick(hwnd);
}

/// The question of the full menu. (The settings window has a list of its own.)
fn removals_text(held: &Value) -> String {
    let n = held["count"].as_u64().unwrap_or(0);
    let names: Vec<String> = held["names"].as_array().into_iter().flatten().filter_map(Value::as_str).take(10).map(|n| short(&ui::clean(n), 100)).collect();
    let more = n.saturating_sub(names.len() as u64);
    let mut list = names.join("\n");
    if more > 0 {
        list += &format!("\nand {more} more");
    }
    format!(
        "The server no longer has {n} item(s) that are in your Cloud Sync folder:\n\n{list}\n\nIf they were deleted on purpose, choose OK to remove them from this PC too. If not, choose Cancel to keep them, and check the server first.\n\nFiles with changes that were never uploaded are kept either way."
    )
}

/// In front, and it stays there: the window that owns it can't be seen, so a box behind others would be lost.
fn message(hwnd: HWND, text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let t = wide(text);
    let _open = Open::new();
    unsafe { MessageBoxW(Some(hwnd), PCWSTR(t.as_ptr()), w!("Cloud Sync"), style | MB_SETFOREGROUND | MB_TOPMOST) }
}

/// "Cancel" is the default button.
fn ask(hwnd: HWND, text: &str) -> bool {
    message(hwnd, text, MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2) == IDOK
}

fn quit(hwnd: HWND, why: Why) {
    ENDING.store(true, Ordering::SeqCst);
    config::log(why.text());
    web::shutdown();
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data(hwnd));
        TRAY_HWND.store(0, Ordering::SeqCst);
        // A second start finds nobody to ask by this title, and waits for the end of this one. The window itself stays: while
        // the engine writes down what waits, Windows must have somebody to tell that it shuts down.
        let _ = SetWindowTextW(hwnd, w!("Cloud Sync is quitting"));
        PostQuitMessage(0); // `run` returns, and the engine is stopped there
    }
}

// ---- The window behind the icon

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let event = (lparam.0 & 0xffff) as u32;
            if [WM_CONTEXTMENU, NIN_SELECT, NIN_KEYSELECT].contains(&event) {
                let (x, y) = (wparam.0 as u16 as i16, (wparam.0 >> 16) as u16 as i16);
                TRAY.with(|t| t.clicked_at.set(Some(POINT { x: x.into(), y: y.into() })));
            }
            match event {
                WM_CONTEXTMENU => {
                    web::hide(Kind::Panel);
                    menu(hwnd, false);
                }
                // A double click opens the folder, as it always did; its first click has opened the panel.
                WM_LBUTTONDBLCLK => {
                    TRAY.with(|t| t.double_click.set(Some(Instant::now())));
                    // (Signed out there is no folder: the window that the first click opened stays.)
                    if ui::state()["phase"] == "running" {
                        web::hide(Kind::Panel);
                        act(hwnd, Do::Command("openFolder"));
                    }
                }
                NIN_SELECT | NIN_KEYSELECT => {
                    let second = TRAY.with(|t| t.double_click.take()).is_some_and(|d| d.elapsed() < Duration::from_millis(700));
                    if !second {
                        left_click(hwnd);
                    }
                }
                NIN_MESSAGE_CLICK => ui::question::to_front(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_OPEN => {
            let phase = ui::state()["phase"].as_str().unwrap_or_default().to_string();
            if phase == "running" {
                act(hwnd, Do::Command("openFolder"));
            } else {
                TRAY.with(|t| t.only_offered.set(false));
                if !web::open(Kind::SignIn, None, None) {
                    menu(hwnd, true);
                }
            }
            LRESULT(0)
        }
        WM_FULL_MENU => {
            if TRAY.with(|t| t.only_offered.take()) {
                say_sign_in(hwnd);
            } else {
                menu(hwnd, true);
            }
            LRESULT(0)
        }
        WM_NOTICE => {
            let (title, text) = NOTICE.lock().unwrap_or_else(PoisonError::into_inner).clone();
            say(hwnd, &title, &text, ONLY_NEWS.load(Ordering::SeqCst));
            LRESULT(0)
        }
        WM_IN_USE => {
            let (typing, window) = web::in_use();
            let question = BOXES.load(Ordering::SeqCst) > 0;
            LRESULT(8 | isize::from(question) | isize::from(typing) << 1 | isize::from(window) << 2)
        }
        WM_QUIT_NOW => {
            quit(hwnd, if wparam.0 == 1 { Why::Update } else { Why::User });
            LRESULT(0)
        }
        // Without this the icon would go and the app stay, with nothing to reach it by.
        WM_CLOSE => {
            quit(hwnd, Why::Windows);
            LRESULT(0)
        }
        // (No update begins from here on, unless somebody keeps Windows from shutting down.)
        WM_QUERYENDSESSION => {
            ENDING.store(true, Ordering::SeqCst);
            LRESULT(1)
        }
        WM_ENDSESSION => {
            ENDING.store(wparam.0 != 0, Ordering::SeqCst);
            if wparam.0 != 0 {
                // (Windows may end the process as soon as this returns: the engine writes down what waits first.)
                if let Some(f) = ON_QUIT.get() {
                    f();
                }
                quit(hwnd, Why::Windows);
            }
            LRESULT(0)
        }
        WM_TIMER | WM_TICK => {
            tick(hwnd);
            LRESULT(0)
        }
        // Light or dark taskbar.
        WM_SETTINGCHANGE => {
            show_icon(hwnd, &ui::state());
            LRESULT(0)
        }
        _ => unsafe {
            // Explorer restarted: put the icon back.
            if msg == RegisterWindowMessageW(w!("TaskbarCreated")) {
                TRAY.with(|t| t.added.set(false));
                tick(hwnd);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
    }
}

/// Stops the engine if the app has to end before `run` returns. Set before the engine starts.
pub fn on_quit(f: fn()) {
    let _ = ON_QUIT.set(f);
}

/// Checks for an update and says the result in a message, for the menu.
pub fn on_check(f: fn()) {
    let _ = ON_CHECK.set(f);
}

/// Runs the tray until "Quit". Then the caller stops the engine. `by_windows`: the user did not start the app.
pub fn run(class: PCWSTR, by_windows: bool) -> anyhow::Result<()> {
    TRAY.with(|t| t.by_windows.set(by_windows));
    create(class)?;
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// The icon and the window behind it.
pub fn create(class: PCWSTR) -> anyhow::Result<HWND> {
    match web::available() {
        true => {}
        false => config::log("no WebView2 runtime on this PC: the tray icon shows the full menu instead of windows"),
    }
    ui::dark_menus();
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, TITLE, WINDOW_STYLE(0), 0, 0, 0, 0, None, None, Some(inst.into()), None)?;
        TRAY_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        tick(hwnd);
        Ok(hwnd)
    }
}

/// For the preview's check: Windows knows the icon.
#[cfg(feature = "preview")]
#[allow(dead_code)]
pub fn has_icon() -> bool {
    TRAY.with(|t| t.added.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(phase: &str) -> Value {
        json!({ "phase": phase, "status": "upToDate", "title": "Up to date", "subtitle": "Checked 2:14 PM", "pause": { "on": false }, "problems": [] })
    }
    fn actions(state: &Value, full: bool) -> Vec<Do> {
        items(state, full).into_iter().flatten().filter_map(|(_, d)| d).collect()
    }

    #[test]
    fn quit_is_always_the_last_item() {
        for phase in ["signedOut", "signingIn", "starting", "running", "signingOut", "error", "new"] {
            for full in [false, true] {
                assert_eq!(actions(&state(phase), full).last(), Some(&Do::Command("quit")), "{phase}");
            }
        }
    }

    #[test]
    fn the_full_menu_can_do_what_the_old_one_could() {
        let mut s = state("running");
        s["problems"] = json!([{ "action": "signInAgain" }, { "action": "reviewRemovals" }, { "action": "showBoth" }]);
        let a = actions(&s, true);
        for d in ["signInAgain", "openFolder", "openWeb", "syncNow", "openBlocklistFile", "openLog", "checkUpdate", "pause"] {
            assert!(a.contains(&Do::Command(d)), "{d}");
        }
        assert!(a.contains(&Do::Removals) && a.contains(&Do::SignOut));
        s["pause"]["on"] = json!(true);
        let a = actions(&s, true);
        assert!(a.contains(&Do::Command("resume")) && !a.contains(&Do::Command("syncNow")), "refused while paused");
        let a = actions(&state("signedOut"), true);
        assert!(a.contains(&Do::Command("signIn")) && !a.contains(&Do::SignOut) && !a.contains(&Do::Command("syncNow")));
    }

    #[test]
    fn signing_in_again_can_be_cancelled_and_its_page_opened_again() {
        let mut s = state("running");
        s["problems"] = json!([{ "action": "signInAgain" }]);
        assert!(!actions(&s, true).contains(&Do::Command("cancelSignIn")));
        s["signingInAgain"] = json!(true);
        let a = actions(&s, true);
        assert_eq!(a.iter().filter(|d| **d == Do::Command("signInAgain")).count(), 1);
        assert!(a.contains(&Do::Command("cancelSignIn")) && a.contains(&Do::Command("openFolder")));
    }

    #[test]
    fn the_short_menu_offers_the_sign_in() {
        for phase in ["signedOut", "signingIn"] {
            assert_eq!(actions(&state(phase), false)[0], Do::SignIn, "{phase}");
        }
        for phase in ["starting", "running", "signingOut", "error"] {
            assert!(!actions(&state(phase), false).contains(&Do::SignIn), "{phase}");
        }
    }

    /// Names of files are in the hover text, the menu and the question about removals.
    #[test]
    fn a_name_can_not_break_the_menu_or_pretend_to_be_another() {
        let mut s = state("running");
        s["title"] = json!(format!("invoice\u{202e}fdp.exe\tCtrl+Q\n{}", "x".repeat(300)));
        let first = items(&s, true)[0].clone().unwrap().0;
        assert!(first.chars().count() <= 60 && first.ends_with('\u{2026}') && !first.contains(['\u{202e}', '\t', '\n']), "{first}");
        let t = tip(&s);
        assert!(!t.contains('\u{202e}') && t.ends_with("\nChecked 2:14 PM"), "{t}");
        let t = removals_text(&json!({ "count": 1, "names": ["a\nb\u{202e}gpj.exe"], "token": "t" }));
        assert!(!t.contains("a\nb") && !t.contains('\u{202e}'), "{t}");
    }

    /// The installer finds the window by its class, and asks with this message.
    #[test]
    fn the_installer_asks_the_app_to_quit() {
        let nsh = include_str!("../installer/app.nsh");
        assert!(nsh.contains(&format!("i {WM_QUIT_NOW:#x}, p 1, p 0)")));
        assert!(nsh.contains(&format!("!define APP_WINDOW \"{}\"", unsafe { CLASS.to_string() }.unwrap())));
        assert!(include_str!("main.rs").contains("only_one(w!(\"Local\\\\CloudSyncSingleInstance\")") && nsh.contains("\"Local\\CloudSyncSingleInstance\""));
    }

    #[test]
    fn the_log_has_the_real_reason() {
        assert!(Why::Update.text().contains("update") && !Why::User.text().contains("update"));
    }

    /// Every command of the menu is one of the contract.
    #[test]
    fn the_menu_only_has_known_commands() {
        for phase in ["signedOut", "signingIn", "running", "error"] {
            for d in actions(&state(phase), true) {
                if let Do::Command(name) = d {
                    let cmd = if name == "pause" { json!({ "cmd": name, "minutes": null }) } else { json!({ "cmd": name }) };
                    assert!(ui::message::parse(&json!({ "id": 1, "cmd": cmd }).to_string()).is_ok(), "{name}");
                }
            }
        }
    }

    #[test]
    fn a_long_hover_text_is_cut_between_characters() {
        let mut field = [7u16; 128];
        cut(&"☁".repeat(300), &mut field);
        assert_eq!((field[126], field[127]), (0x2601, 0));
        cut(&"😀".repeat(300), &mut field);
        assert!(String::from_utf16(&field[..126]).is_ok() && field[126] == 0 && field[127] == 0);
        cut("a", &mut field);
        assert_eq!(field[1], 0);
    }

    #[test]
    fn the_question_about_removals_has_count_names_and_what_happens() {
        let names: Vec<String> = (0..200).map(|i| format!("file {i}")).collect();
        let t = removals_text(&json!({ "count": 1284, "names": names, "token": "t" }));
        assert!(t.contains("1284") && t.contains("file 9\nand 1274 more") && !t.contains("file 10") && t.contains("from this PC"));
        assert!(!t.contains("online?"));
    }
}
