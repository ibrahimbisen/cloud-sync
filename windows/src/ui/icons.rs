//! The tray icon of each state. The .ico files are built into the exe; res/make_tray_icons.py draws them.

use windows::Win32::UI::WindowsAndMessaging::{CreateIconFromResourceEx, HICON, LR_DEFAULTCOLOR};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Ok,
    Sync,
    Pause,
    Offline,
    Attention,
}

/// Which icon stands for `phase` and `status` of the contract. What it does not know looks like "needs attention"
/// rather than like "all good".
pub fn of(phase: &str, status: &str) -> Icon {
    match (phase, status) {
        ("running", "upToDate") => Icon::Ok,
        ("running", "syncing" | "checking") | ("starting" | "signingOut", _) => Icon::Sync,
        ("running", "paused") => Icon::Pause,
        ("running", "offline") | ("signedOut" | "signingIn", _) => Icon::Offline, // (not connected to anything)
        _ => Icon::Attention,
    }
}

/// `dark`: for a dark taskbar.
pub fn file(icon: Icon, dark: bool) -> &'static [u8] {
    macro_rules! ico {
        ($name:literal) => {
            if dark { include_bytes!(concat!("../../res/tray/", $name, "-dark.ico")) } else { include_bytes!(concat!("../../res/tray/", $name, "-light.ico")) }
        };
    }
    match icon {
        Icon::Ok => ico!("ok"),
        Icon::Sync => ico!("sync"),
        Icon::Pause => ico!("pause"),
        Icon::Offline => ico!("offline"),
        Icon::Attention => ico!("attention"),
    }
}

/// The picture of an .ico file for `size` pixels: that size, or else the next larger one.
fn image(ico: &[u8], size: u32) -> Option<(u32, &[u8])> {
    let u16_at = |i: usize| Some(u16::from_le_bytes(ico.get(i..i + 2)?.try_into().ok()?) as usize);
    let u32_at = |i: usize| Some(u32::from_le_bytes(ico.get(i..i + 4)?.try_into().ok()?) as usize);
    let mut all = Vec::new();
    for i in 0..u16_at(4)? {
        let e = 6 + 16 * i;
        let (len, at) = (u32_at(e + 8)?, u32_at(e + 12)?);
        let px = match *ico.get(e)? { 0 => 256, n => u32::from(n) };
        all.push((px, ico.get(at..at.checked_add(len)?)?));
    }
    all.sort_by_key(|(px, _)| *px);
    all.iter().find(|(px, _)| *px >= size).or(all.last()).copied()
}

/// The caller destroys it (`DestroyIcon`).
pub fn load(icon: Icon, dark: bool, size: u32) -> Option<HICON> {
    let (_, png) = image(file(icon, dark), size)?;
    unsafe { CreateIconFromResourceEx(png, true, 0x0003_0000, size as i32, size as i32, LR_DEFAULTCOLOR).ok() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;

    const ALL: [Icon; 5] = [Icon::Ok, Icon::Sync, Icon::Pause, Icon::Offline, Icon::Attention];

    #[test]
    fn every_state_has_its_icon() {
        for (status, icon) in [
            ("upToDate", Icon::Ok),
            ("syncing", Icon::Sync),
            ("checking", Icon::Sync),
            ("paused", Icon::Pause),
            ("offline", Icon::Offline),
            ("attention", Icon::Attention),
            ("something new", Icon::Attention),
        ] {
            assert_eq!(of("running", status), icon, "{status}");
        }
        for (phase, icon) in [
            ("signedOut", Icon::Offline),
            ("signingIn", Icon::Offline),
            ("starting", Icon::Sync),
            ("signingOut", Icon::Sync),
            ("error", Icon::Attention),
            ("", Icon::Attention),
        ] {
            assert_eq!(of(phase, "upToDate"), icon, "{phase}"); // never "all good" when nothing is running
        }
    }

    #[test]
    fn the_files_have_every_size_and_windows_takes_them() {
        for icon in ALL {
            for dark in [false, true] {
                // 100, 125, 150, 175 and 200 percent.
                for size in [16, 20, 24, 28, 32] {
                    let (px, png) = image(file(icon, dark), size).unwrap();
                    assert_eq!(px, size);
                    assert!(png.starts_with(b"\x89PNG"));
                    let h = load(icon, dark, size).expect("an icon");
                    unsafe { DestroyIcon(h).unwrap() };
                }
                assert_eq!(image(file(icon, dark), 36).unwrap().0, 40);
                assert_eq!(image(file(icon, dark), 200).unwrap().0, 48);
            }
        }
    }

    #[test]
    fn all_icons_differ() {
        let mut seen = std::collections::HashSet::new();
        for icon in ALL {
            for dark in [false, true] {
                assert!(seen.insert(image(file(icon, dark), 16).unwrap().1));
            }
        }
    }

    #[test]
    fn a_broken_file_is_no_crash() {
        let f = file(Icon::Ok, true);
        for n in 0..200 {
            let _ = image(&f[..n], 16);
        }
    }
}
