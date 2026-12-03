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
}

impl Dav {
    pub fn new(user: &str, user_id: &str, password: &str) -> Dav {
        Dav {
            agent: agent(120),
            slow: agent(3600),
            auth: basic(user, password),
            user_id: user_id.to_string(),
        }
    }

    fn files_base(&self) -> String {
        format!("https://{HOST}/remote.php/dav/files/{}", utf8_percent_encode(&self.user_id, UNRESERVED))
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
        let data = resp
            .into_body()
            .with_config()
            .limit(512 * 1024 * 1024)
            .read_to_vec()
            .map_err(net)?;
        let text = String::from_utf8_lossy(&data);
        parse_propfind(&text, &format!("/remote.php/dav/files/{}", self.user_id))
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

    /// Uploads a local file. `if_match` = the server ETag this edit is based on.
    pub fn put(&self, rel: &str, file: &mut File, size: u64, mtime: i64, if_match: Option<&str>) -> DResult<()> {
        if size >= CHUNK_THRESHOLD {
            return self.put_chunked(rel, file, size, mtime, if_match);
        }
        let mut b = self
            .req("PUT", &self.url(rel))
            .header("Content-Type", "application/octet-stream")
            .header("OC-Total-Length", size.to_string())
            .header("X-OC-Mtime", mtime.to_string());
        if let Some(e) = if_match.filter(|e| !e.is_empty()) {
            b = b.header("If-Match", format!("\"{e}\""));
        }
        file.seek(SeekFrom::Start(0)).map_err(|e| DavError::Bad(e.to_string()))?;
        let r = b.body(&*file).map_err(|e| DavError::Bad(e.to_string()))?;
        let resp = self.slow.run(r).map_err(net)?;
        check(resp.status().as_u16(), &[200, 201, 204])
    }

    /// Nextcloud chunked upload v2: MKCOL upload dir, PUT chunks, MOVE .file to the target.
    fn put_chunked(&self, rel: &str, file: &mut File, size: u64, mtime: i64, if_match: Option<&str>) -> DResult<()> {
        if let Some(e) = if_match.filter(|e| !e.is_empty()) {
            match self.stat(rel) {
                Ok(cur) if cur.etag == e => {}
                Ok(_) | Err(DavError::NotFound) => return Err(DavError::Precondition),
                Err(err) => return Err(err),
            }
        }
        let dest = self.url(rel);
        let dir = format!(
            "https://{HOST}/remote.php/dav/uploads/{}/cloudsync-{}",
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
            let r = self
                .req("MOVE", &format!("{dir}/.file"))
                .header("Destination", &dest)
                .header("OC-Total-Length", size.to_string())
                .header("Overwrite", "T")
                .header("X-OC-Mtime", mtime.to_string())
                .body(())
                .unwrap();
            check(self.slow.run(r).map_err(net)?.status().as_u16(), &[201, 204])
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

    pub fn delete(&self, rel: &str) -> DResult<()> {
        if rel.is_empty() {
            return Err(DavError::Forbidden); // never the account root
        }
        let r = self.req("DELETE", &self.url(rel)).body(()).unwrap();
        check(self.run(r)?.status().as_u16(), &[200, 204])
    }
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

pub fn parse_propfind(xml: &str, prefix: &str) -> DResult<Vec<Entry>> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| DavError::Bad(e.to_string()))?;
    let mut out = Vec::new();
    for resp in doc.descendants().filter(|n| n.tag_name().name() == "response") {
        let Some(href) = resp
            .children()
            .find(|n| n.tag_name().name() == "href")
            .and_then(|n| n.text())
        else {
            continue;
        };
        let mut props = std::collections::HashMap::new();
        let mut is_dir = false;
        for ps in resp.children().filter(|n| n.tag_name().name() == "propstat") {
            let status = ps
                .children()
                .find(|n| n.tag_name().name() == "status")
                .and_then(|n| n.text())
                .unwrap_or("");
            if !status.is_empty() && !status.contains(" 200") {
                continue;
            }
            for p in ps.descendants() {
                match p.tag_name().name() {
                    "collection" => is_dir = true,
                    name @ ("getetag" | "getlastmodified" | "getcontentlength" | "fileid" | "size") => {
                        if let Some(t) = p.text() {
                            props.insert(name, t.trim().to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        let Some(id) = props.get("fileid").cloned() else { continue };
        let mut path = percent_decode_str(href).decode_utf8_lossy().to_string();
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
        out.push(Entry {
            path,
            id,
            etag: normalize_etag(props.get("getetag").map(String::as_str).unwrap_or("")),
            is_dir,
            size,
            mtime,
        });
    }
    Ok(out)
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
mod tests {
    use super::*;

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
