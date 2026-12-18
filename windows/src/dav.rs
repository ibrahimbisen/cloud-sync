//! Nextcloud WebDAV client (blocking), the same requests as the Mac app's WebDAV.swift.
//! Paths are relative to the account root, "/"-separated, without a leading slash ("" = root).

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    time::Duration,
};

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use ureq::{http, Agent, Body};

use crate::config::{self, HOST};

const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
/// Same as the Mac app: files of 64 MB and more go up in 16 MB chunks (a proxy in front of the
/// server limits single requests).
const CHUNK_THRESHOLD: u64 = 64 * 1024 * 1024;
const CHUNK_SIZE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: String,
    pub id: String,
    pub etag: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Debug)]
pub enum DavError {
    Unauthorized,
    NotFound,
    Forbidden,
    /// Already exists (MKCOL) or not allowed.
    Exists,
    /// If-Match failed: the server copy changed.
    Precondition,
    Unreachable(String),
    Http(u16),
    Bad(String),
}

impl std::fmt::Display for DavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DavError::Unauthorized => write!(f, "sign-in needed (401)"),
            DavError::NotFound => write!(f, "not found on server"),
            DavError::Forbidden => write!(f, "no permission (403)"),
            DavError::Exists => write!(f, "already exists"),
            DavError::Precondition => write!(f, "changed on the server"),
            DavError::Unreachable(s) => write!(f, "server unreachable: {s}"),
            DavError::Http(507) => write!(f, "the server has no space left (HTTP 507)"),
            DavError::Http(423) => write!(f, "locked on the server (HTTP 423)"),
            DavError::Http(c) => write!(f, "HTTP {c}"),
            DavError::Bad(s) => write!(f, "bad response: {s}"),
        }
    }
}
impl std::error::Error for DavError {}

/// The server's file is a different size than the placeholder: it changed since it was listed.
#[derive(Debug)]
pub struct SizeMismatch(pub u64);
impl std::fmt::Display for SizeMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "server file is now {} bytes", self.0)
    }
}
impl std::error::Error for SizeMismatch {}

pub type DResult<T> = Result<T, DavError>;

fn check(status: u16, ok: &[u16]) -> DResult<()> {
    if ok.contains(&status) {
        return Ok(());
    }
    Err(match status {
        401 => DavError::Unauthorized,
        403 => DavError::Forbidden,
        404 => DavError::NotFound,
        405 => DavError::Exists,
        412 => DavError::Precondition,
        502 | 503 | 504 => DavError::Unreachable(format!("HTTP {status}")),
        s => DavError::Http(s),
    })
}

fn net(e: ureq::Error) -> DavError {
    DavError::Unreachable(e.to_string())
}

pub fn normalize_etag(s: &str) -> String {
    let t = s.trim();
    let t = t.strip_prefix("W/").unwrap_or(t);
    t.trim_matches('"').to_string()
}

pub fn encode_path(rel: &str) -> String {
    rel.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| format!("/{}", utf8_percent_encode(s, UNRESERVED)))
        .collect()
}

/// For requests without a login to another server than the Nextcloud one (github.rs).
pub fn plain_agent() -> Agent {
    agent(60)
}

fn agent(timeout_secs: u64) -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .allow_non_standard_methods(true)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(timeout_secs)))
        .timeout_recv_body(Some(Duration::from_secs(600)))
        .user_agent(format!("CloudSync/{} (Windows)", config::VERSION))
        // The operating system's TLS (SChannel on Windows): no bundled certificates to go stale.
        .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
        .build()
        .into()
}

#[derive(Clone)]
pub struct Dav {
    agent: Agent,
    /// Joining chunks of a multi-GB file takes minutes.
    slow: Agent,
    auth: String,
    user_id: String,
    /// "https://<HOST>" (another server only in tests).
    server: String,
}

/// What an upload may replace on the server.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pre<'a> {
    /// Only the version with this ETag (an edit of it): If-Match.
    Match(&'a str),
    /// Nothing: the name must be free (a new file): If-None-Match: *.
    Create,
}

impl Dav {
    pub fn new(user: &str, user_id: &str, password: &str) -> Dav {
        Dav::with_server(&format!("https://{HOST}"), user, user_id, password)
    }

    pub(crate) fn with_server(server: &str, user: &str, user_id: &str, password: &str) -> Dav {
        Dav {
            agent: agent(120),
            slow: agent(3600),
            auth: basic(user, password),
            user_id: user_id.to_string(),
            server: server.trim_end_matches('/').to_string(),
        }
    }

    fn files_base(&self) -> String {
        format!("{}/remote.php/dav/files/{}", self.server, utf8_percent_encode(&self.user_id, UNRESERVED))
    }

    pub fn url(&self, rel: &str) -> String {
        self.files_base() + &encode_path(rel)
    }

    fn req(&self, method: &str, url: &str) -> http::request::Builder {
        http::Request::builder().method(method).uri(url).header("Authorization", &self.auth)
    }

    fn run(&self, r: http::Request<impl ureq::AsSendBody>) -> DResult<http::Response<Body>> {
        self.agent.run(r).map_err(net)
    }

    // MARK: Metadata

    pub fn propfind(&self, rel: &str, depth: u8) -> DResult<Vec<Entry>> {
        const BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><d:getlastmodified/><d:getetag/><d:getcontentlength/><d:resourcetype/><oc:fileid/><oc:size/></d:prop></d:propfind>"#;
        let r = self
            .req("PROPFIND", &self.url(rel))
            .header("Depth", depth.to_string())
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(BODY.as_bytes())
            .map_err(|e| DavError::Bad(e.to_string()))?;
        let resp = self.run(r)?;
        check(resp.status().as_u16(), &[207])?;
        // Read while it arrives: the answer for a very large folder does not fit in memory as one text.
        let body = resp.into_body().into_with_config().limit(512 * 1024 * 1024).reader();
        read_propfind(body, &format!("/remote.php/dav/files/{}", self.user_id))
    }

    pub fn stat(&self, rel: &str) -> DResult<Entry> {
        self.propfind(rel, 0)?.into_iter().next().ok_or(DavError::Bad("empty PROPFIND".into()))
    }

    // MARK: Content

    /// Streams bytes [start, end) to `sink(data, offset)`. Returns the server's full file size.
    pub fn get_range(
        &self,
        rel: &str,
        start: u64,
        end: u64,
        expect_total: u64,
        mut sink: impl FnMut(&[u8], u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        let r = self
            .req("GET", &self.url(rel))
            .header("Range", format!("bytes={}-{}", start, end.saturating_sub(1)))
            .header("Accept-Encoding", "identity")
            .body(())
            .map_err(|e| DavError::Bad(e.to_string()))?;
        let resp = self.run(r)?;
        let status = resp.status().as_u16();
        check(status, &[200, 206])?;
        let total = if status == 206 {
            resp.headers()
                .get("Content-Range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(0)
        } else {
            resp.headers()
                .get("Content-Length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
        };
        if total != 0 && expect_total != 0 && total != expect_total {
            return Err(SizeMismatch(total).into());
        }
        let mut reader = resp.into_body().into_reader();
        // A server that ignores Range sends the whole file: skip to `start`.
        let mut pos = if status == 206 { start } else { 0 };
        let mut buf = vec![0u8; 256 * 1024];
        while pos < end {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                anyhow::bail!("download ended early at {pos} of {end}");
            }
            let chunk_start = pos;
            let chunk_end = pos + n as u64;
            pos = chunk_end;
            if chunk_end <= start {
                continue;
            }
            let from = start.saturating_sub(chunk_start) as usize;
            let to = (end.min(chunk_end) - chunk_start) as usize;
            sink(&buf[from..to], chunk_start + from as u64)?;
        }
        Ok(total)
    }

    /// Uploads a local file. `pre`: what it may replace on the server; a server that has something else
    /// there answers 412 (`Precondition`), and nothing is replaced.
    pub fn put(&self, rel: &str, file: &mut File, size: u64, mtime: i64, pre: Pre) -> DResult<()> {
        let pre = match pre {
            Pre::Match("") => Pre::Create, // no known version: only if new
            p => p,
        };
        if size >= CHUNK_THRESHOLD {
            return self.put_chunked(rel, file, size, mtime, pre);
        }
        let b = self
            .req("PUT", &self.url(rel))
            .header("Content-Type", "application/octet-stream")
            .header("OC-Total-Length", size.to_string())
            .header("X-OC-Mtime", mtime.to_string());
        let b = match pre {
            Pre::Match(e) => b.header("If-Match", format!("\"{e}\"")),
            Pre::Create => b.header("If-None-Match", "*"),
        };
        file.seek(SeekFrom::Start(0)).map_err(|e| DavError::Bad(e.to_string()))?;
        let r = b.body(&*file).map_err(|e| DavError::Bad(e.to_string()))?;
        let resp = self.slow.run(r).map_err(net)?;
        check(resp.status().as_u16(), &[200, 201, 204])
    }

    /// The server still has what `pre` allows to replace (checked with a PROPFIND).
    fn still_matches(&self, rel: &str, pre: Pre) -> DResult<()> {
        match (self.stat(rel), pre) {
            (Ok(cur), Pre::Match(e)) if cur.etag == e => Ok(()),
            (Err(DavError::NotFound), Pre::Create) => Ok(()),
            (Ok(_), _) | (Err(DavError::NotFound), _) => Err(DavError::Precondition),
            (Err(err), _) => Err(err),
        }
    }

    /// Nextcloud chunked upload v2: MKCOL upload dir, PUT chunks, MOVE .file to the target.
    /// If-Match / If-None-Match on that MOVE would be checked against the request's own resource (the
    /// upload's `.file`), not the target, so the target's precondition is sent the way the Nextcloud
    /// desktop client does: `If: <target> (["etag"])` for an edit (Sabre checks it against the target),
    /// `Overwrite: F` for a new file. The server is also asked before the upload and again right before
    /// the MOVE, so a server change made while the chunks went up is never overwritten.
    ///
    /// A 404 anywhere in it can mean the upload folder (or its `.file`) expired on the server, not that the
    /// target is gone. So on a 404 the target is asked for: if it is there (edit) or free (new file) the
    /// whole upload is restarted once; an edit whose target is gone is a `Precondition` as before.
    fn put_chunked(&self, rel: &str, file: &mut File, size: u64, mtime: i64, pre: Pre) -> DResult<()> {
        match self.put_chunked_once(rel, file, size, mtime, pre) {
            Err(DavError::NotFound) => match (self.stat(rel), pre) {
                (Ok(_), Pre::Create) => Err(DavError::Precondition), // someone created it meanwhile
                (Err(DavError::NotFound), Pre::Match(_)) => Err(DavError::Precondition), // edit of something that is gone
                (Ok(_), Pre::Match(_)) | (Err(DavError::NotFound), Pre::Create) => {
                    crate::logf!("chunked upload of {rel}: the server lost the upload folder (404); starting it again");
                    match self.put_chunked_once(rel, file, size, mtime, pre) {
                        Err(DavError::NotFound) if matches!(pre, Pre::Match(_)) => Err(DavError::Precondition),
                        r => r,
                    }
                }
                (Err(e), _) => Err(e),
            },
            r => r,
        }
    }

    fn put_chunked_once(&self, rel: &str, file: &mut File, size: u64, mtime: i64, pre: Pre) -> DResult<()> {
        self.still_matches(rel, pre)?;
        let dest = self.url(rel);
        let dir = format!(
            "{}/remote.php/dav/uploads/{}/cloudsync-{}",
            self.server,
            utf8_percent_encode(&self.user_id, UNRESERVED),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let r = self.req("MKCOL", &dir).header("Destination", &dest).body(()).unwrap();
        check(self.run(r)?.status().as_u16(), &[201])?;
        let result = (|| {
            file.seek(SeekFrom::Start(0)).map_err(|e| DavError::Bad(e.to_string()))?;
            let mut offset = 0u64;
            let mut index = 1;
            while offset < size {
                let want = CHUNK_SIZE.min(size - offset) as usize;
                let mut chunk = vec![0u8; want];
                file.read_exact(&mut chunk).map_err(|e| DavError::Bad(e.to_string()))?;
                let r = self
                    .req("PUT", &format!("{dir}/{index:05}"))
                    .header("Destination", &dest)
                    .header("OC-Total-Length", size.to_string())
                    .header("Content-Type", "application/octet-stream")
                    .body(chunk)
                    .unwrap();
                check(self.slow.run(r).map_err(net)?.status().as_u16(), &[201, 204])?;
                offset += want as u64;
                index += 1;
            }
            self.still_matches(rel, pre)?;
            let b = self
                .req("MOVE", &format!("{dir}/.file"))
                .header("Destination", &dest)
                .header("OC-Total-Length", size.to_string())
                .header("X-OC-Mtime", mtime.to_string());
            let b = match pre {
                Pre::Match(e) => b.header("If", format!("<{dest}> ([\"{e}\"])")).header("Overwrite", "T"),
                Pre::Create => b.header("Overwrite", "F"),
            };
            check(self.slow.run(b.body(()).unwrap()).map_err(net)?.status().as_u16(), &[201, 204])
        })();
        if result.is_err() {
            if let Ok(r) = self.req("DELETE", &dir).body(()) {
                let _ = self.run(r);
            }
        }
        result
    }

    // MARK: Namespace

    pub fn mkcol(&self, rel: &str) -> DResult<()> {
        let r = self.req("MKCOL", &self.url(rel)).body(()).unwrap();
        check(self.run(r)?.status().as_u16(), &[201])
    }

    pub fn mv(&self, from: &str, to: &str) -> DResult<()> {
        let r = self
            .req("MOVE", &self.url(from))
            .header("Destination", self.url(to))
            .header("Overwrite", "F")
            .body(())
            .unwrap();
        check(self.run(r)?.status().as_u16(), &[201, 204])
    }

    /// DELETE (Nextcloud keeps it in its trash bin). `if_match`: files only, the version this PC deletes.
    /// Never for a folder: Nextcloud (Sabre) answers 412 to any If-Match on a collection; folders are
    /// checked with `list_by_levels` + `unknown_below` instead.
    pub fn delete(&self, rel: &str, if_match: Option<&str>) -> DResult<()> {
        if rel.is_empty() {
            return Err(DavError::Forbidden); // never the account root
        }
        let mut b = self.req("DELETE", &self.url(rel));
        if let Some(e) = if_match.filter(|e| !e.is_empty()) {
            b = b.header("If-Match", format!("\"{e}\""));
        }
        check(self.run(b.body(()).unwrap())?.status().as_u16(), &[200, 204])
    }
}

/// The server version an upload may replace: the known item's ETag when the local file is that item (a
/// placeholder of the same server file, or a plain file saved over its path); None when it must be new
/// (a placeholder of another server file, or nothing known there, or no ETag known).
pub fn based_on(blob: Option<&[u8]>, known: Option<&Entry>) -> Option<String> {
    let k = known?;
    if blob.is_some_and(|b| b != k.id.as_bytes()) || k.etag.is_empty() {
        return None;
    }
    Some(k.etag.clone())
}

// MARK: - Folder delete check (the same as the Mac app's Store.listByLevels / unknownBelow, without its blind spots)

/// A folder deletion lists at most this many folders before it gives up (and refuses).
pub const MAX_TREE_FOLDERS: usize = 2000;

/// Everything below the folder `top` with the file id `top_id` (its own entry first), listed folder by folder
/// with `list` (Depth 1). Each sub-folder's own entry must have the ETag and id its parent's listing gave it:
/// a folder that changed or vanished while it was walked gives `None`, and so do another folder now at `top`
/// and a tree of more than `max_folders` folders (the caller refuses the deletion). Errors of the top
/// folder's listing are returned as they are (404: the folder is gone).
pub fn list_by_levels(
    top: &str,
    top_id: &str,
    max_folders: usize,
    mut list: impl FnMut(&str) -> DResult<Vec<Entry>>,
) -> DResult<Option<Vec<Entry>>> {
    let mut out = Vec::new();
    let mut todo: Vec<(String, String, Option<String>)> = vec![(top.to_string(), top_id.to_string(), None)];
    let mut listed = 0;
    while let Some((dir, id, etag)) = todo.pop() {
        listed += 1;
        if listed > max_folders {
            return Ok(None);
        }
        let entries = match list(&dir) {
            Ok(e) => e,
            Err(DavError::NotFound) if etag.is_some() => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(me) = entries.iter().find(|e| e.path == dir) else { return Ok(None) };
        if me.id != id || !me.is_dir || etag.as_ref().is_some_and(|t| *t != me.etag) {
            return Ok(None);
        }
        if etag.is_none() {
            out.push(me.clone());
        }
        for e in entries {
            if e.path == dir {
                continue;
            }
            if crate::store::parent_of(&e.path) != dir || e.id == top_id {
                return Ok(None);
            }
            if e.is_dir {
                todo.push((e.path.clone(), e.id.clone(), Some(e.etag.clone())));
            }
            out.push(e);
        }
    }
    Ok(Some(out))
}

/// The first item below the folder `top` in `tree` (from `list_by_levels`) that this PC doesn't have as it
/// is, with the reason; None when every one is known (`known(path)`: what the store has there) with the
/// same id, files also at the same ETag. Everything else (an item another device added or changed, one this
/// PC never listed, one hidden by the block list or a name Windows can't show) would go with the folder.
pub fn unknown_below(tree: &[Entry], top: &str, known: impl Fn(&str) -> Option<Entry>) -> Option<String> {
    let prefix = format!("{top}/");
    for e in tree.iter().filter(|e| e.path.starts_with(&prefix)) {
        let why = match known(&e.path) {
            None => "not on this PC",
            Some(k) if k.id != e.id || k.is_dir != e.is_dir => "another item on this PC",
            Some(k) if !e.is_dir && k.etag != e.etag => "changed on the server",
            Some(_) => continue,
        };
        return Some(format!("{} ({why})", e.path));
    }
    None
}

/// The server's entry is this PC's own file, whose upload landed earlier (a later step failed and the retry
/// carries a stale precondition): a file of the same size and modification time (`X-OC-Mtime` is sent with
/// every upload). A content hash isn't asked for: the server doesn't give one cheaply.
pub fn is_same_upload(server: &Entry, size: u64, mtime: i64) -> bool {
    !server.is_dir && server.size == size && server.mtime == mtime
}

/// What a folder delete may record before it checks again: the items of `tree` below `top` that have no
/// store row (`listed(path)`: None = no row, else whether that folder was listed here) and sit in a folder
/// this PC never opened. `top` itself must be a known folder that was never opened (Some(false)); an opened
/// folder with an unknown item has really gained it from another device, and nothing is returned.
pub fn unseen_below(tree: &[Entry], top: &str, listed: impl Fn(&str) -> Option<bool>) -> Vec<Entry> {
    if listed(top) != Some(false) {
        return vec![];
    }
    let prefix = format!("{top}/");
    let mut out: Vec<Entry> = vec![];
    for e in tree.iter().filter(|e| e.path.starts_with(&prefix)) {
        if listed(&e.path).is_some() {
            continue;
        }
        let parent = crate::store::parent_of(&e.path);
        if parent == top || listed(parent) == Some(false) || out.iter().any(|o| o.path == parent) {
            out.push(e.clone());
        }
    }
    out
}

fn basic(user: &str, password: &str) -> String {
    use base64_lite::encode;
    format!("Basic {}", encode(format!("{user}:{password}").as_bytes()))
}

/// GET /status.php without auth: the server answers and is not in maintenance.
pub fn server_up() -> bool {
    let a = agent(6);
    let Ok(resp) = a.get(format!("https://{HOST}/status.php")).call() else { return false };
    if resp.status().as_u16() != 200 {
        return false;
    }
    let Ok(text) = resp.into_body().read_to_string() else { return false };
    let Ok(j) = serde_json::from_str::<serde_json::Value>(&text) else { return false };
    j["installed"].as_bool().unwrap_or(true) && !j["maintenance"].as_bool().unwrap_or(false)
}

// MARK: - Sign-in (Nextcloud Login Flow v2: the user signs in in the browser, the app gets an app password)

pub struct LoginFlow {
    pub login_url: String,
    endpoint: String,
    token: String,
}

pub fn login_start() -> DResult<LoginFlow> {
    let a = agent(20);
    let resp = a
        .post(format!("https://{HOST}/index.php/login/v2"))
        .send_empty()
        .map_err(net)?;
    check(resp.status().as_u16(), &[200])?;
    let text = resp.into_body().read_to_string().map_err(net)?;
    let j: serde_json::Value = serde_json::from_str(&text).map_err(|e| DavError::Bad(e.to_string()))?;
    Ok(LoginFlow {
        login_url: j["login"].as_str().unwrap_or_default().to_string(),
        endpoint: j["poll"]["endpoint"].as_str().unwrap_or_default().to_string(),
        token: j["poll"]["token"].as_str().unwrap_or_default().to_string(),
    })
}

/// Some((login name, app password)) once the user approved in the browser.
pub fn login_poll(flow: &LoginFlow) -> DResult<Option<(String, String)>> {
    let a = agent(20);
    let resp = a
        .post(&flow.endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(format!("token={}", utf8_percent_encode(&flow.token, UNRESERVED)))
        .map_err(net)?;
    match resp.status().as_u16() {
        404 => Ok(None),
        200 => {
            let text = resp.into_body().read_to_string().map_err(net)?;
            let j: serde_json::Value = serde_json::from_str(&text).map_err(|e| DavError::Bad(e.to_string()))?;
            Ok(Some((
                j["loginName"].as_str().unwrap_or_default().to_string(),
                j["appPassword"].as_str().unwrap_or_default().to_string(),
            )))
        }
        s => check(s, &[]).map(|_| None),
    }
}

/// Checks a login + app password; returns the Nextcloud user ID used in WebDAV paths.
pub fn whoami(user: &str, password: &str) -> DResult<String> {
    let a = agent(20);
    let resp = a
        .get(format!("https://{HOST}/ocs/v2.php/cloud/user?format=json"))
        .header("Authorization", basic(user, password))
        .header("OCS-APIRequest", "true")
        .header("Accept", "application/json")
        .call()
        .map_err(net)?;
    check(resp.status().as_u16(), &[200])?;
    let text = resp.into_body().read_to_string().map_err(net)?;
    let j: serde_json::Value = serde_json::from_str(&text).map_err(|e| DavError::Bad(e.to_string()))?;
    j["ocs"]["data"]["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or(DavError::Bad("no user id".into()))
}

// MARK: - PROPFIND parsing

/// The entries of a PROPFIND answer that is held as text.
#[cfg(test)]
pub fn parse_propfind(xml: &str, prefix: &str) -> DResult<Vec<Entry>> {
    read_propfind(xml.as_bytes(), prefix)
}

/// The entries of a PROPFIND answer, read while it arrives. An answer that is cut or broken gives an error, never
/// a shorter list: a caller takes an item that is not in the list for deleted on the server.
pub fn read_propfind(body: impl std::io::Read, prefix: &str) -> DResult<Vec<Entry>> {
    let mut out = Vec::new();
    crate::propfind::read(body, |r| out.extend(entry(r, prefix))).map_err(|e| match e {
        crate::propfind::Error::Transport(s) => DavError::Unreachable(s),
        crate::propfind::Error::Syntax(s) => DavError::Bad(s),
    })?;
    Ok(out)
}

fn entry(r: crate::propfind::Response, prefix: &str) -> Option<Entry> {
    let (href, props, is_dir) = (r.href?, r.props, r.is_dir);
    let id = props.get("fileid").cloned()?;
    let mut path = percent_decode_str(&href).decode_utf8_lossy().to_string();
    if let Some(i) = path.find("/remote.php/") {
        path = path[i..].to_string();
    }
    let path = path
        .strip_prefix(prefix)
        .unwrap_or(&path)
        .trim_matches('/')
        .to_string();
    let mtime = props
        .get("getlastmodified")
        .and_then(|s| chrono::DateTime::parse_from_rfc2822(s).ok())
        .map(|d| d.timestamp())
        .unwrap_or(0);
    let size = if is_dir {
        props.get("size").and_then(|s| s.parse().ok()).unwrap_or(0)
    } else {
        props
            .get("getcontentlength")
            .or(props.get("size"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    Some(Entry {
        path,
        id,
        etag: normalize_etag(props.get("getetag").map(String::as_str).unwrap_or("")),
        is_dir,
        size,
        mtime,
    })
}

/// Minimal Base64 (standard alphabet, padded) so the app needs no extra crate for Basic auth.
mod base64_lite {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    pub fn encode(input: &[u8]) -> String {
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for c in input.chunks(3) {
            let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
            let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
            out.push(T[(n >> 18) as usize & 63] as char);
            out.push(T[(n >> 12) as usize & 63] as char);
            out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
            out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
        }
        out
    }
}

#[cfg(test)]
mod requests {
    //! The preconditions really sent, against a scripted local HTTP server.
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    /// Answers each request with the next (status, body) and hands back what it saw: (request line +
    /// headers, lower-cased; body length).
    fn server(script: Vec<(u16, String)>) -> (Dav, std::thread::JoinHandle<Vec<(String, usize)>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut seen = vec![];
            for (status, body) in script {
                let (s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut head, mut len) = (String::new(), 0usize);
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    if let Some(v) = line.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                std::io::copy(&mut r.by_ref().take(len as u64), &mut std::io::sink()).unwrap();
                seen.push((head, len));
                let mut w = s;
                write!(w, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
            seen
        });
        (Dav::with_server(&url, "u", "uid", "p"), h)
    }

    fn propfind(path: &str, etag: &str) -> (u16, String) {
        (
            207,
            format!(
                r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:response><d:href>/remote.php/dav/files/uid/{path}</d:href><d:propstat><d:prop><d:getetag>"{etag}"</d:getetag><d:getcontentlength>1</d:getcontentlength><d:resourcetype/><oc:fileid>5</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
            ),
        )
    }

    fn ok(status: u16) -> (u16, String) {
        (status, String::new())
    }

    fn small_file() -> (std::path::PathBuf, File) {
        let tag = format!("{:?}", std::thread::current().id()).replace(|c: char| !c.is_ascii_alphanumeric(), "");
        let p = std::env::temp_dir().join(format!("cs-win-small-{}-{tag}", std::process::id()));
        std::fs::write(&p, b"hello").unwrap();
        let f = File::open(&p).unwrap();
        (p, f)
    }

    /// Answers each request with the next of `answers`, sent as it is, and closes.
    fn raw_server(answers: Vec<Vec<u8>>) -> (Dav, std::thread::JoinHandle<()>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            for answer in answers {
                let (s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                std::io::copy(&mut r.by_ref().take(len as u64), &mut std::io::sink()).unwrap();
                let mut w = s;
                w.write_all(&answer).unwrap();
            }
        });
        (Dav::with_server(&url, "u", "uid", "p"), h)
    }

    /// A folder list is read while it arrives. One that the connection cuts must be an error of the connection
    /// (tried again later), never a list with fewer items: the items left out would count as deleted.
    #[test]
    fn a_folder_list_that_is_cut_on_the_way_is_no_list() {
        let item = |n: usize| {
            format!(
                "<d:response><d:href>/remote.php/dav/files/uid/f{n}.txt</d:href><d:propstat><d:prop>\
                 <d:getetag>\"e{n}\"</d:getetag><d:getcontentlength>{n}</d:getcontentlength><d:resourcetype/>\
                 <oc:fileid>{n}</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            )
        };
        let items: String = (0..3000).map(item).collect();
        let xml = format!(
            "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">{items}</d:multistatus>"
        );
        let cut = &xml[..xml.len() * 2 / 3];
        let head = "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nConnection: close\r\n";
        let whole = format!("{head}Content-Length: {}\r\n\r\n{xml}", xml.len()).into_bytes();
        // The server closes with no length given: only the text shows that it is not all there.
        let closed = format!("{head}\r\n{cut}").into_bytes();
        // The server promised more bytes than it sent.
        let short = format!("{head}Content-Length: {}\r\n\r\n{cut}", xml.len()).into_bytes();
        // Not XML at all, with the status of a list.
        let page = format!("{head}Content-Length: 22\r\n\r\n<html><p>Busy</html>\r\n").into_bytes();
        let (d, h) = raw_server(vec![whole, closed, short, page]);
        let all = d.propfind("", 1).unwrap();
        assert_eq!(all.len(), 3000);
        assert_eq!((all[2999].path.as_str(), all[2999].etag.as_str(), all[2999].size), ("f2999.txt", "e2999", 2999));
        assert_eq!(all[2999].id, "2999");
        assert!(matches!(d.propfind("", 1), Err(DavError::Unreachable(_))), "closed early");
        assert!(matches!(d.propfind("", 1), Err(DavError::Unreachable(_))), "fewer bytes than promised");
        assert!(matches!(d.propfind("", 1), Err(DavError::Bad(_))), "not XML");
        h.join().unwrap();
    }

    #[test]
    fn put_sends_if_match_for_edits_and_if_none_match_for_new_files() {
        let (d, h) = server(vec![ok(204), ok(201), ok(412), ok(412)]);
        let (p, mut f) = small_file();
        d.put("a.txt", &mut f, 5, 0, Pre::Match("e1")).unwrap();
        d.put("new.txt", &mut f, 5, 0, Pre::Create).unwrap();
        assert!(matches!(d.put("a.txt", &mut f, 5, 0, Pre::Match("e1")), Err(DavError::Precondition)));
        // No known version: only as a new file, never a plain overwrite.
        assert!(matches!(d.put("a.txt", &mut f, 5, 0, Pre::Match("")), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        assert!(seen[0].0.contains("if-match: \"e1\"") && !seen[0].0.contains("if-none-match"), "{}", seen[0].0);
        assert!(seen[1].0.contains("if-none-match: *") && !seen[1].0.contains("if-match:"), "{}", seen[1].0);
        assert!(seen[3].0.contains("if-none-match: *"), "{}", seen[3].0);
        assert_eq!(seen[0].1, 5);
    }

    #[test]
    fn put_into_a_folder_the_server_lost_is_a_409_the_caller_can_see() {
        let (d, h) = server(vec![ok(409)]);
        let (p, mut f) = small_file();
        let r = d.put("gone/a.txt", &mut f, 5, 0, Pre::Create);
        let _ = std::fs::remove_file(p);
        h.join().unwrap();
        assert!(matches!(r, Err(DavError::Http(409))), "{r:?}");
    }

    #[test]
    fn propfind_names_with_unicode_spaces_and_a_user_id_with_symbols() {
        let body = r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
<d:response><d:href>/remote.php/dav/files/a%40b%20c/</d:href><d:propstat><d:prop><d:getetag>"r1"</d:getetag><d:resourcetype><d:collection/></d:resourcetype><oc:fileid>1</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
<d:response><d:href>/remote.php/dav/files/a%40b%20c/%C3%9Cbung%20%231%2B2%25.txt</d:href><d:propstat><d:prop><d:getetag>W/"e2"</d:getetag><d:getcontentlength>7</d:getcontentlength><d:getlastmodified>Tue, 15 Dec 2026 10:00:00 GMT</d:getlastmodified><d:resourcetype/><oc:fileid>2</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
</d:multistatus>"#;
        let (d, h) = server(vec![(207, body.to_string())]);
        let d = Dav { user_id: "a@b c".into(), ..d };
        let e = d.propfind("", 1).unwrap();
        h.join().unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].path, "");
        assert!(e[0].is_dir);
        assert_eq!(e[1].path, "Übung #1+2%.txt");
        assert_eq!((e[1].etag.as_str(), e[1].size, e[1].mtime), ("e2", 7, 1_797_328_800));
    }

    #[test]
    fn delete_sends_if_match_only_when_given() {
        let (d, h) = server(vec![ok(204), ok(412)]);
        d.delete("folder", None).unwrap();
        assert!(matches!(d.delete("f.txt", Some("e1")), Err(DavError::Precondition)));
        assert!(matches!(d.delete("", None), Err(DavError::Forbidden)));
        let seen = h.join().unwrap();
        assert!(seen[0].0.starts_with("delete /remote.php/dav/files/uid/folder ") && !seen[0].0.contains("if-match"));
        assert!(seen[1].0.contains("if-match: \"e1\""));
    }

    fn big_file(name: &str) -> (std::path::PathBuf, File) {
        let p = std::env::temp_dir().join(format!("cs-win-big-{name}-{}", std::process::id()));
        let f = File::create(&p).unwrap();
        f.set_len(CHUNK_THRESHOLD).unwrap(); // sparse: 4 chunks of 16 MB
        drop(f);
        let f = File::open(&p).unwrap();
        (p, f)
    }

    #[test]
    fn chunked_edit_guards_the_final_move() {
        let mut script = vec![propfind("big.bin", "e1"), ok(201)];
        script.extend((0..4).map(|_| ok(201)));
        script.extend([propfind("big.bin", "e1"), ok(204)]);
        let (d, h) = server(script);
        let (p, mut f) = big_file("edit");
        d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Pre::Match("e1")).unwrap();
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        let mv = &seen[7].0;
        assert!(mv.starts_with("move ") && mv.contains("/.file "), "{mv}");
        assert!(mv.contains("if: <http://127.0.0.1:") && mv.contains("/remote.php/dav/files/uid/big.bin> ([\"e1\"])"), "{mv}");
        assert!(mv.contains("overwrite: t"), "{mv}");
        assert!(!mv.contains("if-match"), "If-Match on the MOVE would be checked against the .file: {mv}");
    }

    #[test]
    fn chunked_new_file_never_overwrites() {
        let mut script = vec![ok(404), ok(201)];
        script.extend((0..4).map(|_| ok(201)));
        script.extend([ok(404), ok(412), ok(204)]);
        let (d, h) = server(script);
        let (p, mut f) = big_file("new");
        // Someone else created it just before the MOVE: Overwrite: F makes the server refuse.
        assert!(matches!(d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Pre::Create), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        assert!(seen[7].0.starts_with("move ") && seen[7].0.contains("overwrite: f"), "{}", seen[7].0);
        assert!(seen[8].0.starts_with("delete ") && seen[8].0.contains("/uploads/uid/cloudsync-"), "upload folder cleaned up");
    }

    #[test]
    fn chunked_move_404_restarts_once_when_the_target_is_there() {
        let chunked = |mv: u16, extra: &[u16]| {
            let mut s = vec![propfind("big.bin", "e1"), ok(201)];
            s.extend((0..4).map(|_| ok(201)));
            s.extend([propfind("big.bin", "e1"), ok(mv)]);
            s.extend(extra.iter().map(|c| ok(*c)));
            s
        };
        let mut script = chunked(404, &[204]);
        script.push(propfind("big.bin", "e1")); // the target is still there: the upload folder expired
        script.extend(chunked(204, &[]));
        let (d, h) = server(script);
        let (p, mut f) = big_file("restart");
        d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Pre::Match("e1")).unwrap();
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        assert_eq!(seen.iter().filter(|s| s.0.starts_with("move ")).count(), 2);
    }

    #[test]
    fn chunked_move_404_for_an_edit_whose_target_is_gone_is_a_conflict() {
        let mut script = vec![propfind("big.bin", "e1"), ok(201)];
        script.extend((0..4).map(|_| ok(201)));
        script.extend([propfind("big.bin", "e1"), ok(404), ok(204), ok(404)]);
        let (d, h) = server(script);
        let (p, mut f) = big_file("gone");
        assert!(matches!(d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Pre::Match("e1")), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        assert_eq!(seen.iter().filter(|s| s.0.starts_with("move ")).count(), 1);
    }

    #[test]
    fn an_upload_that_landed_is_recognised_by_size_and_time() {
        let mut e = Entry { path: "a".into(), id: "1".into(), etag: "x".into(), is_dir: false, size: 5, mtime: 100 };
        assert!(is_same_upload(&e, 5, 100));
        assert!(!is_same_upload(&e, 6, 100) && !is_same_upload(&e, 5, 101));
        e.is_dir = true;
        assert!(!is_same_upload(&e, 5, 100));
    }

    #[test]
    fn a_never_opened_folder_gets_its_children_recorded() {
        let ent = |path: &str, dir: bool, etag: &str| Entry { path: path.into(), id: format!("id-{path}"), etag: etag.into(), is_dir: dir, size: 0, mtime: 0 };
        let tree = vec![ent("d", true, "e"), ent("d/f.txt", false, "1"), ent("d/s", true, "2"), ent("d/s/g.txt", false, "3")];
        // d is known and never opened; nothing below it has a row.
        let l = |p: &str| if p == "d" { Some(false) } else { None };
        let got = unseen_below(&tree, "d", l);
        assert_eq!(got.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["d/f.txt", "d/s", "d/s/g.txt"]);
        // An opened folder: an unknown item is another device's, nothing is adopted.
        assert!(unseen_below(&tree, "d", |p| if p == "d" { Some(true) } else { None }).is_empty());
        // An opened sub-folder keeps its unknown items out.
        let l = |p: &str| match p {
            "d" => Some(false),
            "d/s" => Some(true),
            _ => None,
        };
        let got = unseen_below(&tree, "d", l);
        assert_eq!(got.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["d/f.txt"]);
    }

    #[test]
    fn chunked_edit_stops_when_the_server_changed_during_the_upload() {
        let mut script = vec![propfind("big.bin", "e1"), ok(201)];
        script.extend((0..4).map(|_| ok(201)));
        script.extend([propfind("big.bin", "e2"), ok(204)]);
        let (d, h) = server(script);
        let (p, mut f) = big_file("changed");
        assert!(matches!(d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Pre::Match("e1")), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        assert!(!seen.iter().any(|s| s.0.starts_with("move ")), "no MOVE after the server changed");
        assert!(seen[7].0.starts_with("delete "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ent(path: &str, dir: bool, etag: &str) -> Entry {
        Entry { path: path.into(), id: format!("id-{path}"), etag: etag.into(), is_dir: dir, size: 0, mtime: 0 }
    }

    const TREE: &[(&str, bool, &str)] =
        &[("d", true, "d1"), ("d/a.txt", false, "a1"), ("d/s", true, "s1"), ("d/s/t", true, "t1"), ("d/s/t/b.txt", false, "b1")];

    /// A fake server: folder -> its Depth-1 listing (itself first).
    fn fake(tree: &'static [(&'static str, bool, &'static str)]) -> impl FnMut(&str) -> DResult<Vec<Entry>> {
        move |dir: &str| {
            let me = tree.iter().find(|t| t.0 == dir).ok_or(DavError::NotFound)?;
            let mut out = vec![ent(me.0, me.1, me.2)];
            out.extend(tree.iter().filter(|t| t.0 != dir && crate::store::parent_of(t.0) == dir).map(|t| ent(t.0, t.1, t.2)));
            Ok(out)
        }
    }

    #[test]
    fn lists_a_folder_level_by_level() {
        let mut calls = vec![];
        let mut f = fake(TREE);
        let got = list_by_levels("d", "id-d", 100, |d| {
            calls.push(d.to_string());
            f(d)
        })
        .unwrap()
        .unwrap();
        assert_eq!(got[0].path, "d");
        assert_eq!(got.len(), 5);
        calls.sort();
        assert_eq!(calls, vec!["d", "d/s", "d/s/t"]);
    }

    #[test]
    fn refuses_trees_that_change_while_listed() {
        assert!(matches!(list_by_levels("x", "id-x", 100, fake(TREE)), Err(DavError::NotFound)));
        // Another folder now has the name.
        assert!(list_by_levels("d", "id-other", 100, fake(TREE)).unwrap().is_none());
        // A sub-folder vanished, or changed after its parent was listed.
        let mut f = fake(TREE);
        assert!(list_by_levels("d", "id-d", 100, |d| if d == "d/s" { Err(DavError::NotFound) } else { f(d) }).unwrap().is_none());
        let mut f = fake(TREE);
        let r = list_by_levels("d", "id-d", 100, |d| {
            let mut v = f(d)?;
            if d == "d/s/t" {
                v[0].etag = "t2".into();
            }
            Ok(v)
        });
        assert!(r.unwrap().is_none());
        // Too big.
        assert!(list_by_levels("d", "id-d", 2, fake(TREE)).unwrap().is_none());
        // Other errors are passed on (the worker retries).
        let mut f = fake(TREE);
        let r = list_by_levels("d", "id-d", 100, |d| if d == "d/s" { Err(DavError::Unreachable("x".into())) } else { f(d) });
        assert!(matches!(r, Err(DavError::Unreachable(_))));
    }

    #[test]
    fn folder_delete_needs_every_item_known_as_it_is() {
        let tree = list_by_levels("d", "id-d", 100, fake(TREE)).unwrap().unwrap();
        let all: Vec<Entry> = tree.clone();
        let known = |list: Vec<Entry>| move |p: &str| list.iter().find(|e| e.path == p).cloned();
        // Folder ETags change with anything inside: they don't count; the folder itself isn't checked here.
        let mut folders_changed = all.clone();
        folders_changed.iter_mut().filter(|e| e.is_dir).for_each(|e| e.etag = "old".into());
        assert_eq!(unknown_below(&tree, "d", known(folders_changed)), None);
        // Never listed on this PC (e.g. a sub-folder never opened, a blocked item).
        let without: Vec<Entry> = all.iter().filter(|e| e.path != "d/s/t/b.txt").cloned().collect();
        assert_eq!(unknown_below(&tree, "d", known(without)).as_deref(), Some("d/s/t/b.txt (not on this PC)"));
        // Changed on the server since this PC saw it.
        let mut stale = all.clone();
        stale[1].etag = "a0".into();
        assert_eq!(unknown_below(&tree, "d", known(stale)).as_deref(), Some("d/a.txt (changed on the server)"));
        // Another item (other id) at that path.
        let mut other = all.clone();
        other[1].id = "id-x".into();
        assert_eq!(unknown_below(&tree, "d", known(other)).as_deref(), Some("d/a.txt (another item on this PC)"));
    }

    #[test]
    fn uploads_replace_only_the_version_they_are_based_on() {
        let k = Entry { path: "a.txt".into(), id: "7".into(), etag: "e1".into(), is_dir: false, size: 1, mtime: 0 };
        // A placeholder of the known server file: an edit of that version.
        assert_eq!(based_on(Some(b"7"), Some(&k)).as_deref(), Some("e1"));
        // A plain file saved over the known path: also that version.
        assert_eq!(based_on(None, Some(&k)).as_deref(), Some("e1"));
        // A placeholder of another server file, nothing known, or no ETag known: only as a new file.
        assert_eq!(based_on(Some(b"8"), Some(&k)), None);
        assert_eq!(based_on(None, None), None);
        let cleared = Entry { etag: String::new(), ..k };
        assert_eq!(based_on(Some(b"7"), Some(&cleared)), None);
    }

    #[test]
    fn b64() {
        assert_eq!(base64_lite::encode(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64_lite::encode(b"ab"), "YWI=");
    }

    #[test]
    fn parses_propfind() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
 <d:response><d:href>/remote.php/dav/files/Ibrahim/Apply%20Maxing/</d:href>
  <d:propstat><d:prop><d:getlastmodified>Thu, 05 Nov 2026 18:28:00 GMT</d:getlastmodified>
   <d:getetag>"abc"</d:getetag><d:resourcetype><d:collection/></d:resourcetype><oc:fileid>72475</oc:fileid><oc:size>123</oc:size></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  <d:propstat><d:prop><d:getcontentlength/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>
 <d:response><d:href>/remote.php/dav/files/Ibrahim/Apply%20Maxing/a%2Bb.txt</d:href>
  <d:propstat><d:prop><d:getlastmodified>Thu, 05 Nov 2026 18:28:00 GMT</d:getlastmodified>
   <d:getetag>"def"</d:getetag><d:getcontentlength>42</d:getcontentlength><d:resourcetype/><oc:fileid>9</oc:fileid></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
</d:multistatus>"#;
        let e = parse_propfind(xml, "/remote.php/dav/files/Ibrahim").unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].path, "Apply Maxing");
        assert!(e[0].is_dir);
        assert_eq!(e[0].etag, "abc");
        assert_eq!(e[1].path, "Apply Maxing/a+b.txt");
        assert_eq!(e[1].size, 42);
        assert!(!e[1].is_dir);
        assert_eq!(encode_path("a b/c+d"), "/a%20b/c%2Bd");
    }
}

#[cfg(test)]
mod live {
    use super::*;
    /// Read-only check against the real server. Run with CS_USER, CS_UID, CS_PASS set.
    #[test]
    #[ignore]
    fn live_read_only() {
        let (u, id, p) = (std::env::var("CS_USER").unwrap(), std::env::var("CS_UID").unwrap(), std::env::var("CS_PASS").unwrap());
        assert!(server_up());
        assert_eq!(whoami(&u, &p).unwrap(), id);
        let d = Dav::new(&u, &id, &p);
        let root = d.propfind("", 1).unwrap();
        println!("root entries: {}", root.len());
        for e in root.iter().take(12) { println!("  {:?} dir={} size={} id={}", e.path, e.is_dir, e.size, e.id); }
        let f = d.propfind("Projects/Keyboard", 1).unwrap().into_iter().find(|e| !e.is_dir && e.size > 5000).expect("a file");
        let mut got = Vec::new();
        let total = d.get_range(&f.path, 4096, 8192, f.size, |b, off| { assert_eq!(off as usize, 4096 + got.len()); got.extend_from_slice(b); Ok(()) }).unwrap();
        println!("range of {:?}: {} bytes, total {}", f.path, got.len(), total);
        assert_eq!(got.len(), 4096);
        assert_eq!(total, f.size);
        assert!(matches!(d.stat("definitely-not-here-xyz"), Err(DavError::NotFound)));
    }
}

#[cfg(test)]
mod live_noauth {
    use super::*;
    #[test]
    #[ignore]
    fn live_noauth() {
        assert!(server_up(), "status.php");
        let f = login_start().unwrap();
        println!("login url starts: {}", &f.login_url[..f.login_url.len().min(45)]);
        assert!(f.login_url.starts_with("https://"));
        assert!(login_poll(&f).unwrap().is_none(), "not approved yet");
        let d = Dav::new("nobody", "nobody", "wrong");
        println!("bad login -> {:?}", d.stat(""));
        assert!(matches!(d.stat(""), Err(DavError::Unauthorized)));
    }
}
