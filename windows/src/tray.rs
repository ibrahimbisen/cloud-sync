//! Notification-area (tray) icon and its menu: the Windows counterpart of the Mac menu bar item.

use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NOTIFYICONDATAW,
            },
            WindowsAndMessaging::*,
        },
    },
};

use crate::{app, config};

const WM_TRAY: u32 = WM_APP + 1;
const ID_OPEN: usize = 10;
const ID_WEB: usize = 11;
const ID_SYNC: usize = 12;
const ID_LOG: usize = 13;
const ID_SIGNOUT: usize = 14;
const ID_QUIT: usize = 15;
const ID_SIGNIN: usize = 16;
const ID_BLOCK: usize = 17;
const ID_UPDATE: usize = 18;
/// Posted by the updater: quit so the installer can replace CloudSync.exe.
const WM_QUIT_FOR_UPDATE: u32 = WM_APP + 2;

static TRAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Quits the app from any thread (the updater, after starting the installer).
pub fn request_quit() {
    let h = TRAY_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if h == 0 {
        app::quit();
        std::process::exit(0);
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(h as *mut _)), WM_QUIT_FOR_UPDATE, WPARAM(0), LPARAM(0));
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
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

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        ..Default::default()
    };
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        nid.hIcon = LoadIconW(Some(inst.into()), PCWSTR(1 as _))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default();
    }
    nid
}

fn set_tip(nid: &mut NOTIFYICONDATAW) {
    let (title, sub) = app::status_lines();
    let text = if sub.is_empty() { format!("Cloud Sync — {title}") } else { format!("Cloud Sync — {title}\n{sub}") };
    let w: Vec<u16> = text.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip = [0; 128];
    nid.szTip[..w.len()].copy_from_slice(&w);
}

fn show_menu(hwnd: HWND) {
    let (title, sub) = app::status_lines();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let item = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            let t = wide(text);
            let _ = AppendMenuW(menu, flags, id, PCWSTR(t.as_ptr()));
        };
        item(MF_STRING | MF_GRAYED, 1, &title);
        if !sub.is_empty() {
            item(MF_STRING | MF_GRAYED, 2, &sub);
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        if app::signing_in_url().is_some() {
            item(MF_STRING, ID_SIGNIN, "Open the Sign-In Page Again");
        } else if app::is_signed_out() {
            item(MF_STRING, ID_SIGNIN, "Sign In…");
        } else {
            item(MF_STRING, ID_OPEN, "Open Cloud Sync Folder");
            item(MF_STRING, ID_WEB, "Open in Browser");
            item(MF_STRING, ID_SYNC, "Sync Now");
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        item(MF_STRING, ID_BLOCK, "Blocked Files…");
        item(MF_STRING, ID_LOG, "Show Log");
        item(MF_STRING, ID_UPDATE, "Check for Updates…");
        if !app::is_signed_out() && app::signing_in_url().is_none() {
            item(MF_STRING, ID_SIGNOUT, "Sign Out…");
        }
        item(MF_STRING, ID_QUIT, "Quit Cloud Sync");

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY, pt.x, pt.y, Some(0), hwnd, None);
        let _ = DestroyMenu(menu);
        handle_command(hwnd, cmd.0 as usize);
    }
}

fn handle_command(hwnd: HWND, cmd: usize) {
    match cmd {
        ID_OPEN => open_path(&config::sync_root()),
        ID_WEB => open_url(&format!("{}/apps/files", config::server_url())),
        ID_SYNC => app::sync_now(),
        ID_LOG => open_path(&config::data_dir().join("log.txt")),
        ID_BLOCK => open_path(&config::data_dir().join("blocklist.txt")),
        ID_UPDATE => crate::updater::check_now(),
        ID_SIGNIN => match app::signing_in_url() {
            Some(u) => open_url(&u),
            None => app::start(),
        },
        ID_SIGNOUT => unsafe {
            let r = MessageBoxW(
                Some(hwnd),
                w!("Sign out of Cloud Sync on this PC?\n\nFiles that are only in the cloud disappear from the Cloud Sync folder. Everything stays on the server."),
                w!("Cloud Sync"),
                MB_OKCANCEL | MB_ICONQUESTION,
            );
            if r == IDOK {
                std::thread::spawn(app::sign_out);
            }
        },
        ID_QUIT => unsafe {
            app::quit();
            let mut nid = icon_data(hwnd);
            let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);
            PostQuitMessage(0);
        },
        _ => {}
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TRAY => {
                let ev = (lparam.0 & 0xffff) as u32;
                if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP || ev == WM_CONTEXTMENU {
                    show_menu(hwnd);
                } else if ev == WM_LBUTTONDBLCLK {
                    open_path(&config::sync_root());
                }
                LRESULT(0)
            }
            WM_QUIT_FOR_UPDATE => {
                crate::logf!("quitting for the update");
                handle_command(hwnd, ID_QUIT);
                LRESULT(0)
            }
            WM_TIMER => {
                let mut nid = icon_data(hwnd);
                set_tip(&mut nid);
                let _ = Shell_NotifyIconW(NIM_MODIFY, &mut nid);
                LRESULT(0)
            }
            _ => {
                // Explorer restarted: put the icon back.
                if msg == RegisterWindowMessageW(w!("TaskbarCreated")) {
                    let mut nid = icon_data(hwnd);
                    set_tip(&mut nid);
                    let _ = Shell_NotifyIconW(NIM_ADD, &mut nid);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    }
}

/// Runs the tray until "Quit".
pub fn run() -> anyhow::Result<()> {
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let class = w!("CloudSyncTray");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Cloud Sync"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(inst.into()),
            None,
        )?;
        TRAY_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::SeqCst);
        let mut nid = icon_data(hwnd);
        set_tip(&mut nid);
        let _ = Shell_NotifyIconW(NIM_ADD, &mut nid);
        SetTimer(Some(hwnd), 1, 2000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}
