//! The two halves of the app together: the real ui_api.rs with a running engine and the stand-in server on one side, the
//! real page in WebView2 on the other. The windows stay outside of the screen. No sync root is registered, and the
//! data folder and the password store are those of the tests (config.rs).

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{
    web::{self, probe, Options, OPTIONS},
    Kind,
};
use crate::{
    app::{self, Phase},
    config,
    engine::{start_poller, Core},
    fake::{Fake, Line},
    feed::{Did, Problem},
    prefs,
    progress::Way,
    store::Store,
};

/// Nothing is lost when it comes late: WebView2 alone needed more than 30 seconds to start on a PC with no processor free.
/// What must happen has to happen all the same, and a wait ends as soon as it has.
const LONG: u64 = 120;

fn until(secs: u64, done: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    let mut msg = MSG::default();
    loop {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if done() {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn eval(kind: Kind, js: &str) -> Value {
    let got: Rc<RefCell<Option<String>>> = Rc::default();
    let g = got.clone();
    probe::eval(kind, js, move |s| *g.borrow_mut() = Some(s));
    assert!(until(LONG, || got.borrow().is_some()), "no answer from {kind:?}");
    let text = got.borrow().clone().unwrap();
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

fn open(kind: Kind, page: Option<&str>) {
    assert!(web::open(kind, page, None), "{kind:?} did not open");
    assert!(until(LONG, || probe::visible(kind)), "{kind:?} was not shown");
    eval(kind, "window.wrong ??= (addEventListener('error', (e) => wrong.push(e.message)), []);0");
}

/// The page gets the state as the tray's timer sends it. Then it shows every one of `texts`, and nothing in it failed.
fn shows(kind: Kind, texts: &[&str]) {
    // (The state goes on while the page is looked at: the page is held against the state that it was given last.)
    let state = RefCell::new(Value::Null);
    let page = || {
        *state.borrow_mut() = super::state();
        web::tick(&state.borrow().to_string());
        eval(kind, "document.getElementById('app').textContent + ' ' + [...document.querySelectorAll('select')].map((s) => s.value).join(' ')").as_str().unwrap().to_string()
    };
    let end = Instant::now() + Duration::from_secs(LONG);
    loop {
        let (p, state) = (page(), state.borrow());
        // (With something to look at, the panel has a title of its own.)
        let title = match state["problems"].as_array().unwrap().len() {
            _ if kind != Kind::Panel => "",
            0 => state["title"].as_str().unwrap(),
            _ if state["signingInAgain"] == true => state["title"].as_str().unwrap(),
            _ => "Needs attention",
        };
        let Some(missing) = texts.iter().chain([&title]).find(|t| !p.contains(**t)) else { break };
        assert!(Instant::now() < end, "{kind:?} does not show {missing:?} but: {p}\nthe state: {state}");
        drop(state);
        until(1, || true);
    }
    let state = state.borrow();
    assert_eq!(eval(kind, "window.wrong"), json!([]), "errors in the page, with {state}");
}

/// A click in the page, which sends its command to the real engine side.
fn click(kind: Kind, label: &str) {
    let js = format!(
        "(()=>{{const b=[...document.querySelectorAll('dialog button, #app button')].find(b=>(b.getAttribute('aria-label')||b.textContent)==={});if(!b)return false;b.click();return b.getAttribute('aria-disabled')!=='true'}})()",
        json!(label)
    );
    assert_eq!(eval(kind, &js), json!(true), "no button {label:?} in {kind:?}, or it is off");
}

struct End(Option<std::sync::Arc<Core>>);
impl Drop for End {
    fn drop(&mut self) {
        web::shutdown();
        app::quit();
        app::set_account(None);
        if let Some(core) = &self.0 {
            core.wait_stopped(Duration::from_secs(10));
            core.close_store();
        }
        let _ = prefs::change(|p| *p = prefs::Prefs::default());
        let _ = std::fs::remove_dir(config::sync_root());
        // (WebView2's processes need a moment to end.)
        until(LONG, || std::fs::remove_dir_all(config::data_dir().join("WebView2")).is_ok());
        for end in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(config::data_dir().join(format!("cloudsync.sqlite{end}")));
        }
    }
}

#[test]
fn the_page_and_the_real_engine_side_understand_each_other() {
    if web::version().is_none() {
        println!("NOT TESTED: this PC has no WebView2 runtime");
        return;
    }
    let _one = app::tests::ONE.lock().unwrap_or_else(|e| e.into_inner());
    let _reg = crate::startup::tests::ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut end = End(None);
    OPTIONS.with(|o| *o.borrow_mut() = Options { off_screen: true, ..Default::default() });
    let (panel, settings, first) = (Kind::Panel, Kind::Settings, Kind::SignIn);
    let state = super::state;

    // Nobody is signed in: the welcome screen, with the server.
    app::quit();
    let server = Fake::start();
    config::for_tests::use_server(&server.url);
    open(first, None);
    shows(first, &["Welcome to Cloud Sync", config::HOST]);
    click(first, "Sign in with your browser");
    assert!(until(LONG, || state()["phase"] == "signingIn"), "{}", state());
    shows(first, &["Finish in your browser"]);
    click(first, "Cancel");
    assert!(until(LONG, || state()["phase"] == "signedOut"), "{}", state());
    shows(first, &["Welcome to Cloud Sync"]);
    web::hide(first);
    assert!(until(LONG, app::may_start), "the cancelled sign-in has ended");

    // An account that runs, with something in every list.
    server.owner("Ann Example");
    std::fs::create_dir_all(config::sync_root()).unwrap(); // (the server is empty: nothing needs a sync root)
    let core = Core::new(config::sync_root(), server.dav(), Store::open().unwrap());
    end.0 = Some(core.clone());
    let (stop, stopped) = mpsc::channel::<()>();
    let connection = std::thread::spawn(move || {
        let _ = stopped.recv();
    });
    app::set_account(Some(config::Settings { user: "u".into(), user_id: "uid".into() }));
    let poll = start_poller(core.clone());
    *app::phase() = Phase::Running { core: core.clone(), poll, stop, connection };
    assert!(until(LONG, || state()["lastCheck"].is_i64() && state()["account"]["displayName"] == "Ann Example"), "{}", state());
    open(panel, None);
    shows(panel, &["Up to date", "Nothing yet"]);
    core.feed.did(Did::Uploaded, "docs/up.txt");
    core.feed.did(Did::Conflict, "docs/<b>two.txt");
    core.feed.did(Did::Renamed, "docs/new name.txt");
    let moving = core.transfers.begin("docs/film.mp4", Way::Down, 4 << 20);
    moving.transfer.add(1 << 20);
    shows(panel, &["up.txt", "<b>two.txt", "Two versions kept", "Renamed", "film.mp4", "1 MB of 4 MB"]);
    drop(moving);

    // The pause.
    click(panel, "Pause");
    click(panel, "Until I resume");
    assert!(until(LONG, || state()["pause"]["on"] == true));
    shows(panel, &["Paused", "Resume", "Changes wait here"]);
    assert!(super::command(json!({ "cmd": "syncNow" })).is_err());
    open(settings, Some("general"));
    shows(settings, &["Ann Example", &format!("u on {}", config::HOST), "Sync now"]);
    assert_eq!(eval(settings, "[...document.querySelectorAll('.btn')].find((b) => b.textContent === 'Sync now').getAttribute('aria-disabled')"), "true");
    // The check that starts now ends late. What it finds in order is settled then: the problems made below must not be there
    // yet. (Before, nobody waited for it, and on a busy PC it took three of them away again.)
    core.feed.problem(Problem::check("settled by the check"));
    server.before_answer("PROPFIND", "", || std::thread::sleep(Duration::from_secs(1)));
    click(panel, "Resume");
    assert!(until(LONG, || state()["pause"]["on"] == false));

    // Settings, there and back.
    eval(settings, "(()=>{const e=document.querySelector('select');e.value='1048576';e.dispatchEvent(new Event('change',{bubbles:true}))})();0");
    assert!(until(LONG, || state()["settings"]["uploadLimit"] == 1 << 20), "{}", state()["settings"]);
    shows(settings, &["1048576"]);
    click(settings, "Blocked files");
    let blocked: Vec<String> = state()["settings"]["blocked"].as_array().unwrap().iter().map(|b| b["pattern"].as_str().unwrap().into()).collect();
    assert!(!blocked.is_empty());
    shows(settings, &blocked.iter().map(String::as_str).collect::<Vec<_>>());
    click(settings, "Updates and about");
    shows(settings, &[config::VERSION, "Check now"]);

    assert!(until(LONG, || core.feed.problems().is_empty()), "the check has not ended: {}", state());
    // The next one, a minute later, waits until the problems have been looked at.
    let (go_on, held) = mpsc::channel::<()>();
    server.before_answer("PROPFIND", "", move || drop(held.recv()));

    // Every kind of problem. The list of removals is not there yet, as after a restart.
    for p in [
        Problem::sign_in(),
        Problem::held(1284),
        Problem::conflict("docs/plan.txt", "docs/plan (conflict PC).txt"),
        Problem::upload("docs/big.bin", "Your online storage is full.".into()),
        Problem::check("made by the test"),
    ] {
        core.feed.problem(p);
    }
    let titles: Vec<String> = state()["problems"].as_array().unwrap().iter().map(|p| p["title"].as_str().unwrap().into()).collect();
    assert_eq!(titles.len(), 5);
    let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
    shows(panel, &titles);
    web::hide(panel);
    click(settings, "Needs attention5 items");
    shows(settings, &titles);
    click(settings, "Review");
    shows(settings, &["The list isn’t ready yet", "wait until it has checked the server"]);
    click(settings, "Close");
    click(settings, "Try again");
    shows(settings, &titles);
    assert_eq!(eval(settings, "document.querySelector('[role=alert]')"), Value::Null, "the engine takes the id as the page sends it");
    click(settings, "Dismiss: Two versions of plan.txt");
    assert!(until(LONG, || state()["problems"].as_array().unwrap().len() == 4));

    // Signing in again: the phase stays "running".
    click(settings, "Sign in again");
    assert!(!super::signing_in_again(&json!({ "phase": "running", "signingInAgain": false })));
    assert!(until(LONG, || super::signing_in_again(&state())), "{}", state());
    shows(settings, &["Finish in your browser", "Open the page again"]);
    open(panel, None);
    shows(panel, &["Finish in your browser"]);
    click(panel, "Cancel");
    assert!(until(LONG, || !super::signing_in_again(&state())), "{}", state());
    shows(panel, &["Your sign-in has expired", "Sign in again"]);
    for p in core.feed.all() {
        core.feed.solved(&p.key);
    }
    drop(go_on);

    server.line("PROPFIND", "", Line::Lost, 1000);
    let asked = core.status.last_poll.load(Ordering::Relaxed);
    app::sync_now();
    assert!(until(LONG, || state()["status"] == "offline"), "{asked}: {}", state());
    shows(panel, &["Offline", "Try again"]);
    server.heal();
    click(panel, "Try again");
    assert!(until(LONG, || state()["status"] == "upToDate"), "{}", state());

    // The warning before a sign-out; and what the page may not say goes nowhere.
    click(settings, "General");
    click(settings, "Sign out");
    shows(settings, &["Sign out of Cloud Sync on this PC?", "Everything stays on the server."]);
    click(settings, "Cancel");
    assert!(app::can_sign_out());
}
