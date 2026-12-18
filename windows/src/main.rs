#![cfg_attr(windows, windows_subsystem = "windows")]
//! Cloud Sync for Windows: the Nextcloud account in File Explorer, files downloaded when opened,
//! changes synced both ways. Counterpart of the macOS app (File Provider).

mod blocklist;
mod census;
mod config;
mod dav;
#[cfg(test)]
mod fake;
mod github;
mod names;
mod propfind;
mod queue;
mod store;
mod update;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod engine;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod updater;

#[cfg(windows)]
fn main() {
    use windows::{
        core::w,
        Win32::{Foundation::ERROR_ALREADY_EXISTS, Foundation::GetLastError, System::Threading::CreateMutexW},
    };
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--unregister") {
        app::unregister_all();
        return;
    }
    // One copy at a time: a second launch just opens the folder.
    unsafe {
        let m = CreateMutexW(None, true, w!("Local\\CloudSyncSingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            tray::open_path(&config::sync_root());
            return;
        }
        std::mem::forget(m);
    }
    std::panic::set_hook(Box::new(|p| config::log(format!("crash: {p}"))));
    config::log(format!("Cloud Sync {} starting", config::VERSION));
    if !cloud_filter::root::is_supported().unwrap_or(false) {
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::MessageBoxW(
                None,
                w!("Cloud Sync needs Windows 10 (version 1709) or later, on an NTFS drive."),
                w!("Cloud Sync"),
                windows::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
            );
        }
        return;
    }
    app::start();
    updater::start();
    if let Err(e) = tray::run() {
        config::log(format!("tray failed: {e}"));
    }
    config::log("quit");
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Cloud Sync for Windows: build with --target x86_64-pc-windows-gnu");
}
