//! A stand-in for the Nextcloud server, for tests only: made-up files in memory, served over WebDAV on 127.0.0.1.
//! It answers the way Nextcloud does where the app depends on it: file ids that survive a rename, ETags that
//! change on a file and on every folder above it, 412 for a failed If-Match / If-None-Match and for any If-Match
//! on a folder, 409 for a missing parent, 405 for MKCOL on something that exists, and big uploads in pieces.
//! A test can make it slow, cut its connections, or have it refuse the login.

use std::{
    collections::{BTreeMap, HashMap},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use percent_encoding::percent_decode_str;

use crate::dav::{encode_path, Dav};

const BASE: &str = "/remote.php/dav/files/uid";
/// Big files arrive here in pieces: `<UPLOADS><upload>/<number>`, then a MOVE of `<upload>/.file`.
const UPLOADS: &str = "/remote.php/dav/uploads/uid/";
/// A page for people, with status 200.
const PAGE: &str = "/a-page";

/// How the line behaves for some requests.
#[derive(Clone, Copy)]
pub enum Line {
    /// The answer is sent in pieces of this many bytes, with a pause after each.
    Slow(usize, Duration),
    /// The connection ends after this many bytes of the answer.
    Cut(usize),
    /// After this many bytes of the answer nothing more comes for this long, then the connection ends.
    Stall(usize, Duration),
    /// The answer comes this much later.
    Late(Duration),
    /// The request's body is taken in pieces of this many bytes, with a pause after each.
    SlowUpload(usize, Duration),
    /// The request is carried out, and the connection ends without an answer.
    Lost,
    /// The answer says that its bytes begin this much later than was asked for.
    Shifted(u64),
    /// This status is the answer as soon as the headers are there, and the connection ends with the body unread.
    Refuse(u16),
}

/// What the server had at one moment (`Fake::backup`).
#[cfg(windows)]
pub struct Backup(BTreeMap<String, Node>, u64);

#[derive(Clone)]
struct Node {
    id: u64,
    etag: u64,
    dir: bool,
    data: Vec<u8>,
    mtime: i64,
}

/// Asked before a request takes the last copy of files' contents away: (file id, path, content) of each. What it answers is what
/// still needs them (`Fake::ask_before_loss`).
pub type Needs = Arc<dyn Fn(&[(String, String, Vec<u8>)]) -> Vec<String> + Send + Sync>;

#[derive(Default)]
struct Tree {
    needs: Option<Needs>,
    /// Contents that went although something here still needs them.
    lost: Vec<String>,
    /// Path ("a/b", the root is "") to item.
    nodes: BTreeMap<String, Node>,
    next: u64,
    /// The last file id. (Apart from the ETags: a server restored from a backup gives the same ids out again.)
    last_id: u64,
    /// Answers to GET that name another size of the whole file than the file has, and files with no ETag.
    wrong_sizes: BTreeMap<String, u64>,
    no_etags: Vec<String>,
    /// If-Match is not looked at (a server or proxy that does not know it).
    ignores_if_match: bool,
    /// "METHOD path" of every request, in order.
    requests: Vec<String>,
    /// Answers to give instead of the real one: (method, path, status, how many times more).
    faults: Vec<(String, String, u16, usize)>,
    /// Every request gets a 503.
    down: bool,
    /// (method, path or "*" for each, how, how many times more).
    lines: Vec<(String, String, Line, usize)>,
    /// The Authorization header every request must have; None: any.
    login: Option<String>,
    /// The pieces of the big uploads: "<upload>/<number>" to data ("<upload>/" is the upload itself).
    pieces: BTreeMap<String, Vec<u8>>,
    /// The uploads ("PUT path") that run right now, the most that ran at once, and paths that had two at once.
    puts: Vec<String>,
    most_puts: usize,
    double_puts: Vec<String>,
    /// The name of the account's owner.
    name: Option<String>,
    /// The sign-in that the user has approved in the browser.
    approved: Option<(String, String)>,
    /// (method, path): the next such request is sent on to a page (`PAGE`), as a sign-in in front of the server does.
    redirects: Vec<(String, String)>,
    /// What Nextcloud does with a time of the first day of 1970 or before: the file is stored, and the answer is a 500.
    refuses_old_times: bool,
    /// Folders in which this account may only read (as in a share), with all that is in them.
    read_only: Vec<String>,
    /// The logins whose app password was given back.
    revoked: Vec<String>,
    /// Items whose properties the server can't give right now, and the status that it says so with.
    bare: Vec<(String, u16)>,
    /// Names are stored composed (NFC), as Nextcloud does; a single item is still listed under the name that was asked for.
    composes_names: bool,
    /// Items whose name ends in ".part" are in no list.
    hides_parts: bool,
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

    fn new_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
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
            let (id, etag) = (self.new_id(), self.tick());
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
                let id = self.new_id();
                self.nodes.insert(rel.to_string(), Node { id, etag, dir: false, data: data.to_vec(), mtime });
            }
        }
        self.touch_above(rel);
    }

    /// A request is about to take away what is at `rel` and below it. `new`: the content that comes in its place.
    fn before_loss(&mut self, what: &str, rel: &str, new: Option<&[u8]>) {
        let Some(needs) = self.needs.clone() else { return };
        let below = format!("{rel}/");
        let goes = |k: &str| k == rel || k.starts_with(&below);
        let gone: Vec<(String, String, Vec<u8>)> = self
            .nodes
            .iter()
            .filter(|(k, n)| goes(k) && !n.dir && !n.data.is_empty() && new != Some(n.data.as_slice()))
            .filter(|(_, n)| !self.nodes.iter().any(|(k, o)| !goes(k) && !o.dir && o.data == n.data))
            .map(|(k, n)| (n.id.to_string(), k.clone(), n.data.clone()))
            .collect();
        if !gone.is_empty() {
            for l in needs(&gone) {
                println!("LAST COPY: {what} {rel}: {l}");
                self.lost.push(format!("{what} {rel}: {l}"));
            }
        }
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
        if let Some((_, status)) = self.bare.iter().find(|b| b.0 == rel) {
            let href = format!("{BASE}{}", encode_path(rel)).replace('&', "&amp;");
            return format!("<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:getlastmodified/><d:getetag/><d:getcontentlength/><d:resourcetype/><oc:fileid/><oc:size/></d:prop><d:status>HTTP/1.1 {status} X</d:status></d:propstat></d:response>");
        }
        let n = &self.nodes[rel];
        let when = chrono::DateTime::from_timestamp(n.mtime, 0).unwrap_or_default().format("%a, %d %b %Y %H:%M:%S GMT");
        let (slash, kind, len) = if n.dir {
            ("/", "<d:resourcetype><d:collection/></d:resourcetype>".to_string(), String::new())
        } else {
            ("", "<d:resourcetype/>".to_string(), format!("<d:getcontentlength>{}</d:getcontentlength>", n.data.len()))
        };
        let etag = if self.no_etags.iter().any(|r| r == rel) { String::new() } else { format!("&quot;{:x}e&quot;", n.etag) };
        let href = format!("{BASE}{}{slash}", encode_path(rel)).replace('&', "&amp;");
        let rights = match (self.may_write(rel), n.dir) {
            (true, true) => "RGDNVCK",
            (true, false) => "RGDNVW",
            (false, _) => "SRG",
        };
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:getlastmodified>{when}</d:getlastmodified>\
             <d:getetag>{etag}</d:getetag>{len}{kind}<oc:fileid>{}</oc:fileid><oc:size>{}</oc:size>\
             <oc:permissions>{rights}</oc:permissions></d:prop>\
             <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
            n.id,
            self.size(rel)
        )
    }

    fn may_write(&self, rel: &str) -> bool {
        !self.read_only.iter().any(|d| rel == d || rel.strip_prefix(d.as_str()).is_some_and(|r| r.starts_with('/')))
    }

    fn etag_of(&self, rel: &str) -> Option<String> {
        self.nodes.get(rel).map(|n| format!("\"{:x}e\"", n.etag))
    }

    fn line(&mut self, method: &str, rel: &str, body: bool) -> Option<Line> {
        let i = self.lines.iter().position(|(m, p, l, _)| m == method && (p == "*" || p == rel) && matches!(l, Line::SlowUpload(..) | Line::Refuse(_)) == body)?;
        let line = self.lines[i].2;
        self.lines[i].3 -= 1;
        if self.lines[i].3 == 0 {
            self.lines.remove(i);
        }
        Some(line)
    }

    /// The status a test wants for this request instead of the real one.
    fn fault(&mut self, method: &str, rel: &str) -> Option<u16> {
        let i = self.faults.iter().position(|(m, p, _, _)| m == method && *p == rel)?;
        let status = self.faults[i].2;
        self.faults[i].3 -= 1;
        if self.faults[i].3 == 0 {
            self.faults.remove(i);
        }
        Some(status)
    }

    /// A request about a big upload. The final MOVE is checked against the file it is for, as Nextcloud does.
    fn handle_piece(&mut self, method: &str, piece: &str, head: &HashMap<String, String>, body: Vec<u8>) -> u16 {
        let upload = piece.split('/').next().unwrap_or("").to_string() + "/";
        let to = destination(head).unwrap_or_default();
        match method {
            "MKCOL" => {
                self.pieces.insert(upload, vec![]);
                201
            }
            _ if !self.pieces.contains_key(&upload) => 404,
            "PUT" => {
                self.requests.push(format!("PIECE {to}"));
                if let Some(status) = self.fault("PIECE", &to) {
                    return status;
                }
                let number = piece.split('/').nth(1).and_then(|n| n.parse().ok()).unwrap_or(0);
                if !(1..=10_000).contains(&number) {
                    return 400;
                }
                self.pieces.insert(piece.to_string(), body);
                201
            }
            "MOVE" => {
                self.requests.push(format!("JOIN {to}"));
                if let Some(status) = self.fault("JOIN", &to) {
                    return status;
                }
                if !self.may_write(&to) {
                    return 403;
                }
                let current = self.etag_of(&to);
                if head.get("overwrite").is_some_and(|v| v.trim() == "F") && current.is_some() {
                    return 412;
                }
                if head.get("if").is_some_and(|v| !current.as_deref().is_some_and(|c| v.ends_with(&format!("([{c}])")))) {
                    return 412;
                }
                let data: Vec<u8> = self.pieces.iter().filter(|(k, _)| k.starts_with(&upload)).flat_map(|(_, d)| d.iter().copied()).collect();
                if head.get("oc-total-length").and_then(|v| v.parse().ok()) != Some(data.len()) {
                    return 400;
                }
                self.pieces.retain(|k, _| !k.starts_with(&upload));
                self.before_loss("JOIN", &to, Some(&data));
                let mtime = head.get("x-oc-mtime").and_then(|v| v.parse().ok()).unwrap_or(1_780_000_000);
                self.put(&to, &data, mtime);
                201
            }
            "DELETE" => {
                self.pieces.retain(|k, _| !k.starts_with(&upload));
                204
            }
            _ => 405,
        }
    }

    /// One request: (status, extra headers, body).
    fn handle(&mut self, method: &str, target: &str, head: &HashMap<String, String>, body: Vec<u8>) -> (u16, String, Vec<u8>) {
        if self.down {
            return (503, String::new(), vec![]);
        }
        let who = head.get("authorization").cloned().unwrap_or_default();
        if self.login.as_ref().is_some_and(|l| who != *l) || self.revoked.contains(&who) {
            self.requests.push(format!("REFUSED {method}"));
            return (401, String::new(), vec![]);
        }
        if let Some(piece) = target.strip_prefix(UPLOADS) {
            return (self.handle_piece(method, piece, head, body), String::new(), vec![]);
        }
        if let (true, Some(name)) = (target.starts_with("/ocs/v2.php/cloud/user"), &self.name) {
            let json = format!("{{\"ocs\":{{\"data\":{{\"id\":\"uid\",\"display-name\":\"{name}\"}}}}}}");
            return (200, "Content-Type: application/json\r\n".into(), json.into_bytes());
        }
        if (method, target) == ("DELETE", "/ocs/v2.php/core/apppassword") {
            self.requests.push(format!("{method} {target}"));
            let status = self.fault(method, target).unwrap_or(if head.get("ocs-apirequest").is_some_and(|v| v == "true") { 200 } else { 412 });
            if status == 200 {
                self.revoked.push(who);
            }
            return (status, String::new(), vec![]);
        }
        if target == PAGE {
            return (200, "Content-Type: text/html\r\n".into(), b"<html>Please sign in to go on</html>".to_vec());
        }
        let Some(rel) = rel_of(target) else {
            self.requests.push(format!("{method} {target}"));
            let host = head.get("host").cloned().unwrap_or_default();
            let json = match (target, &self.approved) {
                ("/index.php/login/v2", _) => {
                    format!("{{\"login\":\"http://{host}/signin/abc\",\"poll\":{{\"endpoint\":\"http://{host}/index.php/login/v2/poll\",\"token\":\"secret-token\"}}}}")
                }
                ("/index.php/login/v2/poll", Some((user, pw))) => format!("{{\"loginName\":\"{user}\",\"appPassword\":\"{pw}\"}}"),
                _ => return (404, String::new(), vec![]),
            };
            return (200, String::new(), json.into_bytes());
        };
        self.requests.push(format!("{method} {rel}"));
        if let Some(status) = self.fault(method, &rel) {
            return (status, String::new(), vec![]);
        }
        if let Some(i) = self.redirects.iter().position(|(m, p)| m == method && *p == rel) {
            self.redirects.remove(i);
            return (302, format!("Location: {PAGE}\r\n"), vec![]);
        }
        let asked = rel;
        let rel: String = if self.composes_names { unicode_normalization::UnicodeNormalization::nfc(asked.as_str()).collect() } else { asked.clone() };
        let answer = |status: u16| (status, String::new(), vec![]);
        match method {
            "PROPFIND" => {
                if !self.nodes.contains_key(&rel) {
                    return answer(404);
                }
                let mut xml = String::from(
                    "<?xml version=\"1.0\"?>\n<d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">",
                );
                let own = self.response(&rel).replacen(&encode_path(&rel), &encode_path(&asked), 1);
                // (As Nextcloud does with a file whose name ends in ".part": it takes it, and never says that it has it.)
                xml += &if self.hides_parts && rel.ends_with(".part") { own.replace("<oc:fileid>", "<oc:none>").replace("</oc:fileid>", "</oc:none>") } else { own };
                if head.get("depth").map(String::as_str) != Some("0") && self.is_dir(&rel) {
                    for k in self.nodes.keys().filter(|k| !k.is_empty() && parent(k) == rel && !(self.hides_parts && k.ends_with(".part"))) {
                        xml += &self.response(k);
                    }
                }
                xml += "</d:multistatus>";
                (207, "Content-Type: application/xml; charset=utf-8\r\n".into(), xml.into_bytes())
            }
            "GET" => {
                let Some(n) = self.nodes.get(&rel).filter(|n| !n.dir) else { return answer(404) };
                if !self.ignores_if_match && head.get("if-match").is_some_and(|v| Some(v.trim()) != self.etag_of(&rel).as_deref()) {
                    return answer(412);
                }
                let len = n.data.len() as u64;
                let said = self.wrong_sizes.get(&rel).copied().unwrap_or(len);
                let range = head.get("range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| {
                    let (a, b) = r.split_once('-')?;
                    Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok().map_or(len.saturating_sub(1), |b| b.min(len.saturating_sub(1)))))
                });
                match range {
                    Some((a, _)) if a >= len => answer(416),
                    Some((a, b)) => (
                        206,
                        format!("Content-Range: bytes {a}-{b}/{said}\r\nETag: {}\r\n", self.etag_of(&rel).unwrap()),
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
                if !self.may_write(&rel) {
                    return answer(403);
                }
                let mtime = head.get("x-oc-mtime").and_then(|v| v.parse().ok()).unwrap_or(1_780_000_000);
                if self.refuses_old_times && mtime <= 24 * 60 * 60 {
                    self.put(&rel, &body, 1_780_000_000);
                    return answer(500);
                }
                self.before_loss("PUT", &rel, Some(&body));
                self.put(&rel, &body, mtime);
                (if current.is_some() { 204 } else { 201 }, format!("ETag: {}\r\n", self.etag_of(&rel).unwrap()), vec![])
            }
            "DELETE" => {
                let Some(n) = self.nodes.get(&rel) else { return answer(404) };
                if !self.may_write(&rel) {
                    return answer(403);
                }
                // Nextcloud answers 412 to any If-Match on a folder.
                if head.get("if-match").is_some_and(|v| n.dir || Some(v.trim()) != self.etag_of(&rel).as_deref()) {
                    return answer(412);
                }
                self.before_loss("DELETE", &rel, None);
                answer(if self.remove(&rel) { 204 } else { 403 })
            }
            "MOVE" => {
                let Some(to) = destination(head) else { return answer(400) };
                let Some(n) = self.nodes.get(&rel) else { return answer(404) };
                // (As for DELETE.)
                if head.get("if-match").is_some_and(|v| n.dir || Some(v.trim()) != self.etag_of(&rel).as_deref()) {
                    return answer(412);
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

/// The path the Destination header names.
fn destination(head: &HashMap<String, String>) -> Option<String> {
    let dest = percent_decode_str(head.get("destination")?).decode_utf8_lossy().to_string();
    dest.find(BASE).map(|i| dest[i + BASE.len()..].trim_matches('/').to_string())
}

/// An upload that runs, for as long as this lives.
struct Put(Arc<Mutex<Tree>>, String);
impl Put {
    fn begin(tree: &Arc<Mutex<Tree>>, rel: &str) -> Put {
        let mut t = tree.lock().unwrap_or_else(|e| e.into_inner());
        if t.puts.iter().any(|p| p == rel) {
            t.double_puts.push(rel.to_string());
        }
        t.puts.push(rel.to_string());
        t.most_puts = t.most_puts.max(t.puts.len());
        Put(tree.clone(), rel.to_string())
    }
}
impl Drop for Put {
    fn drop(&mut self) {
        let mut t = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = t.puts.iter().position(|p| *p == self.1) {
            t.puts.remove(i);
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
        let rel = match target.starts_with(UPLOADS) {
            true => destination(&head).unwrap_or_default(),
            false => rel_of(&target).unwrap_or_default(),
        };
        let lines = |body: bool| tree.lock().unwrap_or_else(|e| e.into_inner()).line(&method, &rel, body);
        let _put = (method == "PUT").then(|| Put::begin(&tree, &rel));
        let slow_body = lines(true);
        if let Some(Line::Refuse(status)) = slow_body {
            write!(w, "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            return Ok(());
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
            match slow_body {
                Some(Line::SlowUpload(piece, pause)) => {
                    for part in body.chunks_mut(piece) {
                        r.read_exact(part)?;
                        std::thread::sleep(pause);
                    }
                }
                _ => r.read_exact(&mut body)?,
            }
        }
        let (status, mut extra, answer) = tree.lock().unwrap_or_else(|e| e.into_inner()).handle(&method, &target, &head, body);
        // The answer is made. What a test wants to happen before it arrives runs now, with no lock held.
        let hook = {
            let mut hooks = hooks.lock().unwrap_or_else(|e| e.into_inner());
            let rel = rel_of(&target).or_else(|| destination(&head));
            hooks.iter().position(|(m, p, _)| *m == method && Some(p) == rel.as_ref()).map(|i| hooks.remove(i).2)
        };
        if let Some(hook) = hook {
            hook();
        }
        let line = lines(false);
        if let Some(Line::Late(pause)) = line {
            std::thread::sleep(pause);
        }
        if let Some(Line::Lost) = line {
            return Ok(());
        }
        if let Some((Line::Shifted(by), from)) = line.zip(extra.strip_prefix("Content-Range: bytes ").and_then(|r| r.split('-').next()?.parse::<u64>().ok())) {
            extra = extra.replacen(&format!("bytes {from}-"), &format!("bytes {}-", from + by), 1);
        }
        write!(w, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{extra}\r\n", answer.len())?;
        match line {
            Some(Line::Slow(piece, pause)) => {
                for part in answer.chunks(piece) {
                    w.write_all(part)?;
                    w.flush()?;
                    std::thread::sleep(pause);
                }
            }
            Some(Line::Cut(after)) => return w.write_all(&answer[..after.min(answer.len())]),
            Some(Line::Stall(after, pause)) => {
                w.write_all(&answer[..after.min(answer.len())])?;
                w.flush()?;
                std::thread::sleep(pause);
                return Ok(());
            }
            _ => w.write_all(&answer)?,
        }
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
    /// See `Needs`. (No question to this server may be asked in it.)
    pub fn ask_before_loss(&self, needs: Needs) {
        self.tree().needs = Some(needs);
    }

    /// Contents whose last copy went although something still needs them.
    pub fn lost(&self) -> Vec<String> {
        self.tree().lost.clone()
    }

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

    pub fn owner(&self, name: &str) {
        self.tree().name = Some(name.into());
    }

    /// The user approves the sign-in in the browser.
    #[cfg(windows)]
    pub fn approve(&self, user: &str, password: &str) {
        self.tree().approved = Some((user.into(), password.into()));
    }

    /// The account may only read in this folder from now on, or write again.
    pub fn read_only(&self, dir: &str, on: bool) {
        let mut t = self.tree();
        t.read_only.retain(|d| d != dir);
        if on {
            t.read_only.push(dir.into());
        }
    }

    /// This login's app password was given back.
    pub fn is_revoked(&self, user: &str, password: &str) -> bool {
        self.tree().revoked.contains(&crate::dav::basic(user, password))
    }

    /// The uploads that run right now.
    pub fn puts_now(&self) -> usize {
        self.tree().puts.len()
    }

    /// The next `method` request for `rel` gets this status instead of its real answer.
    pub fn fail_once(&self, method: &str, rel: &str, status: u16) {
        self.fail_times(method, rel, status, 1);
    }

    /// The next `times` requests of `method` for `rel` get this status instead of their real answer.
    pub fn fail_times(&self, method: &str, rel: &str, status: u16, times: usize) {
        self.tree().faults.push((method.to_string(), rel.to_string(), status, times));
    }

    /// The server is out of order, or works again.
    pub fn down(&self, on: bool) {
        self.tree().down = on;
    }

    /// The server answers for real again.
    pub fn heal(&self) {
        let mut t = self.tree();
        t.faults.clear();
        t.lines.clear();
    }

    /// The next `times` requests of `method` for `rel` ("*": for any path) have this kind of line.
    pub fn line(&self, method: &str, rel: &str, line: Line, times: usize) {
        self.tree().lines.push((method.to_string(), rel.to_string(), line, times));
    }

    /// Only this login is taken from now on.
    #[cfg(windows)]
    pub fn only_login(&self, user: &str, password: &str) {
        self.tree().login = Some(crate::dav::basic(user, password));
    }

    /// The most uploads that ran at once so far, and the paths that two uploads ran for at once. Counts anew.
    pub fn puts_at_once(&self) -> (usize, Vec<String>) {
        let mut t = self.tree();
        let running = t.puts.len();
        (std::mem::replace(&mut t.most_puts, running), std::mem::take(&mut t.double_puts))
    }

    /// The answers to GET name this size of the whole file, the lists its real one.
    #[cfg(windows)]
    pub fn wrong_size(&self, rel: &str, size: u64) {
        self.tree().wrong_sizes.insert(rel.to_string(), size);
    }

    #[cfg(windows)]
    pub fn bare(&self, rel: &str, status: u16) {
        let mut t = self.tree();
        t.bare.retain(|b| b.0 != rel);
        if status != 0 {
            t.bare.push((rel.to_string(), status));
        }
        t.touch_above(rel);
    }

    /// The file has no ETag in any list.
    #[cfg(windows)]
    pub fn no_etag(&self, rel: &str) {
        self.tree().no_etags.push(rel.to_string());
    }

    /// The next `method` request for `rel` is sent on to a page for people.
    pub fn redirect(&self, method: &str, rel: &str) {
        self.tree().redirects.push((method.to_string(), rel.to_string()));
    }

    pub fn refuse_old_times(&self) {
        self.tree().refuses_old_times = true;
    }

    #[cfg(windows)]
    pub fn hide_parts(&self) {
        self.tree().hides_parts = true;
    }

    #[cfg(windows)]
    pub fn compose_names(&self) {
        self.tree().composes_names = true;
    }

    /// The time of the last change of a file.
    pub fn time_of(&self, rel: &str) -> Option<i64> {
        self.tree().nodes.get(rel).map(|n| n.mtime)
    }

    /// If-Match of a GET is not looked at from now on.
    pub fn ignore_if_match(&self) {
        self.tree().ignores_if_match = true;
    }

    #[cfg(windows)]
    pub fn backup(&self) -> Backup {
        let t = self.tree();
        Backup(t.nodes.clone(), t.last_id)
    }

    /// The server is set back to the backup: its files, their ids and ETags, and the counter for new ids.
    #[cfg(windows)]
    pub fn restore(&self, b: Backup) {
        let mut t = self.tree();
        (t.nodes, t.last_id) = (b.0, b.1);
    }

    /// How many pieces of big uploads lie on the server and belong to no file.
    pub fn pieces(&self) -> usize {
        self.tree().pieces.len()
    }

    /// Runs `what` once, after the answer to the next `method` request for `rel` is made and before it is sent.
    pub fn before_answer(&self, method: &str, rel: &str, what: impl FnOnce() + Send + 'static) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).push((method.to_string(), rel.to_string(), Box::new(what)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dav::{DavError, Parts, Pre, Sending};

    /// A time that Nextcloud takes.
    const NOW: i64 = 1_780_000_005;

    fn temp_file(text: &[u8]) -> (std::path::PathBuf, std::fs::File) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("cs-fake-{}-{n}", std::process::id()));
        std::fs::write(&p, text).unwrap();
        let f = std::fs::File::open(&p).unwrap();
        (p, f)
    }

    /// Bytes that are nowhere the same, for a file of `n`.
    fn bytes(n: usize) -> Vec<u8> {
        (0..n.div_ceil(4) as u32).flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()).take(n).collect()
    }

    #[test]
    fn a_limit_is_for_all_uploads_together_and_a_slow_download_is_no_stalled_one() {
        let s = Fake::start();
        let d = s.dav().with_stall(Duration::from_millis(400));
        d.control.up.set(200_000);
        let data = bytes(100_000);
        let began = std::time::Instant::now();
        let seen = std::thread::scope(|t| {
            for i in 0..8 {
                let (d, data) = (d.clone(), &data);
                t.spawn(move || {
                    let (p, mut f) = temp_file(data);
                    d.put(&format!("f{i}.bin"), &mut f, data.len() as u64, 5, Pre::Create).unwrap();
                    let _ = std::fs::remove_file(p);
                });
            }
            std::thread::sleep(Duration::from_secs(2));
            (s.puts_now(), d.control.up.speed())
        });
        let took = began.elapsed().as_secs_f64();
        assert!((3.5..9.0).contains(&took), "800,000 bytes at 200,000 a second took {took} s");
        assert_eq!((seen.0, s.puts_at_once().0), (8, 8), "all of them go on at once");
        assert!((120_000..280_000).contains(&seen.1), "{} bytes a second", seen.1);
        assert!((0..8).all(|i| s.get(&format!("f{i}.bin")).as_ref() == Some(&data)));

        // Slower than one piece within the time after which a silent line is given up.
        d.control.down.set(32_000);
        let (began, mut got) = (std::time::Instant::now(), Vec::new());
        d.get_range("f0.bin", 0, 100_000, 100_000, "", |b, _| Ok(got.extend_from_slice(b))).unwrap();
        assert!(got == data && began.elapsed() > Duration::from_millis(2500), "{:?}", began.elapsed());
        // The limit goes away while it runs.
        d.control.down.set(16_384);
        let (began, d2) = (std::time::Instant::now(), d.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            d2.control.down.set(0);
        });
        d.get_range("f1.bin", 0, 100_000, 100_000, "", |_, _| Ok(())).unwrap();
        assert!(began.elapsed() < Duration::from_secs(4), "{:?}", began.elapsed());
    }

    #[test]
    fn a_look_through_very_many_folders_goes_on_where_it_was() {
        let s = Fake::start();
        for i in 0..2100 {
            s.mkdir(&format!("big/s{}/d{i:04}", i % 7));
        }
        s.put("big/s1/d0001/deep.txt", b"deep");
        let d = s.dav();
        let id = d.stat("big").unwrap().id;
        let mut w = crate::dav::Walk::new("big", &id, crate::dav::MAX_DELETE_FOLDERS);
        s.fail_once("PROPFIND", "big/s3", 500);
        s.fail_once("PROPFIND", "big/s1/d0008", 503);
        let (mut errors, looks) = (0, std::cell::Cell::new(0));
        let tree = loop {
            // (It is broken off now and then, too.)
            let enough = || {
                looks.set(looks.get() + 1);
                looks.get() % 100 == 0
            };
            match w.go(&d, enough) {
                Ok(Some(t)) => break t.unwrap(),
                Ok(None) => {}
                Err(_) => errors += 1,
            }
        };
        let mut got: Vec<String> = tree.iter().map(|e| e.path.clone()).collect();
        assert_eq!((errors, got[0].as_str()), (2, "big"));
        got.sort();
        let mut want: Vec<String> = s.paths().iter().map(|p| p.trim_end_matches('/').to_string()).collect();
        want.sort();
        assert_eq!(got, want);
        // A folder that changes between the list of the one above it and its own.
        let other = s.clone();
        s.before_answer("PROPFIND", "big", move || other.put("big/s2/new.txt", b"new"));
        assert!(crate::dav::Walk::new("big", &id, 9000).go(&d, || false).unwrap().unwrap().is_none());
        assert!(crate::dav::Walk::new("big", &id, 50).go(&d, || false).unwrap().unwrap().is_none(), "a limit is kept");
    }

    #[test]
    fn a_missing_right_is_known_before_the_upload() {
        let s = Fake::start();
        s.put("ro/a.bin", b"a");
        let d = s.dav();
        let etag = d.stat("ro/a.bin").unwrap().etag;
        assert_eq!(d.refuses_upload("ro/a.bin", Pre::Match(&etag)).unwrap(), None);
        assert_eq!(d.refuses_upload("ro/new.bin", Pre::Create).unwrap(), None);
        s.read_only("ro", true);
        assert_eq!(d.refuses_upload("ro/a.bin", Pre::Match(&etag)).unwrap(), Some(("ro/a.bin".into(), 'W')));
        assert_eq!(d.refuses_upload("ro/new.bin", Pre::Create).unwrap(), Some(("ro".into(), 'C')));
        // What the upload itself would say.
        assert!(matches!(d.refuses_upload("ro/a.bin", Pre::Create), Err(DavError::Precondition)));
        assert!(matches!(d.refuses_upload("ro/a.bin", Pre::Match("old")), Err(DavError::Precondition)));
        assert!(matches!(d.refuses_upload("ro/gone.bin", Pre::Match("old")), Err(DavError::Precondition)));
        assert!(matches!(d.refuses_upload("none/new.bin", Pre::Create), Err(DavError::Http(409))));
    }

    #[test]
    fn a_big_upload_goes_on_after_a_pause_and_after_a_lost_connection() {
        const MB: usize = 1024 * 1024;
        let s = Fake::start();
        let d = s.dav();
        let data = bytes(70 * MB);
        let (p, mut f) = temp_file(&data);
        let size = data.len() as u64;
        let mut put = |d: &Dav, usn: i64, parts: Option<Parts>| {
            let mut how = Sending { usn, parts, ..Sending::default() };
            let r = d.put_with("big.bin", &mut f, size, 5, Pre::Create, &mut how);
            (r, how.parts)
        };
        let pieces = || s.requests().iter().filter(|r| *r == "PIECE big.bin").count();

        // Paused in its second part (of 16 MB): the first is there.
        d.control.up.set(16 * MB as u64);
        let d2 = d.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1100));
            d2.control.pause(None);
        });
        let began = std::time::Instant::now();
        let (r, parts) = put(&d, 7, None);
        assert!(matches!(r, Err(DavError::Paused)), "{r:?}");
        assert!(began.elapsed() < Duration::from_secs(6) && parts.is_some() && !s.has("big.bin"));
        let before = pieces();
        assert!((1..4).contains(&before), "{before} parts");
        assert!(matches!(put(&d, 7, parts.clone()).0, Err(DavError::Paused)), "nothing is sent during the pause");
        assert_eq!(pieces(), before);
        d.control.resume();
        d.control.up.set(0);

        // Then the line breaks after a part has arrived. Only that part is sent twice.
        s.line("PUT", "big.bin", Line::Lost, 1);
        let (r, parts) = put(&d, 7, parts);
        assert!(matches!(r, Err(DavError::Unreachable(_))) && parts.is_some(), "{r:?}");
        assert!(put(&d, 7, parts.clone()).0.is_ok());
        assert_eq!(pieces(), 5 + 1);
        assert!(s.get("big.bin").as_ref() == Some(&data) && s.pieces() == 0);

        // The file was written to since: every part is sent anew.
        s.remove("big.bin");
        assert!(put(&d, 8, parts.clone()).0.is_ok());
        assert_eq!(pieces(), 6 + 5);
        // The server has thrown the parts away meanwhile (`parts`: an upload that is long joined).
        s.remove("big.bin");
        assert!(put(&d, 7, parts).0.is_ok());
        assert!(s.get("big.bin").as_ref() == Some(&data));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn the_server_says_whose_account_it_is() {
        let s = Fake::start();
        assert!(s.dav().display_name().is_err());
        s.owner("Ann Example");
        assert_eq!(s.dav().display_name().unwrap().as_deref(), Some("Ann Example"));
        s.owner(" ");
        assert_eq!(s.dav().display_name().unwrap(), None);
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
        let total = d.get_range("top.bin", 1000, 1500, 3000, "", |b, _| Ok(got.extend_from_slice(b))).unwrap();
        assert_eq!((total, got.len()), (3000, 500));

        // An upload changes the file's ETag and the ETag of every folder above it, not its id.
        let (before_root, before_docs, a) = (d.stat("").unwrap(), d.stat("docs").unwrap(), d.stat("docs/a b.txt").unwrap());
        let (p, mut f) = temp_file(b"alpha two");
        assert!(matches!(d.put("docs/a b.txt", &mut f, 9, NOW, Pre::Create), Err(DavError::Precondition)));
        assert!(matches!(d.put("docs/a b.txt", &mut f, 9, NOW, Pre::Match("old")), Err(DavError::Precondition)));
        d.put("docs/a b.txt", &mut f, 9, NOW, Pre::Match(&a.etag)).unwrap();
        d.put("docs/new.txt", &mut f, 9, NOW, Pre::Create).unwrap();
        assert!(matches!(d.put("no/such/folder.txt", &mut f, 9, NOW, Pre::Create), Err(DavError::Http(409))));
        // An edit of a file whose folder is gone: "not that version" (412) comes before "no such folder" (409).
        assert!(matches!(d.put("no/such/folder.txt", &mut f, 9, NOW, Pre::Match("old")), Err(DavError::Precondition)));
        let _ = std::fs::remove_file(p);
        let after = d.stat("docs/a b.txt").unwrap();
        assert_eq!((after.id.as_str(), after.size, after.mtime), (a.id.as_str(), 9, NOW));
        assert_ne!(after.etag, a.etag);
        assert_ne!(d.stat("docs").unwrap().etag, before_docs.etag);
        assert_ne!(d.stat("").unwrap().etag, before_root.etag);
        assert_eq!(s.get("docs/a b.txt").unwrap(), b"alpha two");

        // Folders: made once, renamed with what is in them, ids kept.
        d.mkcol("made").unwrap();
        assert!(matches!(d.mkcol("made"), Err(DavError::Exists)));
        let sub = d.stat("docs/sub").unwrap();
        d.mv("docs/sub", "made/sub", None).unwrap();
        assert!(matches!(d.mv("docs/new.txt", "top.bin", None), Err(DavError::Precondition)));
        assert!(matches!(d.mv("gone", "x", None), Err(DavError::NotFound)));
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
