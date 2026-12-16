//! A folder the server will not list must not stop the whole pass: new files elsewhere still arrive, nothing below
//! the failing folder is touched. Runs against a tiny WebDAV stub on 127.0.0.1 (no real server needed).

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    thread,
};

use cloudsync::{
    blocklist::Blocklist,
    dav::Dav,
    engine::{Engine, Options},
    state::State,
};

fn multistatus(entries: &[(&str, bool, &str, &str)]) -> String {
    let mut s = String::from(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">"#);
    for (href, dir, etag, id) in entries {
        let kind = if *dir { "<d:resourcetype><d:collection/></d:resourcetype>" } else { "<d:resourcetype/><d:getcontentlength>3</d:getcontentlength>" };
        s += &format!(
            r#"<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:getetag>"{etag}"</d:getetag><d:getlastmodified>Mon, 14 Dec 2026 10:00:00 GMT</d:getlastmodified>{kind}<oc:fileid>{id}</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#
        );
    }
    s + "</d:multistatus>"
}

fn stub() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let mut it = head.lines().next().unwrap_or("").split(' ');
                let (method, path) = (it.next().unwrap_or(""), it.next().unwrap_or("").to_string());
                let (status, body) = match (method, path.as_str()) {
                    ("PROPFIND", "/dav/") => (
                        "207 Multi-Status",
                        multistatus(&[("/dav/", true, "r1", "1"), ("/dav/new.txt", false, "n1", "2"), ("/dav/locked", true, "l1", "3")]),
                    ),
                    ("PROPFIND", "/dav/locked") => ("403 Forbidden", String::new()),
                    ("GET", "/dav/new.txt") => ("200 OK", "abc".to_string()),
                    _ => ("404 Not Found", String::new()),
                };
                let extra = if method == "GET" { "ETag: \"n1\"\r\n" } else { "" };
                let _ = write!(c, "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}", body.len());
            });
        }
    });
    format!("http://127.0.0.1:{port}/dav")
}

#[test]
fn one_folder_that_cannot_be_listed_does_not_stop_the_pass() {
    let url = stub();
    let dir = std::env::temp_dir().join(format!("cs-listing-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let root = dir.join("root");
    fs::create_dir_all(root.join("locked")).unwrap();
    fs::write(root.join("locked/mine.txt"), "mine").unwrap(); // local only: must neither upload nor vanish
    let db = State::open(&dir.join("s.sqlite")).unwrap();
    let mut e = Engine::new(root.clone(), Dav::new(&url, "u", "p"), db, Blocklist::defaults(), "stub").unwrap();
    let r = e.sync_once(Options::default()).expect("the pass must not fail");
    assert_eq!(fs::read_to_string(root.join("new.txt")).unwrap(), "abc", "the new file arrives");
    assert!(root.join("locked/mine.txt").exists(), "a local file below the failing folder stays");
    assert!(r.errors.iter().any(|m| m.starts_with("locked:")), "the failing folder is reported: {:?}", r.errors);
    let _ = fs::remove_dir_all(&dir);
}
