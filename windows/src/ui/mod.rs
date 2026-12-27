//! The windows of the app: tray panel, settings, sign-in. They show `ui_api::state()` and send `ui_api::command()`;
//! nothing here knows the engine. Both are used as JSON, as the contract describes them.

pub mod assets;
pub mod icons;
pub mod message;
pub mod placement;
pub mod question;

// The WebView2 loader is linked into the exe only with Microsoft's tools. A MinGW build has no windows, only the menu.
#[cfg(target_env = "msvc")]
#[path = "web.rs"]
pub mod web;
#[cfg(not(target_env = "msvc"))]
#[path = "no_web.rs"]
pub mod web;

use serde_json::Value;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::HWND,
        Graphics::Gdi::{GetSysColor, COLOR_WINDOW},
        System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
            WindowsAndMessaging::{
                SystemParametersInfoW, TrackPopupMenu, HMENU, SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, TPM_NONOTIFY, TPM_RETURNCMD,
                TPM_RIGHTBUTTON,
            },
        },
    },
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Panel,
    Settings,
    SignIn,
}

/// The sign-in is being renewed in the browser, while the app goes on running.
pub fn signing_in_again(state: &Value) -> bool {
    state["phase"] == "running" && state["signingInAgain"] == true
}

/// Control and text-direction characters can make "exe.gpj" out of "gpj.exe": they are shown as a box instead. The
/// page does the same (`clean` in ui/app.js). A line break stays.
pub fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() && c != '\n' || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { '\u{fffd}' } else { c }).collect()
}

/// The state as the page gets it.
pub fn state() -> Value {
    serde_json::to_value(crate::ui_api::state()).unwrap_or_default()
}

/// Runs a command that `message::check` has let through (or that this app wrote itself).
pub fn command(cmd: Value) -> Result<Option<String>, String> {
    let name = cmd["cmd"].as_str().unwrap_or_default().to_string();
    match serde_json::from_value(cmd) {
        Ok(c) => crate::ui_api::command(c),
        Err(e) => {
            crate::config::log(format!("window: command {name} not understood: {e}"));
            Err("This version of Cloud Sync can't do that.".into())
        }
    }
}

/// Sharp windows on every monitor. Before the first window.
pub fn dpi_aware() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn user_dword(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let (mut v, mut len) = (0u32, 4u32);
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut len)) };
    r.is_ok().then_some(v)
}

/// "Text size" in the Windows settings: 1.0 to 2.25.
pub fn text_scale() -> f64 {
    let v = user_dword(w!("Software\\Microsoft\\Accessibility"), w!("TextScaleFactor")).unwrap_or(100);
    f64::from(v.clamp(100, 225)) / 100.0
}

pub fn high_contrast() -> bool {
    let mut hc = HIGHCONTRASTW { cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
    unsafe {
        SystemParametersInfoW(SPI_GETHIGHCONTRAST, hc.cbSize, Some(&mut hc as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).is_ok()
            && hc.dwFlags.contains(HCF_HIGHCONTRASTON)
    }
}

fn dark(name: PCWSTR) -> bool {
    if high_contrast() {
        let c = unsafe { GetSysColor(COLOR_WINDOW) };
        return (c & 0xff) + (c >> 8 & 0xff) + (c >> 16 & 0xff) < 384;
    }
    user_dword(w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"), name) == Some(0)
}

pub fn dark_windows() -> bool {
    dark(w!("AppsUseLightTheme"))
}

pub fn dark_taskbar() -> bool {
    dark(w!("SystemUsesLightTheme"))
}

/// Native menus as dark as the windows, when the user has chosen dark. Windows has no documented call for it; the one
/// that its own programs and the browsers use is there since version 1903. Without it the menus stay light.
pub fn dark_menus() {
    use windows::{core::PCSTR, Win32::System::{LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32}, Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ}}};
    const SET_PREFERRED_APP_MODE: usize = 135;
    const ALLOW_DARK: i32 = 1;
    unsafe {
        let (mut build, mut len) = ([0u16; 16], 32u32);
        let key = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
        let r = RegGetValueW(HKEY_LOCAL_MACHINE, key, w!("CurrentBuildNumber"), RRF_RT_REG_SZ, None, Some(build.as_mut_ptr().cast()), Some(&mut len));
        let build: u32 = String::from_utf16_lossy(&build).trim_end_matches('\0').parse().unwrap_or(0);
        if r.is_err() || build < 18362 {
            return; // (before 1903 the same number was another function)
        }
        let Ok(lib) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else { return };
        if let Some(f) = GetProcAddress(lib, PCSTR(SET_PREFERRED_APP_MODE as *const u8)) {
            let f: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            f(ALLOW_DARK);
        }
    }
}

/// Shows a native menu and returns the chosen id, 0 for none.
pub fn track(menu: HMENU, x: i32, y: i32, owner: HWND) -> usize {
    unsafe { TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY, x, y, Some(0), owner, None).0 as usize }
}

#[cfg(all(test, target_env = "msvc"))]
mod page_test;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_can_not_turn_its_direction() {
        assert_eq!(clean("a\u{202e}b\tc\u{2066}d\ne"), "a\u{fffd}b\u{fffd}c\u{fffd}d\ne");
        assert_eq!(clean("\u{5e9}\u{5dc}\u{5d5}\u{5dd} \u{1f3d7}.pdf"), "\u{5e9}\u{5dc}\u{5d5}\u{5dd} \u{1f3d7}.pdf"); // (a Hebrew name stays)
    }

    /// What the page relies on, whatever the engine is doing. (Also a check of a new ui_api.rs against the contract.)
    #[test]
    fn the_state_is_as_in_the_contract() {
        let s = state();
        assert!(!s["server"].as_str().unwrap().is_empty(), "also when signed out");
        let text = |k: &str| s[k].as_str().unwrap_or_else(|| panic!("{k} is not a text")).to_string();
        for k in ["title", "subtitle", "folder", "version", "server"] {
            text(k);
        }
        assert!(["signedOut", "signingIn", "starting", "running", "signingOut", "error"].contains(&text("phase").as_str()));
        assert!(["upToDate", "syncing", "checking", "paused", "offline", "attention"].contains(&text("status").as_str()));
        for k in ["transfers", "waiting", "recent", "problems"] {
            assert!(s[k].is_array(), "{k}");
        }
        for (k, fields) in [
            ("", &["account", "lastCheck", "waitingCount"][..]),
            ("pause", &["on", "until"]),
            ("progress", &["filesLeft", "bytesDone", "bytesTotal", "upBps", "downBps", "secondsLeft"]),
            ("settings", &["startAtLogin", "autoUpdate", "uploadLimit", "downloadLimit", "blocked"]),
            ("update", &["state", "version", "checkedAt", "text"]),
        ] {
            let map = if k.is_empty() { &s } else { &s[k] }.as_object().unwrap_or_else(|| panic!("{k} is not an object"));
            for f in fields {
                assert!(map.contains_key(*f), "{k}.{f} is missing");
            }
        }
        assert!(s["signingInAgain"].is_boolean() && s["pause"]["on"].is_boolean() && s["settings"]["blocked"].is_array() && s["waitingCount"].is_u64());
        for b in s["settings"]["blocked"].as_array().unwrap() {
            assert!(b["pattern"].is_string() && b["isDefault"].is_boolean());
        }
    }
}
