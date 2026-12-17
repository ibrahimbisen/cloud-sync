//! A stand-in for the Nextcloud server, for tests only: made-up files in memory, served over WebDAV on 127.0.0.1.
//! It answers the way Nextcloud does where the app depends on it: file ids that survive a rename, ETags that
//! change on a file and on every folder above it, 412 for a failed If-Match / If-None-Match and for any If-Match
//! on a folder, 409 for a missing parent, 405 for MKCOL on something that exists.

use std::{
    collections::{BTreeMap, HashMap},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, MutexGuard},
};

use percent_encoding::percent_decode_str;

use crate::dav::{encode_path, Dav};

const BASE: &str = "/remote.php/dav/files/uid";

#[derive(Clone)]
struct Node {
    id: u64,
    etag: u64,
    dir: bool,
    data: Vec<u8>,
    mtime: i64,
}

#[derive(Default)]
struct Tree {
    /// Path ("a/b", the root is "") to item.
    nodes: BTreeMap<String, Node>,
    next: u64,
    /// "METHOD path" of every request, in order.
    requests: Vec<String>,
    /// Answers to give instead of the real one: (method, path, status, how many times more).
    faults: Vec<(String, String, u16, usize)>,
}

/// Something to do after the answer to one request is made and before it is sent: what happens on the server or
/// on the PC while an answer is on its way. (method, path, what)
type Hooks = Arc<Mutex<Vec<(String, String, Box<dyn FnOnce() + Send>)>>>;

/// The server path ("a/b") a request is for; None when it is not below the files of the account.
fn rel_of(target: &str) -> Option<String> {
    let path = percent_decode_str(target.split('?').next().unwrap_or("")).decode_utf8_lossy().to_string();
    path.strip_prefix(BASE).map(|r| r.trim_matches('/').to_string())
}

fn parent(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(p, _)| p)
}

impl Tree {
    fn tick(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// A change at `rel`: every folder above it gets a new ETag, as on Nextcloud.
    fn touch_above(&mut self, rel: &str) {
        let mut p = rel;
        while !p.is_empty() {
            p = parent(p);
            let t = self.tick();
            if let Some(n) = self.nodes.get_mut(p) {
                n.etag = t;
            }
        }
    }

    fn below(&self, rel: &str) -> Vec<String> {
        let prefix = format!("{rel}/");
        self.nodes.keys().filter(|k| rel.is_empty() && !k.is_empty() || k.starts_with(&prefix)).cloned().collect()
    }

    fn is_dir(&self, rel: &str) -> bool {
        self.nodes.get(rel).is_some_and(|n| n.dir)
    }

    fn mkdir(&mut self, rel: &str) {
        if !rel.is_empty() && !self.nodes.contains_key(parent(rel)) {
            self.mkdir(&parent(rel).to_string());
        }
        if !self.nodes.contains_key(rel) {
            let (id, etag) = (self.tick(), self.tick());
            self.nodes.insert(rel.to_string(), Node { id, etag, dir: true, data: vec![], mtime: 1_780_000_000 });
            self.touch_above(rel);
        }
    }

    fn put(&mut self, rel: &str, data: &[u8], mtime: i64) {
        self.mkdir(&parent(rel).to_string());
        let etag = self.tick();
        match self.nodes.get_mut(rel) {
            Some(n) => (n.etag, n.data, n.mtime) = (etag, data.to_vec(), mtime),
            None => {
                let id = self.tick();
                self.nodes.insert(rel.to_string(), Node { id, etag, dir: false, data: data.to_vec(), mtime });
            }
        }
        self.touch_above(rel);
    }

    fn remove(&mut self, rel: &str) -> bool {
        if rel.is_empty() || !self.nodes.contains_key(rel) {
            return false;
        }
        for k in self.below(rel) {
            self.nodes.remove(&k);
        }
        self.nodes.remove(rel);
        self.touch_above(rel);
        true
    }

    fn rename(&mut self, from: &str, to: &str) -> bool {
        if from.is_empty() || !self.nodes.contains_key(from) || !self.is_dir(parent(to)) {
            return false;
        }
        let mut moved = vec![(from.to_string(), to.to_string())];
        moved.extend(self.below(from).into_iter().map(|k| (k.clone(), format!("{to}{}", &k[from.len()..]))));
        for (old, new) in moved {
            if let Some(n) = self.nodes.remove(&old) {
                self.nodes.insert(new, n);
            }
        }
        self.touch_above(from);
        self.touch_above(to);
        true
    }

    fn size(&self, rel: &str) -> usize {
        match self.nodes.get(rel) {
            Some(n) if n.dir => self.below(rel).iter().map(|k| self.nodes[k].data.len()).sum(),
            Some(n) => n.data.len(),
            None => 0,
        }
    }

    fn response(&self, rel: &str) -> String {
        let n = &self.nodes[rel];
        let when = chrono::DateTime::from_timestamp(n.mtime, 0).unwrap_or_default().format("%a, %d %b %Y %H:%M:%S GMT");
        let (slash, kind, len) = if n.dir {
            ("/", "<d:resourcetype><d:collection/></d:resourcetype>".to_string(), String::new())
        } else {
            ("", "<d:resourcetype/>".to_string(), format!("<d:getcontentlength>{}</d:getcontentlength>", n.data.len()))
        };
        let href = format!("{BASE}{}{slash}", encode_path(rel)).replace('&', "&amp;");
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:getlastmodified>{when}</d:getlastmodified>\
             <d:getetag>&quot;{:x}e&quot;</d:getetag>{len}{kind}<oc:fileid>{}</oc:fileid><oc:size>{}</oc:size></d:prop>\
             <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
            n.etag,
            n.id,
            self.size(rel)
        )
    }

    fn etag_of(&self, rel: &str) -> Option<String> {
        self.nodes.get(rel).map(|n| format!("\"{:x}e\"", n.etag))
    }

    /// One request: (status, extra headers, body).
    fn handle(&mut self, method: &str, target: &str, head: &HashMap<String, String>, body: Vec<u8>) -> (u16, String, Vec<u8>) {
        let Some(rel) = rel_of(target) else {
            self.requests.push(format!("{method} {target}"));
            return (404, String::new(), vec![]);
        };
        self.requests.push(format!("{method} {rel}"));
        if let Some(i) = self.faults.iter().position(|(m, p, _, _)| m == method && *p == rel) {
            let status = self.faults[i].2;
            self.faults[i].3 -= 1;
            if self.faults[i].3 == 0 {
                self.faults.remove(i);
            }
            return (status, String::new(), vec![]);
        }
        let none = || (String::new(), vec![]);
        let answer = |status: u16| (status, String::new(), vec![]);
        match method {
            "PROPFIND" => {
                if !self.nodes.contains_key(&rel) {
                    return answer(404);
                }
                let mut xml = String::from(
                    "<?xml version=\"1.0\"?>\n<d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">",
                );
                xml += &self.response(&rel);
                if head.get("depth").map(String::as_str) != Some("0") && self.is_dir(&rel) {
                    for k in self.nodes.keys().filter(|k| !k.is_empty() && parent(k) == rel) {
                        xml += &self.response(k);
                    }
                }
                xml += "</d:multistatus>";
                (207, "Content-Type: application/xml; charset=utf-8\r\n".into(), xml.into_bytes())
            }
            "GET" => {
                let Some(n) = self.nodes.get(&rel).filter(|n| !n.dir) else { return answer(404) };
                let len = n.data.len() as u64;
                let range = head.get("range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| {
                    let (a, b) = r.split_once('-')?;
                    Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok().map_or(len.saturating_sub(1), |b| b.min(len.saturating_sub(1)))))
                });
                match range {
                    Some((a, _)) if a >= len => answer(416),
                    Some((a, b)) => (
                        206,
                        format!("Content-Range: bytes {a}-{b}/{len}\r\nETag: {}\r\n", self.etag_of(&rel).unwrap()),
                        n.data[a as usize..=b as usize].to_vec(),
                    ),
                    None => (200, format!("ETag: {}\r\n", self.etag_of(&rel).unwrap()), n.data.clone()),
                }
            }
            "PUT" => {
                // The preconditions come first, as on Nextcloud (Sabre): an If-Match for a file that is not
                // there is a 412, also when its folder is gone too. Only then: 409 for a missing folder.
                let current = self.etag_of(&rel);
                if head.get("if-none-match").is_some_and(|v| v.trim() == "*") && current.is_some() {
                    return answer(412);
                }
                if head.get("if-match").is_some_and(|v| Some(v.trim()) != current.as_deref()) {
                    return answer(412);
                }
                if !self.is_dir(parent(&rel)) || self.is_dir(&rel) || rel.is_empty() {
                    return answer(409);
                }
                let mtime = head.get("x-oc-mtime").and_then(|v| v.parse().ok()).unwrap_or(1_780_000_000);
                self.put(&rel, &body, mtime);
                let (h, b) = none();
                (if current.is_some() { 204 } else { 201 }, h, b)
            }
            "DELETE" => {
                let Some(n) = self.nodes.get(&rel) else { return answer(404) };
                // Nextcloud answers 412 to any If-Match on a folder.
                if head.get("if-match").is_some_and(|v| n.dir || Some(v.trim()) != self.etag_of(&rel).as_deref()) {
                    return answer(412);
                }
                answer(if self.remove(&rel) { 204 } else { 403 })
            }
            "MOVE" => {
                let dest = head.get("destination").cloned().unwrap_or_default();
                let dest = percent_decode_str(&dest).decode_utf8_lossy().to_string();
                let Some(to) = dest.find(BASE).map(|i| dest[i + BASE.len()..].trim_matches('/').to_string()) else {
                    return answer(400);
                };
                if !self.nodes.contains_key(&rel) {
                    return answer(404);
                }
                if !self.is_dir(parent(&to)) {
                    return answer(409);
                }
                if self.nodes.contains_key(&to) {
                    if head.get("overwrite").is_some_and(|v| v.trim() == "F") {
                        return answer(412);
                    }
                    self.remove(&to);
                }
                answer(if self.rename(&rel, &to) { 201 } else { 403 })
            }
            "MKCOL" => {
                if self.nodes.contains_key(&rel) {
                    return answer(405);
                }
                if !self.is_dir(parent(&rel)) {
                    return answer(409);
                }
                self.mkdir(&rel);
                answer(201)
            }
            _ => answer(405),
        }
    }
}

fn serve(stream: TcpStream, tree: Arc<Mutex<Tree>>, hooks: Hooks) -> std::io::Result<()> {
    let mut r = BufReader::new(stream.try_clone()?);
    let mut w = stream;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
        let mut head = HashMap::new();
        loop {
            let mut h = String::new();
            if r.read_line(&mut h)? == 0 || h == "\r\n" {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                head.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let mut body = Vec::new();
        if head.get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
            loop {
                let mut size = String::new();
                r.read_line(&mut size)?;
                let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
                let mut chunk = vec![0u8; n + 2];
                r.read_exact(&mut chunk)?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
        } else if let Some(n) = head.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
            body.resize(n, 0);
            r.read_exact(&mut body)?;
        }
        let (status, extra, answer) = tree.lock().unwrap_or_else(|e| e.into_inner()).handle(&method, &target, &head, body);
        // The answer is made. What a test wants to happen before it arrives runs now, with no lock held.
        let hook = {
            let mut hooks = hooks.lock().unwrap_or_else(|e| e.into_inner());
            let rel = rel_of(&target);
            hooks.iter().position(|(m, p, _)| *m == method && Some(p) == rel.as_ref()).map(|i| hooks.remove(i).2)
        };
        if let Some(hook) = hook {
            hook();
        }
        write!(w, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{extra}\r\n", answer.len())?;
        w.write_all(&answer)?;
        w.flush()?;
    }
}

/// The running stand-in server. It lives until the test process ends.
#[derive(Clone)]
pub struct Fake {
    tree: Arc<Mutex<Tree>>,
    hooks: Hooks,
    pub url: String,
}

impl Fake {
    pub fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let tree = Arc::new(Mutex::new(Tree::default()));
        tree.lock().unwrap().mkdir("");
        let hooks = Hooks::default();
        let shared = (tree.clone(), hooks.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (tree, hooks) = shared.clone();
                std::thread::spawn(move || {
                    let _ = serve(stream, tree, hooks);
                });
            }
        });
        Fake { tree, hooks, url }
    }

    fn tree(&self) -> MutexGuard<'_, Tree> {
        self.tree.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The app's client for this server.
    pub fn dav(&self) -> Dav {
        Dav::with_server(&self.url, "u", "uid", "p")
    }

    /// Another device saves a file (its folders are made as needed).
    pub fn put(&self, rel: &str, data: &[u8]) {
        self.tree().put(rel, data, 1_780_000_000);
    }

    pub fn mkdir(&self, rel: &str) {
        self.tree().mkdir(rel);
    }

    /// Another device deletes a file or a folder with all that is in it.
    pub fn remove(&self, rel: &str) -> bool {
        self.tree().remove(rel)
    }

    /// Another device renames or moves an item: it keeps its file id.
    pub fn rename(&self, from: &str, to: &str) -> bool {
        self.tree().rename(from, to)
    }

    pub fn has(&self, rel: &str) -> bool {
        self.tree().nodes.contains_key(rel)
    }

    pub fn get(&self, rel: &str) -> Option<Vec<u8>> {
        self.tree().nodes.get(rel).filter(|n| !n.dir).map(|n| n.data.clone())
    }

    /// Every path the server has, sorted, folders with a "/" at the end.
    pub fn paths(&self) -> Vec<String> {
        self.tree().nodes.iter().filter(|(k, _)| !k.is_empty()).map(|(k, n)| if n.dir { format!("{k}/") } else { k.clone() }).collect()
    }

    /// "METHOD path" of every request so far.
    pub fn requests(&self) -> Vec<String> {
        self.tree().requests.clone()
    }

    /// The next `method` request for `rel` gets this status instead of its real answer.
    pub fn fail_once(&self, method: &str, rel: &str, status: u16) {
        self.fail_times(method, rel, status, 1);
    }

    /// The next `times` requests of `method` for `rel` get this status instead of their real answer.
    pub fn fail_times(&self, method: &str, rel: &str, status: u16, times: usize) {
        self.tree().faults.push((method.to_string(), rel.to_string(), status, times));
    }

    /// The server answers for real again.
    pub fn heal(&self) {
        self.tree().faults.clear();
    }

    /// Runs `what` once, after the answer to the next `method` request for `rel` is made and before it is sent.
    pub fn before_answer(&self, method: &str, rel: &str, what: impl FnOnce() + Send + 'static) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).push((method.to_string(), rel.to_string(), Box::new(what)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dav::{DavError, Pre};

    fn temp_file(text: &[u8]) -> (std::path::PathBuf, std::fs::File) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("cs-fake-{}-{n}", std::process::id()));
        std::fs::write(&p, text).unwrap();
        let f = std::fs::File::open(&p).unwrap();
        (p, f)
    }

    /// The stand-in server and the app's own client agree on every request the engine makes. The engine tests
    /// on Windows build on this.
    #[test]
    fn the_stand_in_server_answers_like_nextcloud() {
        let s = Fake::start();
        s.put("docs/a b.txt", b"alpha");
        s.put("docs/sub/deep & far.txt", b"deep");
        s.put("top.bin", &[7u8; 3000]);
        s.mkdir("empty/inner");
        let d = s.dav();

        // Listing: the folder first, then what is directly in it, with ids, sizes and kinds.
        let root = d.propfind("", 1).unwrap();
        assert_eq!(root.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["", "docs", "empty", "top.bin"]);
        assert!(root[1].is_dir && root[2].is_dir && !root[3].is_dir);
        assert_eq!((root[3].size, root[1].size, root[2].size), (3000, 9, 0));
        let docs = d.propfind("docs", 1).unwrap();
        assert_eq!(docs.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["docs", "docs/a b.txt", "docs/sub"]);
        assert_eq!(d.stat("docs/sub/deep & far.txt").unwrap().size, 4);
        assert!(matches!(d.stat("nope"), Err(DavError::NotFound)));

        // A part of a file.
        let mut got = Vec::new();
        let total = d.get_range("top.bin", 1000, 1500, 3000, |b, _| Ok(got.extend_from_slice(b))).unwrap();
        assert_eq!((total, got.len()), (3000, 500));

        // An upload changes the file's ETag and the ETag of every folder above it, not its id.
        let (before_root, before_docs, a) = (d.stat("").unwrap(), d.stat("docs").unwrap(), d.stat("docs/a b.txt").unwrap());
        let (p, mut f) = temp_file(b"alpha two");
        assert!(matches!(d.put("docs/a b.txt", &mut f, 9, 5, Pre::Create), Err(DavError::Precondition)));
        assert!(matches!(d.put("docs/a b.txt", &mut f, 9, 5, Pre::Match("old")), Err(DavError::Precondition)));
        d.put("docs/a b.txt", &mut f, 9, 5, Pre::Match(&a.etag)).unwrap();
        d.put("docs/new.txt", &mut f, 9, 5, Pre::Create).unwrap();
        assert!(matches!(d.put("no/such/folder.txt", &mut f, 9, 5, Pre::Create), Err(DavError::Http(409))));
        // An edit of a file whose folder is gone: "not that version" (412) comes before "no such folder" (409).
        assert!(matches!(d.put("no/such/folder.txt", &mut f, 9, 5, Pre::Match("old")), Err(DavError::Precondition)));
        let _ = std::fs::remove_file(p);
        let after = d.stat("docs/a b.txt").unwrap();
        assert_eq!((after.id.as_str(), after.size, after.mtime), (a.id.as_str(), 9, 5));
        assert_ne!(after.etag, a.etag);
        assert_ne!(d.stat("docs").unwrap().etag, before_docs.etag);
        assert_ne!(d.stat("").unwrap().etag, before_root.etag);
        assert_eq!(s.get("docs/a b.txt").unwrap(), b"alpha two");

        // Folders: made once, renamed with what is in them, ids kept.
        d.mkcol("made").unwrap();
        assert!(matches!(d.mkcol("made"), Err(DavError::Exists)));
        let sub = d.stat("docs/sub").unwrap();
        d.mv("docs/sub", "made/sub").unwrap();
        assert!(matches!(d.mv("docs/new.txt", "top.bin"), Err(DavError::Precondition)));
        assert!(matches!(d.mv("gone", "x"), Err(DavError::NotFound)));
        assert_eq!(d.stat("made/sub").unwrap().id, sub.id);
        assert!(s.has("made/sub/deep & far.txt") && !s.has("docs/sub"));

        // Deleting: a file only at the ETag given, a folder never with one.
        let new = d.stat("docs/new.txt").unwrap();
        assert!(matches!(d.delete("docs/new.txt", Some("stale")), Err(DavError::Precondition)));
        d.delete("docs/new.txt", Some(&new.etag)).unwrap();
        assert!(matches!(d.delete("docs/new.txt", Some(&new.etag)), Err(DavError::NotFound)));
        assert!(matches!(d.delete("made", Some("any")), Err(DavError::Precondition)));
        d.delete("made", None).unwrap();
        assert_eq!(s.paths(), ["docs/", "docs/a b.txt", "empty/", "empty/inner/", "top.bin"]);

        // Another device's changes, and an answer given once in place of the real one.
        assert!(s.rename("top.bin", "docs/top.bin") && s.remove("docs/a b.txt"));
        s.fail_once("PROPFIND", "docs", 503);
        assert!(matches!(d.propfind("docs", 1), Err(DavError::Unreachable(_))));
        assert_eq!(d.propfind("docs", 1).unwrap().len(), 2);
        s.fail_times("PROPFIND", "docs", 503, 2);
        assert!(d.propfind("docs", 1).is_err() && d.propfind("docs", 1).is_err() && d.propfind("docs", 1).is_ok());
        s.fail_times("PROPFIND", "docs", 503, 9);
        s.heal();
        assert!(d.propfind("docs", 1).is_ok());

        // What happens while an answer is on its way: the answer is the one from before it.
        let other = s.clone();
        s.before_answer("PROPFIND", "docs", move || other.put("docs/late.txt", b"late"));
        assert_eq!(d.propfind("docs", 1).unwrap().len(), 2);
        assert_eq!(d.propfind("docs", 1).unwrap().len(), 3);
        assert!(s.requests().iter().any(|r| r == "MOVE docs/sub") && s.requests().iter().any(|r| r == "MKCOL made"));
    }
}
