//! "Start when I sign in to Windows": the entry in HKCU\...\Run that the installer makes.
//!
//! The installer writes it at every install and update. Before, it so turned the start on again for a user who had
//! turned it off. The user's "off" is written down in a value of its own now, which the installer reads.

use windows::{
    core::{HSTRING, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, WAIT_ABANDONED, WAIT_OBJECT_0, WIN32_ERROR},
        System::Registry::{RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_BINARY, REG_DWORD, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ},
        System::Threading::{CreateMutexW, WaitForSingleObject},
    },
};

const NAME: &str = "CloudSync";
/// The entry starts the app with this, so that it can tell such a start from one by the user. (Older versions ignore it.)
pub const BY_WINDOWS: &str = "--started-by-windows";
/// The installer starts the app with this after an update: it comes back quietly, and says once that it is a new version.
pub const AFTER_UPDATE: &str = "--after-update";

/// One copy of the app at a time. true: this one is it. false: another one runs, and `show` has asked it to show itself.
///
/// One that is just quitting can't be asked any more. It is waited for, 15 s at most, and then this one starts. Before, a
/// start right after "Quit" only opened the folder, and nothing was running after it.
pub fn only_one(name: PCWSTR, show: impl Fn() -> bool) -> bool {
    unsafe {
        let Ok(m) = CreateMutexW(None, true, name) else { return true };
        let mine = GetLastError() != ERROR_ALREADY_EXISTS
            || (0..75).find_map(|_| if show() { Some(false) } else { [WAIT_OBJECT_0, WAIT_ABANDONED].contains(&WaitForSingleObject(m, 200)).then_some(true) }).unwrap_or(false);
        if !mine {
            let _ = CloseHandle(m);
        }
        mine // (the handle stays open for as long as the app runs)
    }
}

/// A key below HKCU. (Tests have keys of their own, never those of the installed app.)
fn key(which: &str) -> HSTRING {
    if cfg!(test) {
        format!(r"Software\CloudSyncTest\{}\{which}", std::process::id()).into()
    } else {
        match which {
            "Run" => r"Software\Microsoft\Windows\CurrentVersion\Run".into(),
            // Where Windows notes what was turned off in the Task Manager or in Settings.
            "Approved" => r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run".into(),
            _ => r"Software\CloudSync".into(), // read by the installer
        }
    }
}

const CHOICE: &str = "StartAtLogin";

fn done(r: WIN32_ERROR) -> anyhow::Result<()> {
    match r {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()), // (nothing to delete)
        r => Ok(r.ok()?),
    }
}

fn has_entry() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, &key("Run"), &HSTRING::from(NAME), RRF_RT_REG_SZ, None, None, None) }.is_ok()
}

/// Turned off in the Task Manager: the first byte is odd.
fn refused_by_windows() -> bool {
    let mut data = [0u8; 64];
    let mut len = data.len() as u32;
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, &key("Approved"), &HSTRING::from(NAME), RRF_RT_REG_BINARY, None, Some(data.as_mut_ptr().cast()), Some(&mut len)) };
    r.is_ok() && len > 0 && data[0] & 1 == 1
}

pub fn is_on() -> bool {
    has_entry() && !refused_by_windows()
}

pub fn set(on: bool) -> anyhow::Result<()> {
    let name = HSTRING::from(NAME);
    let write = |which: &str, name: &HSTRING, kind: u32, data: &[u8]| unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, &key(which), name, kind, Some(data.as_ptr().cast()), data.len() as u32)
    };
    let delete = |which: &str| unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &key(which), PCWSTR(name.as_ptr())) };
    // The choice first: when only that works, the installer still does what the user wants.
    done(write("App", &HSTRING::from(CHOICE), REG_DWORD.0, &(on as u32).to_le_bytes()))?;
    if on {
        let exe = format!("\"{}\" {BY_WINDOWS}\0", std::env::current_exe()?.display());
        let data: Vec<u8> = exe.encode_utf16().flat_map(u16::to_le_bytes).collect();
        done(write("Run", &name, REG_SZ.0, &data))?;
        if refused_by_windows() {
            done(write("Approved", &name, REG_BINARY.0, &[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]))?;
        }
        Ok(())
    } else {
        done(delete("Run"))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use windows::Win32::System::Registry::{RegDeleteTreeW, RRF_RT_REG_DWORD};

    /// The registry keys of this test process go when this does.
    pub struct Clean;
    impl Drop for Clean {
        fn drop(&mut self) {
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(format!(r"Software\CloudSyncTest\{}", std::process::id())));
                // (Goes only when no other test has a key in it.)
                let _ = windows::Win32::System::Registry::RegDeleteKeyW(HKEY_CURRENT_USER, windows::core::w!(r"Software\CloudSyncTest"));
            }
        }
    }

    /// One test at a time uses them.
    pub static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// What the installer reads: None when the user never chose.
    pub fn choice() -> Option<u32> {
        let (mut v, mut len) = (0u32, 4u32);
        let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, &key("App"), &HSTRING::from(CHOICE), RRF_RT_REG_DWORD, None, Some((&raw mut v).cast()), Some(&mut len)) };
        r.is_ok().then_some(v)
    }

    #[test]
    fn it_is_turned_on_and_off_and_the_choice_is_written_down() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let _clean = Clean;
        assert!(key("Run").to_string().starts_with(r"Software\CloudSyncTest\"), "never the real entry");
        assert_eq!((is_on(), choice()), (false, None));
        set(true).unwrap();
        assert_eq!((is_on(), choice()), (true, Some(1)));
        // Turned off in the Task Manager: Windows keeps the entry and notes it elsewhere.
        let off = [3u8, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
        done(unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &key("Approved"), &HSTRING::from(NAME), REG_BINARY.0, Some(off.as_ptr().cast()), 12) }).unwrap();
        assert!(has_entry() && !is_on());
        set(true).unwrap();
        assert!(is_on(), "turned on here, it is on");
        set(false).unwrap();
        set(false).unwrap();
        assert_eq!((is_on(), choice()), (false, Some(0)));
    }

    #[test]
    fn a_start_while_another_one_quits_waits_for_it() {
        use std::{sync::mpsc, thread, time::Duration};
        let name = HSTRING::from(format!(r"Local\CloudSyncTest{}", std::process::id()));
        let (name2, (has, wait), (go, end)) = (name.clone(), mpsc::channel(), mpsc::channel::<()>());
        // (A mutex belongs to a thread: this one stands in for the app that runs.)
        let first = thread::spawn(move || {
            assert!(only_one(PCWSTR(name2.as_ptr()), || panic!("nobody else is there")));
            has.send(()).unwrap();
            let _ = end.recv();
            thread::sleep(Duration::from_millis(500));
        });
        wait.recv().unwrap();
        assert!(!only_one(PCWSTR(name.as_ptr()), || true), "it runs, and shows itself");
        // It quits: its window is gone, and it still writes down what waits.
        go.send(()).unwrap();
        assert!(only_one(PCWSTR(name.as_ptr()), || false), "this one takes its place");
        first.join().unwrap();
    }

    /// The installer has no test of its own: it must read the very value that is written here.
    #[test]
    fn the_installer_reads_the_choice() {
        let nsi = include_str!("../installer/installer.nsi");
        assert!(nsi.contains(r#"ReadRegDWORD $R4 HKCU "Software\CloudSync" "StartAtLogin""#));
        let run = nsi.find(r#"WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run""#).unwrap();
        assert!(nsi[..run].trim_end().ends_with(r#"${If} $R4 != "0""#));
        let entry = format!(r#""CloudSync" '"$INSTDIR\CloudSync.exe" {BY_WINDOWS}'"#);
        assert!(nsi[run..].lines().next().unwrap().ends_with(&entry), "the same entry as the one that is written here");
    }
}
