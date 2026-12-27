//! Drives the windows for pictures, checks and measurements. They stay outside of the visible screen, except for
//! "measure visible".

use std::{
    cell::RefCell,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use windows::Win32::{
    Foundation::{CloseHandle, HWND, RECT},
    Graphics::{
        Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS},
        Gdi::*,
    },
    Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS},
    System::{
        Diagnostics::ToolHelp::*,
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2},
        Threading::{GetCurrentProcessId, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE},
    },
    UI::WindowsAndMessaging::*,
};

use crate::{
    ui::{
        self,
        web::{self, probe, OPTIONS},
        Kind,
    },
    ui_api::{self, Command},
};

/// WebView2 can need this long on a PC with no processor free. A wait ends as soon as it has what it waits for.
const LONG: u64 = 120_000;

fn pump(ms: u64) {
    until(ms, || false);
}
fn until(ms: u64, done: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    let mut msg = MSG::default();
    while Instant::now() < end {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    done()
}
fn answer(kind: Kind, ask: impl FnOnce(Box<dyn FnOnce(String)>)) -> Value {
    let got: Rc<RefCell<Option<String>>> = Rc::default();
    let g = got.clone();
    ask(Box::new(move |s| *g.borrow_mut() = Some(s)));
    assert!(until(LONG, || got.borrow().is_some()), "no answer from {kind:?}");
    let text = got.borrow().clone().unwrap();
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}
fn eval(kind: Kind, js: &str) -> Value {
    answer(kind, |f| probe::eval(kind, js, f))
}
fn dev(kind: Kind, method: &str, args: Value) -> Value {
    answer(kind, |f| probe::devtools(kind, method, &args.to_string(), f))
}
fn tick() {
    web::tick(&ui::state().to_string());
}
fn open(kind: Kind, page: Option<&str>) {
    assert!(web::open(kind, page, None), "{kind:?} did not open");
    assert!(until(LONG, || probe::visible(kind)), "{kind:?} was not shown");
    tick();
    pump(60);
}
fn scene(name: &str) {
    ui_api::set_scene(name);
    tick();
    pump(60);
}
fn click(kind: Kind, label: &str) {
    let js = format!(
        "(()=>{{const l={};const b=[...document.querySelectorAll('dialog button, #app button')].find(b=>(b.getAttribute('aria-label')||b.textContent)===l);if(!b)return false;b.focus();b.click();return true}})()",
        json!(label)
    );
    assert_eq!(eval(kind, &js), json!(true), "no button {label:?} in {kind:?}");
    pump(40);
}
fn key(kind: Kind, name: &str, code: u32) {
    for t in ["rawKeyDown", "keyUp"] {
        let mut args = json!({ "type": t, "key": name, "code": name, "windowsVirtualKeyCode": code });
        if name == "Enter" && t == "rawKeyDown" {
            args["type"] = json!("keyDown");
            args["text"] = json!("\r");
        }
        dev(kind, "Input.dispatchKeyEvent", args);
    }
    pump(40);
}

// ---- Pictures

/// The window as Windows shows it, with its title bar.
fn picture(kind: Kind, file: &Path) {
    pump(120);
    picture_of(probe::hwnd(kind).unwrap(), file);
}
fn picture_of(hwnd: HWND, file: &Path) {
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).unwrap();
        // (A normal window has an invisible edge around it, which is left out below.)
        let mut seen = r;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut seen as *mut RECT as *mut _, 16);
        let (w, h) = (seen.right - seen.left, seen.bottom - seen.top);
        let screen = GetDC(None);
        let (dc, bmp) = (CreateCompatibleDC(Some(screen)), CreateCompatibleBitmap(screen, r.right - r.left, r.bottom - r.top));
        let old = SelectObject(dc, bmp.into());
        assert!(PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(2)).as_bool()); // PW_RENDERFULLCONTENT
        BitBlt(dc, 0, 0, w, h, Some(dc), seen.left - r.left, seen.top - r.top, SRCCOPY).unwrap();
        SelectObject(dc, old);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        GetDIBits(dc, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        let mut out = b"BM".to_vec();
        for n in [54 + px.len() as u32, 0, 54, 40, w as u32, (-h) as u32, 1 | 32 << 16, 0, px.len() as u32, 0, 0, 0, 0] {
            out.extend(n.to_le_bytes());
        }
        out.extend(px);
        std::fs::write(file.with_extension("bmp"), out).unwrap();
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
    }
}

pub fn shots(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for (dark, look) in [(false, "light"), (true, "dark")] {
        OPTIONS.with(|o| *o.borrow_mut() = web::Options { dark: Some(dark), scale: Some(1.0), text: Some(1.0), off_screen: true, ..Default::default() });
        let shot = |kind: Kind, name: &str| picture(kind, &dir.join(format!("{look}-{name}")));

        ui_api::set_scene("upToDate");
        open(Kind::Panel, None);
        for s in ui_api::SCENES.iter().filter(|s| !["signedOut", "signingIn"].contains(s)) {
            scene(s);
            shot(Kind::Panel, &format!("panel-{s}"));
        }
        scene("upToDate");
        click(Kind::Panel, "Pause");
        shot(Kind::Panel, "panel-pause-menu");
        click(Kind::Panel, "Pause");
        scene("signedOut");
        shot(Kind::Panel, "panel-signed-out");
        scene("upToDate");
        ui_api::fail_next("The file “Site plan.pdf” is not in the Cloud Sync folder any more.");
        click(Kind::Panel, "Open folder");
        shot(Kind::Panel, "panel-error-message");
        web::hide(Kind::Panel);
        ui_api::set_scene("attention");
        open(Kind::Panel, None);
        dev(Kind::Panel, "Emulation.setFocusEmulationEnabled", json!({ "enabled": true }));
        key(Kind::Panel, "Tab", 9);
        key(Kind::Panel, "Tab", 9);
        shot(Kind::Panel, "panel-keyboard-focus");
        web::hide(Kind::Panel);

        open(Kind::Settings, Some("attention"));
        shot(Kind::Settings, "settings-attention");
        click(Kind::Settings, "Review");
        shot(Kind::Settings, "settings-review-removals");
        ui_api::fail_next("The list has changed. Look at it again.");
        click(Kind::Settings, "Remove from this PC");
        shot(Kind::Settings, "settings-review-list-changed");
        click(Kind::Settings, "Keep files");
        ui_api::fail_next("No removals are waiting for you right now. If Cloud Sync has just started, wait until it has checked the server.");
        click(Kind::Settings, "Review");
        shot(Kind::Settings, "settings-review-not-yet");
        click(Kind::Settings, "Close");
        scene("signingInAgain");
        shot(Kind::Settings, "settings-signing-in-again");
        scene("attention");
        for (nav, name) in [("General", "general"), ("Blocked files", "blocked"), ("Updates and about", "about")] {
            click(Kind::Settings, nav);
            shot(Kind::Settings, &format!("settings-{name}"));
        }
        for (state, version, text) in [
            ("waiting", "4.7.1", "It is installed by itself as soon as no files are moving."),
            ("notInstalled", "4.7.1", "You still have version 4.7.0. Cloud Sync tries again by itself on Dec 27. Check now tries at once."),
        ] {
            ui_api::edit(|s| s.update = ui_api::Update { state, version: Some(version.into()), checked_at: None, text: Some(text.into()) });
            tick();
            shot(Kind::Settings, &format!("settings-update-{state}"));
        }
        click(Kind::Settings, "Quit");
        shot(Kind::Settings, "settings-quit");
        click(Kind::Settings, "Cancel");
        click(Kind::Settings, "Check for updates now");
        shot(Kind::Settings, "settings-update-checking");
        click(Kind::Settings, "General");
        click(Kind::Settings, "Sign out");
        shot(Kind::Settings, "settings-sign-out");
        click(Kind::Settings, "Cancel");
        scene("signedOut");
        shot(Kind::Settings, "settings-signed-out");
        scene("empty");
        click(Kind::Settings, "Needs attention");
        shot(Kind::Settings, "settings-attention-empty");
        click(Kind::Settings, "Blocked files");
        shot(Kind::Settings, "settings-blocked-empty");
        click(Kind::Settings, "Add");
        shot(Kind::Settings, "settings-blocked-error");
        scene("hostile");
        shot(Kind::Settings, "settings-hostile-blocked");
        web::hide(Kind::Settings);
        open(Kind::Settings, Some("attention"));
        shot(Kind::Settings, "settings-hostile-attention");

        for (sc, page) in [("long", "attention"), ("long", "general"), ("long", "blocked"), ("long", "about"), ("many", "attention"), ("rtl", "general")] {
            web::hide(Kind::Settings);
            ui_api::set_scene(sc);
            open(Kind::Settings, Some(page));
            shot(Kind::Settings, &format!("settings-{sc}-{page}"));
        }

        // Windows contrast themes, as the browser imitates them.
        scene("attention");
        let forced = json!({ "features": [{ "name": "forced-colors", "value": "active" }, { "name": "prefers-color-scheme", "value": look }] });
        for page in ["attention", "general"] {
            web::hide(Kind::Settings);
            open(Kind::Settings, Some(page));
            dev(Kind::Settings, "Emulation.setEmulatedMedia", forced.clone());
            shot(Kind::Settings, &format!("contrast-settings-{page}"));
        }
        for s in ["attention", "syncing"] {
            ui_api::set_scene(s);
            open(Kind::Panel, None);
            dev(Kind::Panel, "Emulation.setEmulatedMedia", forced.clone());
            shot(Kind::Panel, &format!("contrast-panel-{s}"));
            web::hide(Kind::Panel);
        }

        for (s, name) in [("signedOut", "welcome"), ("signingIn", "waiting"), ("error", "error"), ("upToDate", "done")] {
            ui_api::set_scene(s);
            open(Kind::SignIn, None);
            shot(Kind::SignIn, &format!("sign-in-{name}"));
        }
        web::shutdown();

        // Text at 200 percent, and a 150 percent display.
        for (scale, text, name) in [(1.0, 2.0, "text-200"), (1.5, 1.0, "scale-150")] {
            OPTIONS.with(|o| (o.borrow_mut().scale, o.borrow_mut().text) = (Some(scale), Some(text)));
            ui_api::set_scene("attention");
            open(Kind::Panel, None);
            shot(Kind::Panel, &format!("{name}-panel"));
            open(Kind::Settings, Some("general"));
            if text > 1.0 {
                probe::resize(Kind::Settings, 1000, 900);
            }
            shot(Kind::Settings, &format!("{name}-settings-general"));
            click(Kind::Settings, "Needs attention4 items");
            click(Kind::Settings, "Review");
            shot(Kind::Settings, &format!("{name}-settings-review"));
            ui_api::set_scene("signedOut");
            open(Kind::SignIn, None);
            shot(Kind::SignIn, &format!("{name}-sign-in"));
            web::shutdown();
        }
    }
    println!("pictures done");
}

// ---- The icon

/// The real icon for some seconds: clicks, a new taskbar, the end of Windows. The windows stay off the screen.
pub fn tray() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::{core::w, Win32::{Foundation::{LPARAM, WPARAM}, UI::Shell::{Shell_NotifyIconW, NIM_ADD, NOTIFYICONDATAW}}};
    static SAVED: AtomicBool = AtomicBool::new(false);
    OPTIONS.with(|o| *o.borrow_mut() = web::Options { off_screen: true, ..Default::default() });
    let mut bad = 0;
    let mut ok = |what: &str, yes: bool| {
        bad += i32::from(!yes);
        println!("{} {what}", if yes { "ok:" } else { "FAILED:" });
    };
    crate::tray::on_quit(|| SAVED.store(true, Ordering::SeqCst));
    ui_api::set_scene("signedOut");
    let hwnd = crate::tray::create(w!("CloudSyncPreviewTray")).unwrap();
    let send = |msg: u32, wparam: usize, event: u32| unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(event as isize))) };
    const CLICK: u32 = WM_APP + 1;
    const SELECT: u32 = windows::Win32::UI::Shell::NIN_SELECT;

    ok("the sign-in window is offered after a start by the user", until(LONG, || probe::visible(Kind::SignIn)));
    ui_api::take_said();
    send(CLICK, 0, WM_LBUTTONDBLCLK);
    pump(300);
    ok("a double click opens no folder that is not there", ui_api::take_said().is_empty() && probe::visible(Kind::SignIn));
    web::hide(Kind::SignIn);
    send(WM_TIMER, 1, 0);
    pump(300);
    ok("it is offered once", !probe::visible(Kind::SignIn));

    ui_api::set_scene("upToDate");
    ok("the icon is there", until(5000, crate::tray::has_icon));
    let mut nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
    ok("(Windows refuses an icon that it has)", !unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) }.as_bool());
    send(unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }, 0, 0);
    ok("the icon goes on after a new taskbar that kept it", crate::tray::has_icon());

    for _ in 0..25 {
        send(CLICK, 0, SELECT);
        pump(15);
        web::hide(Kind::Panel);
        pump(5);
    }
    pump(500);
    send(CLICK, 0, SELECT);
    ok("the panel opens after many quick clicks", until(5000, || probe::visible(Kind::Panel)));
    send(CLICK, 0, WM_LBUTTONDBLCLK);
    ok("a double click opens the folder", ui_api::take_said().contains(&Command::OpenFolder));

    let quits = || unsafe {
        let mut msg = MSG::default();
        let end = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return true;
                }
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    };
    send(WM_ENDSESSION, 0, 0);
    ok("a shutdown that is called off ends nothing", !quits() && !SAVED.load(Ordering::SeqCst));
    let found = || crate::tray::running(w!("CloudSyncPreviewTray")) == Some(hwnd);
    ok("a second start finds the app", found());
    send(WM_CLOSE, 0, 0);
    ok("a request to close ends the app, not only its icon", quits() && unsafe { IsWindow(Some(hwnd)) }.as_bool());
    ok("a second start does not ask an app that quits", !found());
    send(WM_ENDSESSION, 1, 0);
    ok("what waits is saved when Windows shuts down", SAVED.load(Ordering::SeqCst) && quits());
    std::process::exit(bad);
}

/// The two native menus, for a moment each on the screen (Windows shows them nowhere else).
pub fn menus(dir: &Path) {
    use windows::{core::w, Win32::Foundation::{LPARAM, WPARAM}};
    std::fs::create_dir_all(dir).unwrap();
    OPTIONS.with(|o| *o.borrow_mut() = web::Options { off_screen: true, ..Default::default() });
    ui_api::set_scene("attention");
    let hwnd = crate::tray::create(w!("CloudSyncPreviewTray")).unwrap();
    for (missing, name) in [(false, "menu-short"), (true, "menu-full")] {
        OPTIONS.with(|o| o.borrow_mut().missing = missing);
        let (tray, file) = (hwnd.0 as isize, dir.join(name));
        let taken = std::thread::spawn(move || unsafe {
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end {
                std::thread::sleep(Duration::from_millis(150));
                let mut pid = 0;
                let Ok(menu) = FindWindowW(w!("#32768"), None) else { continue };
                GetWindowThreadProcessId(menu, Some(&mut pid));
                if pid == GetCurrentProcessId() && IsWindowVisible(menu).as_bool() {
                    std::thread::sleep(Duration::from_millis(250)); // (it fades in)
                    picture_of(menu, &file);
                    break;
                }
            }
            let _ = PostMessageW(Some(HWND(tray as *mut _)), WM_CANCELMODE, WPARAM(0), LPARAM(0));
        });
        unsafe { SendMessageW(hwnd, WM_APP + 1, Some(WPARAM(60 | 60 << 16)), Some(LPARAM(WM_CONTEXTMENU as isize))) };
        taken.join().unwrap();
    }
    unsafe { SendMessageW(hwnd, WM_CLOSE, None, None) };
}

// ---- The updater's question

/// "Update now?" is a message box on the updater's thread. The same box here, with the panel and then the settings
/// open: it must come to the front, the panel closes, and the windows go on working behind it. When Windows does not let
/// it come to the front (its setting for that is not touched), its button in the taskbar must flash.
pub fn update_box() {
    use windows::{
        core::w,
        Win32::{
            Foundation::{LPARAM, LRESULT, WPARAM},
            UI::Shell::{DefSubclassProc, SetWindowSubclass},
        },
    };
    thread_local! {
        static FLASHED: RefCell<Vec<isize>> = RefCell::default();
    }
    const HSHELL_FLASH: u32 = 0x8006;
    /// Windows tells this window what goes on in the taskbar.
    unsafe extern "system" fn shell(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == RegisterWindowMessageW(w!("SHELLHOOK")) && wparam.0 as u32 == HSHELL_FLASH {
            FLASHED.with(|f| f.borrow_mut().push(lparam.0));
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
    unsafe {
        let ear = CreateWindowExW(WINDOW_EX_STYLE(0), w!("Static"), None, WS_POPUP, 0, 0, 0, 0, None, None, None, None).unwrap();
        assert!(SetWindowSubclass(ear, Some(shell), 1, 0).as_bool() && RegisterShellHookWindow(ear).as_bool());
    }
    ui_api::set_scene("upToDate");
    let mut bad = 0;
    for kind in [Kind::Panel, Kind::Settings] {
        open(kind, None);
        let user = std::thread::spawn(|| {
            let text = "Cloud Sync 9.9.9 is available. Update now?\n\n(A test. It closes by itself.)";
            ui::question::show(text, "Cloud Sync update test", MB_YESNO | MB_ICONINFORMATION, Some(["Update", "Later"]), ("Cloud Sync 9.9.9", "A test")) == IDYES
        });
        let found = || unsafe { FindWindowW(w!("#32770"), w!("Cloud Sync update test")).ok() };
        let mut ok = |what: &str, yes: bool| {
            bad += i32::from(!yes);
            println!("{} {kind:?}: {what}", if yes { "ok:" } else { "FAILED:" });
        };
        ok("the box comes", until(5000, || found().is_some()));
        let Some(hwnd) = found() else { continue };
        let front = || unsafe { GetForegroundWindow() } == hwnd;
        let flashed = || FLASHED.with(|f| f.borrow().contains(&(hwnd.0 as isize)));
        ok("it is in front, or its button in the taskbar flashes", until(3000, || front() || flashed()));
        let front = front(); // (else Windows holds it back: it is not put on top either, and the panel keeps the focus)
        println!("    (in front: {front}, flashed: {})", flashed());
        ok("it stays on top", !front || unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0 != 0);
        if kind == Kind::Panel {
            ok("the panel has closed", !front || until(2000, || !probe::visible(kind)));
        } else {
            ui_api::edit(|s| s.settings.upload_limit = 0);
            tick();
            pump(200);
            ok("the window goes on working", probe::visible(kind) && eval(kind, "document.querySelector('select').value") == "0");
        }
        unsafe { PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(IDYES.0 as usize), LPARAM(0)).unwrap() };
        ok("its answer arrives", until(3000, || user.is_finished()) && user.join().unwrap());
        web::hide(kind);
    }
    // Minimized, and closed from the taskbar.
    let k = Kind::Settings;
    open(k, None);
    let hwnd = probe::hwnd(k).unwrap();
    unsafe {
        let _ = ShowWindow(hwnd, SW_MINIMIZE);
        SendMessageW(hwnd, WM_CLOSE, None, None);
    }
    let closed = !probe::visible(k);
    open(k, None);
    let back = closed && !unsafe { IsIconic(hwnd) }.as_bool();
    bad += i32::from(!back);
    println!("{} Settings: comes back in full after it was closed while minimized", if back { "ok:" } else { "FAILED:" });
    web::shutdown();
    std::process::exit(bad);
}

// ---- Checks

pub fn check() {
    OPTIONS.with(|o| *o.borrow_mut() = web::Options { off_screen: true, ..Default::default() });
    let (mut good, mut bad) = (0, 0);
    let mut ok = |what: &str, yes: bool, more: &dyn std::fmt::Debug| {
        if yes { good += 1 } else { bad += 1; println!("FAILED: {what}: {more:?}") }
    };

    // Hostile names, in every window and page.
    ui_api::set_scene("hostile");
    open(Kind::Panel, None);
    open(Kind::Settings, Some("attention"));
    let mut pages = vec![(Kind::Panel, "panel")];
    pages.extend(["Needs attention7 items", "General", "Blocked files", "Updates and about"].map(|p| (Kind::Settings, p)));
    for (kind, page) in pages {
        if kind == Kind::Settings {
            click(kind, page);
        }
        let r = eval(kind, "(()=>{const a=document.getElementById('app');return {pwned:window.pwned===undefined, tags:[...new Set([...a.querySelectorAll('*')].map(e=>e.localName))], text:a.textContent, on:[...a.querySelectorAll('*')].some(e=>[...e.attributes].some(x=>/^on|^style$|^src/.test(x.name)))}})()");
        ok(&format!("{page}: nothing ran"), r["pwned"] == true, &r);
        let tags: Vec<&str> = r["tags"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        ok(&format!("{page}: no elements from names"), !tags.iter().any(|t| ["img", "script", "b1", "iframe", "a", "object"].contains(t)), &tags);
        ok(&format!("{page}: no handlers, styles or sources"), r["on"] == false, &r["on"]);
        let text = r["text"].as_str().unwrap();
        ok(&format!("{page}: no direction or control characters"), !text.chars().any(|c| c.is_control() && c != '\n' || ('\u{202a}'..='\u{202e}').contains(&c)), &text);
        if page != "Updates and about" && page != "General" {
            ok(&format!("{page}: names are shown as written"), text.contains("<img src=x onerror=window.pwned=1>.jpg") && text.contains("&lt;b&gt;bold"), &text);
        }
    }

    // The page can't get out.
    let k = Kind::Settings;
    for (what, js, want) in [
        ("innerHTML is refused", "(()=>{try{document.body.innerHTML='<b>x</b>';return 'taken'}catch(e){return e.name}})()", "TypeError"),
        ("eval is refused", "(()=>{try{const s=document.createElement('script');s.textContent='window.pwned=2';document.body.append(s);return String(window.pwned)}catch(e){return 'undefined'}})()", "undefined"),
        ("no new window", "String(window.open('https://example.com'))", "null"),
        ("another origin", "location.origin", "https://cloudsync.invalid"),
    ] {
        let r = eval(k, js);
        ok(what, r == want, &r);
    }
    eval(k, "fetch('https://example.com').then(()=>window.net='open',()=>window.net='closed');fetch('/app.js').then(()=>window.own='open',()=>window.own='closed');0");
    pump(500);
    ok("no network", eval(k, "window.net+window.own") == "closedclosed", &eval(k, "window.net+window.own"));
    for to in ["https://example.com/", "file:///C:/Windows/win.ini", "https://cloudsync.invalid/app.js", "edge://settings", "ms-settings:about"] {
        eval(k, &format!("window.kept=1;location.href={};0", json!(to)));
        pump(400);
        let r = eval(k, "location.href+window.kept");
        ok(&format!("no way to {to}"), r == "https://cloudsync.invalid/index.html?view=settings1", &r);
    }
    ui_api::take_said();
    eval(k, r#"for(const m of [{id:1,cmd:{cmd:'run',path:'x'}},{id:1,cmd:{cmd:'quit',x:1}},'quit',{ui:'navigate'},{id:1,cmd:'quit'}])chrome.webview.postMessage(m);0"#);
    pump(200);
    let said = ui_api::take_said();
    ok("unknown commands go nowhere", said.is_empty(), &said);

    // Every button sends its command, and only that.
    let mut sends = |scene_name: &str, kind: Kind, page: Option<&str>, label: &str, want: Command| {
        ui_api::set_scene(scene_name);
        web::hide(kind);
        open(kind, page);
        ui_api::take_said();
        click(kind, label);
        let said = ui_api::take_said();
        ok(&format!("{label} ({scene_name})"), said == [want], &said);
    };
    use Command::*;
    let (p, s, i) = (Kind::Panel, Kind::Settings, Kind::SignIn);
    sends("upToDate", p, None, "Open folder", OpenFolder);
    sends("upToDate", p, None, "View online", OpenWeb);
    sends("upToDate", p, None, "Check for changes now", SyncNow);
    sends("offline", p, None, "Try again", SyncNow);
    sends("paused", p, None, "Resume", Resume);
    sends("error", p, None, "Try again", SignIn);
    sends("attention", p, None, "Sign in again", SignInAgain);
    sends("attention", s, Some("attention"), "Sign in again", SignInAgain);
    sends("attention", s, Some("attention"), "Show both", ShowItem { path: format!("Projects\\{}", ui_api::COPY) });
    sends("attention", s, Some("attention"), "Try again", Retry { id: "3".into() });
    sends("attention", s, Some("attention"), "Review", HeldRemovals);
    sends("attention", s, Some("attention"), "Dismiss: Two versions of Budget 2027.xlsx", Dismiss { id: "2".into() });
    sends("upToDate", s, Some("general"), "Open the sync folder", OpenFolder);
    sends("upToDate", s, Some("general"), "Sync now", SyncNow);
    sends("upToDate", s, Some("general"), "Sign out", SignOut { confirmed: false });
    sends("upToDate", s, Some("blocked"), "Remove *.tmp", RemoveBlocked { pattern: "*.tmp".into() });
    sends("upToDate", s, Some("blocked"), "Edit as text", OpenBlocklistFile);
    sends("upToDate", s, Some("about"), "Check for updates now", CheckUpdate);
    sends("upToDate", s, Some("about"), "Read what’s new in your browser", OpenReleaseNotes);
    sends("upToDate", s, Some("about"), "Show log", OpenLog);
    sends("signedOut", i, None, "Sign in with your browser", SignIn);
    sends("signingIn", i, None, "Open the page again", SignIn);
    sends("signingIn", i, None, "Cancel", CancelSignIn);
    // Signing in again keeps the phase "running".
    for (kind, page) in [(p, None), (s, Some("attention"))] {
        sends("signingInAgain", kind, page, "Open the page again", SignInAgain);
        sends("signingInAgain", kind, page, "Cancel", CancelSignIn);
    }
    sends("upToDate", i, None, "Open the folder", OpenFolder);
    ok("the sign-in window closes after it", !probe::visible(i), &());

    ui_api::set_scene("signedOut");
    web::hide(i);
    open(i, None);
    ok("the welcome screen shows the server", eval(i, "document.querySelector('dd').textContent") == "cloud.example.com", &());
    web::hide(i);

    // The rest needs more than one step.
    ui_api::set_scene("upToDate");
    web::hide(p);
    open(p, None);
    dev(p, "Emulation.setFocusEmulationEnabled", json!({ "enabled": true }));
    key(p, "Tab", 9);
    ok("Tab starts at the top", eval(p, "document.activeElement.title") == "Check for changes now", &eval(p, "document.activeElement.outerHTML"));
    click(p, "Pause");
    ok("the menu has the focus", eval(p, "document.activeElement.textContent") == "For 1 hour", &eval(p, "document.activeElement.textContent"));
    dev(p, "Emulation.setFocusEmulationEnabled", json!({ "enabled": true }));
    key(p, "ArrowDown", 40);
    ok("arrow keys", eval(p, "document.activeElement.textContent") == "Until tomorrow", &());
    key(p, "ArrowUp", 38);
    key(p, "ArrowUp", 38);
    ok("arrow keys go round", eval(p, "document.activeElement.textContent") == "Until I resume", &());
    key(p, "Escape", 27);
    ok("Esc closes the menu first", probe::visible(p) && eval(p, "document.querySelector('.menu')===null && document.activeElement.textContent==='Pause'") == true, &());
    click(p, "Pause");
    ui_api::take_said();
    click(p, "Until I resume");
    let said = ui_api::take_said();
    ok("pause until I resume", said == [Pause { minutes: None }], &said);
    scene("upToDate");
    click(p, "Pause");
    click(p, "Until tomorrow");
    let said = ui_api::take_said();
    ok("pause until tomorrow", matches!(said[..], [Pause { minutes: Some(m) }] if (400.0..=1920.0).contains(&m)), &said);
    key(p, "Escape", 27);
    ok("Esc closes the panel", !probe::visible(p), &());

    ui_api::set_scene("upToDate");
    open(p, None);
    eval(p, "document.querySelectorAll('.row')[3].focus();window.el=document.activeElement;document.querySelector('.body').scrollTop=20;0");
    ui_api::edit(|s| {
        let first = s.recent[0].clone();
        s.recent.insert(0, ui_api::Recent { name: "New.txt".into(), path: "New.txt".into(), ..first });
        s.title = "Up to date again".into();
    });
    tick();
    pump(60);
    let r = eval(p, "({focus:document.activeElement===window.el,scroll:document.querySelector('.body').scrollTop,title:document.querySelector('h1').textContent,first:document.querySelector('.row .fn').textContent})");
    ok("a new state keeps focus and scroll position", r["focus"] == true && r["scroll"] == 20 && r["title"] == "Up to date again" && r["first"] == "New.txt", &r);
    click(p, "Settings");
    ok("Settings opens the window", until(5000, || probe::visible(s)), &());

    ui_api::set_scene("attention");
    ui_api::edit(|x| x.pause.on = true);
    web::hide(s);
    open(s, Some("attention"));
    click(s, "Try again");
    ok("what a command has to say is shown", eval(s, "document.querySelector('main [role=status]').textContent") == "Cloud Sync is paused. It tries again when you resume.", &());
    ui_api::edit(|x| x.pause.on = false);
    dev(s, "Emulation.setFocusEmulationEnabled", json!({ "enabled": true }));
    const NOT_YET: &str = "No removals are waiting for you right now. If Cloud Sync has just started, wait until it has checked the server.";
    ui_api::fail_next(NOT_YET);
    click(s, "Review");
    let r = eval(s, "({f:document.activeElement.textContent,t:document.querySelector('dialog').textContent,e:document.querySelector('[role=alert]')===null})");
    ok("a list that is not there yet is no error", r["f"] == "Try again" && r["e"] == true && r["t"].as_str().unwrap().contains(NOT_YET), &r);
    ui_api::take_said();
    let again = || { eval(s, "document.querySelector('dialog .pri').click();0"); pump(60) };
    ui_api::fail_next(NOT_YET);
    again();
    ok("still not", eval(s, "document.activeElement.textContent") == "Try again", &());
    again();
    let said = ui_api::take_said();
    ok("it is asked for again", said == [HeldRemovals, HeldRemovals], &said);
    let r = eval(s, "({f:document.activeElement.textContent,t:document.querySelector('dialog').textContent})");
    ok("Keep files is the main button", r["f"] == "Keep files", &r["f"]);
    let t = r["t"].as_str().unwrap();
    ok("count, names and meaning", t.contains("Remove 1,284 items from this PC?") && t.contains("Scan 0200.pdf") && t.contains("and 1,084 more"), &t);
    ui_api::take_said();
    key(s, "Enter", 13);
    let said = ui_api::take_said();
    ok("Enter keeps the files", said.is_empty() && eval(s, "document.querySelector('dialog')===null") == true, &said);
    ok("the focus is back on Review", eval(s, "document.activeElement.textContent") == "Review", &eval(s, "document.activeElement.textContent"));
    click(s, "Review");
    key(s, "Escape", 27);
    ok("Esc keeps them too", probe::visible(s) && eval(s, "document.querySelector('dialog')===null") == true && ui_api::take_said() == [HeldRemovals], &());
    click(s, "Review");
    ui_api::take_said();
    click(s, "Remove from this PC");
    let said = ui_api::take_said();
    ok("approval sends the token", said == [ApproveRemovals { token: "list-1".into() }], &said);
    ok("and closes", eval(s, "document.querySelector('dialog')===null") == true, &());

    click(s, "General");
    click(s, "Sign out");
    let r = eval(s, "({f:document.activeElement.textContent,t:document.querySelector('dialog').textContent})");
    ok("the engine's warning is shown", r["t"].as_str().unwrap().starts_with("Sign out of Cloud Sync on this PC?Cloud Sync has not") && r["t"].as_str().unwrap().contains("up to 3 changes may not be on the server yet") && r["f"] == "Cancel", &r);
    ui_api::take_said();
    eval(s, "[...document.querySelectorAll('dialog button')].find(b=>b.textContent==='Sign out').click();0");
    pump(100);
    let said = ui_api::take_said();
    ok("sign out after the question", said == [SignOut { confirmed: true }], &said);

    scene("paused");
    ui_api::take_said();
    click(s, "General");
    click(s, "Sync now");
    let said = ui_api::take_said();
    ok("no sync now during a pause", said.is_empty() && eval(s, "[...document.querySelectorAll('.btn')].find(b=>b.textContent==='Sync now').getAttribute('aria-disabled')") == "true", &said);

    scene("upToDate");
    eval(s, "document.querySelector('[role=switch]').click();0");
    pump(60);
    let said = ui_api::take_said();
    ok("start at login", said == [SetStartAtLogin { on: false }] && eval(s, "document.querySelector('[role=switch]').checked") == false, &said);
    eval(s, "(()=>{const e=document.querySelectorAll('select')[1];e.value='5242880';e.dispatchEvent(new Event('change',{bubbles:true}))})();0");
    pump(60);
    let said = ui_api::take_said();
    ok("limits", said == [SetLimits { upload: 2 << 20, download: 5 << 20 }] && eval(s, "document.querySelectorAll('select')[1].value") == "5242880", &said);
    ui_api::fail_next("Windows did not allow it.");
    eval(s, "document.querySelector('[role=switch]').click();0");
    pump(100);
    let r = eval(s, "({c:document.querySelector('[role=switch]').checked,t:document.querySelector('[role=alert]').textContent})");
    ok("a failed change goes back and says why", r == json!({ "c": false, "t": "Windows did not allow it." }), &r);
    ui_api::take_said();

    // The updater asks whether the app may quit now.
    click(s, "Updates and about");
    ui_api::take_said();
    eval(s, "document.querySelector('[role=switch]').click();0");
    pump(60);
    let said = ui_api::take_said();
    ok("install updates automatically", said == [SetAutoUpdate { on: false }] && eval(s, "document.querySelector('[role=switch]').checked") == false, &said);
    ok("nothing is typed or asked", !web::in_use().0, &());
    click(s, "Quit");
    ok("a question holds an update back", web::in_use().0, &());
    click(s, "Cancel");
    ok("until it has its answer", !web::in_use().0, &());
    for (state, text) in [("waiting", "Version 9.9.9 is ready"), ("installing", "Installing the update"), ("notInstalled", "Version 9.9.9 could not be installed")] {
        ui_api::edit(|x| x.update = ui_api::Update { state, version: Some("9.9.9".into()), checked_at: None, text: None });
        tick();
        pump(60);
        let shown = eval(s, "document.querySelector('main').textContent");
        ok(state, shown.as_str().unwrap().contains(text), &shown);
    }

    click(s, "Blocked files");
    eval(s, "document.querySelector('.add input').focus();0");
    dev(s, "Input.insertText", json!({ "text": "*.bak" }));
    pump(60);
    ok("something half typed holds an update back", web::in_use().0, &());
    key(s, "Enter", 13);
    let said = ui_api::take_said();
    ok("add a name with Enter", said == [AddBlocked { pattern: "*.bak".into() }] && eval(s, "document.querySelector('.add input').value") == "", &said);
    ok("and does not when it is added", !web::in_use().0, &());
    click(s, "Add");
    ok("an empty name is not sent", ui_api::take_said().is_empty() && eval(s, "document.querySelector('[role=alert]').textContent") == "Type a file or folder name first.", &());

    // Keys held down in the list of speeds: whatever comes between, the last value is the one that is set.
    click(s, "General");
    ui_api::take_said();
    eval(s, "(()=>{const e=document.querySelectorAll('select')[0];for(const v of ['262144','524288','1048576']){e.value=v;e.dispatchEvent(new Event('change',{bubbles:true}))}})();0");
    pump(150);
    let said = ui_api::take_said();
    ok("the last of quick changes is set", matches!(said.last(), Some(SetLimits { upload: 1_048_576, .. })) && ui_api::state().settings.upload_limit == 1 << 20, &said);

    // The panel of every state that has no list.
    scene("signedOut");
    web::hide(p);
    open(p, None);
    let r = eval(p, "({t:document.querySelector('h1').textContent,spin:!!document.querySelector('header .spin'),b:[...document.querySelectorAll('header button')].map(b=>b.textContent)})");
    ok("signed out: a way to sign in, nothing turns", r == json!({ "t": "Signed out", "spin": false, "b": ["Sign in"] }), &r);
    scene("error");
    ok("a start that failed", eval(p, "document.querySelector('.say').textContent").as_str().unwrap().starts_with("Cloud Sync could not start."), &());
    ui_api::edit(|s| s.account = None);
    tick();
    pump(60);
    ok("a sign-in that failed is called that", eval(p, "document.querySelector('.say').textContent").as_str().unwrap().starts_with("The sign-in did not work."), &());
    scene("attention");
    ok("needs attention: the agreed heading", eval(p, "document.querySelector('header .tx').innerText") == "Needs attention\n\n4 things to look at", &eval(p, "document.querySelector('header .tx').innerText"));
    scene("waiting");
    let r = eval(p, "({t:document.querySelector('header .tx').innerText,h:document.querySelector('h2').textContent,n:document.querySelectorAll('.body .row').length})");
    ok("changes that wait", r["t"].as_str().unwrap().starts_with("3 changes waiting\n\nNot on the server yet.") && r["h"] == "Waiting" && r["n"].as_u64() > Some(3), &r);
    scene("long");
    let r = eval(p, "document.querySelector('header').offsetHeight");
    ok("a long name leaves room for the lists", r.as_u64() < Some(150), &r);
    scene("rtl");
    let r = eval(p, "[...document.querySelectorAll('.body .fn')].map(f=>[f.children[0].dir,f.children[1].textContent,f.children[0].getBoundingClientRect().right<=f.children[1].getBoundingClientRect().left+1])");
    ok("names from right to left keep their ending apart", r == json!([["auto", ".pdf", true], ["auto", ".pdf", true], ["auto", ".xlsx", true], ["auto", ".xlsx", true]]), &r);
    // A click beside the open menu closes it, and does nothing else.
    scene("upToDate");
    click(p, "Pause");
    ui_api::take_said();
    eval(p, "(()=>{const r=document.querySelector('.body .row').getBoundingClientRect();document.elementFromPoint(r.left+40,r.top+10).click()})();0");
    pump(60);
    ok("a click beside the menu only closes it", eval(p, "document.querySelector('.menu')===null") == true && ui_api::take_said().is_empty(), &());

    // Screen readers: everything that can be used has a name.
    for page in ["Needs attention3 items", "General", "Blocked files", "Updates and about"] {
        if page.starts_with("Needs") {
            scene("attention");
            click(s, "Needs attention4 items");
        } else {
            click(s, page);
        }
        let tree = dev(s, "Accessibility.getFullAXTree", json!({}));
        let nodes = tree["nodes"].as_array().unwrap();
        let bare: Vec<_> = nodes.iter().filter(|n| {
            let role = n["role"]["value"].as_str().unwrap_or_default();
            n["ignored"] == false && ["button", "switch", "combobox", "textbox", "progressbar", "dialog", "menuitem"].contains(&role) && n["name"]["value"].as_str().unwrap_or_default().is_empty()
        }).collect();
        ok(&format!("{page}: names for screen readers"), nodes.len() > 20 && bare.is_empty(), &bare);
    }
    // Nothing is wider than its window: at 200 percent text the settings have 440 px, the panel stays at 360.
    for (kind, w) in [(s, 440), (s, 880), (p, 360)] {
        for sc in ["attention", "hostile", "syncing", "long", "rtl", "waiting"] {
            ui_api::set_scene(sc);
            web::hide(kind);
            open(kind, None);
            dev(kind, "Emulation.setDeviceMetricsOverride", json!({ "width": w, "height": 500, "deviceScaleFactor": 1, "mobile": false }));
            for page in 0..if kind == s { 4 } else { 1 } {
                if kind == s {
                    eval(kind, &format!("document.querySelectorAll('.nav')[{page}].click();0"));
                    pump(40);
                }
                let r = eval(kind, "[...document.querySelectorAll('#app *')].filter(e=>!e.closest('.vh')&&!e.closest('.fn')&&!e.closest('svg')&&(e.getBoundingClientRect().right>innerWidth+1||e.scrollWidth>e.clientWidth+1&&getComputedStyle(e).display!=='inline'&&!e.matches('.one,.fn,.tx,input,select')&&e.clientWidth>0)).map(e=>e.className+' '+e.localName).slice(0,5)");
                ok(&format!("{sc} page {page} fits {w} px"), r == json!([]), &r);
            }
        }
    }
    // Opened and closed quickly, also while the page goes to sleep and wakes.
    for k in [p, s] {
        web::hide(k);
        for i in 0..12 {
            web::open(k, None, None);
            pump(i * 3);
            web::hide(k);
            pump(i % 4);
        }
    }
    ok("closed windows go to sleep", until(LONG, || { tick(); pump(100); probe::asleep(p) && probe::asleep(s) }), &());
    for k in [p, s] {
        open(k, None);
        ok("awake again", eval(k, "document.querySelectorAll('button').length").as_u64() > Some(3), &k);
    }

    // A page that crashes comes back by itself, where it was; also when all of WebView2 ends.
    scene("upToDate");
    web::hide(p);
    let mut at = RECT::default();
    unsafe { GetWindowRect(probe::hwnd(s).unwrap(), &mut at).unwrap() };
    for (what, whole) in [("the page", false), ("WebView2", true)] {
        let (before, pid) = (probe::hwnd(s).unwrap(), probe::browser_pid(s).unwrap());
        if whole {
            assert!(tree().iter().any(|x| x.0 == pid && x.2 == "msedgewebview2.exe")); // (of this program, no other)
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE, false, pid).unwrap();
                TerminateProcess(h, 1).unwrap();
                let _ = CloseHandle(h);
            }
        } else {
            probe::devtools(s, "Page.crash", "{}", |_| ());
        }
        let back = until(LONG, || { tick(); probe::hwnd(s).is_some_and(|h| h != before) && probe::visible(s) });
        let mut now = RECT::default();
        if back {
            unsafe { GetWindowRect(probe::hwnd(s).unwrap(), &mut now).unwrap() };
        }
        ok(&format!("{what} ended: the window is back in its place"), back && now == at && !probe::visible(p), &(back, now, at));
    }
    probe::devtools(s, "Page.crash", "{}", |_| ());
    ok("again and again: the menu takes over", until(LONG, || { tick(); !web::available() }) && probe::hwnd(s).is_none(), &());
    probe::giving_up(false);
    open(p, None);
    ok("and later the windows again", probe::visible(p), &());

    // WebView2 goes away after a while.
    OPTIONS.with(|o| o.borrow_mut().release_after = Some(Duration::from_millis(500)));
    let pid = probe::browser_pid(p).unwrap();
    for k in [p, s, i] {
        web::hide(k);
    }
    ok("released after closing", until(LONG, || { tick(); probe::hwnd(p).is_none() && !tree().iter().any(|x| x.0 == pid) }), &pid);
    // WebView2 can't start: the menu is used for a while, then a click tries again.
    OPTIONS.with(|o| o.borrow_mut().no_start = true);
    web::open(p, None, None);
    ok("it does not start: the menu takes over", !web::available() && !web::open(p, None, None), &());
    tick();
    OPTIONS.with(|o| o.borrow_mut().no_start = false);
    probe::giving_up(false);
    open(p, None);
    ok("a later try works", eval(p, "document.querySelectorAll('button').length").as_u64() > Some(3), &());
    web::shutdown();
    println!("{good} checks passed, {bad} failed");
    std::process::exit(i32::from(bad > 0));
}

// ---- Measurements

/// This process and everything it started: (process, parent, name).
fn tree() -> Vec<(u32, u32, String)> {
    let mut all = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).unwrap();
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snap, &mut e);
        while more.is_ok() {
            let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            all.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n])));
            more = Process32NextW(snap, &mut e);
        }
        let _ = CloseHandle(snap);
        let mut mine = vec![GetCurrentProcessId()];
        let mut i = 0;
        while i < mine.len() {
            let from = mine[i];
            mine.extend(all.iter().filter(|p| p.1 == from && p.0 != from).map(|p| p.0));
            i += 1;
        }
        all.retain(|p| mine.contains(&p.0));
    }
    all
}
fn memory(when: &str) {
    let (mut private, mut commit, mut n) = (0, 0, 0);
    let mut own = 0;
    for (pid, _, _) in tree() {
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { continue };
            let mut m = PROCESS_MEMORY_COUNTERS_EX2 { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
            if GetProcessMemoryInfo(h, &mut m as *mut _ as *mut _, m.cb).is_ok() {
                (private, commit, n) = (private + m.PrivateWorkingSetSize, commit + m.PrivateUsage, n + 1);
                if pid == GetCurrentProcessId() {
                    own = m.PrivateWorkingSetSize;
                }
            }
            let _ = CloseHandle(h);
        }
    }
    let mb = |b: usize| b as f64 / 1048576.0;
    println!("{when:<34} {n} processes, {:>6.1} MB private memory in use ({:.1} MB in this process), {:.1} MB committed", mb(private), mb(own), mb(commit));
}

pub fn measure(visible: bool) {
    ui_api::set_scene("syncing");
    OPTIONS.with(|o| *o.borrow_mut() = web::Options { off_screen: !visible, release_after: Some(Duration::from_secs(4)), ..Default::default() });
    println!("WebView2 {}", web::version().unwrap_or_default());
    memory("before the first window");
    let timed = |what: &str, kind: Kind| {
        web::open(kind, None, None);
        assert!(until(LONG, || probe::visible(kind)));
        println!("{what:<34} {:.0} ms", probe::last_open().unwrap().as_secs_f64() * 1000.0);
    };
    timed("panel, first opening", Kind::Panel);
    for _ in 0..8 {
        tick();
        pump(500);
    }
    memory("panel open for 4 s");
    for _ in 0..3 {
        web::hide(Kind::Panel);
        pump(1000);
        timed("panel, opened again", Kind::Panel);
        pump(300);
    }
    timed("settings, beside the panel", Kind::Settings);
    pump(3000);
    memory("panel and settings open");
    web::hide(Kind::Settings);
    web::hide(Kind::Panel);
    pump(3000);
    memory("all closed, pages asleep");
    until(LONG, || { tick(); probe::hwnd(Kind::Panel).is_none() && tree().iter().all(|p| p.2 != "msedgewebview2.exe") });
    pump(1000);
    memory("released");
    timed("panel, after the release", Kind::Panel);
    web::hide(Kind::Panel);
    web::shutdown();
}
