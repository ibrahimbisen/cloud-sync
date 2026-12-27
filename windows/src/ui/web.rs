//! The windows, drawn by WebView2 (the Edge engine that is part of Windows 11). Everything here runs on the tray's
//! thread. Nothing runs while no window was opened; a closed window's page sleeps, and some minutes after the last one
//! closed all of WebView2 is let go.
//!
//! Windows and WebView2 call back into this file from inside of most calls. So `UI` is only borrowed for the moment
//! it takes to look something up, never while something else is called.

use std::{
    cell::{Cell, OnceCell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use serde_json::json;
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    core::{w, Interface, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_USE_IMMERSIVE_DARK_MODE,
                DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
            },
            Gdi::{
                CreateSolidBrush, DeleteObject, FillRect, GetMonitorInfoW, GetSysColor, InvalidateRect, MonitorFromPoint, MonitorFromWindow, COLOR_WINDOW, HDC,
                MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL,
            },
        },
        System::{
            Com::{CoInitializeEx, COINIT_APARTMENTTHREADED},
            LibraryLoader::GetModuleHandleW,
            SystemInformation::GetTickCount,
        },
        UI::{
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO, VK_ESCAPE, VK_F4},
            Shell::SHCreateMemStream,
            WindowsAndMessaging::*,
        },
    },
};

use super::{
    assets, message,
    message::FromPage,
    placement::{self, Rect},
    wide, Kind,
};
use crate::{config, tray};

/// Sizes of the settings and the sign-in window without their frame, at 100 percent.
const SETTINGS: (f64, f64) = (880.0, 608.0);
const SIGN_IN: (f64, f64) = (440.0, 496.0);
/// After this long with nothing open, WebView2's processes end.
const RELEASE_AFTER: Duration = Duration::from_secs(180);
/// A page that has not drawn itself by then never will (a slow PC after its start needs some seconds).
const TOO_LONG: Duration = Duration::from_secs(20);
/// So many ends of WebView2 in so short a time are too many: then the menu is used.
const MOST_CRASHES: usize = 3;
const CRASHES_IN: Duration = Duration::from_secs(300);
/// A closed window's page sleeps after this long: not at once, so that quick clicks don't meet it half asleep.
const SLEEP_AFTER: Duration = Duration::from_secs(4);
/// Nobody has touched keyboard and mouse for so long: a window in front is not looked at any more.
const AWAY_MS: u32 = 5 * 60 * 1000;
/// The page did not say that it has drawn itself: it is told once more.
const TELL_AGAIN: Duration = Duration::from_millis(1500);

struct Show {
    page: Option<String>,
    since: Instant,
}

struct View {
    kind: Kind,
    hwnd: HWND,
    controller: OnceCell<ICoreWebView2Controller>,
    web: OnceCell<ICoreWebView2>,
    /// The page was asked for: once is enough, however often the icon is clicked meanwhile.
    starting: Cell<bool>,
    ready: Cell<bool>,
    visible: Cell<bool>,
    /// Set from the click until the page has drawn itself.
    want: RefCell<Option<Show>>,
    hidden_at: Cell<Option<Instant>>,
    asleep: Cell<bool>,
    /// Where the tray icon was, for the panel.
    icon: Cell<Option<RECT>>,
    /// The state that the page has.
    sent: RefCell<String>,
    placed: Cell<bool>,
    /// Windows left the focus with this window when the panel was shown.
    not_mine: Cell<Option<isize>>,
    /// What the page says: something is typed in it, or it asks something.
    holds: Cell<bool>,
}

#[derive(Default)]
struct Ui {
    env: Option<ICoreWebView2Environment>,
    env_asked: bool,
    views: Vec<Rc<View>>,
    closed_at: Option<Instant>,
    /// Something in WebView2 ended by itself: let all go at the next tick.
    broken: bool,
    /// WebView2 did not start: the full menu is used until then.
    given_up: Option<Instant>,
    /// How often that happened, one after the other.
    failures: u32,
    crashes: Vec<Instant>,
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::default();
}

/// The preview program (and the test of the page) shows both looks, any scaling, and stays out of the user's way.
#[cfg(any(test, feature = "preview"))]
#[derive(Clone, Default)]
pub struct Options {
    pub dark: Option<bool>,
    pub scale: Option<f64>,
    pub text: Option<f64>,
    pub off_screen: bool,
    pub release_after: Option<Duration>,
    pub missing: bool,
    /// As if WebView2 could not start.
    pub no_start: bool,
}
#[cfg(any(test, feature = "preview"))]
thread_local! {
    pub static OPTIONS: RefCell<Options> = RefCell::default();
}
macro_rules! option {
    ($name:ident, $default:expr) => {{
        #[cfg(any(test, feature = "preview"))]
        let v = OPTIONS.with(|o| o.borrow().$name.clone());
        #[cfg(not(any(test, feature = "preview")))]
        let v = $default;
        v
    }};
}
fn off_screen() -> bool {
    option!(off_screen, false)
}
fn dark() -> bool {
    option!(dark, None).unwrap_or_else(super::dark_windows)
}
fn text_scale() -> f64 {
    option!(text, None).unwrap_or_else(super::text_scale)
}

fn view(kind: Kind) -> Option<Rc<View>> {
    UI.with(|u| u.borrow().views.iter().find(|v| v.kind == kind).cloned())
}
fn view_of(hwnd: HWND) -> Option<Rc<View>> {
    // (`try_with`: Windows destroys a window that is left when the process ends, and this is gone by then.)
    UI.try_with(|u| u.try_borrow().ok()?.views.iter().find(|v| v.hwnd == hwnd).cloned()).ok()?
}
fn views() -> Vec<Rc<View>> {
    UI.with(|u| u.borrow().views.clone())
}

/// The version of the WebView2 runtime, if this PC has one.
pub fn version() -> Option<String> {
    if option!(missing, false) {
        return None;
    }
    let mut v = PWSTR::null();
    unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut v).ok()? };
    Some(take_pwstr(v)).filter(|v| !v.is_empty())
}

pub fn available() -> bool {
    !UI.with(|u| u.borrow().given_up).is_some_and(|until| Instant::now() < until) && version().is_some()
}

/// Opens a window, or brings it to the front. False: WebView2 can't be used, show the menu.
/// `icon`: where the tray icon is, for the panel.
pub fn open(kind: Kind, page: Option<&str>, icon: Option<RECT>) -> bool {
    if !available() {
        return false;
    }
    let v = match view(kind) {
        Some(v) => v,
        None => match create(kind) {
            Ok(v) => v,
            Err(e) => {
                give_up(&format!("no window: {e}"));
                return false;
            }
        },
    };
    if v.visible.get() {
        unsafe {
            if IsIconic(v.hwnd).as_bool() {
                let _ = ShowWindow(v.hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(v.hwnd);
        }
        if page.is_some() {
            post(&v, &json!({ "type": "show", "page": page }).to_string());
        }
        return true;
    }
    if v.want.borrow().is_some() {
        return true; // on its way
    }
    v.icon.set(icon);
    place(&v, icon);
    look(&v);
    *v.want.borrow_mut() = Some(Show { page: page.map(Into::into), since: Instant::now() });
    if v.ready.get() {
        show_page(&v);
    } else if v.controller.get().is_none() {
        start(&v);
    }
    true
}

pub fn hide(kind: Kind) {
    let Some(v) = view(kind) else { return };
    let wanted = v.want.take().is_some();
    if !v.visible.replace(false) && !wanted {
        return;
    }
    v.hidden_at.set(Some(Instant::now()));
    unsafe {
        let _ = ShowWindow(v.hwnd, SW_HIDE);
        if let Some(c) = v.controller.get() {
            let _ = c.SetIsVisible(false);
        }
    }
    UI.with(|u| {
        let mut u = u.borrow_mut();
        if !u.views.iter().any(|v| v.visible.get()) {
            u.closed_at = Some(Instant::now());
        }
    });
}

/// For the updater: something is typed or asked in a window that is open; the user has a window in front (or has just asked
/// for one). Not when nobody has touched the PC for a while: a window that was left open holds no update back for ever.
pub fn in_use() -> (bool, bool) {
    let (mut typing, mut window) = (false, false);
    for v in views() {
        let coming = v.want.borrow().is_some();
        typing |= v.visible.get() && v.holds.get();
        window |= coming || v.visible.get() && unsafe { GetForegroundWindow() } == v.hwnd;
    }
    (typing, window && !nobody_there())
}

fn nobody_there() -> bool {
    let mut last = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, ..Default::default() };
    unsafe { GetLastInputInfo(&mut last).as_bool() && GetTickCount().wrapping_sub(last.dwTime) > AWAY_MS }
}

/// The click on the tray icon that closes the panel first takes its focus away: it must not open it again.
pub fn just_hidden(kind: Kind) -> bool {
    view(kind).and_then(|v| v.hidden_at.get()).is_some_and(|t| t.elapsed() < Duration::from_millis(400))
}

/// Called by the tray's timer with the newest state. True while a window is open or on its way.
pub fn tick(state: &str) -> bool {
    let (broken, closed_at) = UI.with(|u| {
        let mut u = u.borrow_mut();
        (std::mem::take(&mut u.broken), u.closed_at)
    });
    if broken {
        return start_anew();
    }
    let mut open = false;
    for v in views() {
        if v.want.borrow().as_ref().is_some_and(|w| w.since.elapsed() > TOO_LONG) {
            give_up("the page did not start");
            return false;
        }
        // The panel closes when it loses the focus. If it never got it, it closes when the user goes to another window.
        if let (Kind::Panel, true, Some(before)) = (v.kind, v.visible.get() && !off_screen(), v.not_mine.get()) {
            let front = unsafe { GetForegroundWindow() };
            if front == v.hwnd {
                v.not_mine.set(None);
            } else if front.0 as isize != before {
                hide(Kind::Panel);
            }
        }
        if v.visible.get() {
            send_state(&v, state);
        } else if v.want.borrow().as_ref().is_some_and(|w| w.since.elapsed() > TELL_AGAIN) && v.ready.get() {
            v.sent.borrow_mut().clear();
            show_page(&v);
        } else if v.want.borrow().is_none() && !v.asleep.get() && v.hidden_at.get().is_some_and(|t| t.elapsed() > SLEEP_AFTER) {
            sleep(&v);
        }
        open |= v.visible.get() || v.want.borrow().is_some();
    }
    let after = option!(release_after, None).unwrap_or(RELEASE_AFTER);
    if !open && closed_at.is_some_and(|t| t.elapsed() > after) {
        shutdown();
    }
    open
}

/// Something in WebView2 ended by itself. The windows that were open, or on their way, come back where they were.
fn start_anew() -> bool {
    let (gave_up, often) = UI.with(|u| {
        let mut u = u.borrow_mut();
        u.crashes.retain(|t| t.elapsed() < CRASHES_IN);
        if u.given_up.is_none_or(|until| Instant::now() >= until) {
            u.crashes.push(Instant::now());
        }
        (u.given_up.is_some_and(|until| Instant::now() < until), u.crashes.len() >= MOST_CRASHES)
    });
    let mut open_now = Vec::new();
    for v in views() {
        let page = v.want.borrow().as_ref().and_then(|w| w.page.clone());
        if v.visible.get() || v.want.borrow().is_some() {
            let mut r = RECT::default();
            let normal = unsafe { GetWindowRect(v.hwnd, &mut r).is_ok() && !IsIconic(v.hwnd).as_bool() && !IsZoomed(v.hwnd).as_bool() };
            open_now.push((v.kind, page, v.icon.get(), normal.then_some(r)));
        }
    }
    if often && !gave_up {
        give_up("WebView2 ended again and again");
        UI.with(|u| u.borrow_mut().broken = false);
    }
    shutdown();
    if gave_up || often {
        return false;
    }
    let mut any = false;
    for (kind, page, icon, at) in open_now {
        any |= open(kind, page.as_deref(), icon);
        if let (Some(v), Some(r)) = (view(kind), at) {
            unsafe {
                let _ = SetWindowPos(v.hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }
    any
}

/// Ends the pages and WebView2's processes.
pub fn shutdown() {
    let (all, env) = UI.with(|u| {
        let mut u = u.borrow_mut();
        u.closed_at = None;
        u.env_asked = false;
        (std::mem::take(&mut u.views), u.env.take())
    });
    for v in &all {
        v.visible.set(false);
        unsafe {
            if let Some(c) = v.controller.get() {
                let _ = c.Close();
            }
            let _ = DestroyWindow(v.hwnd);
        }
    }
    drop(env);
}

/// How long the menu takes the place of the windows, after so many failures before this one.
///
/// Before, one failure was enough until the app was started again. A PC that went to sleep while a window opened, or was
/// very busy for 20 seconds, had only the menu for days.
fn retry_after(failures: u32) -> Duration {
    Duration::from_secs(60 * [1, 10, 60][failures.min(2) as usize])
}

/// The windows don't work on this PC: log why, and show the menu for the click that is waiting.
fn give_up(why: &str) {
    let wait = UI.with(|u| retry_after(u.borrow().failures));
    config::log(format!("window: {why}; using the menu instead for {} min", wait.as_secs() / 60));
    let waiting = views().iter().any(|v| v.want.borrow().is_some());
    UI.with(|u| {
        let mut u = u.borrow_mut();
        u.given_up = Some(Instant::now() + wait);
        u.failures += 1;
        u.broken = true; // (not `shutdown` here: this may run inside a call from WebView2)
    });
    for v in views() {
        v.want.take();
    }
    if waiting {
        tray::show_full_menu();
    }
}

// ---- The window

fn colors() -> (COLORREF, COLORREF) {
    if super::high_contrast() {
        let c = COLORREF(unsafe { GetSysColor(COLOR_WINDOW) });
        return (c, COLORREF(DWMWA_COLOR_DEFAULT));
    }
    // --bg and --line of ui/app.css.
    if dark() { (COLORREF(0x202020), COLORREF(0x3b3b3b)) } else { (COLORREF(0xf3f3f3), COLORREF(0xe0e0e0)) }
}

fn create(kind: Kind) -> windows::core::Result<Rc<View>> {
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let class = if cfg!(any(test, feature = "preview")) { w!("CloudSyncPreviewWindow") } else { w!("CloudSyncWindow") };
        let icon = LoadIconW(Some(inst.into()), PCWSTR(1 as _)).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: icon,
            ..Default::default()
        };
        RegisterClassW(&wc); // (fails when it is there already)
        let (ex, style, title) = match kind {
            Kind::Panel => (WS_EX_TOOLWINDOW | WS_EX_TOPMOST, WS_POPUP | WS_CLIPCHILDREN, w!("Cloud Sync")),
            Kind::Settings => (WINDOW_EX_STYLE(0), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, w!("Cloud Sync")),
            Kind::SignIn => (WINDOW_EX_STYLE(0), (WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX) | WS_CLIPCHILDREN, w!("Sign in to Cloud Sync")),
        };
        let hwnd = CreateWindowExW(ex, class, title, style, 0, 0, 100, 100, None, None, Some(inst.into()), None)?;
        let v = Rc::new(View {
            kind,
            hwnd,
            controller: OnceCell::new(),
            web: OnceCell::new(),
            starting: Cell::new(false),
            ready: Cell::new(false),
            visible: Cell::new(false),
            want: RefCell::new(None),
            hidden_at: Cell::new(None),
            asleep: Cell::new(false),
            icon: Cell::new(None),
            sent: RefCell::default(),
            placed: Cell::new(false),
            not_mine: Cell::new(None),
            holds: Cell::new(false),
        });
        UI.with(|u| u.borrow_mut().views.push(v.clone()));
        Ok(v)
    }
}

fn attribute<T>(hwnd: HWND, what: DWMWINDOWATTRIBUTE, value: T) {
    unsafe {
        // (Windows 10 does not know all of them: then the window has square corners and a plain title bar.)
        let _ = DwmSetWindowAttribute(hwnd, what, &value as *const T as *const _, std::mem::size_of::<T>() as u32);
    }
}

/// Title bar, border and background in the colours of the page.
fn look(v: &View) {
    let (bg, line) = colors();
    attribute(v.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, i32::from(dark()));
    if v.kind == Kind::Panel {
        attribute(v.hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND);
        attribute(v.hwnd, DWMWA_BORDER_COLOR, line);
    } else {
        attribute(v.hwnd, DWMWA_CAPTION_COLOR, if super::high_contrast() { COLORREF(DWMWA_COLOR_DEFAULT) } else { bg });
    }
    if let Some(c) = v.controller.get().and_then(|c| c.cast::<ICoreWebView2Controller2>().ok()) {
        let c0 = COREWEBVIEW2_COLOR { A: 255, R: bg.0 as u8, G: (bg.0 >> 8) as u8, B: (bg.0 >> 16) as u8 };
        unsafe {
            let _ = c.SetDefaultBackgroundColor(c0);
        }
    }
    unsafe {
        let _ = InvalidateRect(Some(v.hwnd), None, true);
    }
}

fn rect(r: RECT) -> Rect {
    Rect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top }
}

fn place(v: &View, icon: Option<RECT>) {
    unsafe {
        // Where the user left it, if that monitor is still there.
        let there = off_screen() || !MonitorFromWindow(v.hwnd, MONITOR_DEFAULTTONULL).is_invalid();
        if v.kind != Kind::Panel && v.placed.replace(true) && there {
            return;
        }
        let icon = rect(icon.unwrap_or_else(|| {
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            RECT { left: p.x, top: p.y, right: p.x, bottom: p.y }
        }));
        let monitor = MonitorFromPoint(POINT { x: icon.x + icon.w / 2, y: icon.y + icon.h / 2 }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut mi);
        let (mut dpi, mut dpi_y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        let (scale, text) = (option!(scale, None).unwrap_or(f64::from(dpi) / 96.0), text_scale());
        let work = rect(mi.rcWork);
        let mut to = if v.kind == Kind::Panel {
            placement::panel(icon, rect(mi.rcMonitor), work, scale, text)
        } else {
            let (w, h) = if v.kind == Kind::Settings { SETTINGS } else { SIGN_IN };
            let mut r = RECT { left: 0, top: 0, right: (w * scale * text) as i32, bottom: (h * scale * text) as i32 };
            let style = WINDOW_STYLE(GetWindowLongPtrW(v.hwnd, GWL_STYLE) as u32);
            let _ = AdjustWindowRectExForDpi(&mut r, style, false, WINDOW_EX_STYLE(0), dpi);
            placement::centered(work, r.right - r.left, r.bottom - r.top)
        };
        if off_screen() {
            to.x = -30_000;
        }
        // Twice: the first call moves it to the monitor, whose scaling Windows then applies to it.
        for _ in 0..2 {
            let _ = SetWindowPos(v.hwnd, None, to.x, to.y, to.w, to.h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
    fit(v);
}

/// The page fills the window, at the scaling of its monitor and the user's text size.
fn fit(v: &View) {
    let Some(c) = v.controller.get() else { return };
    unsafe {
        let mut r = RECT::default();
        let _ = GetClientRect(v.hwnd, &mut r);
        if let Ok(c3) = c.cast::<ICoreWebView2Controller3>() {
            let scale = option!(scale, None).unwrap_or(f64::from(GetDpiForWindow(v.hwnd).max(48)) / 96.0);
            let _ = c3.SetShouldDetectMonitorScaleChanges(false);
            let _ = c3.SetRasterizationScale(scale * text_scale());
        }
        let _ = c.SetBounds(r);
    }
}

/// The page has drawn itself: now the window is shown, never an empty one.
fn reveal(v: &View) {
    let Some(show) = v.want.take() else { return };
    v.visible.set(true);
    UI.with(|u| {
        let mut u = u.borrow_mut();
        (u.given_up, u.failures) = (None, 0);
    });
    unsafe {
        if off_screen() {
            let _ = ShowWindow(v.hwnd, SW_SHOWNOACTIVATE);
        } else {
            // (Closed from the taskbar while it was minimized: SW_SHOW would leave it there.)
            let _ = ShowWindow(v.hwnd, if IsIconic(v.hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
            let _ = SetForegroundWindow(v.hwnd);
        }
        if let (Some(c), false) = (v.controller.get(), off_screen()) {
            let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
        let front = GetForegroundWindow();
        v.not_mine.set((front != v.hwnd).then_some(front.0 as isize));
    }
    LAST_OPEN.set(Some(show.since.elapsed()));
    tray::windows_changed();
}

thread_local! {
    /// From the click to the shown window, for the log and the preview's measurements.
    static LAST_OPEN: Cell<Option<Duration>> = const { Cell::new(None) };
}

fn sleep(v: &View) {
    v.asleep.set(true);
    unsafe {
        if let Some(c) = v.controller.get() {
            let _ = c.SetIsVisible(false);
        }
        if let Some(w) = v.web.get().and_then(|w| w.cast::<ICoreWebView2_3>().ok()) {
            let _ = w.TrySuspend(&TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(()))));
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(v) = view_of(hwnd) else { return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) } };
    unsafe {
        match msg {
            WM_ACTIVATE => {
                let inactive = (wparam.0 & 0xffff) as u32 == WA_INACTIVE;
                if inactive && v.kind == Kind::Panel && !off_screen() {
                    hide(Kind::Panel);
                } else if !inactive {
                    focus(&v);
                }
                return LRESULT(0);
            }
            WM_SETFOCUS => {
                focus(&v);
                return LRESULT(0);
            }
            WM_KEYDOWN if wparam.0 == usize::from(VK_ESCAPE.0) && v.kind != Kind::Settings => hide(v.kind),
            WM_CLOSE => {
                hide(v.kind); // the page is kept for a while, in case it is opened again
                return LRESULT(0);
            }
            WM_SIZE => {
                if let (Some(c), true) = (v.controller.get(), v.visible.get()) {
                    let _ = c.SetIsVisible(wparam.0 as u32 != SIZE_MINIMIZED);
                }
                if wparam.0 as u32 != SIZE_MINIMIZED {
                    fit(&v);
                }
                return LRESULT(0);
            }
            WM_MOVE => {
                if let Some(c) = v.controller.get() {
                    let _ = c.NotifyParentWindowPositionChanged();
                }
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                if v.visible.get() {
                    let r = rect(*(lparam.0 as *const RECT));
                    let _ = SetWindowPos(hwnd, None, r.x, r.y, r.w, r.h, SWP_NOZORDER | SWP_NOACTIVATE);
                }
                fit(&v);
                return LRESULT(0);
            }
            WM_GETMINMAXINFO if v.kind != Kind::Panel => {
                let s = f64::from(GetDpiForWindow(hwnd).max(48)) / 96.0;
                let info = &mut *(lparam.0 as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT { x: (360.0 * s) as i32, y: (320.0 * s) as i32 };
                return LRESULT(0);
            }
            WM_ERASEBKGND => {
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                let b = CreateSolidBrush(colors().0);
                FillRect(HDC(wparam.0 as *mut _), &r, b);
                let _ = DeleteObject(b.into());
                return LRESULT(1);
            }
            // Light or dark, a contrast theme, the text size.
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
                look(&v);
                fit(&v);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn focus(v: &View) {
    if let (Some(c), true, false) = (v.controller.get(), v.visible.get(), off_screen()) {
        unsafe {
            let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }
}

// ---- The page

/// Starts WebView2 if it does not run, then the page of this window. All of it goes on in the background.
fn start(v: &Rc<View>) {
    let (env, asked) = UI.with(|u| {
        let mut u = u.borrow_mut();
        let asked = std::mem::replace(&mut u.env_asked, true);
        (u.env.clone(), asked)
    });
    if let Some(env) = env {
        return start_page(v, env);
    }
    if asked {
        return; // every window that waits is started when it is there
    }
    if option!(no_start, false) {
        return give_up("told not to start");
    }
    // WebView2 shows a message of its own when it can't write there: found out before it is asked.
    let folder = config::data_dir().join("WebView2");
    let probe = folder.join("probe.tmp");
    if let Err(e) = std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(&probe, b"")) {
        return give_up(&format!("no data folder for WebView2: {e}"));
    }
    let _ = std::fs::remove_file(&probe);
    let r = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let o = CoreWebView2EnvironmentOptions::default();
        // The oldest runtime that has what is used here (the default is the newest one the binding knows).
        o.set_target_compatible_browser_version("109.0.1518.46".into());
        // A crash report could hold names of files: it stays on this PC.
        o.set_is_custom_crash_reporting_enabled(true);
        o.set_enable_tracking_prevention(false); // (there are no sites to protect from)
        #[cfg(any(test, feature = "preview"))]
        if off_screen() {
            o.set_additional_browser_arguments("--disable-features=CalculateNativeWinOcclusion".into());
        }
        let folder = HSTRING::from(folder.as_os_str());
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &folder,
            &ICoreWebView2EnvironmentOptions::from(o),
            &CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(|r, env| {
                match r.map(|()| env) {
                    Ok(Some(env)) => {
                        UI.with(|u| u.borrow_mut().env = Some(env.clone()));
                        for v in views() {
                            if v.want.borrow().is_some() && v.controller.get().is_none() {
                                start_page(&v, env.clone());
                            }
                        }
                    }
                    Ok(None) => give_up("WebView2 did not start"),
                    Err(e) => give_up(&format!("WebView2 did not start: {e}")),
                }
                Ok(())
            })),
        )
    };
    if let Err(e) = r {
        give_up(&format!("WebView2 did not start: {e}"));
    }
}

fn start_page(v: &Rc<View>, env: ICoreWebView2Environment) {
    if v.starting.replace(true) {
        return;
    }
    let (weak, env2) = (Rc::downgrade(v), env.clone());
    let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |r, c| {
        // (Let go meanwhile: then nobody waits for it.)
        let Some(v) = weak.upgrade().filter(|v| view_of(v.hwnd).is_some()) else {
            if let Some(c) = c {
                unsafe { c.Close()? };
            }
            return Ok(());
        };
        let r = r.and_then(|()| match c {
            Some(c) => set_up(&v, &env2, c),
            None => Err(windows::Win32::Foundation::E_POINTER.into()),
        });
        if let Err(e) = r {
            give_up(&format!("the page did not start: {e}"));
        }
        Ok(())
    }));
    if let Err(e) = unsafe { env.CreateCoreWebView2Controller(v.hwnd, &done) } {
        give_up(&format!("the page did not start: {e}"));
    }
}

fn uri(read: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut s = PWSTR::null();
    if read(&mut s).is_err() {
        return String::new();
    }
    take_pwstr(s)
}

fn set_up(v: &Rc<View>, env: &ICoreWebView2Environment, c: ICoreWebView2Controller) -> windows::core::Result<()> {
    let kind = v.kind;
    let page = assets::page(kind);
    let mut token = 0;
    unsafe {
        let web = c.CoreWebView2()?;
        let _ = v.controller.set(c.clone());
        let _ = v.web.set(web.clone());
        look(v);
        fit(v);

        // Only what the page needs. (Older runtimes don't have all of these settings; the rest is refused below.)
        let s = web.Settings()?;
        let debug = cfg!(debug_assertions);
        s.SetAreDevToolsEnabled(debug)?;
        s.SetAreDefaultContextMenusEnabled(debug)?;
        s.SetAreDefaultScriptDialogsEnabled(false)?;
        s.SetAreHostObjectsAllowed(false)?;
        s.SetIsStatusBarEnabled(false)?;
        s.SetIsZoomControlEnabled(false)?;
        s.SetIsBuiltInErrorPageEnabled(false)?;
        if let Ok(s) = s.cast::<ICoreWebView2Settings3>() {
            s.SetAreBrowserAcceleratorKeysEnabled(debug)?;
        }
        if let Ok(s) = s.cast::<ICoreWebView2Settings4>() {
            s.SetIsGeneralAutofillEnabled(false)?;
            s.SetIsPasswordAutosaveEnabled(false)?;
        }
        if let Ok(s) = s.cast::<ICoreWebView2Settings5>() {
            s.SetIsPinchZoomEnabled(false)?;
        }
        if let Ok(s) = s.cast::<ICoreWebView2Settings6>() {
            s.SetIsSwipeNavigationEnabled(false)?;
        }
        if let Ok(s) = s.cast::<ICoreWebView2Settings8>() {
            s.SetIsReputationCheckingRequired(false)?; // (asks Microsoft about addresses; there are none)
        }
        if let Ok(c) = c.cast::<ICoreWebView2Controller4>() {
            c.SetAllowExternalDrop(false)?;
        }
        #[cfg(any(test, feature = "preview"))]
        if let (Some(dark), Ok(w)) = (option!(dark, None), web.cast::<ICoreWebView2_13>()) {
            w.Profile()?.SetPreferredColorScheme(if dark { COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK } else { COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT })?;
        }

        // Every request is answered from the exe or refused; none goes to the network.
        web.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
        let env = env.clone();
        web.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let req = args.Request()?;
                let answer = match assets::find(&uri(|p| req.Method(p)), &uri(|p| req.Uri(p))) {
                    Some((kind, bytes)) => {
                        let h = HSTRING::from(assets::headers(kind));
                        env.CreateWebResourceResponse(SHCreateMemStream(Some(bytes)).as_ref(), 200, w!("OK"), &h)?
                    }
                    None => env.CreateWebResourceResponse(None, 403, w!("Forbidden"), w!(""))?,
                };
                args.SetResponse(&answer)
            })),
            &mut token,
        )?;
        web.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                if uri(|p| args.Uri(p)) != page {
                    config::log("window: refused to open another page");
                    args.SetCancel(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        web.add_FrameNavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(|_, args| args.map_or(Ok(()), |a| a.SetCancel(true)))),
            &mut token,
        )?;
        web.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| args.map_or(Ok(()), |a| a.SetHandled(true)))),
            &mut token,
        )?;
        web.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| args.map_or(Ok(()), |a| a.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)))),
            &mut token,
        )?;
        if let Ok(w) = web.cast::<ICoreWebView2_4>() {
            w.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(|_, args| args.map_or(Ok(()), |a| a.SetCancel(true)))),
                &mut token,
            )?;
        }
        if let Ok(w) = web.cast::<ICoreWebView2_18>() {
            w.add_LaunchingExternalUriScheme(
                &LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| args.map_or(Ok(()), |a| a.SetCancel(true)))),
                &mut token,
            )?;
        }
        web.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(|_, args| {
                let mut what = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                if let Some(a) = args {
                    a.ProcessFailedKind(&mut what)?;
                }
                config::log(format!("window: a WebView2 process ended (kind {})", what.0));
                // Helper processes come back by themselves; without these two, or when the page hangs, it starts anew.
                if [
                    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
                    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
                    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
                ]
                .contains(&what)
                {
                    UI.with(|u| u.borrow_mut().broken = true);
                }
                Ok(())
            })),
            &mut token,
        )?;
        let hwnd = v.hwnd;
        c.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(a) = args else { return Ok(()) };
                let (mut kind, mut key) = (COREWEBVIEW2_KEY_EVENT_KIND::default(), 0);
                a.KeyEventKind(&mut kind)?;
                a.VirtualKey(&mut key)?;
                if kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN && key == u32::from(VK_F4.0) {
                    a.SetHandled(true)?;
                    PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        let weak = Rc::downgrade(v);
        web.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let (Some(v), Some(args)) = (weak.upgrade(), args) else { return Ok(()) };
                if uri(|p| args.Source(p)) != page {
                    return Ok(());
                }
                match message::parse(&uri(|p| args.WebMessageAsJson(p))) {
                    Ok(m) => handle(&v, m),
                    Err(e) => config::log(format!("window: refused a message: {e}")),
                }
                Ok(())
            })),
            &mut token,
        )?;
        c.SetIsVisible(true)?;
        web.Navigate(&HSTRING::from(page))
    }
}

fn post(v: &View, json: &str) {
    if let Some(w) = v.web.get().filter(|_| v.ready.get()) {
        let text = wide(json);
        unsafe {
            if let Err(e) = w.PostWebMessageAsJson(PCWSTR(text.as_ptr())) {
                config::log(format!("window: a message was not sent: {e}"));
            }
        }
    }
}

fn send_state(v: &View, state: &str) {
    if *v.sent.borrow() != state {
        *v.sent.borrow_mut() = state.into();
        post(v, &format!(r#"{{"type":"state","state":{state}}}"#));
    }
}

/// Wakes the page and tells it what to show; it answers "rendered", and then the window appears.
fn show_page(v: &View) {
    let page = v.want.borrow().as_ref().and_then(|w| w.page.clone());
    unsafe {
        if let Some(c) = v.controller.get() {
            let _ = c.SetIsVisible(true);
        }
        if let Some(w) = v.web.get().filter(|_| v.asleep.take()).and_then(|w| w.cast::<ICoreWebView2_3>().ok()) {
            let _ = w.Resume();
        }
    }
    send_state(v, &super::state().to_string());
    post(v, &json!({ "type": "show", "page": page }).to_string());
}

fn handle(v: &View, m: FromPage) {
    match m {
        FromPage::Ready => {
            v.ready.set(true);
            v.sent.borrow_mut().clear();
            show_page(v);
        }
        FromPage::Rendered => reveal(v),
        FromPage::Close => hide(v.kind),
        FromPage::Holds(on) => v.holds.set(on),
        FromPage::OpenSettings(page) => {
            open(Kind::Settings, page.as_deref(), None);
        }
        FromPage::OpenSignIn => {
            open(Kind::SignIn, None, None);
        }
        FromPage::Command { id, cmd } => {
            let answer = match super::command(cmd) {
                Ok(value) => json!({ "type": "reply", "id": id, "ok": true, "value": value }),
                Err(error) => json!({ "type": "reply", "id": id, "ok": false, "error": error }),
            };
            post(v, &answer.to_string());
            send_state(v, &super::state().to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_windows_are_tried_again_after_a_failure() {
        let minutes: Vec<u64> = (0..5).map(|n| retry_after(n).as_secs() / 60).collect();
        assert_eq!(minutes, [1, 10, 60, 60, 60]);
        give_up("made by the test");
        assert!(!available());
        UI.with(|u| u.borrow_mut().given_up = Some(Instant::now()));
        assert_eq!(available(), version().is_some());
    }
}

/// What the preview program needs to look at its own windows.
#[cfg(any(test, feature = "preview"))]
#[allow(dead_code)]
pub mod probe {
    use super::*;

    pub fn hwnd(kind: Kind) -> Option<HWND> {
        view(kind).map(|v| v.hwnd)
    }
    pub fn visible(kind: Kind) -> bool {
        view(kind).is_some_and(|v| v.visible.get())
    }
    pub fn asleep(kind: Kind) -> bool {
        view(kind).is_some_and(|v| v.asleep.get())
    }
    /// The menu is used from now on, or the windows again.
    pub fn giving_up(yes: bool) {
        UI.with(|u| u.borrow_mut().given_up = yes.then(|| Instant::now() + Duration::from_secs(60)));
    }
    pub fn last_open() -> Option<Duration> {
        LAST_OPEN.take()
    }
    pub fn browser_pid(kind: Kind) -> Option<u32> {
        let mut pid = 0;
        unsafe { view(kind)?.web.get()?.BrowserProcessId(&mut pid).ok()? };
        Some(pid)
    }
    /// Runs a script in the page; `then` gets the result as JSON.
    pub fn eval(kind: Kind, js: &str, then: impl FnOnce(String) + 'static) {
        let v = view(kind).unwrap();
        let f = ExecuteScriptCompletedHandler::create(Box::new(move |_, r| {
            then(r);
            Ok(())
        }));
        unsafe { v.web.get().unwrap().ExecuteScript(&HSTRING::from(js), &f).unwrap() }
    }
    /// The browser's own test commands (contrast theme, keys, pictures).
    pub fn devtools(kind: Kind, method: &str, args: &str, then: impl FnOnce(String) + 'static) {
        let v = view(kind).unwrap();
        let f = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |r, j| {
            then(r.map_or_else(|e| format!("ERROR {e} {j}"), |()| j.clone()));
            Ok(())
        }));
        unsafe { v.web.get().unwrap().CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(args), &f).unwrap() }
    }
    pub fn resize(kind: Kind, w: i32, h: i32) {
        unsafe { SetWindowPos(hwnd(kind).unwrap(), None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE).unwrap() }
    }
    pub fn refit() {
        for v in views() {
            look(&v);
            fit(&v);
        }
    }
}
