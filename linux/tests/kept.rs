//! What is never synced is never the server's to delete, and an answer that lists nothing is not an empty folder.
//! Runs against a tiny WebDAV stub on 127.0.0.1 whose answers the test changes between passes (no real server).

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::{Arc, Mutex, Once},
    thread,
};

use cloudsync::{
    blocklist::Blocklist,
    dav::Dav,
    engine::{Engine, Options},
    state::State,
};

/// (href, is a folder, ETag, file id)
type Listing = Vec<(&'static str, bool, &'static str, &'static str)>;

fn multistatus(entries: &Listing) -> String {
    let mut s = String::from(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">"#);
    for (href, dir, etag, id) in entries {
        let kind = if *dir { "<d:resourcetype><d:collection/></d:resourcetype>" } else { "<d:resourcetype/><d:getcontentlength>3</d:getcontentlength>" };
        s += &format!(
            r#"<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:getetag>"{etag}"</d:getetag><d:getlastmodified>Mon, 14 Dec 2026 10:00:00 GMT</d:getlastmodified>{kind}<oc:fileid>{id}</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#
        );
    }
    s + "</d:multistatus>"
}

/// The server: folder path -> its Depth 1 answer (None in the map = 404). Every file's content is "abc".
#[derive(Default)]
struct Server {
    folders: std::collections::HashMap<&'static str, Listing>,
    seen: Vec<String>,
}

fn stub(server: Arc<Mutex<Server>>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let server = server.clone();
            thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let want = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                    .unwrap_or(0);
                while buf.len() < end + want {
                    match c.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let mut it = head.lines().next().unwrap_or("").split(' ');
                let (method, path) = (it.next().unwrap_or("").to_string(), it.next().unwrap_or("").to_string());
                let mut s = server.lock().unwrap();
                s.seen.push(format!("{method} {path}"));
                let (status, body, extra) = match method.as_str() {
                    "PROPFIND" => match s.folders.get(path.as_str()) {
                        Some(l) => ("207 Multi-Status", multistatus(l), String::new()),
                        None => ("404 Not Found", String::new(), String::new()),
                    },
                    "GET" => {
                        // The ETag its folder's listing gives the file.
                        let etag = s.folders.values().flatten().find(|e| e.0 == path).map(|e| e.2).unwrap_or("x");
                        ("200 OK", "abc".to_string(), format!("ETag: \"{etag}\"\r\n"))
                    }
                    _ => ("405 Method Not Allowed", String::new(), String::new()),
                };
                drop(s);
                let _ = write!(c, "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}", body.len());
            });
        }
    });
    format!("http://127.0.0.1:{port}/dav")
}

/// A scratch folder; local deletions go to a trash inside the temporary directory, never the real one.
fn scratch(name: &str) -> PathBuf {
    static ENV: Once = Once::new();
    ENV.call_once(|| {
        let d = std::env::temp_dir().join(format!("cs-kept-data-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        std::env::set_var("XDG_DATA_HOME", d);
    });
    let dir = std::env::temp_dir().join(format!("cs-kept-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("root")).unwrap();
    dir
}

fn engine(dir: &std::path::Path, url: &str) -> Engine {
    let db = State::open(&dir.join("s.sqlite")).unwrap();
    Engine::new(dir.join("root"), Dav::new(url, "u", "p"), db, Blocklist::defaults(), "stub").unwrap()
}

/// Another device deletes (or renames) a project folder. This machine's `.git`, `node_modules` and a link in it were
/// never synced: they stay where they are. Only the synced files go to the trash, and the folder is not created on
/// the server again. Before, the whole folder went to the trash.
#[cfg(unix)]
#[test]
fn a_folder_deleted_on_the_server_keeps_what_was_never_synced() {
    let server = Arc::new(Mutex::new(Server::default()));
    {
        let mut s = server.lock().unwrap();
        s.folders.insert("/dav/", vec![("/dav/", true, "r1", "1"), ("/dav/keep.txt", false, "k1", "2"), ("/dav/proj", true, "p1", "3")]);
        s.folders.insert("/dav/proj", vec![("/dav/proj", true, "p1", "3"), ("/dav/proj/a.txt", false, "a1", "4"), ("/dav/proj/sub", true, "s1", "5"), ("/dav/proj/docs", true, "d1", "7")]);
        s.folders.insert("/dav/proj/sub", vec![("/dav/proj/sub", true, "s1", "5"), ("/dav/proj/sub/c.txt", false, "c1", "6")]);
        s.folders.insert("/dav/proj/docs", vec![("/dav/proj/docs", true, "d1", "7"), ("/dav/proj/docs/d.txt", false, "d2", "8")]);
    }
    let dir = scratch("folder");
    let root = dir.join("root");
    let mut e = engine(&dir, &stub(server.clone()));
    let r = e.sync_once(Options::default()).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(fs::read_to_string(root.join("proj/sub/c.txt")).unwrap(), "abc");

    // Never synced: skip-list names and a link.
    fs::create_dir_all(root.join("proj/.git")).unwrap();
    fs::write(root.join("proj/.git/HEAD"), "ref: refs/heads/main").unwrap();
    fs::create_dir_all(root.join("proj/sub/node_modules/x")).unwrap();
    fs::write(root.join("proj/sub/node_modules/x/index.js"), "x").unwrap();
    std::os::unix::fs::symlink("/etc/hosts", root.join("proj/link")).unwrap();

    // The folder is gone on the server.
    {
        let mut s = server.lock().unwrap();
        s.folders.insert("/dav/", vec![("/dav/", true, "r2", "1"), ("/dav/keep.txt", false, "k1", "2")]);
        for f in ["/dav/proj", "/dav/proj/sub", "/dav/proj/docs"] {
            s.folders.remove(f);
        }
        s.seen.clear();
    }
    let r = e.sync_once(Options::default()).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.deleted_local, 1);
    assert!(!root.join("proj/a.txt").exists(), "the synced file went to the trash");
    assert!(!root.join("proj/sub/c.txt").exists(), "the synced file in the sub-folder too");
    assert!(!root.join("proj/docs").exists(), "a sub-folder with synced files only goes as a whole");
    assert_eq!(fs::read_to_string(root.join("proj/.git/HEAD")).unwrap(), "ref: refs/heads/main", ".git stays");
    assert!(root.join("proj/sub/node_modules/x/index.js").exists(), "node_modules stays");
    assert!(fs::symlink_metadata(root.join("proj/link")).is_ok(), "the link stays");
    assert!(root.join("keep.txt").exists());

    // Later passes: nothing to do, nothing reported, and the folder is not made on the server again.
    for _ in 0..2 {
        let r = e.sync_once(Options::default()).unwrap();
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.changes(), 0, "{r}");
    }
    let seen = server.lock().unwrap().seen.clone();
    assert!(!seen.iter().any(|q| q.starts_with("MKCOL") || q.starts_with("PUT") || q.starts_with("DELETE")), "{seen:?}");
    assert!(root.join("proj/.git/HEAD").exists());

    // The user removes what was kept: now the rest of the folder goes, and still nothing is sent to the server.
    fs::remove_dir_all(root.join("proj/.git")).unwrap();
    fs::remove_dir_all(root.join("proj/sub/node_modules")).unwrap();
    fs::remove_file(root.join("proj/link")).unwrap();
    let r = e.sync_once(Options::default()).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert!(!root.join("proj").exists(), "the empty folder is gone");
    let r = e.sync_once(Options::default()).unwrap();
    assert_eq!(r.changes(), 0, "{r}");
    let seen = server.lock().unwrap().seen.clone();
    assert!(!seen.iter().any(|q| q.starts_with("MKCOL") || q.starts_with("PUT") || q.starts_with("DELETE")), "{seen:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// A folder inside another folder that the server does not list for a while (an external storage that is away, a
/// lock, an error of its own) is not deleted on the server. Before, the pass after the failed one took it for
/// deleted: the folder above it had the same ETag as in the saved list, so the saved list was used, and the folder
/// that failed is not in that list. Its local copy went to the trash, and came back by download half an hour later.
#[test]
fn a_folder_two_levels_down_that_is_not_listed_once_is_not_taken_for_deleted() {
    let server = Arc::new(Mutex::new(Server::default()));
    {
        let mut s = server.lock().unwrap();
        s.folders.insert("/dav/", vec![("/dav/", true, "r1", "1"), ("/dav/docs", true, "d1", "2")]);
        s.folders.insert("/dav/docs", vec![("/dav/docs", true, "d1", "2"), ("/dav/docs/top.txt", false, "t1", "3"), ("/dav/docs/sub", true, "s1", "4"), ("/dav/docs/other", true, "o1", "7")]);
        s.folders.insert("/dav/docs/sub", vec![("/dav/docs/sub", true, "s1", "4"), ("/dav/docs/sub/a.txt", false, "a1", "5")]);
        s.folders.insert("/dav/docs/other", vec![("/dav/docs/other", true, "o1", "7"), ("/dav/docs/other/o.txt", false, "o2", "8")]);
    }
    let dir = scratch("nested");
    let root = dir.join("root");
    let mut e = engine(&dir, &stub(server.clone()));
    let r = e.sync_once(Options::default()).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert!(root.join("docs/sub/a.txt").exists() && root.join("docs/other/o.txt").exists());

    // Something changes in docs/sub (its ETag and those of the folders above it move), and its list is not given.
    {
        let mut s = server.lock().unwrap();
        s.folders.insert("/dav/", vec![("/dav/", true, "r2", "1"), ("/dav/docs", true, "d2", "2")]);
        s.folders.insert("/dav/docs", vec![("/dav/docs", true, "d2", "2"), ("/dav/docs/top.txt", false, "t1", "3"), ("/dav/docs/sub", true, "s2", "4"), ("/dav/docs/other", true, "o1", "7")]);
        s.folders.remove("/dav/docs/sub");
    }
    // The pass with the failure, and two passes after it with the server as it is.
    for pass in 1..=3 {
        server.lock().unwrap().seen.clear();
        let r = e.sync_once(Options::default()).unwrap();
        assert!(root.join("docs/sub/a.txt").exists(), "pass {pass}: the file in the folder that is not listed stays here");
        assert_eq!(r.deleted_local, 0, "pass {pass}: {r}");
        assert!(r.errors.iter().any(|m| m.starts_with("docs/sub:")), "pass {pass}: the folder is asked for again and reported: {:?}", r.errors);
        let seen = server.lock().unwrap().seen.clone();
        assert!(!seen.iter().any(|q| q == "PROPFIND /dav/docs/other"), "pass {pass}: the folder beside it is not listed again: {seen:?}");
    }
    assert!(root.join("docs/top.txt").exists() && root.join("docs/other/o.txt").exists());

    // The server gives the list again: what is new in it arrives, with no change of any ETag above it.
    server.lock().unwrap().folders.insert(
        "/dav/docs/sub",
        vec![("/dav/docs/sub", true, "s2", "4"), ("/dav/docs/sub/a.txt", false, "a1", "5"), ("/dav/docs/sub/b.txt", false, "b1", "6")],
    );
    let r = e.sync_once(Options::default()).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!((r.downloaded, r.deleted_local), (1, 0), "{r}");
    assert!(root.join("docs/sub/a.txt").exists() && root.join("docs/sub/b.txt").exists());
    // And then the saved list is used again: nothing is listed below the top.
    server.lock().unwrap().seen.clear();
    let r = e.sync_once(Options::default()).unwrap();
    assert_eq!(r.changes(), 0, "{r}");
    let seen = server.lock().unwrap().seen.clone();
    assert_eq!(seen, ["PROPFIND /dav/"], "{seen:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// A 207 answer without any entry is not an empty folder. Taken as one, every file in the local folder looked
/// deleted on the server and went to the trash.
#[test]
fn a_listing_without_any_entry_deletes_nothing() {
    let server = Arc::new(Mutex::new(Server::default()));
    {
        let mut s = server.lock().unwrap();
        s.folders.insert("/dav/", vec![("/dav/", true, "r1", "1"), ("/dav/docs", true, "d1", "2")]);
        s.folders.insert("/dav/docs", vec![("/dav/docs", true, "d1", "2"), ("/dav/docs/a.txt", false, "a1", "3")]);
    }
    let dir = scratch("empty");
    let root = dir.join("root");
    let mut e = engine(&dir, &stub(server.clone()));
    let r = e.sync_once(Options::default()).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert!(root.join("docs/a.txt").exists());

    // The sub-folder's answer is empty (its ETag moved, so it is listed again).
    {
        let mut s = server.lock().unwrap();
        s.folders.insert("/dav/", vec![("/dav/", true, "r2", "1"), ("/dav/docs", true, "d2", "2")]);
        s.folders.insert("/dav/docs", vec![]);
    }
    let r = e.sync_once(Options::default()).unwrap();
    assert!(root.join("docs/a.txt").exists(), "nothing is deleted for an answer that lists nothing");
    assert_eq!(r.deleted_local, 0);
    assert!(r.errors.iter().any(|m| m.starts_with("docs:")), "the folder is reported: {:?}", r.errors);

    // The sub-folder's answer is the listing of another folder (a proxy that mixes answers up): the same.
    server.lock().unwrap().folders.insert("/dav/docs", vec![("/dav/other", true, "o1", "9"), ("/dav/other/x.txt", false, "x1", "10")]);
    let r = e.sync_once(Options::default()).unwrap();
    assert!(root.join("docs/a.txt").exists(), "nothing is deleted for an answer about another folder");
    assert_eq!(r.deleted_local, 0);
    assert!(!root.join("other").exists() && !root.join("docs/x.txt").exists(), "and nothing of it is downloaded");
    assert!(r.errors.iter().any(|m| m.starts_with("docs:")), "the folder is reported: {:?}", r.errors);

    // The whole account answers with nothing: the pass fails, nothing is touched.
    server.lock().unwrap().folders.insert("/dav/", vec![]);
    assert!(e.sync_once(Options::default()).is_err());
    assert!(root.join("docs/a.txt").exists());
    let _ = fs::remove_dir_all(&dir);
}
