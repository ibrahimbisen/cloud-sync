//! Made-up data for every state of the contract, for the preview program. No engine, no files, no network.
#![allow(dead_code)]

use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub user: String,
    pub display_name: Option<String>,
    pub server: Option<String>,
}
#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Pause {
    pub on: bool,
    pub until: Option<i64>,
}
#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub files_left: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub up_bps: u64,
    pub down_bps: u64,
    pub seconds_left: Option<u64>,
}
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    pub id: String,
    pub name: String,
    pub path: String,
    pub direction: &'static str,
    pub done: u64,
    pub total: Option<u64>,
}
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Waiting {
    pub name: String,
    pub path: String,
    pub kind: &'static str,
    pub since: i64,
}
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Recent {
    pub name: String,
    pub path: String,
    pub kind: &'static str,
    pub at: i64,
}
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    pub id: String,
    pub kind: &'static str,
    pub title: String,
    pub text: String,
    pub at: i64,
    pub path: Option<String>,
    pub count: Option<u64>,
    pub action: &'static str,
    pub can_dismiss: bool,
}
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Blocked {
    pub pattern: String,
    pub is_default: bool,
}
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub start_at_login: bool,
    pub auto_update: bool,
    pub upload_limit: u64,
    pub download_limit: u64,
    pub blocked: Vec<Blocked>,
}
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    pub state: &'static str,
    pub version: Option<String>,
    pub checked_at: Option<i64>,
    pub text: Option<String>,
}
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub phase: &'static str,
    pub status: &'static str,
    pub title: String,
    pub subtitle: String,
    pub account: Option<Account>,
    pub server: String,
    pub folder: String,
    pub version: String,
    pub last_check: Option<i64>,
    pub pause: Pause,
    pub progress: Progress,
    pub transfers: Vec<Transfer>,
    pub waiting: Vec<Waiting>,
    pub waiting_count: u64,
    pub recent: Vec<Recent>,
    pub problems: Vec<Problem>,
    pub settings: Settings,
    pub update: Update,
    pub signing_in_again: bool,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "cmd", rename_all = "camelCase")]
pub enum Command {
    SignIn,
    CancelSignIn,
    SignInAgain,
    SignOut { confirmed: bool },
    SyncNow,
    Pause { minutes: Option<f64> },
    Resume,
    OpenFolder,
    OpenWeb,
    OpenLog,
    OpenBlocklistFile,
    ShowItem { path: String },
    Retry { id: String },
    Dismiss { id: String },
    HeldRemovals,
    ApproveRemovals { token: String },
    SetStartAtLogin { on: bool },
    SetAutoUpdate { on: bool },
    SetLimits { upload: u64, download: u64 },
    AddBlocked { pattern: String },
    RemoveBlocked { pattern: String },
    CheckUpdate,
    OpenReleaseNotes,
    Quit,
}

pub const SCENES: [&str; 18] = [
    "upToDate", "syncing", "waiting", "checking", "paused", "offline", "attention", "signingInAgain", "signedOut", "signingIn", "starting", "signingOut", "error", "empty", "hostile", "long", "rtl", "many",
];

/// Names as an attacker, or a careless program, would write them.
pub const HOSTILE: [&str; 7] = [
    "<img src=x onerror=window.pwned=1>.jpg",
    "\"><script>window.pwned=1</script>.txt",
    "&lt;b&gt;bold&lt;/b&gt; &amp; 100%.md",
    "invoice\u{202e}fdp.exe",
    "line one\nline two\r\t.txt",
    "javascript:window.pwned=1",
    "Final_final_presentation_deck_for_the_board_meeting_with_speaker_notes_and_all_the_appendices_🏗️👩‍👩‍👧_version_(2).pptx",
];

struct Fake {
    state: State,
    said: Vec<Command>,
    /// The next command fails with this.
    fail: Option<String>,
}
fn fake() -> std::sync::MutexGuard<'static, Fake> {
    static FAKE: OnceLock<Mutex<Fake>> = OnceLock::new();
    FAKE.get_or_init(|| Mutex::new(Fake { state: scene("attention"), said: Vec::new(), fail: None })).lock().unwrap()
}
pub fn set_scene(name: &str) {
    let mut f = fake();
    f.state = scene(name);
    f.said.clear();
    f.fail = None;
}
pub fn edit(change: impl FnOnce(&mut State)) {
    change(&mut fake().state);
}
pub fn fail_next(text: &str) {
    fake().fail = Some(text.into());
}
pub fn take_said() -> Vec<Command> {
    std::mem::take(&mut fake().said)
}

/// The problem of a conflict has the path of the copy.
pub const COPY: &str = "Budget 2027 (conflict SAM-PC 2026-12-21).xlsx";

fn at(minutes_ago: i64) -> i64 {
    chrono::Utc::now().timestamp() - minutes_ago * 60
}
fn path(name: &str) -> String {
    format!("Projects\\{name}") // (from the sync folder on)
}

pub fn scene(name: &str) -> State {
    const MB: u64 = 1024 * 1024;
    let recent = |list: &[(&str, &'static str, i64)]| -> Vec<Recent> {
        list.iter().map(|(n, k, m)| Recent { name: n.to_string(), path: path(n), kind: k, at: at(*m) }).collect()
    };
    let waiting = |list: &[(&str, &'static str, i64)]| -> Vec<Waiting> {
        list.iter().map(|(n, k, m)| Waiting { name: n.to_string(), path: path(n), kind: k, since: at(*m) }).collect()
    };
    let mut s = State {
        phase: "running",
        status: "upToDate",
        title: "Up to date".into(),
        subtitle: "Checked at 2:14 PM".into(),
        account: Some(Account { user: "sam@example.com".into(), display_name: Some("Sam Rivera".into()), server: Some("cloud.example.com".into()) }),
        server: "cloud.example.com".into(),
        folder: "C:\\Users\\Sam\\Cloud Sync".into(),
        version: "4.5.19".into(),
        last_check: Some(at(1)),
        pause: Pause::default(),
        progress: Progress::default(),
        transfers: vec![],
        waiting: vec![],
        waiting_count: 0,
        recent: recent(&[
            ("Site plan.pdf", "uploaded", 2),
            ("Team offsite schedule.docx", "downloaded", 9),
            ("Quarterly planning workbook with regional forecasts and notes v12 final.xlsx", "uploaded", 26),
            ("Logo pack.zip", "downloaded", 61),
            ("Old draft.txt", "deleted", 75),
            ("Meeting notes.md", "renamed", 190),
            ("Invoice 0142.pdf", "uploaded", 1500),
            ("Budget 2027.xlsx", "conflict", 1700),
        ]),
        problems: vec![],
        settings: Settings {
            start_at_login: true,
            auto_update: true,
            upload_limit: 2 * MB,
            download_limit: 0,
            blocked: [("node_modules", true), ("*.tmp", true), ("~$*", true), ("Projects/**/dist", false), ("Thumbs.db", true)]
                .map(|(p, d)| Blocked { pattern: p.into(), is_default: d })
                .into(),
        },
        update: Update { state: "upToDate", version: None, checked_at: Some(at(12)), text: None },
        signing_in_again: name == "signingInAgain",
    };
    match name {
        "syncing" => {
            s.status = "syncing";
            s.title = "Syncing 14 files".into();
            s.subtitle = "860 MB of 1.4 GB".into();
            s.progress = Progress { files_left: 14, bytes_done: 860 * MB, bytes_total: 1434 * MB, up_bps: 4 * MB + 200_000, down_bps: MB + 100_000, seconds_left: Some(120) };
            let t = |id: &str, n: &str, direction, done: u64, total: Option<u64>| Transfer { id: id.into(), name: n.into(), path: path(n), direction, done, total };
            s.transfers = vec![
                t("1", "Site survey video.mp4", "up", 212 * MB, Some(340 * MB)),
                t("2", "Quarterly planning workbook with regional forecasts and notes v12 final.xlsx", "up", 3 * MB, Some(8 * MB + 400_000)),
                t("3", "Team offsite photos.zip", "down", 96 * MB, None),
            ];
        }
        // An upload that failed and is tried again later; the user has dismissed what was said about it.
        "waiting" => {
            s.status = "syncing";
            s.title = "3 changes waiting".into();
            s.subtitle = "Not on the server yet. Cloud Sync tries again by itself.".into();
            s.waiting = waiting(&[("Floor plan rev C.dwg", "upload", 4), ("Client feedback.docx", "rename", 11), ("Scan 0031.pdf", "delete", 15)]);
            s.waiting_count = 3;
        }
        "checking" => {
            s.status = "checking";
            s.title = "Checking for changes".into();
            s.subtitle = "Looking at 214 items".into();
        }
        "paused" => {
            s.status = "paused";
            s.title = "Paused".into();
            s.subtitle = "Until 4:00 PM".into();
            s.pause = Pause { on: true, until: Some(at(-90)) };
            s.waiting = waiting(&[("Floor plan rev C.dwg", "upload", 4), ("Client feedback.docx", "rename", 11), ("Scan 0031.pdf", "delete", 15)]);
            s.waiting_count = 3;
        }
        "offline" => {
            s.status = "offline";
            s.title = "Offline".into();
            s.subtitle = "Can’t reach the server".into();
            s.waiting = waiting(&[("Floor plan rev C.dwg", "upload", 4), ("Client feedback.docx", "upload", 11)]);
            s.waiting_count = 2;
            s.update.state = "failed";
        }
        "attention" | "signingInAgain" => {
            s.status = "attention";
            (s.title, s.subtitle) = if name == "attention" {
                ("4 things need your attention".into(), "Your sign-in has expired".into())
            } else {
                ("Sign in in your browser".into(), "Waiting for your approval there.".into())
            };
            let p = |id: &str, kind, title: &str, text: &str, ago, path: Option<&str>, count, action, can_dismiss| Problem {
                id: id.into(), kind, title: title.into(), text: text.into(), at: at(ago), path: path.map(self::path), count, action, can_dismiss,
            };
            s.problems = vec![
                p("1", "signIn", "Your sign-in has expired", "Syncing has stopped until you sign in. Your files on this PC are safe.", 22, None, None, "signInAgain", false),
                p("2", "conflict", "Two versions of Budget 2027.xlsx", "It was changed here and online at the same time, so both were kept. The version from this PC is “Budget 2027 (conflict SAM-PC 2026-12-21).xlsx”.", 1300, Some(COPY), None, "showBoth", true),
                p("3", "uploadFailed", "Drone footage north side.mov didn’t upload", "Your online storage is full. This file needs 840 MB and 120 MB is free. Make some space, then try again.", 1600, Some("Drone footage north side.mov"), None, "retry", true),
                p("4", "heldRemovals", "1,284 items were deleted online", "The server no longer has them. Nothing is removed from this PC until you decide.", 1700, None, Some(1284), "reviewRemovals", false),
            ];
        }
        "signedOut" | "signingIn" | "error" => {
            s.phase = match name { "signedOut" => "signedOut", "signingIn" => "signingIn", _ => "error" };
            (s.title, s.subtitle) = match name {
                "signedOut" => ("Signed out".into(), "Sign in to see your files in File Explorer.".into()),
                "signingIn" => ("Sign in in your browser".into(), "Waiting for your approval there.".into()),
                _ => ("Something went wrong".into(), "Cloud Sync can’t move its old folder. Close all programs that use it.".into()),
            };
            s.status = if name == "signingIn" { "checking" } else { "attention" };
            if name != "error" {
                s.account = None;
            }
            s.last_check = None;
            s.recent.clear();
        }
        "starting" | "signingOut" => {
            s.phase = if name == "starting" { "starting" } else { "signingOut" };
            s.status = "checking";
            s.title = if name == "starting" { "Starting…" } else { "Signing out…" }.into();
            s.subtitle.clear();
            s.recent.clear();
        }
        "empty" => {
            s.recent.clear();
            s.settings.blocked.clear();
            s.last_check = None;
            s.subtitle = "Not checked yet".into();
            s.update = Update { state: "idle", version: None, checked_at: None, text: None };
        }
        // One problem with the longest name that Windows takes: the engine's title and text are about it.
        "long" => {
            let name = format!("{}.pdf", "Quarterly_planning_workbook_".repeat(9));
            s.status = "attention";
            (s.title, s.subtitle) = (format!("{name} didn’t upload"), format!("The server did not take it. The reason: {}", "connection reset ".repeat(40)));
            s.problems = vec![Problem {
                id: "1".into(), kind: "uploadFailed", title: s.title.clone(), text: s.subtitle.clone(), at: at(2), path: Some(path(&name)), count: None, action: "retry", can_dismiss: true,
            }];
            s.recent = recent(&[(&name, "uploaded", 1), (&"W".repeat(255), "downloaded", 2), (&"資料".repeat(100), "renamed", 3)]);
            s.settings.blocked = vec![Blocked { pattern: "W".repeat(260), is_default: false }];
            s.account = Some(Account { user: "u".repeat(120), display_name: Some("Maximiliana ".repeat(12)), server: Some("cloud.example.com".into()) });
            s.folder = format!("C:\\Users\\{}\\Cloud Sync", "Sam".repeat(60));
            s.update = Update { state: "failed", version: None, checked_at: None, text: Some(format!("Could not check for updates: {}", "https://api.example.com/".repeat(12))) };
        }
        "rtl" => {
            s.recent = recent(&[("תוכנית עבודה שנתית.pdf", "uploaded", 2), ("תוכנית עבודה שנתית מפורטת לכל המחלקות והסניפים בארץ ובחוץ לארץ.pdf", "uploaded", 3), ("ميزانية المشروع ٢٠٢٧.xlsx", "downloaded", 5), ("Budget תקציב 2027.xlsx", "uploaded", 9)]);
            s.account = Some(Account { user: "sam@example.com".into(), display_name: Some("דנה כהן".into()), server: Some("cloud.example.com".into()) });
        }
        // As much as the engine ever sends, and more.
        "many" => {
            s.status = "attention";
            (s.title, s.subtitle) = ("200 things need your attention".into(), "File 1.pdf didn’t upload".into());
            s.problems = (1..=200).map(|i| Problem {
                id: i.to_string(), kind: "uploadFailed", title: format!("File {i}.pdf didn’t upload"), text: "Your online storage is full.".into(), at: at(i), path: Some(path("x")), count: None, action: "retry", can_dismiss: true,
            }).collect();
            s.recent = (0..50).map(|i| Recent { name: format!("File {i}.pdf"), path: path(&format!("File {i}.pdf")), kind: "uploaded", at: at(i) }).collect();
            s.settings.blocked = (0..2000).map(|i| Blocked { pattern: format!("*.ext{i}"), is_default: false }).collect();
            s.waiting_count = 54_321;
        }
        "hostile" => {
            s.status = "attention";
            s.title = format!("Needs attention {}", HOSTILE[0]);
            s.subtitle = HOSTILE[1].into();
            s.account = Some(Account { user: HOSTILE[1].into(), display_name: Some(HOSTILE[0].into()), server: Some(HOSTILE[2].into()) });
            s.recent = HOSTILE.iter().map(|n| Recent { name: n.to_string(), path: path(n), kind: "uploaded", at: at(3) }).collect();
            s.waiting = HOSTILE.iter().map(|n| Waiting { name: n.to_string(), path: path(n), kind: "upload", since: at(3) }).collect();
            s.waiting_count = 1_234_567;
            s.settings.blocked = HOSTILE.iter().map(|n| Blocked { pattern: n.to_string(), is_default: false }).collect();
            s.update.text = Some(HOSTILE[0].into());
            s.problems = HOSTILE.iter().enumerate().map(|(i, n)| Problem {
                id: format!("{i}{n}"), kind: "error", title: n.to_string(), text: format!("Error: {n}"), at: at(5), path: Some(path(n)), count: None, action: "showLog", can_dismiss: true,
            }).collect();
        }
        _ => {}
    }
    s
}

pub fn state() -> State {
    fake().state.clone()
}

pub fn command(cmd: Command) -> Result<Option<String>, String> {
    let mut f = fake();
    f.said.push(cmd.clone());
    if let Some(e) = f.fail.take() {
        return Err(e);
    }
    let s = &mut f.state;
    match cmd {
        Command::SignOut { confirmed: false } => {
            return Ok(Some("Sign out of Cloud Sync on this PC?\n\nCloud Sync has not finished: up to 3 changes may not be on the server yet. If you sign out now they are not sent. Files stay on this PC, in a folder that is set aside when you sign in again; renames and deletes that were not sent are lost.\n\nFiles that are only in the cloud disappear from the Cloud Sync folder. Everything that was sent stays on the server.".into()));
        }
        Command::SignOut { .. } => *s = scene("signedOut"),
        Command::SignIn => *s = scene("signingIn"),
        Command::SignInAgain => *s = scene("signingInAgain"),
        Command::CancelSignIn => *s = scene(if s.phase == "running" { "attention" } else { "signedOut" }),
        Command::SyncNow if s.pause.on => return Err("Cloud Sync is paused. Resume it to sync.".into()),
        Command::Quit => crate::tray::request_quit(crate::tray::Why::User),
        Command::Pause { minutes: Some(m) } if m.is_nan() || m <= 0.0 => return Err("The pause needs a time that is still to come.".into()),
        Command::Pause { minutes } => {
            *s = scene("paused");
            if minutes.is_none() {
                s.subtitle = "Until you resume".into();
            }
        }
        Command::Resume => *s = scene("upToDate"),
        Command::HeldRemovals => {
            let names: Vec<String> = (1..=200).map(|i| format!("Old projects\\Scans 2019\\Scan {i:04}.pdf")).collect();
            return Ok(Some(json!({ "count": 1284, "names": names, "token": "list-1" }).to_string()));
        }
        Command::ApproveRemovals { token } if token != "list-1" => return Err("The list has changed. Look at it again.".into()),
        Command::ApproveRemovals { .. } => s.problems.retain(|p| p.kind != "heldRemovals"),
        Command::Retry { .. } if s.pause.on => return Ok(Some("Cloud Sync is paused. It tries again when you resume.".into())),
        Command::Dismiss { id } => s.problems.retain(|p| p.id != id),
        Command::SetStartAtLogin { on } => s.settings.start_at_login = on,
        Command::SetAutoUpdate { on } => s.settings.auto_update = on,
        Command::SetLimits { upload, download } => (s.settings.upload_limit, s.settings.download_limit) = (upload, download),
        Command::AddBlocked { pattern } => s.settings.blocked.push(Blocked { pattern, is_default: false }),
        Command::RemoveBlocked { pattern } => s.settings.blocked.retain(|b| b.pattern != pattern),
        Command::CheckUpdate => s.update.state = "checking",
        _ => {}
    }
    Ok(None)
}
