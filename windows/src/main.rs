#![cfg_attr(windows, windows_subsystem = "windows")]
//! Cloud Sync for Windows: the Nextcloud account in File Explorer, files downloaded when opened,
//! changes synced both ways. Counterpart of the macOS app (File Provider).

mod auto_update;
mod blocklist;
mod census;
mod config;
mod control;
mod dav;
#[cfg(test)]
mod fake;
mod feed;
mod github;
mod lanes;
mod names;
mod plain;
mod prefs;
mod progress;
mod propfind;
mod queue;
mod store;
mod update;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod engine;
#[cfg(windows)]
mod listing;
#[cfg(windows)]
mod startup;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod ui_api;
#[cfg(windows)]
mod updater;
#[cfg(windows)]
mod watch;

#[cfg(windows)]
fn main() {
    use windows::core::w;
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--unregister") {
        app::unregister_all();
        return;
    }
    ui::dpi_aware();
    let after_update = args.iter().any(|a| a == startup::AFTER_UPDATE);
    let quiet = after_update || args.iter().any(|a| a == startup::BY_WINDOWS);
    // One copy at a time: a second launch asks the first one to show itself. (Not when nobody asked for the app.)
    if !startup::only_one(w!("Local\\CloudSyncSingleInstance"), || if quiet { tray::running(tray::CLASS).is_some() } else { tray::open_running() }) {
        return;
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
    tray::on_quit(app::quit);
    tray::on_check(updater::check_now);
    app::start();
    updater::start(after_update);
    if let Err(e) = tray::run(tray::CLASS, quiet) {
        config::log(format!("tray failed: {e}"));
    }
    app::quit();
    config::log("quit");
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Cloud Sync for Windows: build with --target x86_64-pc-windows-gnu");
}
