//! An answer that lists nothing of the asked folder is not an empty folder.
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
