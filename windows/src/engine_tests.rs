//! The engine on a real Windows: a sync root registered for the test in a folder of its own, the stand-in server
//! of fake.rs, made-up files. Nothing of a real account is used, and nothing outside the test's folder is changed
//! but the Recycle Bin, which gets the test's own files.
//!
//! Windows does not tell an app about the file operations the app does itself. So what a user would do (open,
//! save, delete, rename, send to the Recycle Bin) is done by another process: this test binary, started again
//! with the action in the environment (`user_action`).
//!
//! These tests are `#[ignore]`: `cargo test` on a developer's PC registers nothing. The Windows workflow runs
//! them by name.

use std::{
    process::{Command, Stdio},
    sync::OnceLock,
};

use cloud_filter::root::{Connection, SecurityId, Session, SyncRootId, SyncRootIdBuilder, SyncRootInfo};

use super::*;
use crate::fake::Fake;

const ACTION: &str = "CLOUDSYNC_TEST_ACTION";
static REAL_LOCALAPPDATA: OnceLock<Option<std::ffi::OsString>> = OnceLock::new();

// MARK: - The user (another process)

fn recycle(path: &str) -> std::io::Result<String> {
    use windows::{
        core::PCWSTR,
        Win32::UI::Shell::{SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW},
    };
    // The list of paths ends with two NULs.
    let from: Vec<u16> = path.encode_utf16().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_NOERRORUI.0 | FOF_SILENT.0) as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 {
        return Err(std::io::Error::other(format!("SHFileOperation code {code:#x}")));
    }
    Ok(format!("sent to the Recycle Bin (aborted: {})", op.fAnyOperationsAborted.as_bool()))
}

#[test]
#[ignore = "the helper process of engine_on_this_pc; does nothing on its own"]
fn user_action() {
    let Ok(action) = std::env::var(ACTION) else { return };
    let a: Vec<&str> = action.split('\t').collect();
    let arg = |i: usize| a.get(i).copied().unwrap_or("");
    let run = || -> std::io::Result<String> {
        Ok(match arg(0) {
            "read" => {
                // The text in quotes, with its line ends written out: the answer stays on one line.
                let d = fs::read(arg(1))?;
                format!("{} bytes: {:?}", d.len(), String::from_utf8_lossy(&d[..d.len().min(120)]))
            }
            "write" => {
                fs::write(arg(1), arg(2))?;
                "written".into()
            }
            "delete" => {
                if fs::symlink_metadata(arg(1))?.is_dir() {
                    fs::remove_dir_all(arg(1))?;
                } else {
                    fs::remove_file(arg(1))?;
                }
                "deleted".into()
            }
            "rename" => {
                fs::rename(arg(1), arg(2))?;
                "renamed".into()
            }
            "mkdir" => {
                fs::create_dir(arg(1))?;
                "made".into()
            }
            "list" => {
                let mut names: Vec<String> = fs::read_dir(arg(1))?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
                names.sort();
                names.join("|")
            }
            "recycle" => recycle(arg(1))?,
            other => return Err(std::io::Error::other(format!("unknown action {other}"))),
        })
    };
    match run() {
        Ok(s) => println!("ACTION ok {s}"),
        Err(e) => println!("ACTION error {e} (os {:?})", e.raw_os_error()),
    }
}

/// Does `args` as the user would and returns its result line ("ok …" or "error …").
fn act(args: &[&str]) -> String {
    static N: AtomicUsize = AtomicUsize::new(0);
    let out = std::env::temp_dir().join(format!("cloudsync-test-{}-{}.out", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let file = File::create(&out).unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["engine::on_this_pc::user_action", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .env(ACTION, args.join("\t"))
        .stdin(Stdio::null())
        .stdout(Stdio::from(file.try_clone().unwrap()))
        .stderr(Stdio::from(file));
    // The user's programs see the real profile, not the test's data folder.
    match REAL_LOCALAPPDATA.get().cloned().flatten() {
        Some(v) => cmd.env("LOCALAPPDATA", v),
        None => cmd.env_remove("LOCALAPPDATA"),
    };
    let mut child = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let text = fs::read_to_string(&out).unwrap_or_default();
    let _ = fs::remove_file(&out);
    // The test runner writes its own "test … ... " before the answer, on the same line.
    let line = text
        .lines()
        .find_map(|l| l.find("ACTION ").map(|i| l[i + "ACTION ".len()..].to_string()))
        .unwrap_or_else(|| format!("error no result (exit {status:?}): {}", text.trim()));
    println!("  user: {} -> {line}", args.join(" "));
    line
}

// MARK: - The PC

/// The engine's callbacks, written down as they arrive.
struct Traced {
    inner: Filter,
    trace: Arc<Mutex<Vec<String>>>,
    root: PathBuf,
}

impl Traced {
    fn note(&self, s: String) {
        println!("  windows: {s}");
        self.trace.lock().unwrap().push(s);
    }

    fn short(&self, p: &Path) -> String {
        match p.strip_prefix(&self.root) {
            Ok(r) => format!("<root>\\{}", r.display()),
            Err(_) => p.display().to_string(),
        }
    }

    fn who(r: &Request) -> String {
        r.process().map(|p| p.name().to_string_lossy().rsplit('\\').next().unwrap_or("").to_string()).unwrap_or_default()
    }
}

impl SyncFilter for Traced {
    fn fetch_data(&self, request: Request, ticket: ticket::FetchData, info: info::FetchData) -> CResult<()> {
        self.note(format!("fetch_data {} {:?} by {}", self.short(&request.path()), info.required_file_range(), Self::who(&request)));
        self.inner.fetch_data(request, ticket, info)
    }

    fn fetch_placeholders(&self, request: Request, ticket: ticket::FetchPlaceholders, info: info::FetchPlaceholders) -> CResult<()> {
        self.note(format!("fetch_placeholders {} by {}", self.short(&request.path()), Self::who(&request)));
        self.inner.fetch_placeholders(request, ticket, info)
    }

    fn delete(&self, request: Request, ticket: ticket::Delete, info: info::Delete) -> CResult<()> {
        let what = format!(
            "delete {} dir={} undelete={} id={:#x} by {}",
            self.short(&request.path()),
            info.is_directory(),
            info.is_undelete(),
            request.file_id(),
            Self::who(&request)
        );
        let r = self.inner.delete(request, ticket, info);
        self.note(format!("{what} -> {r:?}"));
        r
    }

    fn deleted(&self, request: Request, info: info::Deleted) {
        self.note(format!("deleted {} id={:#x}", self.short(&request.path()), request.file_id()));
        self.inner.deleted(request, info)
    }

    fn rename(&self, request: Request, ticket: ticket::Rename, info: info::Rename) -> CResult<()> {
        let what = format!(
            "rename {} -> {} dir={} source_in_scope={} target_in_scope={} id={:#x} by {}",
            self.short(&request.path()),
            self.short(&info.target_path()),
            info.is_directory(),
            info.source_in_scope(),
            info.target_in_scope(),
            request.file_id(),
            Self::who(&request)
        );
        let r = self.inner.rename(request, ticket, info);
        self.note(format!("{what} -> {r:?}"));
        r
    }

    fn renamed(&self, request: Request, info: info::Renamed) {
        self.note(format!("renamed {} -> {} id={:#x}", self.short(&info.source_path()), self.short(&request.path()), request.file_id()));
        self.inner.renamed(request, info)
    }

    fn dehydrate(&self, request: Request, ticket: ticket::Dehydrate, info: info::Dehydrate) -> CResult<()> {
        self.note(format!("dehydrate {}", self.short(&request.path())));
        self.inner.dehydrate(request, ticket, info)
    }

    fn closed(&self, request: Request, info: info::Closed) {
        self.note(format!("closed {} deleted={} by {}", self.short(&request.path()), info.deleted(), Self::who(&request)));
        self.inner.closed(request, info)
    }

    fn state_changed(&self, event: StateWatchEvent) {
        if let StateWatchEvent::Changed(paths) = &event {
            let names: Vec<String> = paths.iter().map(|p| self.short(p)).collect();
            self.note(format!("state_changed {}", names.join(", ")));
        }
        self.inner.state_changed(event)
    }
}

struct Pc {
    base: PathBuf,
    root: PathBuf,
    server: Fake,
    core: Arc<Core>,
    conn: Option<Connection<Traced>>,
    id: SyncRootId,
    trace: Arc<Mutex<Vec<String>>>,
    failures: Mutex<Vec<String>>,
}

impl Pc {
    fn start(server: Fake) -> Pc {
        // Not under %TEMP%: there Windows registers the root but then says that it is not registered (seen by
        // the authors of the cloud-filter crate, tests/behavior/lifecycle.md).
        let base = std::env::current_dir().unwrap().join("target").join(format!("cloudsync-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("root")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        // Database, log and block list of the test go to the test's own folder.
        REAL_LOCALAPPDATA.get_or_init(|| std::env::var_os("LOCALAPPDATA"));
        std::env::set_var("LOCALAPPDATA", base.join("data"));
        let root = canonical_path(&base.join("root")).unwrap();
        println!("sync root {}; Cloud Files supported: {:?}", root.display(), cloud_filter::root::is_supported());
        let id = SyncRootIdBuilder::new("CloudSyncTest")
            .user_security_id(SecurityId::current_user().unwrap())
            .account_name(format!("t{}", std::process::id()))
            .build();
        let info = crate::app::root_policies(SyncRootInfo::default())
            .with_display_name("Cloud Sync Test")
            .with_icon("%SystemRoot%\\system32\\charmap.exe,0")
            .with_version("1.0.0")
            .with_blob(b"test")
            .with_path(&root)
            .unwrap();
        id.register(info).expect("register the test sync root");
        let core = Core::new(root.clone(), server.dav(), Store::open().unwrap());
        start_worker(core.clone());
        let mut pc = Pc { base, root, server, core, conn: None, id, trace: Arc::default(), failures: Mutex::default() };
        pc.connect();
        pc
    }

    /// What app.rs does when Cloud Sync starts.
    fn connect(&mut self) {
        if let Err(e) = self.core.census() {
            println!("  the look at the folder before the start failed: {e:#}");
        }
        let traced = Traced { inner: Filter::new(self.core.clone()), trace: self.trace.clone(), root: self.root.clone() };
        let conn = Session::new().connect(&self.root, traced).expect("connect the sync root");
        conn.filter().inner.state_changed(StateWatchEvent::Changed(vec![self.root.clone()]));
        self.conn = Some(conn);
    }

    /// What quitting Cloud Sync does.
    fn disconnect(&mut self) {
        self.conn = None;
    }

    fn local(&self, rel: &str) -> PathBuf {
        self.core.local_of(rel)
    }

    fn path(&self, rel: &str) -> String {
        self.local(rel).display().to_string()
    }

    fn mark(&self) -> (usize, usize) {
        (self.trace.lock().unwrap().len(), self.server.requests().len())
    }

    /// The callbacks and the server requests since `mark`.
    fn since(&self, mark: (usize, usize)) -> (Vec<String>, Vec<String>) {
        (self.trace.lock().unwrap()[mark.0..].to_vec(), self.server.requests()[mark.1..].to_vec())
    }

    fn check(&self, ok: bool, what: &str) -> bool {
        println!("  {} {what}", if ok { "ok:" } else { "FAILED:" });
        if !ok {
            self.failures.lock().unwrap().push(what.to_string());
        }
        ok
    }

    /// Waits until `done`, for at most `secs` seconds.
    fn wait(&self, secs: u64, what: &str, mut done: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while !done() {
            if Instant::now() > end {
                return self.check(false, &format!("{what} (not within {secs} s)"));
            }
            thread::sleep(Duration::from_millis(100));
        }
        self.check(true, what)
    }

    fn poll(&self) {
        if let Err(e) = self.core.poll() {
            self.check(false, &format!("the check of the server works: {e:#}"));
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(crate::config::data_dir().join("log.txt")).unwrap_or_default()
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        println!("---- the app's log ----\n{}---- end of the log ----", self.log());
        self.conn = None;
        if let Err(e) = self.id.unregister() {
            println!("unregister: {e}");
        }
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// What the item at `path` is on this PC.
fn local_state(path: &Path) -> String {
    let md = match fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) => return format!("absent ({:?})", e.kind()),
    };
    let kind = if md.is_dir() { "folder" } else { "file" };
    match open_placeholder(path).ok().and_then(|p| p.info().ok().flatten()) {
        None => format!("plain {kind}, {} bytes", md.len()),
        Some(i) => format!(
            "placeholder {kind}, {} bytes, {} on disk, in sync {}, modified {}, pin {:?}, id {:#x}",
            md.len(),
            i.on_disk_data_size(),
            i.is_in_sync(),
            i.modified_data_size(),
            i.pin_state(),
            i.file_id()
        ),
    }
}

fn file_id(path: &Path) -> Option<i64> {
    open_placeholder(path).ok().and_then(|p| p.info().ok().flatten()).map(|i| i.file_id())
}

/// Where the file with this NTFS id is now.
fn where_is(root: &Path, id: i64) -> String {
    use windows::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED};
    match open_by_id(root, id, true) {
        Err(e) => format!("does not open: {e} (os {:?})", e.raw_os_error()),
        Ok(f) => {
            let mut buf = vec![0u16; 2048];
            let n = unsafe { GetFinalPathNameByHandleW(HANDLE(f.as_raw_handle()), &mut buf, FILE_NAME_NORMALIZED) } as usize;
            if n == 0 || n > buf.len() {
                format!("opens, path unknown: {}", std::io::Error::last_os_error())
            } else {
                String::from_utf16_lossy(&buf[..n])
            }
        }
    }
}

fn seed(s: &Fake) {
    s.put("docs/a.txt", b"alpha\n");
    s.put("docs/b.txt", b"bravo bravo\n");
    s.put("docs/sub/deep.txt", b"deep\n");
    s.put("keep.txt", b"keep\n");
    s.put("big.bin", &(0..300_000u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>());
    s.put("Mixed/note.txt", b"note\n");
    s.put("gone/x.txt", b"x\n");
    s.put("gone/y.txt", b"y\n");
    s.put("gone/inner/z.txt", b"z\n");
    s.put("never/n.txt", b"n\n");
    s.put("bin/hydrated.txt", b"hydrated\n");
    s.put("bin/cloud.txt", b"cloud only\n");
    s.put("bin/folder/r1.txt", b"r1\n");
    s.put("bin/folder/r2.txt", b"r2\n");
    s.put("bin/unopened/u.txt", b"u\n");
    s.put("out/hydrated.txt", b"moved out\n");
    s.put("out/cloud.txt", b"moved out, cloud only\n");
    s.put("off/delete-me.txt", b"delete me\n");
    s.put("off/rename-me.txt", b"rename me\n");
    s.put("off/stay.txt", b"stay\n");
    s.put("off/dir/in.txt", b"in\n");
}

#[test]
#[ignore = "registers a sync root on this PC and uses its Recycle Bin; the Windows workflow runs it"]
fn engine_on_this_pc() {
    // A test that hangs must not use the runner until the job's own limit: it ends itself and says so.
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15 * 60));
        println!("FAILED: the engine test did not end within 15 minutes; stopping it");
        std::process::exit(3);
    });
    let server = Fake::start();
    seed(&server);
    let mut pc = Pc::start(server.clone());

    println!("== the first check lists the account");
    pc.poll();
    pc.check(act(&["list", &pc.path("")]).contains("keep.txt"), "the top folder shows the server's items");
    pc.check(is_placeholder(&pc.local("keep.txt")), "keep.txt is a placeholder");
    let listed = act(&["list", &pc.path("docs")]);
    pc.check(listed == "ok a.txt|b.txt|sub", &format!("opening docs lists it: {listed}"));

    println!("== a file opens with the server's content");
    let read = act(&["read", &pc.path("docs/a.txt")]);
    pc.check(read == r#"ok 6 bytes: "alpha\n""#, &format!("docs/a.txt reads as on the server: {read}"));
    let big = act(&["read", &pc.path("big.bin")]);
    pc.check(big.starts_with("ok 300000 bytes"), &format!("a file of several ranges reads whole: {}", &big[..big.len().min(24)]));

    println!("== a new file and an edit go to the server");
    act(&["write", &pc.path("docs/new.txt"), "new file"]);
    pc.wait(60, "the new file is on the server", || server.get("docs/new.txt").as_deref() == Some(b"new file"));
    act(&["write", &pc.path("docs/a.txt"), "alpha edited"]);
    pc.wait(60, "the edit is on the server", || server.get("docs/a.txt").as_deref() == Some(b"alpha edited"));
    act(&["mkdir", &pc.path("docs/made")]);
    act(&["write", &pc.path("docs/made/inside.txt"), "inside"]);
    pc.wait(60, "a new folder and its file are on the server", || server.get("docs/made/inside.txt").as_deref() == Some(b"inside"));

    println!("== a delete and a rename go to the server");
    act(&["delete", &pc.path("docs/b.txt")]);
    pc.wait(60, "the deleted file is gone from the server", || !server.has("docs/b.txt"));
    act(&["rename", &pc.path("keep.txt"), &pc.path("kept.txt")]);
    pc.wait(60, "the renamed file has its new name on the server", || server.has("kept.txt") && !server.has("keep.txt"));
    act(&["delete", &pc.path("docs/sub")]);
    pc.wait(60, "a deleted folder is gone from the server", || !server.has("docs/sub"));

    println!("== changes of another device arrive");
    server.put("docs/from-server.txt", b"from the server");
    server.put("docs/a.txt", b"alpha from another device");
    server.remove("docs/new.txt");
    pc.poll();
    pc.check(pc.local("docs/from-server.txt").exists(), "a new server file shows up");
    pc.check(!pc.local("docs/new.txt").exists(), "a file deleted on the server is removed here");
    let read = act(&["read", &pc.path("docs/a.txt")]);
    pc.check(read == r#"ok 25 bytes: "alpha from another device""#, &format!("a changed server file reads new: {read}"));

    // ---- What is not known yet: written down, not judged.
    println!("== PROBE: the Recycle Bin");
    act(&["list", &pc.path("bin")]);
    act(&["list", &pc.path("bin/folder")]);
    act(&["read", &pc.path("bin/hydrated.txt")]);
    act(&["read", &pc.path("bin/folder/r1.txt")]);
    let mut recycled = Vec::new();
    for rel in ["bin/hydrated.txt", "bin/cloud.txt", "bin/folder", "bin/unopened"] {
        let local = pc.local(rel);
        let id = file_id(&local);
        println!("PROBE recycle {rel}: before: {}", local_state(&local));
        let mark = pc.mark();
        let result = act(&["recycle", &pc.path(rel)]);
        thread::sleep(Duration::from_secs(8));
        let (calls, requests) = pc.since(mark);
        println!("PROBE recycle {rel}: {result}; here now: {}; on the server: {}", local_state(&local), server.has(rel));
        if let Some(id) = id {
            println!("PROBE recycle {rel}: the file with its id is now at: {}", where_is(&pc.root, id));
        }
        for c in &calls {
            println!("PROBE recycle {rel}: windows: {c}");
        }
        println!("PROBE recycle {rel}: requests: {requests:?}");
        // Where Windows put it, to bring it back below.
        let target = calls.iter().find_map(|c| {
            let rest = c.strip_prefix("rename ")?;
            let (_, to) = rest.split_once(" -> ")?;
            Some(to.split_once(" dir=")?.0.to_string()).filter(|t| !t.starts_with("<root>"))
        });
        recycled.push((rel, target));
    }
    println!("== PROBE: back from the Recycle Bin (what its Restore does: a rename back)");
    for (rel, target) in &recycled {
        let Some(target) = target else {
            println!("PROBE restore {rel}: no rename was seen, nothing to bring back");
            continue;
        };
        let mark = pc.mark();
        let result = act(&["rename", target, &pc.path(rel)]);
        thread::sleep(Duration::from_secs(8));
        let (calls, requests) = pc.since(mark);
        println!("PROBE restore {rel}: {result}; here now: {}; on the server: {}", local_state(&pc.local(rel)), server.has(rel));
        for c in &calls {
            println!("PROBE restore {rel}: windows: {c}");
        }
        println!("PROBE restore {rel}: requests: {requests:?}");
    }

    println!("== PROBE: moved out of the folder and back (same drive)");
    act(&["list", &pc.path("out")]);
    act(&["read", &pc.path("out/hydrated.txt")]);
    for rel in ["out/hydrated.txt", "out/cloud.txt"] {
        let outside = pc.base.join("outside").join(rel.rsplit('/').next().unwrap());
        let outside = outside.display().to_string();
        println!("PROBE move out {rel}: before: {}", local_state(&pc.local(rel)));
        let mark = pc.mark();
        let result = act(&["rename", &pc.path(rel), &outside]);
        thread::sleep(Duration::from_secs(8));
        let (calls, requests) = pc.since(mark);
        println!("PROBE move out {rel}: {result}; outside now: {}; on the server: {}", local_state(Path::new(&outside)), server.has(rel));
        for c in &calls {
            println!("PROBE move out {rel}: windows: {c}");
        }
        println!("PROBE move out {rel}: requests: {requests:?}");
        println!("PROBE move out {rel}: reading it outside: {}", act(&["read", &outside]));
        let mark = pc.mark();
        let result = act(&["rename", &outside, &pc.path(rel)]);
        thread::sleep(Duration::from_secs(8));
        let (calls, requests) = pc.since(mark);
        println!("PROBE move back {rel}: {result}; here now: {}; on the server: {}", local_state(&pc.local(rel)), server.has(rel));
        for c in &calls {
            println!("PROBE move back {rel}: windows: {c}");
        }
        println!("PROBE move back {rel}: requests: {requests:?}");
    }

    println!("== PROBE: the server deletes a folder this PC never opened");
    let partial = open_placeholder(&pc.local("never")).ok().and_then(|p| p.state().ok().flatten()).map(|s| s.partial());
    let seen = fs::read_dir(pc.local("never")).map(|it| it.flatten().count());
    println!("PROBE never: before: {}; partial {partial:?}; the app itself sees {seen:?} items in it", local_state(&pc.local("never")));
    server.remove("never");
    pc.poll();
    println!("PROBE never: here now: {}", local_state(&pc.local("never")));

    println!("== PROBE: the server deletes a folder that holds a file of the block list here");
    act(&["list", &pc.path("gone")]);
    act(&["list", &pc.path("gone/inner")]);
    act(&["read", &pc.path("gone/x.txt")]);
    act(&["write", &pc.path("gone/Thumbs.db"), "local only"]);
    act(&["write", &pc.path("gone/inner/debug.log"), "local only too"]);
    thread::sleep(Duration::from_secs(3));
    server.remove("gone");
    pc.poll();
    for rel in ["gone", "gone/x.txt", "gone/y.txt", "gone/Thumbs.db", "gone/inner", "gone/inner/z.txt", "gone/inner/debug.log"] {
        println!("PROBE gone: {rel}: {}; in the database: {}", local_state(&pc.local(rel)), pc.core.st().get(rel).is_some());
    }
    println!("PROBE gone: opening what is left: {}", act(&["read", &pc.path("gone/y.txt")]));

    println!("== PROBE: another device renames a file by delete and create, only the letter case differs");
    act(&["list", &pc.path("Mixed")]);
    server.remove("Mixed/note.txt");
    server.put("Mixed/NOTE.txt", b"NOTE, the new one\n");
    pc.poll();
    println!("PROBE case: the folder shows: {}", act(&["list", &pc.path("Mixed")]));
    println!("PROBE case: it reads: {}", act(&["read", &pc.path("Mixed/NOTE.txt")]));
    // One at a time: two of the store's locks in one statement wait for each other for ever.
    let old_row = pc.core.st().get("Mixed/note.txt").is_some();
    let new_row = pc.core.st().get("Mixed/NOTE.txt").is_some();
    println!("PROBE case: database: note.txt {old_row}, NOTE.txt {new_row}");
    pc.poll();
    println!("PROBE case: after one more check: {}", act(&["list", &pc.path("Mixed")]));

    println!("== PROBE: deleted and renamed while Cloud Sync is not running");
    act(&["list", &pc.path("off")]);
    act(&["list", &pc.path("off/dir")]);
    act(&["read", &pc.path("off/stay.txt")]);
    let ids: Vec<(&str, Option<i64>)> = ["off", "off/delete-me.txt", "off/rename-me.txt", "off/stay.txt", "off/dir"].into_iter().map(|r| (r, file_id(&pc.local(r)))).collect();
    for (rel, id) in &ids {
        println!("PROBE offline: before: {rel}: {}; by id: {}", local_state(&pc.local(rel)), id.map_or("-".into(), |i| where_is(&pc.root, i)));
    }
    pc.disconnect();
    thread::sleep(Duration::from_secs(1));
    println!("PROBE offline: delete: {}", act(&["delete", &pc.path("off/delete-me.txt")]));
    println!("PROBE offline: rename: {}", act(&["rename", &pc.path("off/rename-me.txt"), &pc.path("off/renamed.txt")]));
    println!("PROBE offline: recycle a folder: {}", act(&["recycle", &pc.path("off/dir")]));
    println!("PROBE offline: read a hydrated file: {}", act(&["read", &pc.path("off/stay.txt")]));
    println!("PROBE offline: list: {}", act(&["list", &pc.path("off")]));
    for (rel, id) in &ids {
        println!("PROBE offline: while closed: {rel}: {}; by id: {}", local_state(&pc.local(rel)), id.map_or("-".into(), |i| where_is(&pc.root, i)));
    }
    let mark = pc.mark();
    pc.connect();
    thread::sleep(Duration::from_secs(8));
    pc.poll();
    let (calls, requests) = pc.since(mark);
    for c in &calls {
        println!("PROBE offline: after the start: windows: {c}");
    }
    println!("PROBE offline: after the start: requests: {requests:?}");
    println!("PROBE offline: the server now has: {:?}", server.paths().into_iter().filter(|p| p.starts_with("off")).collect::<Vec<_>>());
    println!("PROBE offline: the folder now shows: {}", act(&["list", &pc.path("off")]));

    println!("== PROBE: what is left of the folder when its registration is removed");
    pc.disconnect();
    println!("PROBE unregister: {:?}", pc.id.unregister());
    for rel in ["", "docs", "docs/a.txt", "docs/from-server.txt", "big.bin", "kept.txt", "off", "off/stay.txt", "off/renamed.txt", "Mixed"] {
        println!("PROBE unregister: {rel:?}: {}", local_state(&pc.local(rel)));
    }

    let failures = pc.failures.lock().unwrap().clone();
    drop(pc);
    assert!(failures.is_empty(), "{} checks failed:\n{}", failures.len(), failures.join("\n"));
}
