//! Shows the windows of Cloud Sync with made-up data. It has a name, window classes and a data folder of its own, and
//! holds none of the app's engine, updater, registry or password code, so it can run beside the installed app.
//!
//!   cargo run --features preview --bin cloudsync-preview              a tray icon to click (state: "attention")
//!   ... -- show paused                                                the same with another state
//!   ... -- menu                                                       as on a PC without WebView2
//!   ... -- shots <folder>                                             pictures of every window and state
//!   ... -- check                                                      tries the page: hostile names, keys, buttons
//!   ... -- tray                                                       tries the icon: clicks, a new taskbar, the end of Windows
//!   ... -- menus <folder>                                             pictures of the two native menus (on the screen, 1 s)
//!   ... -- update-box                                                 "Update now?" with a window open (on the screen, 3 s)
//!   ... -- measure                                                    opening times and memory
#![cfg(windows)]
#![allow(dead_code)]

mod config {
    //! In place of src/config.rs: a data folder under %TEMP%, or CLOUDSYNC_PREVIEW_DATA.
    use std::path::PathBuf;
    pub fn data_dir() -> PathBuf {
        let d = std::env::var_os("CLOUDSYNC_PREVIEW_DATA").map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("CloudSyncPreview"));
        let _ = std::fs::create_dir_all(&d);
        d
    }
    pub fn log(s: impl AsRef<str>) {
        println!("log: {}", s.as_ref());
    }
}
#[path = "../src/tray.rs"]
mod tray;
#[path = "../src/ui/mod.rs"]
mod ui;
mod ui_api;

mod drive;

fn main() {
    ui::dpi_aware();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str);
    match arg(0).unwrap_or("show") {
        "shots" => drive::shots(std::path::Path::new(arg(1).expect("a folder"))),
        "check" => drive::check(),
        "tray" => drive::tray(),
        "menus" => drive::menus(std::path::Path::new(arg(1).expect("a folder"))),
        "update-box" => drive::update_box(),
        "measure" => drive::measure(arg(1) == Some("visible")),
        "menu" => {
            ui::web::OPTIONS.with(|o| o.borrow_mut().missing = true);
            tray::run(windows::core::w!("CloudSyncPreviewTray"), false).unwrap();
        }
        _ => {
            ui_api::set_scene(arg(1).unwrap_or("attention"));
            tray::run(windows::core::w!("CloudSyncPreviewTray"), false).unwrap();
        }
    }
}
