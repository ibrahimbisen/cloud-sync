//! A message box of a thread that has no window: the updater's "Update now?". Windows can refuse to bring it to the front
//! while the user works in another program (the "foreground lock"; how strict it is, is a setting of the PC). Then it stays
//! behind, and its button in the taskbar flashes until the user goes there, and a message at the tray icon says what is
//! asked; a click on that opens the box.
//!
//! Before, nothing showed that a question waits, and the update with it.

use std::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicIsize, Ordering},
};

use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::*,
    },
};

use super::wide;
use crate::{config, tray};

/// So long the box has to come to the front by itself.
const LOOK_AFTER_MS: u32 = 700;

/// The box that is open and was not in front.
static BEHIND: AtomicIsize = AtomicIsize::new(0);

struct Asked {
    /// Other words on the buttons Yes and No.
    buttons: Option<[Vec<u16>; 2]>,
    /// For the message at the tray icon: its title and text.
    notice: (String, String),
}

thread_local! {
    static ASKED: RefCell<Option<Asked>> = const { RefCell::new(None) };
    static HOOK: Cell<HHOOK> = Cell::default();
    static BOX: Cell<HWND> = Cell::default();
}

/// Shows the box and waits for the answer. `buttons`: Yes and No with other words on them.
pub fn show(text: &str, title: &str, style: MESSAGEBOX_STYLE, buttons: Option<[&str; 2]>, notice: (&str, &str)) -> MESSAGEBOX_RESULT {
    ASKED.set(Some(Asked { buttons: buttons.map(|b| b.map(wide)), notice: (notice.0.into(), notice.1.into()) }));
    let (text, title) = (wide(text), wide(title));
    // (A test must not take the front from what the user of the PC does.)
    let front = if cfg!(test) { MESSAGEBOX_STYLE(0) } else { MB_SETFOREGROUND | MB_TOPMOST };
    unsafe {
        HOOK.set(SetWindowsHookExW(WH_CBT, Some(created), None, GetCurrentThreadId()).unwrap_or_default());
        let timer = SetTimer(None, 0, LOOK_AFTER_MS, Some(look)); // (the box's own loop runs it)
        let answer = MessageBoxW(None, PCWSTR(text.as_ptr()), PCWSTR(title.as_ptr()), style | front);
        let _ = KillTimer(None, timer);
        unhook();
        BOX.take();
        if BEHIND.swap(0, Ordering::SeqCst) != 0 {
            tray::notice("", ""); // it has its answer: the message goes
        }
        answer
    }
}

unsafe fn unhook() {
    let h = HOOK.take();
    if !h.is_invalid() {
        let _ = UnhookWindowsHookEx(h);
    }
}

/// The box is about to be shown.
unsafe extern "system" fn created(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HCBT_ACTIVATE as i32 {
        let hwnd = HWND(wparam.0 as *mut _);
        BOX.set(hwnd);
        ASKED.with_borrow(|a| {
            if let Some([yes, no]) = a.as_ref().and_then(|a| a.buttons.as_ref()) {
                let _ = SetDlgItemTextW(hwnd, IDYES.0, PCWSTR(yes.as_ptr()));
                let _ = SetDlgItemTextW(hwnd, IDNO.0, PCWSTR(no.as_ptr()));
            }
        });
        #[cfg(test)]
        let _ = SetWindowPos(hwnd, None, -30_000, 0, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        unhook();
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Once, a moment after the box came: is it where the user sees it?
unsafe extern "system" fn look(_: HWND, _: u32, timer: usize, _: u32) {
    let hwnd = BOX.get();
    if hwnd.is_invalid() {
        return; // (not there yet)
    }
    let _ = KillTimer(None, timer);
    // (The test is about a box that is behind. Beside another test that opens a window, Windows can put it in front.)
    if GetForegroundWindow() == hwnd && !cfg!(test) {
        return;
    }
    BEHIND.store(hwnd.0 as isize, Ordering::SeqCst);
    config::log("the question did not come to the front: its button in the taskbar flashes, and the tray icon says so");
    let _ = FlashWindowEx(&FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG, // until it is in front
        uCount: 0,
        dwTimeout: 0,
    });
    if let Some(n) = ASKED.with_borrow(|a| a.as_ref().map(|a| a.notice.clone())) {
        tray::notice(&n.0, &n.1);
    }
}

/// The user clicked the message at the tray icon: Windows allows it now.
pub fn to_front() {
    let hwnd = HWND(BEHIND.load(Ordering::SeqCst) as *mut _);
    if !hwnd.is_invalid() {
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn until(done: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        done()
    }

    /// The box of the test counts as one that is behind (see `look`). Whether it is, the preview's check `update-box` looks at.
    #[test]
    fn a_question_that_stays_behind_is_told_at_the_tray_icon() {
        for (answer, yes) in [(IDYES, true), (IDNO, false)] {
            let asks = std::thread::spawn(|| {
                show("Update now? (A test.)", "Cloud Sync unit test", MB_YESNO, Some(["Update", "Later"]), ("9.9.9 is available", "Click here to answer.")) == IDYES
            });
            assert!(until(|| BEHIND.load(Ordering::SeqCst) != 0), "nobody saw that it is not in front");
            assert!(until(|| tray::noticed() == ("9.9.9 is available".into(), "Click here to answer.".into())), "{:?}", tray::noticed());
            let hwnd = HWND(BEHIND.load(Ordering::SeqCst) as *mut _);
            let mut words = [0u16; 32];
            let words = [IDYES, IDNO].map(|id| unsafe {
                let n = GetDlgItemTextW(hwnd, id.0, &mut words);
                String::from_utf16_lossy(&words[..n as usize])
            });
            assert_eq!(words, ["Update", "Later"]);
            unsafe { PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(answer.0 as usize), LPARAM(0)).unwrap() };
            assert_eq!(asks.join().unwrap(), yes);
            assert_eq!(BEHIND.load(Ordering::SeqCst), 0);
            assert_eq!(tray::noticed(), Default::default(), "the message goes with the box");
        }
    }
}
