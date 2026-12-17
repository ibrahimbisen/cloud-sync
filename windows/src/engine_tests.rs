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
            // What many programs do when they save: write the new text beside the file, then put it in its place.
            "replace" => {
                let tmp = format!("{}.tmp-save", arg(1));
                fs::write(&tmp, arg(2))?;
                fs::rename(&tmp, arg(1))?;
                "replaced".into()
            }
            // What some programs do when they save: delete the file, then write it anew.
            "resave" => {
                fs::remove_file(arg(1))?;
                fs::write(arg(1), arg(2))?;
                "saved anew".into()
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
        Self::register(&id, &root);
        let core = Core::new(root.clone(), server.dav(), Store::open().unwrap());
        start_worker(core.clone());
        let mut pc = Pc { base, root, server, core, conn: None, id, trace: Arc::default(), failures: Mutex::default() };
        pc.connect();
        pc
    }

    /// Registers the folder with Windows, under the rules the app uses.
    fn register(id: &SyncRootId, root: &Path) {
        let info = crate::app::root_policies(SyncRootInfo::default())
            .with_display_name("Cloud Sync Test")
            .with_icon("%SystemRoot%\\system32\\charmap.exe,0")
            .with_version("1.0.0")
            .with_blob(b"test")
            .with_path(root)
            .unwrap();
        id.register(info).expect("register the test sync root");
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

    /// What quitting Cloud Sync does. (The worker of this test lives on; with no callbacks it gets nothing new.)
    fn disconnect(&mut self) {
        self.idle(20);
        self.conn = None;
        thread::sleep(Duration::from_secs(1));
    }

    fn local(&self, rel: &str) -> PathBuf {
        self.core.local_of(rel)
    }

    fn path(&self, rel: &str) -> String {
        self.local(rel).display().to_string()
    }

    fn row(&self, rel: &str) -> Option<crate::store::Item> {
        self.core.st().get(rel)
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

    /// Waits until the worker has nothing left to do (at most `secs` seconds; no check of its own).
    fn idle(&self, secs: u64) {
        thread::sleep(Duration::from_millis(1500));
        let end = Instant::now() + Duration::from_secs(secs);
        let st = &self.core.status;
        let busy = || st.queued.load(Ordering::Relaxed) + st.uploading.load(Ordering::Relaxed) + st.downloading.load(Ordering::Relaxed) > 0;
        while busy() && Instant::now() < end {
            thread::sleep(Duration::from_millis(100));
        }
        thread::sleep(Duration::from_millis(600));
        if busy() {
            println!("  (the worker still has work after {secs} s)");
        }
    }

    fn poll(&self) {
        if let Err(e) = self.core.poll() {
            self.check(false, &format!("the check of the server works: {e:#}"));
        }
    }

    /// The user opens the file: it has this text.
    fn reads(&self, rel: &str, text: &str) -> bool {
        let got = act(&["read", &self.path(rel)]);
        self.check(got == format!("ok {} bytes: {text:?}", text.len()), &format!("{rel} opens with its text ({got})"))
    }

    fn here(&self, rel: &str) -> bool {
        fs::symlink_metadata(self.local(rel)).is_ok()
    }

    /// How many changes and uploads the worker still has to do.
    fn waiting(&self) -> usize {
        self.core.status.queued.load(Ordering::Relaxed)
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

/// (bytes on this disk, in sync) of a placeholder; None for anything else.
fn held(path: &Path) -> Option<(i64, bool)> {
    open_placeholder(path).ok().and_then(|p| p.info().ok().flatten()).map(|i| (i.on_disk_data_size(), i.is_in_sync()))
}

/// Where Windows moved the item at `<root>\rel` to, from the callbacks in `calls`.
fn moved_to(calls: &[String], rel: &str) -> Option<String> {
    let from = format!("rename <root>\\{} -> ", rel.replace('/', "\\"));
    calls.iter().find_map(|c| Some(c.strip_prefix(&from)?.split_once(" dir=")?.0.to_string()))
}

fn count(requests: &[String], what: &str) -> usize {
    requests.iter().filter(|r| *r == what).count()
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
    s.put("lost/a.txt", b"a of lost\n");
    s.put("lost/b.txt", b"b of lost\n");
    s.put("race/keep.txt", b"keep\n");
    s.put("bin/hydrated.txt", b"hydrated\n");
    s.put("bin/cloud.txt", b"cloud only\n");
    s.put("bin/changed.txt", b"as this PC saw it\n");
    s.put("bin/folder/r1.txt", b"r1\n");
    s.put("bin/folder/r2.txt", b"r2\n");
    s.put("bin/unopened/u.txt", b"u\n");
    s.put("out/hydrated.txt", b"moved out\n");
    s.put("out/cloud.txt", b"moved out, cloud only\n");
    s.put("safe/one.txt", b"one, first version\n");
    s.put("safe/two.txt", b"two, first version\n");
    s.put("off/recycled.txt", b"recycle me\n");
    s.put("off/deleted.txt", b"delete me for good\n");
    s.put("off/cloud-deleted.txt", b"delete me, cloud only\n");
    s.put("off/rename-me.txt", b"rename me\n");
    s.put("off/stay.txt", b"stay\n");
    s.put("off/edit-me.txt", b"edit me\n");
    s.put("off/dir/in.txt", b"in\n");
    s.put("off/bin-dir/h.txt", b"h\n");
    s.put("db/cloud.txt", b"cloud only\n");
    s.put("db/kept.txt", b"on this disk\n");
    s.put("db/recycled.txt", b"recycled with no database\n");
    s.put("db/never/n.txt", b"n\n");
    s.put("deny/delete-me.txt", b"refused for a while\n");
    s.put("deny/no-right.txt", b"no right to delete\n");
    s.put("deny/free.txt", b"free\n");
    s.put("deny/wait/held.txt", b"held back\n");
    s.put("deny/rename-me.txt", b"no right to rename\n");
    s.put("deny/taken-src.txt", b"renamed to a taken name\n");
    s.put("deny/resave.txt", b"first version\n");
    s.put("swap/new.txt", b"the new text\n");
    s.put("swap/doc.txt", b"the old text\n");
    s.put("swap/cloud-new.txt", b"the new text, cloud only\n");
    s.put("swap/cloud-doc.txt", b"the old text, cloud only\n");
    s.put("swap/changed-new.txt", b"moved over a changed file\n");
    s.put("swap/changed-doc.txt", b"as this PC saw it\n");
    s.put("late/a.txt", b"deleted elsewhere, renamed here\n");
    s.put("late/stay.txt", b"stay\n");
    s.put("late/c.txt", b"deleted elsewhere, moved here\n");
    s.put("late/d.txt", b"deleted elsewhere, moved here from this disk\n");
    s.put("late2/keep.txt", b"keep\n");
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
    pc.reads("docs/a.txt", "alpha\n");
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
    // keep.txt was never opened: it is only in the cloud. A rename must not download it, nor upload it again.
    let mark = pc.mark();
    act(&["rename", &pc.path("keep.txt"), &pc.path("kept.txt")]);
    pc.wait(60, "the renamed file has its new name on the server", || server.has("kept.txt") && !server.has("keep.txt"));
    pc.wait(30, "the renamed file is in sync again", || held(&pc.local("kept.txt")).is_some_and(|(_, in_sync)| in_sync));
    pc.idle(20);
    let requests = pc.since(mark).1;
    pc.check(count(&requests, "MOVE keep.txt") == 1, &format!("the rename was one MOVE: {requests:?}"));
    pc.check(!requests.iter().any(|r| r == "GET kept.txt" || r == "GET keep.txt" || r == "PUT kept.txt"), "a rename downloads nothing and uploads nothing");
    pc.check(held(&pc.local("kept.txt")).is_some_and(|(on_disk, _)| on_disk == 0), &format!("the renamed file is still only in the cloud: {}", local_state(&pc.local("kept.txt"))));
    pc.reads("kept.txt", "keep\n");
    act(&["delete", &pc.path("docs/sub")]);
    pc.wait(60, "a deleted folder is gone from the server", || !server.has("docs/sub"));

    println!("== changes of another device arrive");
    server.put("docs/from-server.txt", b"from the server");
    server.put("docs/a.txt", b"alpha from another device");
    server.remove("docs/new.txt");
    pc.poll();
    pc.check(pc.here("docs/from-server.txt"), "a new server file shows up");
    pc.check(!pc.here("docs/new.txt"), "a file deleted on the server is removed here");
    pc.reads("docs/a.txt", "alpha from another device");

    println!("== another device changes a file that is open in a program here");
    // The file is two folders down. While its new version waits, no folder above it may count as checked: a check
    // starts at the top, and goes no further when the top looks unchanged. Before the fix the second check below
    // did nothing, and the file kept its old text until something else changed on the server.
    let open = fs::File::open(pc.local("docs/made/inside.txt")).unwrap();
    server.put("docs/made/inside.txt", b"inside, from another device");
    pc.poll();
    pc.check(!pc.log().contains("updated from server: docs/made/inside.txt"), "while the file is open here, it is left as it is");
    drop(open);
    pc.poll();
    pc.check(pc.log().contains("updated from server: docs/made/inside.txt"), "the next check brings the new version, with no other change on the server");
    pc.reads("docs/made/inside.txt", "inside, from another device");
    pc.poll();
    pc.check(pc.row("").zip(server.dav().stat("").ok()).is_some_and(|(row, now)| row.e.etag == now.etag), "and then the top folder counts as checked again");

    println!("== the Recycle Bin: what the Delete key does");
    act(&["list", &pc.path("bin")]);
    act(&["list", &pc.path("bin/folder")]);
    pc.reads("bin/hydrated.txt", "hydrated\n");
    pc.reads("bin/changed.txt", "as this PC saw it\n");
    pc.reads("bin/folder/r1.txt", "r1\n");
    pc.idle(20);
    // A file that is on this disk. Before the fix: no request at all, the server kept it.
    let mark = pc.mark();
    let result = act(&["recycle", &pc.path("bin/hydrated.txt")]);
    pc.check(result.starts_with("ok") && !pc.here("bin/hydrated.txt"), &format!("a file on this disk goes to the Recycle Bin: {result}"));
    pc.wait(60, "a file sent to the Recycle Bin is deleted on the server", || !server.has("bin/hydrated.txt"));
    let (calls, requests) = pc.since(mark);
    let in_bin = moved_to(&calls, "bin/hydrated.txt");
    pc.check(in_bin.as_deref().is_some_and(|t| t.to_uppercase().contains("$RECYCLE.BIN")), &format!("Windows renames it into the bin: {in_bin:?}"));
    pc.check(count(&requests, "DELETE bin/hydrated.txt") == 1, &format!("with one DELETE: {requests:?}"));
    pc.check(pc.row("bin/hydrated.txt").is_none(), "and its row is gone");
    // A file that is only in the cloud: Windows deletes it for good.
    let result = act(&["recycle", &pc.path("bin/cloud.txt")]);
    pc.wait(60, &format!("a cloud-only file sent to the Recycle Bin is deleted on the server ({result})"), || !server.has("bin/cloud.txt"));
    // A folder that was opened, with a file on this disk and one in the cloud.
    let mark = pc.mark();
    let result = act(&["recycle", &pc.path("bin/folder")]);
    pc.wait(60, &format!("an opened folder sent to the Recycle Bin is deleted on the server ({result})"), || !server.has("bin/folder"));
    let folder_in_bin = moved_to(&pc.since(mark).0, "bin/folder");
    // A folder that was never opened.
    let result = act(&["recycle", &pc.path("bin/unopened")]);
    pc.wait(60, &format!("a never-opened folder sent to the Recycle Bin is deleted on the server ({result})"), || !server.has("bin/unopened"));
    // A file another device changed since this PC saw it: the server's version must stay, and comes back here.
    server.put("bin/changed.txt", b"changed by another device\n");
    let mark = pc.mark();
    let result = act(&["recycle", &pc.path("bin/changed.txt")]);
    pc.wait(60, &format!("the delete of a file the server changed is asked for ({result})"), || count(&pc.since(mark).1, "DELETE bin/changed.txt") >= 1);
    pc.wait(30, "and the server's newer version comes back here", || pc.here("bin/changed.txt"));
    pc.check(server.get("bin/changed.txt").as_deref() == Some(b"changed by another device\n"), "the server keeps the version this PC never had");
    pc.reads("bin/changed.txt", "changed by another device\n");

    println!("== back from the Recycle Bin (its Restore is a rename back)");
    if let Some(target) = &in_bin {
        let result = act(&["rename", target, &pc.path("bin/hydrated.txt")]);
        pc.wait(60, &format!("a restored file is on the server again ({result})"), || server.get("bin/hydrated.txt").as_deref() == Some(b"hydrated\n"));
    }
    if let Some(target) = &folder_in_bin {
        let result = act(&["rename", target, &pc.path("bin/folder")]);
        pc.wait(60, &format!("a restored folder is on the server again with its file ({result})"), || server.get("bin/folder/r1.txt").as_deref() == Some(b"r1\n"));
    } else {
        pc.check(false, "Windows renamed the opened folder into the bin (no rename was seen)");
    }

    println!("== moved out of the folder, to another folder of the drive");
    act(&["list", &pc.path("out")]);
    pc.reads("out/hydrated.txt", "moved out\n");
    for (rel, text) in [("out/hydrated.txt", "moved out\n"), ("out/cloud.txt", "moved out, cloud only\n")] {
        let outside = pc.base.join("outside").join(rel.rsplit('/').next().unwrap()).display().to_string();
        let result = act(&["rename", &pc.path(rel), &outside]);
        pc.wait(60, &format!("{rel} moved out is deleted on the server ({result})"), || !server.has(rel));
        let got = act(&["read", &outside]);
        pc.check(got == format!("ok {} bytes: {text:?}", text.len()), &format!("and is whole where it was moved to ({got})"));
        if rel == "out/hydrated.txt" {
            let result = act(&["rename", &outside, &pc.path(rel)]);
            pc.wait(60, &format!("moved back in, it is on the server again ({result})"), || server.get(rel).as_deref() == Some(text.as_bytes()));
        }
    }

    println!("== the server deletes a folder this PC never opened");
    server.remove("never");
    pc.poll();
    pc.check(!pc.here("never"), &format!("it is removed here: {}", local_state(&pc.local("never"))));

    println!("== the server deletes a folder that holds files of the block list made here");
    act(&["list", &pc.path("gone")]);
    act(&["list", &pc.path("gone/inner")]);
    pc.reads("gone/x.txt", "x\n");
    act(&["write", &pc.path("gone/Thumbs.db"), "local only"]);
    act(&["write", &pc.path("gone/inner/debug.log"), "local only too"]);
    pc.idle(20);
    server.remove("gone");
    pc.poll();
    for rel in ["gone/x.txt", "gone/y.txt", "gone/inner/z.txt"] {
        pc.check(!pc.here(rel), &format!("the server's file {rel} is removed here: {}", local_state(&pc.local(rel))));
    }
    for rel in ["gone", "gone/Thumbs.db", "gone/inner", "gone/inner/debug.log"] {
        pc.check(pc.here(rel), &format!("{rel}, which is only on this PC, stays"));
    }
    let rows: Vec<bool> = ["gone", "gone/x.txt", "gone/inner", "gone/inner/z.txt"].into_iter().map(|r| pc.row(r).is_some()).collect();
    pc.check(rows.iter().all(|r| !r), &format!("no row of the deleted folder stays: {rows:?}"));
    pc.check(!server.has("gone"), "nothing of it went back to the server");
    // A file made in what is left goes up, in a folder made again.
    act(&["write", &pc.path("gone/kept-new.txt"), "made after the delete"]);
    pc.wait(60, "a new file in the kept folder is uploaded", || server.get("gone/kept-new.txt").as_deref() == Some(b"made after the delete"));
    pc.check(!server.has("gone/Thumbs.db") && !server.has("gone/inner"), "the files of the block list still stay off the server");

    println!("== an edit in a folder that another device deleted");
    act(&["list", &pc.path("lost")]);
    pc.reads("lost/a.txt", "a of lost\n");
    pc.idle(20);
    server.remove("lost");
    act(&["write", &pc.path("lost/a.txt"), "edited after the folder was deleted"]);
    pc.wait(60, "the edit reaches the server, in a folder made again", || server.get("lost/a.txt").as_deref() == Some(b"edited after the folder was deleted"));
    pc.poll();
    pc.check(!pc.here("lost/b.txt"), &format!("the folder's other file, which the server no longer has, is removed here: {}", local_state(&pc.local("lost/b.txt"))));
    pc.check(pc.here("lost/a.txt") && !server.has("lost/b.txt"), "the edited file stays, and nothing else went up");

    println!("== another device renames a file, only the letter case differs");
    act(&["list", &pc.path("Mixed")]);
    pc.reads("Mixed/note.txt", "note\n");
    pc.idle(20);
    // As delete + create (another file with another id).
    server.remove("Mixed/note.txt");
    server.put("Mixed/NOTE.txt", b"NOTE, the new one\n");
    pc.poll();
    let shown = act(&["list", &pc.path("Mixed")]);
    pc.check(shown == "ok NOTE.txt", &format!("the folder shows the new name: {shown}"));
    pc.reads("Mixed/NOTE.txt", "NOTE, the new one\n");
    let (old_row, new_row) = (pc.row("Mixed/note.txt").is_some(), pc.row("Mixed/NOTE.txt").is_some());
    pc.check(!old_row && new_row, &format!("the store has the new name only (old {old_row}, new {new_row})"));
    pc.poll();
    let shown = act(&["list", &pc.path("Mixed")]);
    pc.check(shown == "ok NOTE.txt", &format!("one more check changes nothing: {shown}"));
    // As a rename (the same file, the same id).
    pc.idle(20);
    server.rename("Mixed/NOTE.txt", "Mixed/Note.txt");
    pc.poll();
    let shown = act(&["list", &pc.path("Mixed")]);
    pc.check(shown == "ok Note.txt", &format!("a rename in letter case only is followed here: {shown}"));
    pc.reads("Mixed/Note.txt", "NOTE, the new one\n");
    pc.check(pc.row("Mixed/Note.txt").is_some() && pc.row("Mixed/NOTE.txt").is_none(), "and in the store");

    println!("== a file made here while the server's answer is on its way");
    act(&["list", &pc.path("race")]);
    server.put("race/other.txt", b"other\n"); // so that the check lists the folder
    {
        let (path, core, other) = (pc.path("race/made-meanwhile.txt"), pc.core.clone(), server.clone());
        server.before_answer("PROPFIND", "race", move || {
            // The answer (without this file) is made. Now the user saves a file, and its upload lands.
            act(&["write", &path, "made while the answer was on its way"]);
            let end = Instant::now() + Duration::from_secs(40);
            while !(other.has("race/made-meanwhile.txt") && core.st().get("race/made-meanwhile.txt").is_some()) && Instant::now() < end {
                thread::sleep(Duration::from_millis(50));
            }
            thread::sleep(Duration::from_millis(1200));
        });
    }
    pc.poll();
    pc.check(server.has("race/made-meanwhile.txt"), "the file was uploaded while the answer was on its way");
    pc.check(held(&pc.local("race/made-meanwhile.txt")).is_some_and(|(on_disk, _)| on_disk > 0), &format!("and it is still here with its data: {}", local_state(&pc.local("race/made-meanwhile.txt"))));
    pc.check(pc.here("race/other.txt"), "the server's new file of that answer shows up");
    pc.check(!pc.log().contains("removed locally (deleted on server): race/made-meanwhile.txt"), "it was not removed as \"deleted on the server\"");

    println!("== a folder made here under a name the server already has");
    server.put("both/server.txt", b"made on another device\n");
    act(&["mkdir", &pc.path("both")]);
    act(&["write", &pc.path("both/local.txt"), "made here"]);
    pc.wait(60, "this PC's file is on the server", || server.get("both/local.txt").as_deref() == Some(b"made here"));
    pc.wait(60, "the server's file in it shows up here", || pc.here("both/server.txt"));
    pc.reads("both/server.txt", "made on another device\n");
    pc.check(server.get("both/server.txt").as_deref() == Some(b"made on another device\n"), "and is untouched on the server");

    println!("== a delete the server refuses is not asked for twice a second");
    server.fail_times("DELETE", "docs/from-server.txt", 500, 10_000);
    let mark = pc.mark();
    act(&["delete", &pc.path("docs/from-server.txt")]);
    pc.wait(30, "the delete is asked for", || count(&pc.since(mark).1, "DELETE docs/from-server.txt") >= 1);
    thread::sleep(Duration::from_secs(7));
    let asked = count(&pc.since(mark).1, "DELETE docs/from-server.txt");
    pc.check((2..=4).contains(&asked), &format!("in 7 seconds it is asked for 2 to 4 times (waits of 2 s, 4 s, ...): {asked}"));
    server.heal();
    pc.wait(60, "when the server takes it, the delete goes through", || !server.has("docs/from-server.txt"));

    println!("== a change the server refuses holds back only the changes that have to do with it");
    act(&["list", &pc.path("deny")]);
    act(&["list", &pc.path("deny/wait")]);
    pc.idle(20);
    server.fail_times("DELETE", "deny/delete-me.txt", 500, 10_000);
    let mark = pc.mark();
    act(&["delete", &pc.path("deny/delete-me.txt")]);
    pc.wait(30, "the delete is asked for, and refused", || count(&pc.since(mark).1, "DELETE deny/delete-me.txt") >= 1);
    // Before the fix nothing made after a refused change reached the server, until the app was started again.
    act(&["delete", &pc.path("deny/free.txt")]);
    act(&["rename", &pc.path("deny/wait/held.txt"), &pc.path("deny/wait/moved.txt")]);
    pc.wait(20, "a delete made after it reaches the server while the first one still waits", || !server.has("deny/free.txt"));
    pc.wait(20, "and so does a rename", || server.has("deny/wait/moved.txt") && !server.has("deny/wait/held.txt"));
    pc.check(server.has("deny/delete-me.txt") && pc.waiting() > 0, "(the first one is still refused, and still waits)");
    server.heal();
    pc.wait(60, "when the server takes the first one, it goes through too", || !server.has("deny/delete-me.txt"));

    println!("== a delete the server does not allow (an item shared without that right)");
    pc.idle(10);
    server.fail_times("DELETE", "deny/no-right.txt", 403, 10_000);
    let mark = pc.mark();
    act(&["delete", &pc.path("deny/no-right.txt")]);
    pc.wait(30, "the delete is asked for", || count(&pc.since(mark).1, "DELETE deny/no-right.txt") >= 1);
    // Before the fix it was asked for again without end, and the item stayed away from this PC.
    pc.wait(30, "the item comes back here", || pc.here("deny/no-right.txt"));
    pc.idle(10);
    thread::sleep(Duration::from_secs(4));
    let asked = count(&pc.since(mark).1, "DELETE deny/no-right.txt");
    pc.check(asked == 1 && pc.waiting() == 0, &format!("the delete is asked for once, and nothing is left waiting: {asked}, {}", pc.waiting()));
    pc.reads("deny/no-right.txt", "no right to delete\n");
    pc.check(server.get("deny/no-right.txt").as_deref() == Some(b"no right to delete\n"), "the server has it as before");
    server.heal();

    println!("== a rename the server does not allow");
    pc.idle(10);
    server.fail_times("MOVE", "deny/rename-me.txt", 403, 10_000);
    let mark = pc.mark();
    let result = act(&["rename", &pc.path("deny/rename-me.txt"), &pc.path("deny/renamed.txt")]);
    // Before the fix the rename was asked for again without end; the item kept the new name here, could not be
    // renamed or deleted ("in use"), and held back every later change.
    pc.wait(60, &format!("the item gets its old name back here ({result})"), || pc.here("deny/rename-me.txt") && !pc.here("deny/renamed.txt"));
    pc.idle(10);
    pc.check(server.has("deny/rename-me.txt") && !server.has("deny/renamed.txt"), "the server has it as before");
    pc.check(pc.row("deny/rename-me.txt").is_some() && pc.row("deny/renamed.txt").is_none(), "and so has the store");
    let moves = count(&pc.since(mark).1, "MOVE deny/rename-me.txt");
    pc.check(moves == 1 && pc.waiting() == 0, &format!("the move was asked for once, and nothing is left waiting: {moves}, {}", pc.waiting()));
    pc.reads("deny/rename-me.txt", "no right to rename\n");
    pc.wait(30, "and it is in sync", || held(&pc.local("deny/rename-me.txt")).is_some_and(|(_, in_sync)| in_sync));
    server.heal();
    let result = act(&["rename", &pc.path("deny/rename-me.txt"), &pc.path("deny/renamed.txt")]);
    pc.wait(60, &format!("when the server allows it, the same rename goes through ({result})"), || server.has("deny/renamed.txt") && !server.has("deny/rename-me.txt"));

    println!("== a rename to a name that another device has just used");
    pc.idle(10);
    server.put("deny/taken.txt", b"from another device\n"); // this PC has not checked the server since
    let result = act(&["rename", &pc.path("deny/taken-src.txt"), &pc.path("deny/taken.txt")]);
    pc.wait(60, &format!("the item gets its old name back here ({result})"), || pc.here("deny/taken-src.txt"));
    pc.idle(10);
    pc.poll();
    pc.check(pc.waiting() == 0, &format!("nothing is left waiting: {}", pc.waiting()));
    pc.reads("deny/taken.txt", "from another device\n");
    pc.reads("deny/taken-src.txt", "renamed to a taken name\n");
    let both = (server.get("deny/taken.txt"), server.get("deny/taken-src.txt"));
    pc.check(both == (Some(b"from another device\n".to_vec()), Some(b"renamed to a taken name\n".to_vec())), "the server has both files, untouched");

    println!("== a program saves by deleting the file and writing it anew; another device changed the file meanwhile");
    pc.reads("deny/resave.txt", "first version\n");
    pc.idle(20);
    server.put("deny/resave.txt", b"changed by another device\n");
    let result = act(&["resave", &pc.path("deny/resave.txt"), "saved here"]);
    let copy = || server.paths().into_iter().find(|p| p.starts_with("deny/resave (conflict "));
    pc.wait(60, &format!("this PC's text goes to the server as a copy beside the file ({result})"), || copy().and_then(|c| server.get(&c)).as_deref() == Some(b"saved here"));
    // Before the fix this PC's text replaced the version of the other device, which this PC never had.
    pc.check(server.get("deny/resave.txt").as_deref() == Some(b"changed by another device\n"), "the version of the other device is not overwritten");
    pc.idle(20);
    pc.poll();
    pc.reads("deny/resave.txt", "changed by another device\n");

    println!("== a file moved over another file (Replace)");
    act(&["list", &pc.path("swap")]);
    pc.reads("swap/new.txt", "the new text\n");
    pc.reads("swap/doc.txt", "the old text\n");
    pc.idle(20);
    // The first pair is on this disk, the second is only in the cloud.
    for (from, to, text) in [("swap/new.txt", "swap/doc.txt", "the new text\n"), ("swap/cloud-new.txt", "swap/cloud-doc.txt", "the new text, cloud only\n")] {
        let mark = pc.mark();
        let result = act(&["rename", &pc.path(from), &pc.path(to)]);
        if !result.starts_with("ok") {
            println!("PROBE replace: Windows did not do it: {result}");
            continue;
        }
        // Before the fix the server refused the move each time (the name is taken), and it was asked for without end.
        pc.wait(60, &format!("{to}: the server has the moved file under the name"), || server.get(to).as_deref() == Some(text.as_bytes()) && !server.has(from));
        pc.idle(20);
        let (calls, requests) = pc.since(mark);
        for c in &calls {
            println!("PROBE replace: windows: {c}");
        }
        println!("PROBE replace: requests: {requests:?}");
        pc.check(pc.waiting() == 0, &format!("nothing is left waiting: {}", pc.waiting()));
        pc.check(!pc.here(from), "the old name is free here");
        let same = pc.row(to).zip(server.dav().stat(to).ok()).is_some_and(|(row, now)| row.e.id == now.id && row.e.etag == now.etag);
        pc.check(same && pc.row(from).is_none(), "the store has the file as the server has it");
        pc.poll();
        pc.reads(to, text);
    }
    // The file that is replaced was changed by another device, and this PC has not seen that version.
    server.put("swap/changed-doc.txt", b"changed by another device\n");
    let result = act(&["rename", &pc.path("swap/changed-new.txt"), &pc.path("swap/changed-doc.txt")]);
    if result.starts_with("ok") {
        pc.wait(60, "moved over a file that another device changed: the moved file gets its old name back", || pc.here("swap/changed-new.txt"));
        pc.idle(10);
        pc.poll();
        let both = (server.get("swap/changed-doc.txt"), server.get("swap/changed-new.txt"));
        pc.check(both == (Some(b"changed by another device\n".to_vec()), Some(b"moved over a changed file\n".to_vec())), "the server keeps both, the changed one untouched");
        pc.reads("swap/changed-doc.txt", "changed by another device\n");
        pc.reads("swap/changed-new.txt", "moved over a changed file\n");
        pc.check(pc.waiting() == 0, &format!("nothing is left waiting: {}", pc.waiting()));
    } else {
        println!("PROBE replace: Windows did not do it: {result}");
    }

    println!("== another device deletes a file while this PC renames it");
    act(&["list", &pc.path("late")]);
    pc.idle(20);
    server.remove("late/a.txt");
    {
        let (from, to, other) = (pc.path("late/a.txt"), pc.path("late/b.txt"), server.clone());
        // The server holds its answer to the move for a while: during the check below, the rename is made on
        // this PC and not on the server yet.
        server.before_answer("MOVE", "late/a.txt", || thread::sleep(Duration::from_secs(3)));
        server.before_answer("PROPFIND", "late", move || {
            act(&["rename", &from, &to]);
            let end = Instant::now() + Duration::from_secs(20);
            while !other.requests().iter().any(|r| r == "MOVE late/a.txt") && Instant::now() < end {
                thread::sleep(Duration::from_millis(50));
            }
        });
    }
    pc.poll();
    pc.idle(20);
    pc.poll();
    // Before the fix the check dropped the item's rows while the rename waited. The renamed file then stayed here
    // for good, with no row: a file that is only in the cloud, and that the server no longer has.
    pc.check(!pc.here("late/b.txt") && !pc.here("late/a.txt"), &format!("the file is removed here, under its new name too: {}", local_state(&pc.local("late/b.txt"))));
    pc.check(pc.row("late/a.txt").is_none() && pc.row("late/b.txt").is_none() && pc.here("late/stay.txt"), "no row of it stays, and the file beside it does");
    pc.check(pc.waiting() == 0, &format!("nothing is left waiting: {}", pc.waiting()));

    println!("== another device deletes a file while this PC moves it to another folder");
    act(&["list", &pc.path("late2")]);
    pc.reads("late/d.txt", "deleted elsewhere, moved here from this disk\n");
    pc.idle(20);
    pc.poll();
    // The first file is only in the cloud, the second is on this disk. This PC has not checked the server since.
    for name in ["c.txt", "d.txt"] {
        let (from, to) = (format!("late/{name}"), format!("late2/{name}"));
        server.remove(&from);
        let mark = pc.mark();
        let result = act(&["rename", &pc.path(&from), &pc.path(&to)]);
        pc.wait(30, &format!("{name}: the move is asked for ({result})"), || count(&pc.since(mark).1, &format!("MOVE {from}")) >= 1);
        pc.idle(20);
        pc.poll();
        pc.idle(20);
        pc.poll();
        // Before the fix only the folder it came from was listed again, and the file stayed in the other one for
        // good: in the store, shown as in sync, and not on the server.
        pc.check(!pc.here(&to) && !pc.here(&from), &format!("{name}: the file is removed here, in the folder it was moved to: {}", local_state(&pc.local(&to))));
        pc.check(pc.row(&to).is_none() && pc.row(&from).is_none(), &format!("{name}: no row of it stays"));
        pc.check(!server.has(&to) && pc.waiting() == 0, &format!("{name}: it is not sent to the server again, and nothing is left waiting: {}", pc.waiting()));
    }
    pc.check(pc.here("late2/keep.txt") && pc.here("late/stay.txt"), "the files beside them stay");

    // What most programs do when they save (Office, editors): the new text goes into a helper file, which then
    // takes the place of the old file. Windows calls no rename for it; the file at the path is a new plain file.
    println!("== a program saves by putting a new file in the place of the old one");
    act(&["list", &pc.path("safe")]);
    pc.reads("safe/one.txt", "one, first version\n");
    pc.idle(20);
    let ids = || (server.dav().stat("safe/one.txt").map(|e| e.id).ok(), server.dav().stat("safe/two.txt").map(|e| e.id).ok());
    let before = ids();
    // one.txt is on this disk, two.txt is only in the cloud.
    for (rel, text) in [("safe/one.txt", "one, second version"), ("safe/two.txt", "two, second version")] {
        let mark = pc.mark();
        let result = act(&["replace", &pc.path(rel), text]);
        pc.wait(45, &format!("{rel}: the saved version reaches the server ({result})"), || server.get(rel).as_deref() == Some(text.as_bytes()));
        pc.idle(10);
        let requests = pc.since(mark).1;
        let (puts, deletes) = (count(&requests, &format!("PUT {rel}")), count(&requests, &format!("DELETE {rel}")));
        pc.check(puts == 1 && deletes == 0, &format!("as one upload over the server's file, which is not deleted: {requests:?}"));
        pc.check(held(&pc.local(rel)).is_some_and(|(on_disk, _)| on_disk > 0), &format!("and the saved file is here with its data: {}", local_state(&pc.local(rel))));
    }
    let after = ids();
    pc.check(before.0.is_some() && before.1.is_some() && before == after, &format!("the server's files are the same files as before (ids {before:?}, now {after:?})"));
    let left: Vec<String> = server.paths().into_iter().filter(|p| p.starts_with("safe")).collect();
    pc.check(left == ["safe/", "safe/one.txt", "safe/two.txt"], &format!("and the helper files are not on the server: {left:?}"));

    println!("== renamed, deleted and sent to the Recycle Bin while Cloud Sync is not running");
    act(&["list", &pc.path("off")]);
    act(&["list", &pc.path("off/dir")]);
    act(&["list", &pc.path("off/bin-dir")]);
    for (rel, text) in [("off/recycled.txt", "recycle me\n"), ("off/deleted.txt", "delete me for good\n"), ("off/stay.txt", "stay\n"), ("off/edit-me.txt", "edit me\n"), ("off/bin-dir/h.txt", "h\n")] {
        pc.reads(rel, text);
    }
    let before: Vec<String> = server.paths().into_iter().filter(|p| !p.starts_with("off")).collect();
    pc.disconnect();
    let did = |what: &str, result: String| {
        println!("PROBE while closed: {what}: {result}");
        result.starts_with("ok")
    };
    let recycled = did("recycle a file that is on this disk", act(&["recycle", &pc.path("off/recycled.txt")])) && !pc.here("off/recycled.txt");
    let deleted = did("delete for good a file that is on this disk", act(&["delete", &pc.path("off/deleted.txt")]));
    let cloud_deleted = did("delete for good a cloud-only file", act(&["delete", &pc.path("off/cloud-deleted.txt")]));
    let renamed = did("rename a cloud-only file", act(&["rename", &pc.path("off/rename-me.txt"), &pc.path("off/renamed.txt")]));
    let dir_renamed = did("rename a folder", act(&["rename", &pc.path("off/dir"), &pc.path("off/dir2")]));
    let dir_recycled = did("recycle a folder", act(&["recycle", &pc.path("off/bin-dir")])) && !pc.here("off/bin-dir");
    let edited = did("edit a file", act(&["write", &pc.path("off/edit-me.txt"), "edited while closed"]));
    let made = did("make a file", act(&["write", &pc.path("off/new.txt"), "made while closed"]));
    for rel in ["off", "off/recycled.txt", "off/deleted.txt", "off/cloud-deleted.txt", "off/rename-me.txt", "off/renamed.txt", "off/dir", "off/dir2", "off/dir2/in.txt", "off/bin-dir", "off/stay.txt", "off/edit-me.txt"] {
        let (id, state) = (pc.row(rel).and_then(|r| r.local_id), local_state(&pc.local(rel)));
        println!("PROBE while closed: {rel}: {state}; the id the store has: {id:?}, now at: {:?}", id.map(|i| path_of_id(&pc.root, i)));
    }
    let mark = pc.mark();
    pc.connect();
    if recycled {
        pc.wait(60, "the file sent to the Recycle Bin while closed is deleted on the server", || !server.has("off/recycled.txt"));
    }
    if renamed {
        pc.wait(60, "the file renamed while closed has its new name on the server", || server.has("off/renamed.txt") && !server.has("off/rename-me.txt"));
    }
    if dir_renamed {
        pc.wait(60, "the folder renamed while closed has its new name on the server, with its file", || server.has("off/dir2/in.txt") && !server.has("off/dir"));
    }
    if dir_recycled {
        pc.wait(60, "the folder sent to the Recycle Bin while closed is deleted on the server", || !server.has("off/bin-dir"));
    }
    if edited {
        pc.wait(60, "the edit made while closed is on the server", || server.get("off/edit-me.txt").as_deref() == Some(b"edited while closed"));
    }
    if made {
        pc.wait(60, "the file made while closed is on the server", || server.get("off/new.txt").as_deref() == Some(b"made while closed"));
    }
    pc.idle(30);
    pc.poll();
    pc.idle(20);
    let (calls, requests) = pc.since(mark);
    for c in &calls {
        println!("PROBE after the start: windows: {c}");
    }
    println!("PROBE after the start: requests: {requests:?}");
    println!("PROBE after the start: the folder shows: {}", act(&["list", &pc.path("off")]));
    // Deleted for good: nothing on this PC proves who removed it. The server keeps it, and it comes back.
    if deleted {
        pc.check(server.get("off/deleted.txt").as_deref() == Some(b"delete me for good\n"), "a file deleted for good while closed is NOT deleted on the server");
        pc.check(pc.here("off/deleted.txt"), "it comes back here");
    }
    if cloud_deleted {
        pc.check(server.has("off/cloud-deleted.txt") && pc.here("off/cloud-deleted.txt"), "the same for a cloud-only file deleted while closed");
    }
    let deletes: Vec<&String> = requests.iter().filter(|r| r.starts_with("DELETE ")).collect();
    let allowed = ["DELETE off/recycled.txt", "DELETE off/bin-dir", "DELETE off/bin-dir/h.txt"];
    pc.check(deletes.iter().all(|d| allowed.contains(&d.as_str())), &format!("the only deletes sent are those of the items in the Recycle Bin: {deletes:?}"));
    if renamed {
        pc.check(count(&requests, "MOVE off/rename-me.txt") == 1, "the rename made while closed was one MOVE");
        pc.check(!requests.iter().any(|r| r == "PUT off/renamed.txt" || r.starts_with("GET off/rename")), "with no download and no upload");
        pc.reads("off/renamed.txt", "rename me\n");
    }
    pc.reads("off/stay.txt", "stay\n");
    let now: Vec<String> = server.paths().into_iter().filter(|p| !p.starts_with("off")).collect();
    pc.check(before == now, "nothing outside that folder changed on the server");

    println!("== the database is lost, and the server deletes items meanwhile");
    act(&["list", &pc.path("db")]);
    pc.reads("db/kept.txt", "on this disk\n");
    pc.reads("db/recycled.txt", "recycled with no database\n");
    pc.disconnect();
    pc.core.st().clear().unwrap();
    println!("PROBE no database: recycle a file: {}", act(&["recycle", &pc.path("db/recycled.txt")]));
    server.remove("db/cloud.txt");
    server.remove("db/kept.txt");
    server.remove("db/never");
    let mark = pc.mark();
    pc.connect();
    pc.idle(20);
    // Folders the user makes at this moment: empty, not uploaded yet, so Windows has them as plain folders.
    // The check that takes the account over again must leave them alone (it removed them before the fix).
    fs::create_dir_all(pc.local("db/made-here/inner")).unwrap();
    pc.poll();
    pc.check(pc.here("db/made-here/inner"), &format!("empty folders made here just before the check stay: {}", local_state(&pc.local("db/made-here"))));
    pc.wait(60, "and they reach the server", || server.has("db/made-here/inner"));
    pc.idle(20);
    let requests = pc.since(mark).1;
    pc.check(!requests.iter().any(|r| r.starts_with("DELETE ") || r.starts_with("MOVE ")), &format!("with no database, no delete and no move is sent: {:?}", requests.iter().filter(|r| !r.starts_with("PROPFIND")).collect::<Vec<_>>()));
    pc.check(server.has("db/recycled.txt"), "the file recycled meanwhile stays on the server");
    pc.check(!pc.here("db/cloud.txt"), &format!("the placeholder of a cloud-only file the server deleted is removed: {}", local_state(&pc.local("db/cloud.txt"))));
    pc.check(!pc.here("db/never"), &format!("and that of a never-opened folder: {}", local_state(&pc.local("db/never"))));
    pc.check(pc.here("db/kept.txt"), "a file with data on this disk stays, though the server deleted it");
    pc.check(pc.row("").is_some_and(|r| r.listed) && pc.row("docs/a.txt").is_some(), "the store knows the account again");

    println!("== the Cloud Sync folder itself is sent to the Recycle Bin and made anew, the store is not emptied");
    // One start and stop, so that the store has the NTFS id of every item again.
    pc.disconnect();
    pc.connect();
    pc.disconnect();
    let ids = pc.core.st().all().map(|rows| rows.iter().filter(|r| r.local_id.is_some()).count()).unwrap_or(0);
    pc.check(ids > 5, &format!("the store has the NTFS ids of the local copies: {ids}"));
    let before = server.paths();
    println!("PROBE new folder: unregister: {:?}", pc.id.unregister());
    println!("PROBE new folder: recycle the folder: {}", act(&["recycle", &pc.root.display().to_string()]));
    pc.check(!pc.root.exists(), "the old folder is gone from its place");
    fs::create_dir_all(&pc.root).unwrap();
    Pc::register(&pc.id, &pc.root);
    let mark = pc.mark();
    pc.connect();
    pc.idle(20);
    pc.poll();
    pc.idle(20);
    let requests = pc.since(mark).1;
    pc.check(!requests.iter().any(|r| r.starts_with("DELETE ") || r.starts_with("MOVE ") || r.starts_with("PUT ")), &format!("an empty new folder sends no delete, no move and no upload: {:?}", requests.iter().filter(|r| !r.starts_with("PROPFIND")).collect::<Vec<_>>()));
    pc.check(server.paths() == before, "the server has what it had");
    let ids = pc.core.st().all().map(|rows| rows.iter().filter(|r| r.local_id.is_some()).count()).unwrap_or(99);
    println!("PROBE new folder: NTFS ids left in the store: {ids}; the folder shows: {}", act(&["list", &pc.path("")]));
    pc.poll();
    let shown = act(&["list", &pc.path("")]);
    pc.check(shown.contains("docs") && shown.contains("kept.txt"), &format!("the new folder is filled from the server: {shown}"));

    println!("== the engine is stopped (sign-out, quit)");
    pc.idle(20);
    pc.core.stop_worker();
    println!("PROBE after the stop: {}", act(&["write", &pc.path("after-stop.txt"), "made after the engine was stopped"]));
    thread::sleep(Duration::from_secs(4));
    pc.check(pc.here("after-stop.txt") && !server.has("after-stop.txt"), "a stopped engine sends nothing more to the server; the file stays on this PC");

    let failures = pc.failures.lock().unwrap().clone();
    drop(pc);
    assert!(failures.is_empty(), "{} checks failed:\n{}", failures.len(), failures.join("\n"));
}
