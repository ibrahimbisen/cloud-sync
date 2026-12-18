//! Blocking WebDAV client: the same requests as the Mac app's WebDAV.swift and the Windows app's dav.rs,
//! but for any server URL (Nextcloud: https://<host>/remote.php/dav/files/<user>).
//! Paths are relative to the WebDAV root, "/"-separated, without a leading slash ("" = root).

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    time::Duration,
};

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use ureq::{http, Agent, Body};

const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
/// Same as the Mac app: on Nextcloud, files of 64 MB and more go up in 16 MB chunks
/// (a proxy in front of the server may limit single requests).
const CHUNK_THRESHOLD: u64 = 64 * 1024 * 1024;
const CHUNK_SIZE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: String,
    pub etag: String,
    pub is_dir: bool,
    pub size: u64,
    /// Seconds since 1970.
    pub mtime: i64,
    /// Nextcloud/ownCloud file ID; such servers change a folder's ETag when anything inside it changes.
    pub fileid: Option<String>,
}

#[derive(Debug)]
pub enum DavError {
    Unauthorized,
    NotFound,
    Forbidden,
    /// MKCOL on something that exists, or a method not allowed.
    Exists,
    /// If-Match / If-None-Match failed: the server copy changed.
    Precondition,
    Unreachable(String),
    Http(u16),
    Bad(String),
}

impl std::fmt::Display for DavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DavError::Unauthorized => write!(f, "sign-in failed (401): check the user name and app password"),
            DavError::NotFound => write!(f, "not found on the server"),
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

impl DavError {
    /// Errors that will hit every request: stop the sync pass instead of trying each file.
    pub fn is_fatal(&self) -> bool {
        matches!(self, DavError::Unauthorized | DavError::Unreachable(_))
    }
}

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
        502..=504 => DavError::Unreachable(format!("HTTP {status}")),
        s => DavError::Http(s),
    })
}

fn net(e: ureq::Error) -> DavError {
    DavError::Unreachable(e.to_string())
}

fn bad(e: impl std::fmt::Display) -> DavError {
    DavError::Bad(e.to_string())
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

pub fn encode_segment(s: &str) -> String {
    utf8_percent_encode(s, UNRESERVED).to_string()
}

/// For requests without a login to another server than the Nextcloud one (github.rs).
pub fn plain_agent() -> Agent {
    agent(60)
}

fn agent(timeout_secs: u64) -> Agent {
    make_agent(timeout_secs, Some(Duration::from_secs(600)), None)
}

/// For file downloads. The body timeout of `agent` is a budget for the WHOLE body, so a file that needs more than
/// 10 minutes (a few GB on a normal line) could never be downloaded: every pass failed at the same place. Here
/// the body has no total limit; instead any single read that waits 5 minutes ends the download (a stalled
/// connection must not hang the service for ever).
fn download_agent() -> Agent {
    make_agent(600, None, Some(Duration::from_secs(300)))
}

fn make_agent(timeout_secs: u64, body: Option<Duration>, per_read: Option<Duration>) -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .allow_non_standard_methods(true)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(timeout_secs)))
        .timeout_recv_body(body)
        .timeout_per_read(per_read)
        .user_agent(format!("CloudSync/{} (Linux)", env!("CARGO_PKG_VERSION")))
        // The system's certificates (/etc/ssl/certs), so a private CA the system trusts works too.
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build())
        .build()
        .into()
}

#[derive(Clone)]
pub struct Dav {
    agent: Agent,
    /// Uploads and joining chunks of a multi-GB file take minutes.
    slow: Agent,
    /// Downloads: no total limit on the body (see `download_agent`).
    dl: Agent,
    auth: String,
    /// WebDAV root URL without the trailing slash.
    base: String,
    /// Decoded URL path of `base`, used to turn hrefs into relative paths.
    base_path: String,
}

impl Dav {
    pub fn new(dav_url: &str, user: &str, password: &str) -> Dav {
        let base = dav_url.trim_end_matches('/').to_string();
        let base_path = url_path(&base);
        Dav { agent: agent(120), slow: agent(3600), dl: download_agent(), auth: basic(user, password), base, base_path }
    }

    pub fn url(&self, rel: &str) -> String {
        self.base.clone() + &encode_path(rel)
    }

    /// Nextcloud's chunked-upload folder (…/remote.php/dav/uploads/<user>), if this is a Nextcloud files URL.
    fn uploads_base(&self) -> Option<String> {
        let i = self.base.find("/remote.php/dav/files/")?;
        Some(format!("{}/remote.php/dav/uploads/{}", &self.base[..i], &self.base[i + "/remote.php/dav/files/".len()..]))
    }

    fn req(&self, method: &str, url: &str) -> http::request::Builder {
        http::Request::builder().method(method).uri(url).header("Authorization", &self.auth)
    }

    fn run(&self, r: http::Request<impl ureq::AsSendBody>) -> DResult<http::Response<Body>> {
        self.agent.run(r).map_err(net)
    }

    // MARK: Metadata

    pub fn propfind(&self, rel: &str, depth: u8) -> DResult<Vec<Entry>> {
        const BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><d:getlastmodified/><d:getetag/><d:getcontentlength/><d:resourcetype/><oc:fileid/></d:prop></d:propfind>"#;
        let mut url = self.url(rel);
        if rel.trim_matches('/').is_empty() {
            url.push('/');
        }
        let r = self
            .req("PROPFIND", &url)
            .header("Depth", depth.to_string())
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(BODY.as_bytes())
            .map_err(bad)?;
        let resp = self.run(r)?;
        check(resp.status().as_u16(), &[207])?;
        // Read while it arrives: the answer for a very large folder does not fit in memory as one text.
        read_propfind(resp.into_body().into_with_config().limit(512 * 1024 * 1024).reader(), &self.base_path)
    }

    pub fn stat(&self, rel: &str) -> DResult<Entry> {
        let want = rel.trim_matches('/');
        let all = self.propfind(rel, 0)?;
        all.iter()
            .find(|e| e.path == want)
            .or(all.first())
            .cloned()
            .ok_or(DavError::Bad("empty PROPFIND".into()))
    }

    // MARK: Content

    /// Downloads into `out`. Returns the ETag the server sent (empty if none).
    pub fn get(&self, rel: &str, out: &mut File) -> DResult<String> {
        let r = self.req("GET", &self.url(rel)).header("Accept-Encoding", "identity").body(()).map_err(bad)?;
        let resp = self.dl.run(r).map_err(net)?;
        check(resp.status().as_u16(), &[200])?;
        let etag = header_etag(&resp);
        let expect = resp
            .headers()
            .get("Content-Length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let mut reader = resp.into_body().into_reader();
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        loop {
            let n = reader.read(&mut buf).map_err(|e| DavError::Unreachable(e.to_string()))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(bad)?;
            total += n as u64;
        }
        if let Some(len) = expect {
            if len != total {
                return Err(DavError::Unreachable(format!("download ended at {total} of {len} bytes")));
            }
        }
        Ok(etag)
    }

    /// Uploads a local file. `if_match` = the server ETag this edit is based on; None = only if new
    /// (If-None-Match: *). Returns the new ETag if the server sent one.
    pub fn put(&self, rel: &str, file: &mut File, size: u64, mtime: i64, if_match: Option<&str>) -> DResult<String> {
        if size >= CHUNK_THRESHOLD {
            if let Some(uploads) = self.uploads_base() {
                return self.put_chunked(&uploads, rel, file, size, mtime, if_match);
            }
        }
        let mut b = self
            .req("PUT", &self.url(rel))
            .header("Content-Type", "application/octet-stream")
            .header("OC-Total-Length", size.to_string())
            .header("X-OC-Mtime", mtime.to_string());
        b = match if_match {
            Some(e) => b.header("If-Match", format!("\"{e}\"")),
            None => b.header("If-None-Match", "*"),
        };
        file.seek(SeekFrom::Start(0)).map_err(bad)?;
        // A &File body is sent with its Content-Length (no chunked transfer encoding).
        let r = b.body(&*file).map_err(bad)?;
        let resp = self.slow.run(r).map_err(net)?;
        check(resp.status().as_u16(), &[200, 201, 204])?;
        Ok(header_etag(&resp))
    }

    /// The server still has what an upload may replace: the version `if_match`, or nothing (None).
    fn still_matches(&self, rel: &str, if_match: Option<&str>) -> DResult<()> {
        match (self.stat(rel), if_match) {
            (Ok(cur), Some(e)) if cur.etag == e => Ok(()),
            (Err(DavError::NotFound), None) => Ok(()),
            (Ok(_), _) | (Err(DavError::NotFound), Some(_)) => Err(DavError::Precondition),
            (Err(err), _) => Err(err),
        }
    }

    /// Nextcloud chunked upload v2: MKCOL an upload folder, PUT the chunks, MOVE .file to the target.
    /// If-Match on that MOVE is checked against the request's own resource (the upload's `.file`, whose
    /// ETag is never the target's), so it failed with 412 every time. The target's precondition is sent
    /// the way the Nextcloud desktop client does: `If: <target> (["etag"])` for an edit (Sabre checks it
    /// against the target), `Overwrite: F` for a new file. The server is also asked before the upload and
    /// again right before the MOVE, so a change made while the chunks went up is never overwritten.
    ///
    /// A 404 anywhere in it can mean the upload folder (or its `.file`) expired on the server, not that the
    /// target is gone. So on a 404 the target is asked for: if it is there (edit) or free (new file) the
    /// whole upload is restarted once; an edit whose target is gone is a `Precondition` as before.
    fn put_chunked(&self, uploads: &str, rel: &str, file: &mut File, size: u64, mtime: i64, if_match: Option<&str>) -> DResult<String> {
        match self.put_chunked_once(uploads, rel, file, size, mtime, if_match) {
            Err(DavError::NotFound) => match (self.stat(rel), if_match) {
                (Ok(_), None) => Err(DavError::Precondition), // someone created it meanwhile
                (Err(DavError::NotFound), Some(_)) => Err(DavError::Precondition), // edit of something that is gone
                (Ok(_), Some(_)) | (Err(DavError::NotFound), None) => {
                    eprintln!("chunked upload of {rel}: the server lost the upload folder (404); starting it again");
                    match self.put_chunked_once(uploads, rel, file, size, mtime, if_match) {
                        Err(DavError::NotFound) if if_match.is_some() => Err(DavError::Precondition),
                        r => r,
                    }
                }
                (Err(e), _) => Err(e),
            },
            r => r,
        }
    }

    fn put_chunked_once(&self, uploads: &str, rel: &str, file: &mut File, size: u64, mtime: i64, if_match: Option<&str>) -> DResult<String> {
        self.still_matches(rel, if_match)?;
        let dest = self.url(rel);
        let dir = format!("{uploads}/cloudsync-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0));
        let r = self.req("MKCOL", &dir).header("Destination", &dest).body(()).map_err(bad)?;
        check(self.run(r)?.status().as_u16(), &[201])?;
        let result = (|| {
            file.seek(SeekFrom::Start(0)).map_err(bad)?;
            let mut offset = 0u64;
            let mut index = 1;
            while offset < size {
                let want = CHUNK_SIZE.min(size - offset) as usize;
                let mut chunk = vec![0u8; want];
                file.read_exact(&mut chunk).map_err(bad)?;
                let r = self
                    .req("PUT", &format!("{dir}/{index:05}"))
                    .header("Destination", &dest)
                    .header("OC-Total-Length", size.to_string())
                    .header("Content-Type", "application/octet-stream")
                    .body(chunk)
                    .map_err(bad)?;
                check(self.slow.run(r).map_err(net)?.status().as_u16(), &[201, 204])?;
                offset += want as u64;
                index += 1;
            }
            self.still_matches(rel, if_match)?;
            let mut b = self
                .req("MOVE", &format!("{dir}/.file"))
                .header("Destination", &dest)
                .header("OC-Total-Length", size.to_string())
                .header("X-OC-Mtime", mtime.to_string());
            b = match if_match {
                Some(e) => b.header("If", format!("<{dest}> ([\"{e}\"])")).header("Overwrite", "T"),
                None => b.header("Overwrite", "F"),
            };
            let resp = self.slow.run(b.body(()).map_err(bad)?).map_err(net)?;
            check(resp.status().as_u16(), &[201, 204])?;
            Ok(header_etag(&resp))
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
        let r = self.req("MKCOL", &self.url(rel)).body(()).map_err(bad)?;
        check(self.run(r)?.status().as_u16(), &[201])
    }

    /// Everything the server has below the folder `rel` (its own entry included), folder by folder with
    /// Depth 1. See `list_by_levels`.
    pub fn list_tree(&self, rel: &str) -> DResult<Option<Vec<Entry>>> {
        list_by_levels(rel, MAX_TREE_FOLDERS, |d| self.propfind(d, 1))
    }

    /// DELETE (on Nextcloud this moves the item to the trash bin). `if_match` guards against a change
    /// made since the listing: files only. Nextcloud (Sabre) answers 412 to any If-Match on a folder,
    /// so folders are checked with `list_tree` before and deleted without it.
    pub fn delete(&self, rel: &str, if_match: Option<&str>) -> DResult<()> {
        if rel.trim_matches('/').is_empty() {
            return Err(DavError::Forbidden); // never the root
        }
        let mut b = self.req("DELETE", &self.url(rel));
        if let Some(e) = if_match.filter(|e| !e.is_empty()) {
            b = b.header("If-Match", format!("\"{e}\""));
        }
        check(self.run(b.body(()).map_err(bad)?)?.status().as_u16(), &[200, 204])
    }
}

/// A folder deletion lists at most this many folders before it gives up (and refuses).
pub const MAX_TREE_FOLDERS: usize = 2000;

/// Everything below the folder `top` (its own entry first), listed folder by folder with `list`
/// (Depth 1; Depth infinity is often turned off). Each sub-folder's own entry must have the ETag (and
/// file ID) its parent's listing gave it, so a folder that changed or vanished while it was walked gives
/// `None`, as does a tree of more than `max_folders` folders: the caller then refuses to delete.
/// Errors of the top folder's listing are returned as they are (404: the folder is gone).
pub fn list_by_levels(
    top: &str,
    max_folders: usize,
    mut list: impl FnMut(&str) -> DResult<Vec<Entry>>,
) -> DResult<Option<Vec<Entry>>> {
    let top = top.trim_matches('/');
    let mut out = Vec::new();
    let mut todo: Vec<(String, Option<Entry>)> = vec![(top.to_string(), None)];
    let mut listed = 0;
    while let Some((dir, seen)) = todo.pop() {
        listed += 1;
        if listed > max_folders {
            return Ok(None);
        }
        let entries = match list(&dir) {
            Ok(e) => e,
            Err(DavError::NotFound) if seen.is_some() => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(me) = entries.iter().find(|e| e.path == dir) else { return Ok(None) };
        match &seen {
            Some(s) => {
                if !me.is_dir || me.etag != s.etag || me.fileid != s.fileid {
                    return Ok(None);
                }
            }
            None => {
                if !me.is_dir {
                    return Ok(None);
                }
                out.push(me.clone());
            }
        }
        let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        for e in entries {
            let inside = e.path.len() > prefix.len() && e.path.starts_with(&prefix) && !e.path[prefix.len()..].contains('/');
            if !inside {
                continue;
            }
            if e.is_dir {
                todo.push((e.path.clone(), Some(e.clone())));
            }
            out.push(e);
        }
    }
    Ok(Some(out))
}

fn header_etag(resp: &http::Response<Body>) -> String {
    ["OC-ETag", "ETag"]
        .iter()
        .find_map(|h| resp.headers().get(*h).and_then(|v| v.to_str().ok()))
        .map(normalize_etag)
        .unwrap_or_default()
}

fn basic(user: &str, password: &str) -> String {
    format!("Basic {}", base64_lite::encode(format!("{user}:{password}").as_bytes()))
}

/// The path of a URL as it is written, still percent-encoded ("https://h/a%20b/?x" -> "/a%20b/").
fn raw_url_path(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("");
    path.split(['?', '#']).next().unwrap_or("")
}

/// The decoded path of a URL ("https://h/a%20b/" -> "/a b"), without the trailing slash.
fn url_path(url: &str) -> String {
    percent_decode_str(raw_url_path(url)).decode_utf8_lossy().trim_end_matches('/').to_string()
}

/// Nextcloud: the user ID used in WebDAV paths for this login (they differ when signing in with an email).
/// `Ok(None)` when the server has no such API (not Nextcloud); `Err(Unauthorized)` for a wrong password.
pub fn nextcloud_user_id(server: &str, user: &str, password: &str) -> DResult<Option<String>> {
    let resp = agent(20)
        .get(format!("{}/ocs/v2.php/cloud/user?format=json", server.trim_end_matches('/')))
        .header("Authorization", basic(user, password))
        .header("OCS-APIRequest", "true")
        .header("Accept", "application/json")
        .call()
        .map_err(net)?;
    match resp.status().as_u16() {
        401 => Err(DavError::Unauthorized),
        200 => {
            let text = resp.into_body().read_to_string().map_err(net)?;
            let j: serde_json::Value = serde_json::from_str(&text).map_err(bad)?;
            Ok(j["ocs"]["data"]["id"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
        }
        _ => Ok(None),
    }
}

// MARK: - PROPFIND parsing

/// The entries of a PROPFIND answer that is held as text.
pub fn parse_propfind(xml: &str, base_path: &str) -> DResult<Vec<Entry>> {
    read_propfind(xml.as_bytes(), base_path)
}

/// The entries of a PROPFIND answer, read while it arrives. An answer that is cut or broken gives an error, never
/// a shorter list: a caller takes an item that is not in the list for deleted on the server.
pub fn read_propfind(body: impl std::io::Read, base_path: &str) -> DResult<Vec<Entry>> {
    let base = base_path.trim_end_matches('/');
    let mut out = Vec::new();
    crate::propfind::read(body, |r| out.extend(entry(r, base))).map_err(|e| match e {
        crate::propfind::Error::Transport(s) => DavError::Unreachable(s),
        crate::propfind::Error::Syntax(s) => DavError::Bad(s),
    })?;
    Ok(out)
}

fn entry(r: crate::propfind::Response, base: &str) -> Option<Entry> {
    let (href, props, is_dir) = (r.href?, r.props, r.is_dir);
    let href = href.trim();
    // Decoded once. A full URL ("https://host/…", as some servers send) was decoded twice: a name with a "%" and
    // two hex digits in it ("100%25 done.txt" on the wire) became another name, so the real file looked deleted on
    // the server (its local copy went to the trash) and the name that was read could never be downloaded.
    let href_path = if href.contains("://") { raw_url_path(href) } else { href };
    let decoded = percent_decode_str(href_path).decode_utf8_lossy().to_string();
    let decoded = decoded.trim_end_matches('/');
    let rest = decoded.strip_prefix(base)?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    let path = rest.trim_matches('/').to_string();
    // A server must not be able to make us write outside the folder, or to a name that is not one item
    // here ("..", ".", an empty part, a NUL): such an entry is left out, with what is below it.
    if path.split('/').any(|seg| seg == ".." || seg == "." || seg.contains('\0')) || path.contains("//") {
        eprintln!("ignoring the server entry {path:?}: not a usable name");
        return None;
    }
    let mtime = props
        .get("getlastmodified")
        .and_then(|s| chrono::DateTime::parse_from_rfc2822(s).ok())
        .map(|d| d.timestamp())
        .unwrap_or(0);
    let size = if is_dir { 0 } else { props.get("getcontentlength").and_then(|s| s.parse().ok()).unwrap_or(0) };
    Some(Entry {
        path,
        etag: normalize_etag(props.get("getetag").map(String::as_str).unwrap_or("")),
        is_dir,
        size,
        mtime,
        fileid: props.get("fileid").cloned().filter(|s| !s.is_empty()),
    })
}

/// Minimal Base64 (standard alphabet, padded) for Basic auth.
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
mod tests {
    use super::*;

    #[test]
    fn b64() {
        assert_eq!(base64_lite::encode(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64_lite::encode(b"ab"), "YWI=");
    }

    #[test]
    fn paths() {
        assert_eq!(encode_path("a b/c+d"), "/a%20b/c%2Bd");
        assert_eq!(url_path("https://h.example/remote.php/dav/files/J%20Doe/"), "/remote.php/dav/files/J Doe");
        assert_eq!(url_path("http://127.0.0.1:8080"), "");
        let d = Dav::new("https://h.example/remote.php/dav/files/jd/", "jd", "pw");
        assert_eq!(d.url("a/b c"), "https://h.example/remote.php/dav/files/jd/a/b%20c");
        assert_eq!(d.uploads_base().unwrap(), "https://h.example/remote.php/dav/uploads/jd");
        assert!(Dav::new("http://127.0.0.1:8080/", "a", "b").uploads_base().is_none());
    }

    #[test]
    fn parses_nextcloud_propfind() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
 <d:response><d:href>/remote.php/dav/files/jd/Apply%20Maxing/</d:href>
  <d:propstat><d:prop><d:getlastmodified>Thu, 05 Nov 2026 18:28:00 GMT</d:getlastmodified>
   <d:getetag>"abc"</d:getetag><d:resourcetype><d:collection/></d:resourcetype><oc:fileid>72475</oc:fileid></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  <d:propstat><d:prop><d:getcontentlength/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>
 <d:response><d:href>/remote.php/dav/files/jd/Apply%20Maxing/a%2Bb.txt</d:href>
  <d:propstat><d:prop><d:getlastmodified>Thu, 05 Nov 2026 18:28:00 GMT</d:getlastmodified>
   <d:getetag>W/"def"</d:getetag><d:getcontentlength>42</d:getcontentlength><d:resourcetype/><oc:fileid>9</oc:fileid></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
</d:multistatus>"#;
        let e = parse_propfind(xml, "/remote.php/dav/files/jd").unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].path, "Apply Maxing");
        assert!(e[0].is_dir);
        assert_eq!(e[0].etag, "abc");
        assert_eq!(e[0].fileid.as_deref(), Some("72475"));
        assert_eq!(e[1].path, "Apply Maxing/a+b.txt");
        assert_eq!(e[1].etag, "def");
        assert_eq!(e[1].size, 42);
        assert_eq!(e[1].mtime, 1793903280);
        assert!(!e[1].is_dir);
    }

    #[test]
    fn a_name_with_a_percent_sign_is_decoded_once_also_in_a_full_url() {
        let item = |href: &str| {
            format!(
                "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:getetag>\"e\"</d:getetag>\
                 <d:getcontentlength>1</d:getcontentlength><d:resourcetype/></d:prop>\
                 <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            )
        };
        // The file is named "100%25 done.txt" (a "%", then "25"): on the wire its "%" is "%25".
        for href in ["/dav/u/100%2525%20done.txt", "https://h.example/dav/u/100%2525%20done.txt", "http://h.example:8080/dav/u/100%2525%20done.txt?x=1"] {
            let xml = format!("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\">{}</d:multistatus>", item(href));
            let e = parse_propfind(&xml, "/dav/u").unwrap();
            assert_eq!(e.len(), 1, "{href}");
            assert_eq!(e[0].path, "100%25 done.txt", "{href}");
        }
        // The folder itself, as a full URL with a space in the account's path.
        let xml = format!("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\">{}</d:multistatus>", item("https://h.example/dav/J%20Doe/"));
        assert_eq!(parse_propfind(&xml, "/dav/J Doe").unwrap()[0].path, "");
    }

    fn ent(path: &str, dir: bool, etag: &str) -> Entry {
        Entry { path: path.into(), etag: etag.into(), is_dir: dir, size: 0, mtime: 0, fileid: Some(format!("id-{path}")) }
    }

    /// A fake server tree: folder -> its Depth-1 listing (itself first).
    fn fake(tree: &'static [(&'static str, bool, &'static str)]) -> impl FnMut(&str) -> DResult<Vec<Entry>> {
        move |dir: &str| {
            let me = tree.iter().find(|t| t.0 == dir).ok_or(DavError::NotFound)?;
            let prefix = format!("{dir}/");
            let mut out = vec![ent(me.0, me.1, me.2)];
            for t in tree {
                if t.0.starts_with(&prefix) && !t.0[prefix.len()..].contains('/') {
                    out.push(ent(t.0, t.1, t.2));
                }
            }
            Ok(out)
        }
    }

    const TREE: &[(&str, bool, &str)] =
        &[("d", true, "d1"), ("d/a.txt", false, "a1"), ("d/s", true, "s1"), ("d/s/t", true, "t1"), ("d/s/t/b.txt", false, "b1")];

    #[test]
    fn lists_a_tree_level_by_level() {
        let mut calls = vec![];
        let mut list = fake(TREE);
        let got = list_by_levels("d", 100, |d| {
            calls.push(d.to_string());
            list(d)
        })
        .unwrap()
        .unwrap();
        let mut paths: Vec<_> = got.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths[0], "d");
        paths.sort();
        assert_eq!(paths, vec!["d", "d/a.txt", "d/s", "d/s/t", "d/s/t/b.txt"]);
        calls.sort();
        assert_eq!(calls, vec!["d", "d/s", "d/s/t"]);
    }

    #[test]
    fn a_tree_that_changes_while_listed_or_is_too_big_gives_none() {
        // The top folder is gone: 404 as it is.
        assert!(matches!(list_by_levels("x", 100, fake(TREE)), Err(DavError::NotFound)));
        // A sub-folder vanished after its parent was listed.
        let mut base = fake(TREE);
        assert!(list_by_levels("d", 100, |d| if d == "d/s/t" { Err(DavError::NotFound) } else { base(d) }).unwrap().is_none());
        // A sub-folder's ETag differs from what its parent's listing said.
        let mut base = fake(TREE);
        let r = list_by_levels("d", 100, |d| {
            let mut v = base(d)?;
            if d == "d/s" {
                v[0].etag = "s2".into();
            }
            Ok(v)
        });
        assert!(r.unwrap().is_none());
        // Too many folders.
        assert!(list_by_levels("d", 2, fake(TREE)).unwrap().is_none());
        // Other errors are passed on.
        let mut base = fake(TREE);
        assert!(matches!(
            list_by_levels("d", 100, |d| if d == "d/s" { Err(DavError::Unreachable("x".into())) } else { base(d) }),
            Err(DavError::Unreachable(_))
        ));
    }

    /// A one-shot HTTP server on 127.0.0.1 that answers each request with the next status of `statuses`
    /// and hands back the request heads it saw.
    pub(crate) fn mock_server(statuses: Vec<u16>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        mock_server_with(statuses.into_iter().map(|s| (s, String::new())).collect())
    }

    /// Same, with a body per answer.
    pub(crate) fn mock_server_with(script: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut seen = vec![];
            for (status, answer) in script {
                let (s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap();
                seen.push(head);
                let mut w = s;
                write!(w, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len()).unwrap();
            }
            seen
        });
        (url, h)
    }

    #[test]
    fn folder_delete_sends_no_if_match() {
        let (url, h) = mock_server(vec![204, 412]);
        let d = Dav::new(&url, "u", "p");
        d.delete("dir", None).unwrap();
        assert!(matches!(d.delete("f.txt", Some("e1")), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        assert!(seen[0].starts_with("DELETE /dir ") && !seen[0].to_ascii_lowercase().contains("if-match"), "{}", seen[0]);
        assert!(seen[1].to_ascii_lowercase().contains("if-match: \"e1\""), "{}", seen[1]);
    }

    fn stat_answer(path: &str, etag: &str) -> (u16, String) {
        (
            207,
            format!(
                r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:response><d:href>/remote.php/dav/files/u/{path}</d:href><d:propstat><d:prop><d:getetag>"{etag}"</d:getetag><d:getcontentlength>1</d:getcontentlength><d:resourcetype/><oc:fileid>5</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
            ),
        )
    }

    fn big_file(name: &str) -> (std::path::PathBuf, File) {
        let p = std::env::temp_dir().join(format!("cs-lin-big-{name}-{}", std::process::id()));
        let f = File::create(&p).unwrap();
        f.set_len(CHUNK_THRESHOLD).unwrap(); // sparse: 4 chunks of 16 MB
        drop(f);
        (p.clone(), File::open(&p).unwrap())
    }

    fn ok(status: u16) -> (u16, String) {
        (status, String::new())
    }

    /// stat, MKCOL, 4 chunks, stat again, MOVE (+ the upload folder's DELETE after a failure).
    fn chunked(first: (u16, String), again: (u16, String), mv: u16, extra: &[u16]) -> Vec<(u16, String)> {
        let mut s = vec![first, ok(201)];
        s.extend((0..4).map(|_| ok(201)));
        s.extend([again, ok(mv)]);
        s.extend(extra.iter().map(|c| ok(*c)));
        s
    }

    #[test]
    fn chunked_edit_puts_the_precondition_on_the_target() {
        let (url, h) = mock_server_with(chunked(stat_answer("big.bin", "e1"), stat_answer("big.bin", "e1"), 204, &[]));
        let d = Dav::new(&format!("{url}/remote.php/dav/files/u"), "u", "p");
        let (p, mut f) = big_file("edit");
        d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Some("e1")).unwrap();
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        let mv = seen[7].to_ascii_lowercase();
        assert!(mv.starts_with("move ") && mv.contains("/remote.php/dav/uploads/u/cloudsync-") && mv.contains("/.file "), "{mv}");
        assert!(mv.contains(&format!("if: <{url}/remote.php/dav/files/u/big.bin> ([\"e1\"])")), "{mv}");
        assert!(mv.contains("overwrite: t"), "{mv}");
        assert!(!mv.contains("if-match"), "If-Match on the MOVE is checked against the .file: {mv}");
    }

    #[test]
    fn chunked_new_file_never_overwrites() {
        let (url, h) = mock_server_with(chunked(ok(404), ok(404), 412, &[204]));
        let d = Dav::new(&format!("{url}/remote.php/dav/files/u"), "u", "p");
        let (p, mut f) = big_file("new");
        assert!(matches!(d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, None), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        let mv = seen[7].to_ascii_lowercase();
        assert!(mv.starts_with("move ") && mv.contains("overwrite: f") && !mv.contains("if-match") && !mv.contains("\r\nif:"), "{mv}");
        assert!(seen[8].starts_with("DELETE ") && seen[8].contains("/uploads/u/cloudsync-"), "upload folder cleaned up");
    }

    #[test]
    fn chunked_move_404_restarts_once_when_the_target_is_there() {
        let mut s = chunked(stat_answer("big.bin", "e1"), stat_answer("big.bin", "e1"), 404, &[204]);
        s.push(stat_answer("big.bin", "e1")); // the target is still there: the upload folder expired
        s.extend(chunked(stat_answer("big.bin", "e1"), stat_answer("big.bin", "e1"), 204, &[]));
        let (url, h) = mock_server_with(s);
        let d = Dav::new(&format!("{url}/remote.php/dav/files/u"), "u", "p");
        let (p, mut f) = big_file("restart");
        d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Some("e1")).unwrap();
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        assert_eq!(seen.iter().filter(|s| s.starts_with("MOVE ")).count(), 2, "{seen:?}");
    }

    #[test]
    fn chunked_move_404_for_an_edit_whose_target_is_gone_is_a_conflict() {
        let mut s = chunked(stat_answer("big.bin", "e1"), stat_answer("big.bin", "e1"), 404, &[204]);
        s.push(ok(404)); // target gone
        let (url, h) = mock_server_with(s);
        let d = Dav::new(&format!("{url}/remote.php/dav/files/u"), "u", "p");
        let (p, mut f) = big_file("gone");
        assert!(matches!(d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Some("e1")), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        assert_eq!(seen.iter().filter(|s| s.starts_with("MOVE ")).count(), 1);
    }

    #[test]
    fn chunked_edit_stops_when_the_server_changed_during_the_upload() {
        let (url, h) = mock_server_with(chunked(stat_answer("big.bin", "e1"), stat_answer("big.bin", "e2"), 204, &[]));
        let d = Dav::new(&format!("{url}/remote.php/dav/files/u"), "u", "p");
        let (p, mut f) = big_file("changed");
        assert!(matches!(d.put("big.bin", &mut f, CHUNK_THRESHOLD, 0, Some("e1")), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        let _ = std::fs::remove_file(p);
        // The scripted 9th answer (204) went to the cleanup DELETE, not to a MOVE.
        assert!(!seen.iter().any(|s| s.starts_with("MOVE ")), "no MOVE after the server changed");
        assert!(seen[7].starts_with("DELETE "), "{}", seen[7]);
    }

    #[test]
    fn entries_that_could_leave_the_folder_are_dropped() {
        let one = |href: &str| {
            format!(
                r#"<?xml version="1.0"?><multistatus xmlns="DAV:"><response><href>{href}</href><propstat><prop><getetag>"1"</getetag><getcontentlength>3</getcontentlength><resourcetype/></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>"#
            )
        };
        for bad in ["/dav/../../etc/passwd", "/dav/a/%2e%2e/b", "/dav/a/./b", "/dav/a//b", "/dav/a%00b", "/dav/..", "/dav/a/.."] {
            let got = parse_propfind(&one(bad), "/dav").unwrap();
            assert!(got.is_empty(), "{bad} gave {got:?}");
        }
        let got = parse_propfind(&one("/dav/a/..b/c.d"), "/dav").unwrap();
        assert_eq!(got[0].path, "a/..b/c.d");
    }

    #[test]
    fn downloads_have_no_total_body_limit() {
        let d = Dav::new("http://127.0.0.1:1", "u", "p");
        let c = d.dl.config();
        assert!(c.timeouts().recv_body.is_none(), "a download over 10 minutes must not be cut off");
        assert!(c.timeout_per_read().is_some(), "a stalled download must still end");
        assert!(d.agent.config().timeouts().recv_body.is_some());
    }

    /// Answers each request with the next of `answers`, sent as it is, and closes.
    fn raw_server(answers: Vec<Vec<u8>>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader};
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
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap();
                let mut w = s;
                w.write_all(&answer).unwrap();
            }
        });
        (url, h)
    }

    /// A folder list is read while it arrives. One that the connection cuts must be an error of the connection
    /// (tried again later), never a list with fewer items: the items left out would count as deleted.
    #[test]
    fn a_folder_list_that_is_cut_on_the_way_is_no_list() {
        let item = |n: usize| {
            format!(
                "<d:response><d:href>/f{n}.txt</d:href><d:propstat><d:prop><d:getetag>\"e{n}\"</d:getetag>\
                 <d:getcontentlength>{n}</d:getcontentlength><d:resourcetype/></d:prop>\
                 <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            )
        };
        let items: String = (0..3000).map(item).collect();
        let xml = format!("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\">{items}</d:multistatus>");
        let cut = &xml[..xml.len() * 2 / 3];
        let head = "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nConnection: close\r\n";
        let whole = format!("{head}Content-Length: {}\r\n\r\n{xml}", xml.len()).into_bytes();
        // The server closes with no length given: only the text shows that it is not all there.
        let closed = format!("{head}\r\n{cut}").into_bytes();
        // The server promised more bytes than it sent.
        let short = format!("{head}Content-Length: {}\r\n\r\n{cut}", xml.len()).into_bytes();
        // Not XML at all, with the status of a list.
        let page = format!("{head}Content-Length: 22\r\n\r\n<html><p>Busy</html>\r\n").into_bytes();
        let (url, h) = raw_server(vec![whole, closed, short, page]);
        let d = Dav::new(&url, "u", "p");
        let all = d.propfind("", 1).unwrap();
        assert_eq!(all.len(), 3000);
        assert_eq!((all[2999].path.as_str(), all[2999].etag.as_str(), all[2999].size), ("f2999.txt", "e2999", 2999));
        assert!(matches!(d.propfind("", 1), Err(DavError::Unreachable(_))), "closed early");
        assert!(matches!(d.propfind("", 1), Err(DavError::Unreachable(_))), "fewer bytes than promised");
        assert!(matches!(d.propfind("", 1), Err(DavError::Bad(_))), "not XML");
        h.join().unwrap();
    }

    #[test]
    fn parses_plain_webdav_with_full_urls() {
        let xml = r#"<?xml version="1.0"?><multistatus xmlns="DAV:">
 <response><href>http://127.0.0.1:8080/</href><propstat><prop><resourcetype><collection/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat></response>
 <response><href>http://127.0.0.1:8080/x%C3%A9.txt</href><propstat><prop><getetag>"1-2"</getetag><getcontentlength>3</getcontentlength><resourcetype/></prop><status>HTTP/1.1 200 OK</status></propstat></response>
</multistatus>"#;
        let e = parse_propfind(xml, "").unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].path, "");
        assert_eq!(e[1].path, "xé.txt");
        assert_eq!(e[1].fileid, None);
    }
}
