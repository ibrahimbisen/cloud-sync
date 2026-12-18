//! Asks GitHub for the newest release and downloads files of it: public requests, without a login. This file is
//! identical in windows/src and linux/src; what the answers mean is in update.rs.
//!
//! GitHub sends a download on to another host (release-assets.githubusercontent.com today, others before). That is
//! followed here, to https only: the requests carry no password, token or cookie, and a file is used only when the
//! signed manifest lists its SHA-256. The requests to the Nextcloud server are not made here (dav.rs), and nothing of
//! that account comes here.

use std::io::{Read, Write};

use ureq::{http, Agent, Body};

use crate::update::{Problem, Release, ReleaseCheck, REPOSITORY};

/// The answer about a release is a few KB (its notes and its list of files).
const MAX_ANSWER_BYTES: u64 = 2_000_000;

pub struct Source {
    agent: Agent,
    /// "https://api.github.com" and "https://github.com" (a stand-in only in tests).
    api: String,
    web: String,
    https_only: bool,
    check: ReleaseCheck,
}

impl Source {
    pub fn new() -> Source {
        Source {
            agent: crate::dav::plain_agent(),
            api: "https://api.github.com".into(),
            web: "https://github.com".into(),
            https_only: true,
            check: ReleaseCheck::default(),
        }
    }

    /// The newest finished release. `now`: Unix time. `manual`: the user asked, so an answer from before is not used.
    pub fn latest(&mut self, now: i64, manual: bool) -> Result<Release, Problem> {
        if let Some(r) = self.check.known(now, manual)? {
            return Ok(r);
        }
        let url = format!("{}/repos/{REPOSITORY}/releases/latest", self.api);
        let mut req = http::Request::get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(e) = &self.check.etag {
            req = req.header("If-None-Match", e);
        }
        let resp = self.send(req)?;
        let (parts, body) = resp.into_parts();
        let header = |n: &str| parts.headers.get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
        let mut data = vec![];
        if parts.status.as_u16() == 200 {
            body.into_reader().take(MAX_ANSWER_BYTES).read_to_end(&mut data).map_err(|e| Problem::Offline(e.to_string()))?;
        }
        self.check.answer(parts.status.as_u16(), header, &data, now)
    }

    /// Downloads a file of `release` into `out`. `size`: what it must have; more is not read.
    pub fn download(&self, release: &Release, name: &str, size: u64, out: &mut impl Write) -> anyhow::Result<()> {
        let req = http::Request::get(release.download_url(&self.web, name)).header("Accept-Encoding", "identity");
        let resp = self.send(req)?;
        match resp.status().as_u16() {
            200 => {}
            // Listed a moment ago: the release is being changed.
            404 => return Err(Problem::Incomplete { version: release.version_text.clone(), missing: name.into() }.into()),
            s => return Err(Problem::Http(s).into()),
        }
        let mut body = resp.into_body().into_reader();
        let mut buf = vec![0u8; 256 * 1024];
        let mut got = 0u64;
        loop {
            // A connection that breaks is an error here, or just the end: both are a cut download.
            let n = match body.read(&mut buf) {
                Ok(n) => n,
                Err(_) => return Err(Problem::Cut { name: name.into(), got, want: size }.into()),
            };
            if n == 0 {
                break;
            }
            got += n as u64;
            if got > size {
                anyhow::bail!("{name} is longer than the {size} bytes it should have");
            }
            out.write_all(&buf[..n])?;
        }
        if got < size {
            return Err(Problem::Cut { name: name.into(), got, want: size }.into());
        }
        Ok(())
    }

    fn send(&self, req: http::request::Builder) -> Result<http::Response<Body>, Problem> {
        let req = req.body(()).map_err(|e| Problem::Malformed(e.to_string()))?;
        let req = self.agent.configure_request(req).https_only(self.https_only).build();
        self.agent.run(req).map_err(|e| Problem::Offline(e.to_string()))
    }
}

impl Default for Source {
    fn default() -> Self {
        Source::new()
    }
}

/// A stand-in for GitHub on 127.0.0.1 (tests only).
#[cfg(test)]
pub mod stand_in {
    use super::*;
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
    };

    #[derive(Clone, Default)]
    pub struct Reply {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
        /// Send only so many bytes of the body, then close.
        pub cut: Option<usize>,
    }

    impl Reply {
        pub fn ok(body: &[u8]) -> Reply {
            Reply { status: 200, body: body.to_vec(), ..Default::default() }
        }
        pub fn status(status: u16) -> Reply {
            Reply { status, ..Default::default() }
        }
        pub fn header(mut self, k: &str, v: &str) -> Reply {
            self.headers.push((k.into(), v.into()));
            self
        }
    }

    pub struct Server {
        pub url: String,
        /// Path to the answer.
        pub replies: Arc<Mutex<HashMap<String, Reply>>>,
        /// Every request with its headers, as received.
        pub requests: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        pub fn start() -> Server {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", l.local_addr().unwrap());
            let replies: Arc<Mutex<HashMap<String, Reply>>> = Default::default();
            let requests: Arc<Mutex<Vec<String>>> = Default::default();
            let (rep, req) = (replies.clone(), requests.clone());
            thread::spawn(move || {
                for mut s in l.incoming().flatten() {
                    let mut head = String::new();
                    let mut r = BufReader::new(s.try_clone().unwrap());
                    while r.read_line(&mut head).unwrap_or(0) > 2 {}
                    let path = head.split(' ').nth(1).unwrap_or("").to_string();
                    req.lock().unwrap().push(head);
                    let a = rep.lock().unwrap().get(&path).cloned().unwrap_or(Reply::status(404));
                    let mut t = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", a.status);
                    if a.status != 304 {
                        t += &format!("Content-Length: {}\r\n", a.body.len());
                    }
                    for (k, v) in &a.headers {
                        t += &format!("{k}: {v}\r\n");
                    }
                    let _ = s.write_all((t + "\r\n").as_bytes());
                    let _ = s.write_all(&a.body[..a.cut.unwrap_or(a.body.len())]);
                }
            });
            Server { url, replies, requests }
        }

        pub fn set(&self, path: &str, r: Reply) {
            self.replies.lock().unwrap().insert(path.into(), r);
        }

        pub fn set_latest(&self, r: Reply) {
            self.set(&format!("/repos/{REPOSITORY}/releases/latest"), r);
        }

        /// A release with these files, all downloadable.
        pub fn publish(&self, version: &str, files: &[(String, &[u8])]) {
            let assets: Vec<_> =
                files.iter().map(|(n, b)| serde_json::json!({"name": n, "size": b.len(), "state": "uploaded"})).collect();
            let j = serde_json::json!({"tag_name": format!("v{version}"), "draft": false, "prerelease": false, "assets": assets});
            self.set_latest(Reply::ok(j.to_string().as_bytes()).header("ETag", &format!("W/\"{version}\"")));
            for (n, b) in files {
                self.set(&format!("/{REPOSITORY}/releases/download/v{version}/{n}"), Reply::ok(b));
            }
        }

        pub fn source(&self) -> Source {
            Source { api: self.url.clone(), web: self.url.clone(), https_only: false, ..Source::new() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{stand_in::*, *};

    const FILE: &str = "CloudSync-9.9.9-windows-setup.exe";

    fn problem(e: anyhow::Error) -> Problem {
        e.downcast::<Problem>().unwrap()
    }

    #[test]
    fn asks_with_the_etag_and_without_a_login() {
        let s = Server::start();
        let mut src = s.source();
        assert_eq!(src.latest(1000, false), Err(Problem::NotPublished), "404: private, or no release");
        s.publish("9.9.9", &[(FILE.into(), b"hello")]);
        let r = src.latest(5000, false).unwrap();
        assert_eq!(r.version_text, "9.9.9");
        assert_eq!(src.latest(5100, false).unwrap(), r, "the answer from before");
        assert_eq!(s.requests.lock().unwrap().len(), 2);
        s.set_latest(Reply::status(304));
        assert_eq!(src.latest(9000, false).unwrap(), r, "not changed");
        let all = s.requests.lock().unwrap().clone();
        assert_eq!(all.len(), 3);
        assert!(all[2].to_lowercase().contains("if-none-match: w/\"9.9.9\""), "{}", all[2]);
        for q in &all {
            let q = q.to_lowercase();
            assert!(q.contains("user-agent: cloudsync/"), "GitHub refuses requests without a name: {q}");
            assert!(!q.contains("authorization") && !q.contains("cookie"), "{q}");
        }
        s.set_latest(Reply::status(403).header("X-RateLimit-Remaining", "0").header("X-RateLimit-Reset", "15000"));
        assert_eq!(src.latest(14000, false), Err(Problem::RateLimited { until: 15000 }));
        assert_eq!(src.latest(14500, true), Err(Problem::RateLimited { until: 15000 }));
        assert_eq!(s.requests.lock().unwrap().len(), 4, "no request while GitHub wants none");
        s.set_latest(Reply::status(304));
        assert_eq!(src.latest(15001, false).unwrap(), r);
    }

    #[test]
    fn downloads_from_the_host_github_names() {
        let (github, files) = (Server::start(), Server::start());
        github.publish("9.9.9", &[(FILE.into(), b"hello")]);
        files.set("/asset?sig=1", Reply::ok(b"hello"));
        let path = format!("/{REPOSITORY}/releases/download/v9.9.9/{FILE}");
        github.set(&path, Reply::status(302).header("Location", &format!("{}/asset?sig=1", files.url)));
        let mut src = github.source();
        let r = src.latest(1, false).unwrap();
        let mut out = vec![];
        src.download(&r, FILE, 5, &mut out).unwrap();
        assert_eq!(out, b"hello");
        let q = files.requests.lock().unwrap()[0].to_lowercase();
        assert!(!q.contains("authorization") && !q.contains("cookie"), "{q}");
        // The real source does not go on to http.
        src.https_only = true;
        assert!(matches!(problem(src.download(&r, FILE, 5, &mut vec![]).unwrap_err()), Problem::Offline(_)));
    }

    #[test]
    fn a_cut_or_wrong_download_is_an_error() {
        let s = Server::start();
        s.publish("9.9.9", &[(FILE.into(), b"hello")]);
        let mut src = s.source();
        let r = src.latest(1, false).unwrap();
        let path = format!("/{REPOSITORY}/releases/download/v9.9.9/{FILE}");
        s.set(&path, Reply { cut: Some(2), ..Reply::ok(b"hello") });
        let cut = |got| Problem::Cut { name: FILE.into(), got, want: 5 };
        assert_eq!(problem(src.download(&r, FILE, 5, &mut vec![]).unwrap_err()), cut(2));
        s.set(&path, Reply::ok(b"hel"));
        assert_eq!(problem(src.download(&r, FILE, 5, &mut vec![]).unwrap_err()), cut(3), "ended well, but too short");
        s.set(&path, Reply::ok(b"hello there"));
        let mut out = vec![];
        assert!(src.download(&r, FILE, 5, &mut out).is_err() && out.len() <= 5, "longer than the manifest says");
        s.set(&path, Reply::status(404));
        assert!(matches!(problem(src.download(&r, FILE, 5, &mut vec![]).unwrap_err()), Problem::Incomplete { .. }));
        s.set(&path, Reply::status(503));
        assert_eq!(problem(src.download(&r, FILE, 5, &mut vec![]).unwrap_err()), Problem::Http(503));
    }

    #[test]
    fn offline() {
        let mut src = Server::start().source();
        src.api = "http://127.0.0.1:1".into();
        assert!(matches!(src.latest(1, true), Err(Problem::Offline(_))));
    }
}
