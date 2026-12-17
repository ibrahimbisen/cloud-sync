//! Two-way sync against a real WebDAV server (never a personal Nextcloud). Set
//! CLOUDSYNC_TEST_DAV=http://127.0.0.1:8765, CLOUDSYNC_TEST_USER and CLOUDSYNC_TEST_PASS, e.g. with
//! `wsgidav --config tests/wsgidav.yaml --root /tmp/davroot`. Without them these tests do nothing.
//! Each test works in its own server folder with two or three "machines" (folders + state files).

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Once,
    time::Duration,
};

use cloudsync::{
    blocklist::Blocklist,
    dav::{Dav, DavError},
    engine::{Engine, Options, Report},
    state::State,
};

struct Server {
    url: String,
    user: String,
    pass: String,
}

fn server() -> Option<Server> {
    let url = std::env::var("CLOUDSYNC_TEST_DAV").ok()?;
    static ENV: Once = Once::new();
    ENV.call_once(|| {
        // Local deletions go to $XDG_DATA_HOME/Trash: keep them out of the real one.
        let d = std::env::temp_dir().join(format!("cs-it-data-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        std::env::set_var("XDG_DATA_HOME", d);
    });
    Some(Server {
        url: url.trim_end_matches('/').to_string(),
        user: std::env::var("CLOUDSYNC_TEST_USER").unwrap_or_default(),
        pass: std::env::var("CLOUDSYNC_TEST_PASS").unwrap_or_default(),
    })
}

/// A fresh server folder and a scratch directory for one test.
struct World {
    s: Server,
    url: String,
    dir: PathBuf,
}

impl World {
    fn new(name: &str) -> Option<World> {
        let Some(s) = server() else {
            eprintln!("CLOUDSYNC_TEST_DAV not set: skipping");
            return None;
        };
        let top = Dav::new(&s.url, &s.user, &s.pass);
        let folder = format!("it-{name}-{}", std::process::id());
        let _ = top.delete(&folder, None);
        top.mkcol(&folder).expect("MKCOL test folder");
        let dir = std::env::temp_dir().join(format!("cs-it-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Some(World { url: format!("{}/{folder}", s.url), s, dir })
    }

    fn dav(&self) -> Dav {
        Dav::new(&self.url, &self.s.user, &self.s.pass)
    }

    fn machine(&self, name: &str) -> Machine {
        let root = self.dir.join(name);
        fs::create_dir_all(&root).unwrap();
        self.machine_at(name, root)
    }

    fn machine_at(&self, name: &str, root: PathBuf) -> Machine {
        let db = State::open(&self.dir.join(format!("{name}.sqlite"))).unwrap();
        let eng = Engine::new(root.clone(), self.dav(), db, Blocklist::defaults(), &format!("{}\n{}", self.url, root.display())).unwrap();
        Machine { root, eng }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        if let Some((base, folder)) = self.url.rsplit_once('/') {
            let _ = Dav::new(base, &self.s.user, &self.s.pass).delete(folder, None);
        }
    }
}

struct Machine {
    root: PathBuf,
    eng: Engine,
}

impl Machine {
    fn sync(&mut self) -> Report {
        let r = self.eng.sync_once(Options::default()).expect("sync");
        assert!(r.errors.is_empty(), "sync errors: {:?}", r.errors);
        r
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
    fn write(&self, rel: &str, text: &str) {
        let p = self.p(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    fn read(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.p(rel)).ok()
    }
    fn exists(&self, rel: &str) -> bool {
        self.p(rel).exists()
    }
    /// Every file below the root as "path=content", sorted.
    fn files(&self) -> Vec<String> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let p = e.path();
                if p.is_dir() {
                    walk(base, &p, out);
                } else {
                    let rel = p.strip_prefix(base).unwrap().to_string_lossy().to_string();
                    out.push(format!("{rel}={}", fs::read_to_string(&p).unwrap_or_default()));
                }
            }
        }
        let mut out = vec![];
        walk(&self.root, &self.root, &mut out);
        out.sort();
        out
    }
}

fn remote_text(w: &World, rel: &str) -> Option<String> {
    let mut f = tempfile();
    let got = w.dav().get(rel, &mut f.1);
    let text = fs::read_to_string(&f.0).unwrap();
    let _ = fs::remove_file(&f.0);
    match got {
        Ok(_) => Some(text),
        Err(DavError::NotFound) => None,
        Err(e) => panic!("GET {rel}: {e}"),
    }
}

fn tempfile() -> (PathBuf, fs::File) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!("cs-it-get-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let f = fs::File::create(&p).unwrap();
    (p, f)
}

#[test]
fn two_machines_sync_both_ways() {
    let Some(w) = World::new("both") else { return };
    let (mut a, mut b) = (w.machine("a"), w.machine("b"));

    a.write("hello.txt", "hello from a");
    a.write("docs/notes/today.md", "# today");
    a.write("emptydir/.keep", "");
    a.write("with space & ü.txt", "unicode");
    let r = a.sync();
    assert_eq!(r.uploaded, 4);
    assert_eq!(remote_text(&w, "docs/notes/today.md").as_deref(), Some("# today"));

    let r = b.sync();
    assert_eq!(r.downloaded, 4);
    assert_eq!(a.files(), b.files());

    // An edit on b reaches a.
    b.write("docs/notes/today.md", "# today, edited on b");
    assert_eq!(b.sync().uploaded, 1);
    assert_eq!(a.sync().downloaded, 1);
    assert_eq!(a.read("docs/notes/today.md").as_deref(), Some("# today, edited on b"));

    // A second pass with nothing changed does nothing.
    assert_eq!(a.sync().changes(), 0);
    assert_eq!(b.sync().changes(), 0);

    // Deletes are passed on (the file was synced before and unchanged).
    fs::remove_file(a.p("hello.txt")).unwrap();
    assert_eq!(a.sync().deleted_remote, 1);
    assert_eq!(remote_text(&w, "hello.txt"), None);
    assert_eq!(b.sync().deleted_local, 1);
    assert!(!b.exists("hello.txt"));

    // A deleted folder goes as a whole.
    fs::remove_dir_all(b.p("docs")).unwrap();
    assert_eq!(b.sync().deleted_remote, 1);
    let r = a.sync();
    assert_eq!(r.deleted_local, 1);
    assert!(!a.exists("docs"));
    assert_eq!(a.files(), b.files());
}

#[test]
fn changed_on_both_sides_keeps_both() {
    let Some(w) = World::new("conflict") else { return };
    let (mut a, mut b) = (w.machine("a"), w.machine("b"));
    a.write("plan.txt", "v1");
    a.sync();
    b.sync();

    a.write("plan.txt", "v2 from a");
    b.write("plan.txt", "v2 from b, longer");
    a.sync();
    let r = b.sync();
    assert_eq!(r.conflicts, 1);

    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let copy = format!("plan (conflict {date}).txt");
    // The server's version keeps the name; b's edit is kept next to it, here and on the server.
    assert_eq!(b.read("plan.txt").as_deref(), Some("v2 from a"));
    assert_eq!(b.read(&copy).as_deref(), Some("v2 from b, longer"));
    assert_eq!(remote_text(&w, &copy).as_deref(), Some("v2 from b, longer"));
    assert_eq!(remote_text(&w, "plan.txt").as_deref(), Some("v2 from a"));
    a.sync();
    assert_eq!(a.files(), b.files());
}

#[test]
fn first_sync_merges_and_never_deletes() {
    let Some(w) = World::new("first") else { return };
    let mut a = w.machine("a");
    a.write("server-only.txt", "from the server");
    a.write("both-same.txt", "same");
    a.write("both-different.txt", "server version");
    a.sync();

    // A machine that already has files, never synced: nothing may be deleted on either side.
    let mut c = w.machine("c");
    c.write("local-only.txt", "from c");
    c.write("both-same.txt", "same");
    c.write("both-different.txt", "c version!");
    let r = c.sync();
    assert_eq!((r.deleted_local, r.deleted_remote), (0, 0));
    assert_eq!(r.conflicts, 1);
    assert_eq!(c.read("server-only.txt").as_deref(), Some("from the server"));
    assert_eq!(c.read("both-same.txt").as_deref(), Some("same"));
    assert_eq!(c.read("both-different.txt").as_deref(), Some("server version"));
    assert_eq!(remote_text(&w, "local-only.txt").as_deref(), Some("from c"));
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    assert_eq!(c.read(&format!("both-different (conflict {date}).txt")).as_deref(), Some("c version!"));

    // An empty folder signing in to a full account downloads; it does not mirror the emptiness.
    let mut d = w.machine("d");
    let r = d.sync();
    assert_eq!(r.deleted_remote, 0);
    assert_eq!(d.files(), c.files());
}

#[test]
fn edits_beat_deletes() {
    let Some(w) = World::new("editwins") else { return };
    let (mut a, mut b) = (w.machine("a"), w.machine("b"));
    a.write("keep.txt", "anchor");
    a.write("f.txt", "1");
    a.write("dir/g.txt", "1");
    a.sync();
    b.sync();

    // a deletes, b edits: the edit survives everywhere.
    fs::remove_file(a.p("f.txt")).unwrap();
    fs::remove_dir_all(a.p("dir")).unwrap();
    b.write("f.txt", "edited on b");
    b.write("dir/g.txt", "edited on b");
    b.sync();
    let r = a.sync();
    assert_eq!(r.deleted_remote, 0);
    assert_eq!(a.read("f.txt").as_deref(), Some("edited on b"));
    assert_eq!(a.read("dir/g.txt").as_deref(), Some("edited on b"));
}

#[test]
fn skip_list_items_stay_put() {
    let Some(w) = World::new("skip") else { return };
    let dav = w.dav();
    dav.mkcol("node_modules").unwrap();
    let mut f = tempfile();
    use std::io::Write;
    f.1.write_all(b"server log").unwrap();
    dav.put("server.log", &mut fs::File::open(&f.0).unwrap(), 10, 0, None).unwrap();
    let _ = fs::remove_file(&f.0);

    let mut a = w.machine("a");
    a.write("proj/node_modules/lib/index.js", "x");
    a.write("proj/.git/HEAD", "ref");
    a.write("proj/src/main.rs", "fn main() {}");
    a.write("~$doc.docx", "lock");
    a.write("build/out.o", "o");
    a.write("x.tmp", "t");
    a.sync();
    assert!(remote_text(&w, "proj/src/main.rs").is_some());
    for p in ["proj/node_modules/lib/index.js", "proj/.git/HEAD", "~$doc.docx", "build/out.o", "x.tmp"] {
        assert_eq!(remote_text(&w, p), None, "{p} must not be uploaded");
    }
    assert!(!a.exists("server.log") && !a.exists("node_modules"), "skipped server items are not downloaded");
    // And nothing skipped is deleted on either side.
    a.sync();
    assert!(a.exists("proj/node_modules/lib/index.js"));
    assert_eq!(remote_text(&w, "server.log").as_deref(), Some("server log"));
}

/// `cloudsync run` looks at the skip list file before every pass (`reload_blocklist`): an edit applies at the next
/// pass, not after a restart. A list that cannot be read changes nothing.
#[test]
fn an_edited_skip_list_applies_at_the_next_pass() {
    let Some(w) = World::new("reload") else { return };
    let mut a = w.machine("a");
    let list = w.dir.join("blocklist.txt");
    fs::write(&list, "*.tmp\n").unwrap();
    let mut bl = Blocklist::load(&list).unwrap();
    a.eng.set_blocklist(Blocklist::new(&bl.patterns())).unwrap();
    a.write("keep.txt", "k");
    a.write("one.key", "1");
    a.sync();
    assert_eq!(remote_text(&w, "one.key").as_deref(), Some("1"));
    // Not edited: nothing to do.
    assert!(cloudsync::reload_blocklist(&mut a.eng, &bl, &list).unwrap().is_none());

    // Edited: the next pass goes by the new list.
    fs::write(&list, "*.tmp\n*.key\n").unwrap();
    bl = cloudsync::reload_blocklist(&mut a.eng, &bl, &list).unwrap().expect("the edit is seen");
    assert!(bl.is_blocked("two.key", false));
    assert!(cloudsync::reload_blocklist(&mut a.eng, &bl, &list).unwrap().is_none(), "seen once, not at every pass");
    a.write("two.key", "2");
    a.write("more.txt", "m");
    a.sync();
    assert_eq!(remote_text(&w, "more.txt").as_deref(), Some("m"));
    assert_eq!(remote_text(&w, "two.key"), None, "a name the edited list skips must not be uploaded");
    // What was synced before the edit is left alone on both sides.
    assert!(a.exists("one.key"));
    assert_eq!(remote_text(&w, "one.key").as_deref(), Some("1"));

    // The file cannot be read (a folder is in its place): an error, and the engine keeps the list it has.
    fs::remove_file(&list).unwrap();
    fs::create_dir(&list).unwrap();
    assert!(cloudsync::reload_blocklist(&mut a.eng, &bl, &list).is_err());
    a.write("three.key", "3");
    a.write("last.txt", "l");
    a.sync();
    assert_eq!(remote_text(&w, "last.txt").as_deref(), Some("l"));
    assert_eq!(remote_text(&w, "three.key"), None, "an unreadable list must not turn the skipping off");
}

#[test]
fn emptied_folder_does_not_wipe_the_server() {
    let Some(w) = World::new("massdelete") else { return };
    let mut a = w.machine("a");
    for i in 0..5 {
        a.write(&format!("f{i}.txt"), "data");
    }
    a.sync();
    // The folder is emptied (e.g. an unmounted drive left an empty mount point).
    for i in 0..5 {
        fs::remove_file(a.p(&format!("f{i}.txt"))).unwrap();
    }
    let r = a.eng.sync_once(Options::default()).unwrap();
    assert_eq!(r.deleted_remote, 0);
    assert!(r.errors.iter().any(|e| e.contains("held back")), "{:?}", r.errors);
    assert_eq!(remote_text(&w, "f0.txt").as_deref(), Some("data"));

    // The folder itself is gone: refuse instead of deleting.
    fs::remove_dir_all(&a.root).unwrap();
    assert!(a.eng.sync_once(Options::default()).is_err());
    assert_eq!(remote_text(&w, "f0.txt").as_deref(), Some("data"));
}

#[test]
fn server_errors_never_delete_local_files() {
    let Some(w) = World::new("errors") else { return };
    let mut a = w.machine("a");
    a.write("precious.txt", "keep me");
    a.sync();

    // Wrong password, and a server that is down: the pass fails, nothing local changes.
    let root = a.root.clone();
    let db = State::open(&w.dir.join("a.sqlite")).unwrap();
    let pairing = format!("{}\n{}", w.url, root.display());
    let wrong = Dav::new(&w.url, &w.s.user, "wrong password");
    let mut e = Engine::new(root.clone(), wrong, db, Blocklist::defaults(), &pairing).unwrap();
    assert!(e.sync_once(Options::default()).is_err());
    drop(e);
    let db = State::open(&w.dir.join("a.sqlite")).unwrap();
    let down = Dav::new("http://127.0.0.1:9/nothing", "x", "y");
    let mut e = Engine::new(root.clone(), down, db, Blocklist::defaults(), &pairing).unwrap();
    assert!(e.sync_once(Options::default()).is_err());
    assert_eq!(fs::read_to_string(root.join("precious.txt")).unwrap(), "keep me");
}

#[test]
fn uploads_never_overwrite_unseen_server_changes() {
    let Some(w) = World::new("ifmatch") else { return };
    let dav = w.dav();
    let (p, mut f) = tempfile();
    use std::io::Write;
    f.write_all(b"first").unwrap();
    let mut f = fs::File::open(&p).unwrap();
    // New files are only created, never replace an existing one (If-None-Match: *).
    dav.put("doc.txt", &mut f, 5, 0, None).unwrap();
    assert!(matches!(dav.put("doc.txt", &mut f, 5, 0, None), Err(DavError::Precondition)));
    // Edits only replace the version they are based on (If-Match).
    let etag = dav.stat("doc.txt").unwrap().etag;
    assert!(matches!(dav.put("doc.txt", &mut f, 5, 0, Some("stale")), Err(DavError::Precondition)));
    assert!(matches!(dav.delete("doc.txt", Some("stale")), Err(DavError::Precondition)));
    dav.put("doc.txt", &mut f, 5, 0, Some(&etag)).unwrap();
    let _ = fs::remove_file(p);
    let _ = Duration::from_secs(0);
}

/// The Linux update notice against a server laid out like Nextcloud (…/remote.php/dav/files/<user>/Applications/…).
#[test]
fn update_notice() {
    use cloudsync::{config::Config, update_notice};
    // Signed with a throwaway test key (not the release key): lists CloudSync-99.0.0-linux-x86_64.tar.gz = "hello".
    const TEST_KEY: &str = "HucC0FpMrMi7DsVOZNRpCPEdCTAQLMtssxgf4ObMSoM=";
    const MANIFEST: &str = r#"{"format": 1, "key": "test", "payload": "eyJ0eXBlIjoiY2xvdWRzeW5jLXJlbGVhc2UtbWFuaWZlc3QiLCJ2ZXJzaW9uIjoiOTkuMC4wIiwiZmlsZXMiOlt7Im5hbWUiOiJDbG91ZFN5bmMtOTkuMC4wLWxpbnV4LXg4Nl82NC50YXIuZ3oiLCJzaXplIjo1LCJzaGEyNTYiOiIyY2YyNGRiYTVmYjBhMzBlMjZlODNiMmFjNWI5ZTI5ZTFiMTYxZTVjMWZhNzQyNWU3MzA0MzM2MjkzOGI5ODI0In1dfQ==", "signature": "S4fFKFpIffiZ2rZXc6pTDvdCbWBH0eyyzyZgav8jhz8QGjav98RcjOFeFXUmF/iItV6ziFFtfzP/fEr57VHKCA=="}"#;
    let Some(w) = World::new("update") else { return };
    let top = w.dav();
    let mut p = String::new();
    for seg in ["remote.php", "dav", "files", "alice", "Applications", "Cloud Sync Application"] {
        p = if p.is_empty() { seg.to_string() } else { format!("{p}/{seg}") };
        top.mkcol(&p).unwrap();
    }
    let put = |name: &str, body: &str| {
        let f = w.dir.join("upload.tmp");
        fs::write(&f, body).unwrap();
        top.put(&format!("{p}/{name}"), &mut fs::File::open(&f).unwrap(), body.len() as u64, 0, None).unwrap();
    };
    let cfg = Config {
        dav_url: format!("{}/remote.php/dav/files/alice", w.url),
        user: w.s.user.clone(),
        folder: w.dir.join("CloudSync"),
        interval_secs: 60,
    };
    // Nothing newer yet.
    put("CloudSync-0.1.0-linux-x86_64.tar.gz", "old");
    assert_eq!(update_notice::check_with_keys(&cfg, &w.s.pass, &[TEST_KEY]).unwrap(), None);
    // Newer file without its manifest: not announced.
    put("CloudSync-99.0.0-linux-x86_64.tar.gz", "hello");
    assert!(update_notice::check_with_keys(&cfg, &w.s.pass, &[TEST_KEY]).is_err());
    // With the signed manifest: announced, with the hash from the manifest.
    put("CloudSync-99.0.0-manifest.json", MANIFEST);
    let n = update_notice::check_with_keys(&cfg, &w.s.pass, &[TEST_KEY]).unwrap().expect("notice");
    assert_eq!(n.version, "99.0.0");
    assert_eq!(n.sha256, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
    assert!(update_notice::describe(&n).iter().any(|l| l.contains("sha256sum -c")));
    // The same manifest is refused with the real release key (the test key is not trusted).
    let e = update_notice::check(&cfg, &w.s.pass).unwrap_err().to_string();
    assert!(e.contains("signature"), "{e}");
    // A newer stray file without a manifest doesn't hide the good one.
    put("CloudSync-99.1.0-linux-x86_64.tar.gz", "stray");
    let n = update_notice::check_with_keys(&cfg, &w.s.pass, &[TEST_KEY]).unwrap().expect("notice despite the stray file");
    assert_eq!(n.version, "99.0.0");
}

/// R22: a local deletion whose trash fails keeps the file (never a permanent delete) and is retried.
#[test]
fn failed_trash_keeps_the_file_and_retries() {
    let Some(w) = World::new("trashfail") else { return };
    let (mut a, mut b) = (w.machine("a"), w.machine("b"));
    a.write("keep.txt", "anchor");
    a.write("gone.txt", "deleted on a");
    a.write("dir/inner.txt", "inner");
    a.sync();
    b.sync();
    fs::remove_file(a.p("gone.txt")).unwrap();
    fs::remove_dir_all(a.p("dir")).unwrap();
    assert_eq!(a.sync().deleted_remote, 2);

    // b's trash can't be used (a file where the Trash folder should be).
    let saved = std::env::var_os("XDG_DATA_HOME");
    let bad = w.dir.join("bad-data");
    fs::create_dir_all(&bad).unwrap();
    fs::write(bad.join("Trash"), "not a folder").unwrap();
    std::env::set_var("XDG_DATA_HOME", &bad);
    let r = b.eng.sync_once(Options::default()).unwrap();
    match &saved {
        Some(v) => std::env::set_var("XDG_DATA_HOME", v),
        None => std::env::remove_var("XDG_DATA_HOME"),
    }
    assert_eq!(r.deleted_local, 0);
    assert_eq!(r.errors.len(), 2, "{:?}", r.errors);
    assert!(r.errors.iter().all(|e| e.contains("kept")), "{:?}", r.errors);
    assert_eq!(b.read("gone.txt").as_deref(), Some("deleted on a"));
    assert_eq!(b.read("dir/inner.txt").as_deref(), Some("inner"));

    // The failed items wait out a backoff: the next pass leaves them alone and doesn't report them again.
    let r = b.eng.sync_once(Options::default()).unwrap();
    assert_eq!((r.deleted_local, r.errors.len()), (0, 0), "{:?}", r.errors);
    assert_eq!(b.read("gone.txt").as_deref(), Some("deleted on a"));

    // With a working trash (and the backoff over) the next pass finishes the job, into the trash.
    cloudsync::trash::reset_backoff();
    let r = b.sync();
    assert_eq!(r.deleted_local, 2);
    assert!(!b.exists("gone.txt") && !b.exists("dir"));
    let trash = std::path::PathBuf::from(saved.unwrap()).join("Trash/files");
    assert!(fs::read_dir(&trash).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("gone.txt")));
}

/// R21: a folder deleted here is deleted on the server only if everything in it is known here as it is.
#[test]
fn folder_delete_checks_the_server_tree() {
    let Some(w) = World::new("folderdel") else { return };
    let mut a = w.machine("a");
    a.write("keep.txt", "anchor");
    a.write("proj/src/main.rs", "fn main() {}");
    a.write("proj/readme.md", "hi");
    a.write("plain/sub/deep/x.txt", "x");
    a.sync();

    // Known as it is, at every level: deleted on the server.
    fs::remove_dir_all(a.p("plain")).unwrap();
    assert_eq!(a.sync().deleted_remote, 1);
    assert!(matches!(w.dav().stat("plain"), Err(DavError::NotFound)));

    // The server has a file in proj/src this machine never had (the skip list hides *.tmp from it).
    let (tp, mut tf) = tempfile();
    use std::io::Write;
    tf.write_all(b"server only").unwrap();
    w.dav().put("proj/src/notes.tmp", &mut fs::File::open(&tp).unwrap(), 11, 0, None).unwrap();
    let _ = fs::remove_file(tp);
    fs::remove_dir_all(a.p("proj")).unwrap();
    let r = a.eng.sync_once(Options::default()).unwrap();
    assert_eq!(r.deleted_remote, 0);
    assert!(r.errors.iter().any(|e| e.contains("deletion refused") && e.contains("proj/src/notes.tmp")), "{:?}", r.errors);
    assert_eq!(remote_text(&w, "proj/src/notes.tmp").as_deref(), Some("server only"));
    assert_eq!(remote_text(&w, "proj/readme.md").as_deref(), Some("hi"));
    // The next pass brings the folder back here (without the skipped file).
    let r = a.sync();
    assert_eq!(r.downloaded, 2);
    assert_eq!(a.read("proj/src/main.rs").as_deref(), Some("fn main() {}"));
    assert!(!a.exists("proj/src/notes.tmp"));
    assert_eq!(a.sync().changes(), 0);
}

fn put_remote(w: &World, rel: &str, text: &str) {
    let (p, mut f) = tempfile();
    use std::io::Write;
    f.write_all(text.as_bytes()).unwrap();
    let mut f = fs::File::open(&p).unwrap();
    w.dav().put(rel, &mut f, text.len() as u64, 0, None).unwrap();
    let _ = fs::remove_file(p);
}

/// An edit made on another machine must not take the executable bit away from the file here.
#[test]
fn download_over_a_file_keeps_its_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let Some(w) = World::new("perms") else { return };
    let (mut a, mut b) = (w.machine("a"), w.machine("b"));
    a.write("run.sh", "#!/bin/sh\necho one\n");
    fs::set_permissions(a.p("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    a.sync();
    b.sync();
    fs::set_permissions(b.p("run.sh"), fs::Permissions::from_mode(0o750)).unwrap();
    a.write("run.sh", "#!/bin/sh\necho two, longer\n");
    a.sync();
    assert_eq!(b.sync().downloaded, 1);
    assert_eq!(b.read("run.sh").as_deref(), Some("#!/bin/sh\necho two, longer\n"));
    assert_eq!(fs::metadata(b.p("run.sh")).unwrap().permissions().mode() & 0o777, 0o750);
    // A conflict: the server's version takes the name and the permissions of the file it replaced.
    a.write("run.sh", "#!/bin/sh\nfrom a, again\n");
    b.write("run.sh", "#!/bin/sh\nfrom b\n");
    fs::set_permissions(b.p("run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
    a.sync();
    b.sync();
    assert_eq!(b.read("run.sh").as_deref(), Some("#!/bin/sh\nfrom a, again\n"));
    assert_eq!(fs::metadata(b.p("run.sh")).unwrap().permissions().mode() & 0o777, 0o700);
}

/// A folder deleted on the server is not trashed when a file was saved into it after the scan.
#[test]
fn local_folder_delete_looks_again_before_trashing() {
    let Some(w) = World::new("lookagain") else { return };
    let (mut a, mut b) = (w.machine("a"), w.machine("b"));
    a.write("proj/sub/old.txt", "old");
    a.sync();
    b.sync();
    assert_eq!(b.eng.unsynced_below("proj").unwrap(), None);
    // Things the scan does not look at do not count: the skip list, our partial downloads, links.
    b.write("proj/sub/x.log", "skipped");
    b.write("proj/.cloudsync-1-1.part", "half");
    std::os::unix::fs::symlink("old.txt", b.p("proj/sub/link")).unwrap();
    assert_eq!(b.eng.unsynced_below("proj").unwrap(), None);
    b.write("proj/sub/new.txt", "saved a moment ago");
    assert_eq!(b.eng.unsynced_below("proj").unwrap().as_deref(), Some("proj/sub/new.txt"));
    fs::remove_file(b.p("proj/sub/new.txt")).unwrap();
    std::thread::sleep(Duration::from_millis(10));
    b.write("proj/sub/old.txt", "edited");
    assert_eq!(b.eng.unsynced_below("proj").unwrap().as_deref(), Some("proj/sub/old.txt"));
}

/// A server file named like our partial downloads is not downloaded, and so never "deleted here" and then on the server.
#[test]
fn server_file_named_like_a_partial_download_is_left_alone() {
    let Some(w) = World::new("partname") else { return };
    let mut a = w.machine("a");
    put_remote(&w, ".cloudsync-1-1.part", "not ours");
    put_remote(&w, "real.txt", "real");
    a.sync();
    a.sync();
    assert!(!a.exists(".cloudsync-1-1.part"));
    assert_eq!(a.read("real.txt").as_deref(), Some("real"));
    assert_eq!(remote_text(&w, ".cloudsync-1-1.part").as_deref(), Some("not ours"));
}

/// A clock that went back must not keep the ETag cache for ever: the full walk is done and its time saved.
#[test]
fn clock_set_back_does_not_freeze_the_cache() {
    let Some(w) = World::new("clock") else { return };
    let mut a = w.machine("a");
    a.write("d/x.txt", "x");
    a.sync();
    let future = (std::time::SystemTime::now() + Duration::from_secs(10 * 24 * 3600))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    a.eng.state().set_meta("last_full_list", &future.to_string());
    a.sync();
    let saved: u64 = a.eng.state().meta("last_full_list").unwrap().parse().unwrap();
    assert!(saved < future, "the full listing was not redone ({saved} >= {future})");
}
