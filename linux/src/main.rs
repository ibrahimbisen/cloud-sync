//! cloudsync login | sync | run | status | check-update | logout | install-service

use std::{
    fs::{self, File},
    io::{BufRead, IsTerminal, Write},
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};

use anyhow::{bail, Context};
use cloudsync::{
    blocklist::Blocklist,
    config::{self, Config},
    dav::{self, Dav, DavError},
    engine::{self, Options},
    update_notice,
};

const HELP: &str = "Cloud Sync for Linux: keeps a folder in two-way sync with your Nextcloud.

Usage:
  cloudsync login [--server URL] [--user NAME] [--folder DIR] [--password-stdin] [--dav-url URL]
      Sign in with your Nextcloud user name and an app password
      (Nextcloud > Settings > Security > Devices & sessions > Create new app password).
      The folder defaults to ~/CloudSync. --dav-url sets the WebDAV folder directly (any WebDAV server).
  cloudsync sync [--allow-mass-delete]
      Sync once and exit.
  cloudsync run [--interval SECONDS]
      Keep syncing: on every change in the folder, and every 60 seconds for server changes.
  cloudsync status
      Show the account, the folder, the last sync, and whether a newer Cloud Sync is available.
  cloudsync check-update
      Look for a newer Cloud Sync in the shared release folder on the server now
      (`cloudsync run` does it at start and every 30 minutes) and say how to install it.
  cloudsync install-service
      Install and start a systemd user service that runs `cloudsync run` at login.
  cloudsync logout
      Forget the password and the sync state (your files stay where they are).

Files: ~/.config/cloudsync (settings, skip list blocklist.txt), ~/.local/share/cloudsync (state).";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run_cli(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("cloudsync: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run_cli(args: &[String]) -> anyhow::Result<i32> {
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    let rest = &args[args.len().min(1)..];
    match cmd {
        "login" => login(rest),
        "sync" => sync(rest),
        "run" => run(rest),
        "status" => status(),
        "check-update" => check_update(),
        "logout" => logout(),
        "install-service" => install_service(),
        "--version" | "-V" | "version" => {
            println!("cloudsync {}", config::VERSION);
            Ok(0)
        }
        "help" | "--help" | "-h" => {
            println!("{HELP}");
            Ok(0)
        }
        other => {
            eprintln!("unknown command: {other}\n\n{HELP}");
            Ok(2)
        }
    }
}

/// --name value options and --flags.
struct Args {
    values: Vec<(String, String)>,
    flags: Vec<String>,
}

fn parse(rest: &[String], with_value: &[&str], flags: &[&str]) -> anyhow::Result<Args> {
    let mut a = Args { values: vec![], flags: vec![] };
    let mut it = rest.iter();
    while let Some(x) = it.next() {
        let (name, inline) = match x.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (x.clone(), None),
        };
        if with_value.contains(&name.as_str()) {
            let v = match inline {
                Some(v) => v,
                None => it.next().cloned().with_context(|| format!("{name} needs a value"))?,
            };
            a.values.push((name, v));
        } else if flags.contains(&name.as_str()) && inline.is_none() {
            a.flags.push(name);
        } else {
            bail!("unknown option {x} (see `cloudsync help`)");
        }
    }
    Ok(a)
}

impl Args {
    fn get(&self, name: &str) -> Option<String> {
        self.values.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.clone())
    }
    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }
}

fn log(msg: impl AsRef<str>) {
    eprintln!("{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg.as_ref());
}

fn prompt(question: &str, default: Option<&str>) -> anyhow::Result<String> {
    if !std::io::stdin().is_terminal() {
        return default.map(str::to_string).with_context(|| format!("{question}: give it as an option"));
    }
    match default {
        Some(d) => eprint!("{question} [{d}]: "),
        None => eprint!("{question}: "),
    }
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let line = line.trim().to_string();
    if line.is_empty() {
        return default.map(str::to_string).with_context(|| format!("{question} is needed"));
    }
    Ok(line)
}

fn expand_home(p: &str) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if p == "~" => home(),
        None => PathBuf::from(p),
    }
}

fn state_file() -> PathBuf {
    config::data_dir().join("state.sqlite")
}

/// One cloudsync at a time per user: `sync` and `run` hold this lock while they work.
fn take_lock() -> anyhow::Result<File> {
    fs::create_dir_all(config::data_dir())?;
    let f = File::options().create(true).truncate(false).write(true).open(config::data_dir().join("lock"))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(_) => bail!("another cloudsync is already syncing (probably `cloudsync run` or the service)"),
    }
}

fn is_running() -> bool {
    let Ok(f) = File::options().write(true).open(config::data_dir().join("lock")) else { return false };
    let busy = f.try_lock().is_err();
    busy
}

// MARK: - login

fn login(rest: &[String]) -> anyhow::Result<i32> {
    let a = parse(rest, &["--server", "--user", "--folder", "--dav-url"], &["--password-stdin"])?;
    let old = Config::load().ok();
    let dav_url_opt = a.get("--dav-url");
    let server = match (&dav_url_opt, a.get("--server")) {
        (Some(_), s) => s,
        (None, Some(s)) => Some(s),
        (None, None) => Some(prompt("Nextcloud server (e.g. https://cloud.example.com)", None)?),
    };
    let server = server.map(|s| {
        let s = s.trim().trim_end_matches('/').to_string();
        if s.contains("://") {
            s
        } else {
            format!("https://{s}")
        }
    });
    let user = match a.get("--user") {
        Some(u) => u,
        None => prompt("User name", old.as_ref().map(|c| c.user.as_str()))?,
    };
    let password = if a.has("--password-stdin") || !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(['\n', '\r']).to_string()
    } else {
        rpassword::prompt_password("App password (Nextcloud > Settings > Security > Devices & sessions): ")?
    };
    if password.is_empty() {
        bail!("no password given");
    }

    let dav_url = match dav_url_opt {
        Some(u) => u.trim_end_matches('/').to_string(),
        None => {
            let server = server.clone().unwrap_or_default();
            let uid = match dav::nextcloud_user_id(&server, &user, &password) {
                Ok(Some(id)) => id,
                Ok(None) => user.clone(),
                Err(DavError::Unauthorized) => bail!("wrong user name or app password"),
                Err(e) => bail!("cannot reach {server}: {e}"),
            };
            format!("{server}/remote.php/dav/files/{}", dav::encode_segment(&uid))
        }
    };
    let root = Dav::new(&dav_url, &user, &password).stat("").map_err(|e| anyhow::anyhow!("checking {dav_url}: {e}"))?;
    if !root.is_dir {
        bail!("{dav_url} is not a folder");
    }

    let folder = match a.get("--folder") {
        Some(f) => expand_home(&f),
        None => old.as_ref().map(|c| c.folder.clone()).unwrap_or_else(config::default_folder),
    };
    let folder = if folder.is_absolute() { folder } else { std::env::current_dir()?.join(folder) };
    if folder.exists() && !folder.is_dir() {
        bail!("{} is a file, not a folder", folder.display());
    }
    fs::create_dir_all(&folder)?;

    let cfg = Config {
        dav_url,
        user,
        folder: fs::canonicalize(&folder)?,
        interval_secs: old.as_ref().map(|c| c.interval_secs).unwrap_or(config::DEFAULT_INTERVAL_SECS),
    };
    if let Some(old) = &old {
        if old.account() != cfg.account() {
            config::clear_password(old);
        }
    }
    cfg.save()?;
    let vault = config::store_password(&cfg, &password)?;
    println!("Signed in to {} as {}.", cfg.dav_url, cfg.user);
    println!("Folder: {}", cfg.folder.display());
    println!("Password saved in the {vault}.");
    println!("\nNext: `cloudsync sync` to sync once, or `cloudsync install-service` to keep syncing in the background.");
    Ok(0)
}

fn signed_in() -> anyhow::Result<(Config, String)> {
    let cfg = Config::load()?;
    let (pw, _) = config::load_password(&cfg).context("no saved password: run `cloudsync login` again")?;
    Ok((cfg, pw))
}

// MARK: - sync / run

fn sync(rest: &[String]) -> anyhow::Result<i32> {
    let a = parse(rest, &[], &["--allow-mass-delete"])?;
    let (cfg, pw) = signed_in()?;
    let _lock = take_lock()?;
    let mut eng = cloudsync::open_engine(&cfg, &pw, &state_file())?;
    let report = eng.sync_once(Options { allow_mass_delete: a.has("--allow-mass-delete") })?;
    for e in &report.errors {
        eprintln!("error: {e}");
    }
    println!("{report}");
    Ok(if report.errors.is_empty() { 0 } else { 1 })
}

fn run(rest: &[String]) -> anyhow::Result<i32> {
    let a = parse(rest, &["--interval"], &[])?;
    let (mut cfg, mut pw) = signed_in()?;
    let interval = match a.get("--interval") {
        Some(s) => s.parse::<u64>().context("--interval takes seconds")?,
        None => cfg.interval_secs,
    }
    .max(5);
    let _lock = take_lock()?;
    let mut eng = cloudsync::open_engine(&cfg, &pw, &state_file())?;
    let mut bl = cloudsync::load_blocklist()?;
    log(format!(
        "cloudsync {} syncing {} with {} every {interval} s and on changes",
        config::VERSION,
        cfg.folder.display(),
        cfg.dav_url
    ));

    let (tx, rx) = mpsc::channel::<()>();
    let mut watcher: Option<notify::RecommendedWatcher> = None;
    let mut next_watch_try = std::time::Instant::now();
    let mut next_update_check = std::time::Instant::now();
    let mut announced = String::new();
    loop {
        if std::time::Instant::now() >= next_update_check {
            next_update_check = std::time::Instant::now() + Duration::from_secs(cloudsync::update::CHECK_INTERVAL_SECS);
            match update_notice::check(&cfg, &pw) {
                Ok(Some(n)) if n.version != announced => {
                    log(update_notice::log_line(&n));
                    announced = n.version;
                }
                Ok(_) => {}
                Err(e) => log(format!("update check: {e:#}")),
            }
        }
        // The skip list is read again before every pass: an edit applies now, not after a restart of the service
        // (until then newly listed names kept syncing). A list that cannot be read keeps the last good one.
        match cloudsync::load_blocklist() {
            Ok(fresh) if fresh.signature() != bl.signature() => match eng.set_blocklist(Blocklist::new(&fresh.patterns())) {
                Ok(()) => {
                    log("the skip list changed; using it");
                    bl = fresh;
                    watcher = None;
                    next_watch_try = std::time::Instant::now();
                }
                Err(e) => log(format!("could not apply the new skip list: {e:#}")),
            },
            Ok(_) => {}
            Err(e) => log(format!("{e:#}; keeping the list as it was")),
        }
        let wait = match eng.sync_once(Options::default()) {
            Ok(r) => {
                if r.changes() > 0 || !r.errors.is_empty() {
                    log(format!("synced: {r}"));
                }
                for e in r.errors.iter().take(20) {
                    log(format!("  error: {e}"));
                }
                Duration::from_secs(interval)
            }
            Err(e) => {
                log(format!("sync failed: {e:#}"));
                let auth = e.downcast_ref::<DavError>().is_some_and(|d| matches!(d, DavError::Unauthorized));
                if auth {
                    // `cloudsync login` with a new app password while this runs: use it now, not after a restart.
                    if let Some((c, p)) = cloudsync::credentials_changed(&cfg, &pw) {
                        match cloudsync::open_engine(&c, &p, &state_file()) {
                            Ok(e) => {
                                log("the saved sign-in changed; using it");
                                eng = e;
                                cfg = c;
                                pw = p;
                                watcher = None;
                                next_watch_try = std::time::Instant::now();
                                continue;
                            }
                            Err(e) => log(format!("could not use the new sign-in: {e:#}")),
                        }
                    }
                }
                Duration::from_secs(if auth { interval.max(300) } else { interval })
            }
        };
        // A failed start (too many folders for inotify…) is tried again after 10 minutes, not every pass.
        if watcher.is_none() && cfg.folder.is_dir() && std::time::Instant::now() >= next_watch_try {
            watcher = start_watcher(&cfg.folder, &bl, tx.clone());
            if watcher.is_none() {
                next_watch_try = std::time::Instant::now() + Duration::from_secs(600);
            }
        }
        // Wait for the interval, or for a change in the folder (then let it settle for 2 seconds).
        if rx.recv_timeout(wait).is_ok() {
            std::thread::sleep(Duration::from_secs(2));
            while rx.try_recv().is_ok() {}
        }
    }
}

fn start_watcher(folder: &std::path::Path, bl: &Blocklist, tx: mpsc::Sender<()>) -> Option<notify::RecommendedWatcher> {
    use notify::{EventKind, RecursiveMode, Watcher};
    let (root, bl) = (folder.to_path_buf(), Blocklist::new(&bl.patterns()));
    let handler = move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        if matches!(ev.kind, EventKind::Access(_)) {
            return;
        }
        if engine::event_matters(&root, &bl, &ev.paths) {
            let _ = tx.send(());
        }
    };
    match notify::recommended_watcher(handler) {
        Ok(mut w) => match w.watch(folder, RecursiveMode::Recursive) {
            Ok(()) => Some(w),
            Err(e) => {
                log(format!("not watching the folder for changes ({e}); checking every interval instead"));
                None
            }
        },
        Err(e) => {
            log(format!("no file watcher ({e}); checking every interval instead"));
            None
        }
    }
}

// MARK: - status / logout / service

fn status() -> anyhow::Result<i32> {
    let cfg = match Config::load() {
        Ok(c) => c,
        Err(_) => {
            println!("Not signed in. Run `cloudsync login`.");
            return Ok(1);
        }
    };
    println!("Server:    {}", cfg.dav_url);
    println!("User:      {}", cfg.user);
    println!("Folder:    {}", cfg.folder.display());
    match config::load_password(&cfg) {
        Some((_, v)) => println!("Password:  {v}"),
        None => println!("Password:  missing: run `cloudsync login`"),
    }
    println!("Syncing:   {}", if is_running() { "yes (cloudsync run is active)" } else { "no background sync running" });
    if state_file().exists() {
        let db = cloudsync::state::State::open(&state_file())?;
        let when = |k: &str| {
            db.meta(k)
                .and_then(|v| v.parse::<i64>().ok())
                .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
                .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
        };
        let (files, dirs) = db.synced_count();
        println!("Synced:    {files} files in {dirs} folders");
        println!("Last sync: {}", when("last_sync").unwrap_or_else(|| "never".into()));
        if let Some(r) = db.meta("last_result") {
            println!("Result:    {r}");
        }
        if let Some(ok) = when("last_ok") {
            println!("Last OK:   {ok}");
        }
    } else {
        println!("Last sync: never");
    }
    match update_notice::load() {
        Some(n) => {
            for (i, line) in update_notice::describe(&n).iter().enumerate() {
                println!("{}{line}", if i == 0 { "Update:    " } else { "           " });
            }
        }
        None => println!("Update:    none known (this is {}; `cloudsync check-update` checks now)", config::VERSION),
    }
    Ok(0)
}

fn check_update() -> anyhow::Result<i32> {
    let (cfg, pw) = signed_in()?;
    match update_notice::check(&cfg, &pw)? {
        Some(n) => {
            for line in update_notice::describe(&n) {
                println!("{line}");
            }
        }
        None => println!("Cloud Sync {} is up to date.", config::VERSION),
    }
    Ok(0)
}

fn logout() -> anyhow::Result<i32> {
    let Ok(cfg) = Config::load() else {
        println!("Not signed in.");
        return Ok(0);
    };
    let _lock = take_lock()?;
    config::clear_password(&cfg);
    for ext in ["sqlite", "sqlite-wal", "sqlite-shm"] {
        let _ = fs::remove_file(state_file().with_extension(ext));
    }
    let _ = fs::remove_file(config::config_dir().join("config.json"));
    println!("Signed out. Your files in {} were left as they are.", cfg.folder.display());
    Ok(0)
}

fn install_service() -> anyhow::Result<i32> {
    Config::load()?;
    let exe = fs::canonicalize(std::env::current_exe()?)?;
    let unit_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".config"))
        .join("systemd/user");
    fs::create_dir_all(&unit_dir)?;
    let exe = exe.to_string_lossy();
    let exe = if exe.contains(char::is_whitespace) { format!("\"{exe}\"") } else { exe.to_string() };
    let unit = include_str!("../cloudsync.service").replace("%h/.local/bin/cloudsync", &exe);
    let path = unit_dir.join("cloudsync.service");
    fs::write(&path, unit)?;
    println!("Wrote {}", path.display());
    let ok = |args: &[&str]| std::process::Command::new("systemctl").arg("--user").args(args).status().is_ok_and(|s| s.success());
    if ok(&["daemon-reload"]) && ok(&["enable", "--now", "cloudsync.service"]) {
        println!("Started. Follow it with: journalctl --user -u cloudsync -f");
        Ok(0)
    } else {
        println!("Start it with: systemctl --user daemon-reload && systemctl --user enable --now cloudsync");
        Ok(1)
    }
}
