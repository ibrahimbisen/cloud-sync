//! Nextcloud WebDAV client (blocking), the same requests as the Mac app's WebDAV.swift.
//! Paths are relative to the account root, "/"-separated, without a leading slash ("" = root).

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, RwLock,
    },
    time::{Duration, Instant},
};

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use ureq::{http, Agent, Body, SendBody};

use crate::{
    config,
    control::Control,
    progress::Transfer,
};

const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
/// Same as the Mac app: files of 64 MB and more go up in 16 MB chunks (a proxy in front of the
/// server limits single requests).
pub const CHUNK_THRESHOLD: u64 = 64 * 1024 * 1024;
const CHUNK_SIZE: u64 = 16 * 1024 * 1024;
/// Nextcloud takes parts with the numbers 1 to 10,000.
const MOST_CHUNKS: u64 = 10_000;
/// The server throws the parts of an unfinished upload away after a day.
pub const PARTS_LIVE: i64 = 20 * 60 * 60;
/// A download that gets no byte for this long has stalled. (Windows gives up on a program's read after 60 s without
/// progress too.)
const DOWNLOAD_STALL: Duration = Duration::from_secs(60);
/// An upload whose connection takes no byte for this long has stalled.
const UPLOAD_STALL: Duration = Duration::from_secs(120);
/// How long the answer to an upload (64 MB at most, or one part) may take after its last byte. Before, it was the hour
/// that joining the parts may take: with the connection gone in that moment, the upload held its place for an hour.
const UPLOAD_ANSWER: u64 = 600;

/// The size of the parts of a big file. Before, it was 16 MB for every file: one of more than 156 GB went up to its
/// 10,000th part, was refused there, and began anew, for ever.
fn chunk_size(size: u64) -> u64 {
    const MB: u64 = 1024 * 1024;
    CHUNK_SIZE.max(size.div_ceil(MOST_CHUNKS).next_multiple_of(MB))
}

/// Nextcloud refuses a time of the first day of 1970 or before (some archives give files such a time), and does so when
/// it has stored the file already: it answers 500. Before, each try left one more conflict copy there.
fn takes_time(mtime: i64) -> bool {
    mtime > 24 * 60 * 60
}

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
    /// The server is there, and the answer about this one item broke off, or is a page of something in between. It is tried
    /// again; nothing else waits for it.
    Broken(String),
    /// Broken off because the user paused Cloud Sync.
    Paused,
    /// The file that is to be sent can't be read on this PC.
    Local(String),
    /// The file was changed, replaced or removed here while it was sent: nothing of it was stored.
    Changed,
    /// A program has the file open to write at the moment when that must not be.
    InUse,
    /// The server lists this item, and does not say what it is (see `Listing::unclear`).
    Unclear(String),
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
            DavError::Broken(s) => write!(f, "no whole answer of the server: {s}"),
            DavError::Paused => write!(f, "paused"),
            DavError::Local(s) => write!(f, "the file can't be read on this PC: {s}"),
            DavError::Changed => write!(f, "file changed during upload"),
            DavError::InUse => write!(f, "a program has the file open to write"),
            DavError::Unclear(p) => write!(f, "the server lists {p:?} and gives no details of it"),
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
        // These say nothing about the one file: too many requests, or something between here and the server answers in
        // its place (408 and 520 to 530), also with a page to sign in to (3xx).
        408 | 429 | 502 | 503 | 504 | 520..=530 | 300..=399 => DavError::Unreachable(format!("HTTP {status}")),
        // 200, where the server itself never says that: the page of a sign-in or a proxy, shown with no redirect. (Before, an
        // upload and a delete that got one counted as done, and later one such page held back all uploads. When every answer is one,
        // the check of the server finds that out: `check_list`.)
        200 => DavError::Broken(format!("HTTP {status}")),
        s => DavError::Http(s),
    })
}

/// Of a list (PROPFIND). A page in its place says that nothing can be asked now.
fn check_list(status: u16) -> DResult<()> {
    check(status, &[207]).map_err(|e| match e {
        DavError::Broken(s) => DavError::Unreachable(s),
        e => e,
    })
}

fn net(e: ureq::Error) -> DavError {
    DavError::Unreachable(e.to_string())
}

/// "bytes 5-9/20" -> (5, 20). A total that is not known ("*") is 0.
fn content_range(v: &str) -> Option<(u64, u64)> {
    let (range, total) = v.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    let from = range.split_once('-')?.0.trim().parse().ok()?;
    Some((from, if total.trim() == "*" { 0 } else { total.trim().parse().ok()? }))
}

pub fn normalize_etag(s: &str) -> String {
    let t = s.trim();
    let t = t.strip_prefix("W/").unwrap_or(t).trim_matches('"');
    // A web server that packs an answer puts this behind the ETag of its header. The lists of the server never have it, so it
    // looked like another version. (The Nextcloud desktop app takes it off too.)
    ["-gzip", "-br"].iter().find_map(|e| t.strip_suffix(e)).unwrap_or(t).to_string()
}

pub fn encode_path(rel: &str) -> String {
    rel.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| format!("/{}", utf8_percent_encode(s, UNRESERVED)))
        .collect()
}

/// For requests without a login to another server than the Nextcloud one (github.rs).
pub fn plain_agent() -> Agent {
    agent_config(60, Some(Duration::from_secs(600)), None).build().into()
}

fn agent(timeout_secs: u64) -> Agent {
    make_agent(timeout_secs, Some(Duration::from_secs(600)), None)
}

/// For file downloads. The body timeout of `agent` is a budget for the WHOLE body, so a download that needs more
/// than 10 minutes (a few GB on a normal line) always failed. Here the body has no total limit; instead any single
/// read that waits for `stall` ends the request: a stalled connection must not hang for ever. (As on Linux.)
fn download_agent(stall: Duration) -> Agent {
    make_agent(120, None, Some(stall))
}

/// For the Nextcloud server. It never sends a request on to another address; what stands in front of it may, to a page to
/// sign in to. Before, that was followed: a PUT then became a GET of the page, and its 200 counted as "uploaded".
fn make_agent(timeout_secs: u64, body: Option<Duration>, per_read: Option<Duration>) -> Agent {
    agent_config(timeout_secs, body, per_read).max_redirects(0).build().into()
}

fn agent_config(timeout_secs: u64, body: Option<Duration>, per_read: Option<Duration>) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    Agent::config_builder()
        .http_status_as_error(false)
        .allow_non_standard_methods(true)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(timeout_secs)))
        .timeout_recv_body(body)
        .timeout_per_read(per_read)
        .timeout_per_write(Some(UPLOAD_STALL))
        .user_agent(format!("CloudSync/{} (Windows)", config::VERSION))
        // The operating system's TLS (SChannel on Windows): no bundled certificates to go stale.
        .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
}

/// Items that have a name on the server that Windows can't show, given by another device to an item that was here already. It
/// keeps its old name on this PC (`OtherName::path`), and everything that is asked or sent about it goes to the server's name.
/// The rest of the program only knows the name on this PC.
#[derive(Clone, Default)]
pub struct Names(Arc<RwLock<Vec<OtherName>>>);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OtherName {
    /// On this PC, as the store has it.
    path: String,
    id: String,
    /// The server's name, in the same folder.
    name: String,
}

const NAMES: &str = "names_there";

impl Names {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<OtherName>> {
        self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<OtherName>> {
        self.0.write().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    /// What the database has of them.
    pub fn take_over(&self, store: &crate::store::Store) {
        *self.write() = store.meta(NAMES).ok().flatten().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        self.settle(store);
    }

    /// The path of `rel` on the server.
    pub fn there(&self, rel: &str) -> String {
        let all = self.read();
        if all.is_empty() || rel.is_empty() {
            return rel.to_string();
        }
        let (mut out, mut at) = (String::new(), 0);
        for part in rel.split('/') {
            at += part.len() + usize::from(at > 0);
            let name = all.iter().find(|n| n.path == rel[..at]).map_or(part, |n| &n.name);
            out = crate::store::join(&out, name);
        }
        out
    }

    /// The names that the server has for them.
    pub fn theirs(&self) -> Vec<String> {
        self.read().iter().map(|n| crate::store::join(crate::store::parent_of(&n.path), &n.name)).collect()
    }

    /// The item `id`, here at `path`, is `name` on the server.
    pub fn set(&self, store: &crate::store::Store, path: &str, id: &str, name: &str) -> rusqlite::Result<()> {
        {
            let mut all = self.write();
            all.retain(|n| n.path != path);
            all.push(OtherName { path: path.into(), id: id.into(), name: name.into() });
        }
        self.save(store)
    }

    pub fn save(&self, store: &crate::store::Store) -> rusqlite::Result<()> {
        store.set_meta(NAMES, &serde_json::to_string(&*self.read()).unwrap_or_default())
    }

    /// The rows of `from` are those of `to` now. (The item itself has got a name that both sides have.)
    pub fn renamed(&self, from: &str, to: &str) {
        let mut all = self.write();
        all.retain(|n| n.path != from);
        for n in all.iter_mut() {
            if let Some(inside) = n.path.strip_prefix(from).filter(|r| r.starts_with('/')) {
                n.path = format!("{to}{inside}");
            }
        }
    }

    /// Only an item that is still in the store at its path has another name.
    pub fn settle(&self, store: &crate::store::Store) {
        if self.is_empty() {
            return;
        }
        // (A store that can't be read says nothing.)
        let gone = {
            let mut all = self.write();
            let before = all.len();
            all.retain(|n| store.get(&n.path).map_or(true, |r| r.is_some_and(|r| r.e.id == n.id)));
            all.len() != before
        };
        if let Some(Err(e)) = gone.then(|| self.save(store)) {
            crate::logf!("the other names of the server were not written down: {e}");
        }
    }

    /// The list of the folder `rel` with the names of this PC. When the server has another item by now with the name that one of
    /// them has here, that name counts, and the other one is not shown, like any name that Windows can't show.
    fn to_ours(&self, rel: &str, list: &mut Listing) {
        if self.is_empty() {
            return;
        }
        let there = self.there(rel);
        let name_of = |p: &str| p.rsplit('/').next().unwrap_or("").to_string();
        let taken: std::collections::HashSet<String> =
            list.entries.iter().map(|e| &e.path).chain(&list.unclear).filter(|p| **p != there && crate::store::parent_of(p) == there).map(|p| name_of(p).to_lowercase()).collect();
        let ours = |path: &str| crate::store::parent_of(path) == rel && !path.is_empty();
        if self.read().iter().any(|n| ours(&n.path) && taken.contains(&name_of(&n.path).to_lowercase())) {
            self.write().retain(|n| !(ours(&n.path) && taken.contains(&name_of(&n.path).to_lowercase())));
        }
        let all = self.read();
        let ours = |path: &mut String| {
            if *path == there {
                *path = rel.to_string();
            } else if crate::store::parent_of(path) == there {
                let name = name_of(path);
                let here = all.iter().find(|n| ours(&n.path) && n.name == name);
                *path = here.map_or_else(|| crate::store::join(rel, &name), |n| n.path.clone());
            }
        };
        list.entries.iter_mut().map(|e| &mut e.path).chain(list.unclear.iter_mut()).for_each(ours);
    }
}

#[derive(Clone)]
pub struct Dav {
    /// Items with another name on the server, one list for every copy of this client.
    pub names: Names,
    agent: Agent,
    /// Joining chunks of a multi-GB file takes minutes.
    slow: Agent,
    /// Uploads.
    up: Agent,
    /// Downloads: no total limit on the body (see `download_agent`).
    dl: Agent,
    /// How long a download may go without a byte.
    stall: Duration,
    /// The login, one for every copy of this client: a new sign-in to the same account replaces it (`set_login`).
    auth: Arc<RwLock<String>>,
    /// Set by `stop`: no new request, and what is under way ends.
    stopped: Arc<AtomicBool>,
    user_id: String,
    /// "https://<HOST>" (another server only in tests).
    server: String,
    /// Pause and speed limits, one for every copy of this client.
    pub control: Arc<Control>,
}

/// The parts of a big file that the server has already, from an upload that was broken off.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Parts {
    /// The name of the upload on the server.
    upload: String,
    /// The file they are for, and its state then. Windows gives every change of a file a new number (`usn`): with the
    /// same one, no byte of it was written since.
    rel: String,
    size: u64,
    mtime: i64,
    usn: i64,
    /// So many bytes from the beginning are there.
    done: u64,
    /// The sum of them (see `add_up`). None: written down by an older version, and of no use.
    #[serde(default)]
    sum: Option<u64>,
    /// When the upload began (Unix seconds).
    pub at: i64,
}

#[cfg(test)]
impl Parts {
    pub fn of(rel: &str, at: i64) -> Parts {
        Parts { upload: "u".into(), rel: rel.into(), size: 1, mtime: 1, usn: 1, done: 1, sum: Some(1), at }
    }
}

/// What goes with an upload.
#[derive(Default)]
pub struct Sending<'a> {
    /// Counts the bytes.
    pub transfer: Option<&'a Transfer>,
    /// The number of the last change of the file; 0: not known, then no upload is taken up again.
    pub usn: i64,
    /// Goes in: the parts of an earlier try. Comes out: what a later try can go on with.
    pub parts: Option<Parts>,
    /// Told after each part that has arrived, so that a later try can go on also when the app ends in between.
    pub save: Option<&'a dyn Fn(&Parts)>,
    /// Comes out: the ETag of what was stored, if the server said it.
    pub etag: Option<String>,
}

/// What is sent: a file that programs may write, replace, rename or delete meanwhile.
///
/// What is read of it at different moments can be of different versions. So nothing that was read in more than one go
/// becomes a file on the server before `still_the_same` has shown that all of it was there at one moment, with no program
/// that had it open to write.
pub trait Source {
    /// Fills `buf` with the bytes from `at` on. `DavError::Changed`: it is not the file any more that it was.
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> DResult<()>;
    /// All of it was read in one go and is kept: it can't change.
    fn is_kept(&self) -> bool {
        false
    }
    /// Ok: no program has it open to write right now.
    fn at_rest(&mut self) -> DResult<()> {
        Ok(())
    }
    /// What was sent is what was there when `at_rest` was asked: its sum, in blocks of `block` bytes.
    fn was_sent(&mut self, _block: u64, _sum: u64) {}
}

/// A file that nobody else writes.
impl Source for File {
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> DResult<()> {
        let local = |e: std::io::Error| DavError::Local(e.to_string());
        self.seek(SeekFrom::Start(at)).map_err(local)?;
        self.read_exact(buf).map_err(local)
    }
}

/// The sum of a file so far, `sum`, and its next block. (Only to notice changes made by accident.)
fn add_up(sum: u64, block: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write_u64(sum);
    h.write(block);
    h.finish()
}

/// The sum of the first `size` bytes, in blocks of `block`. `go_on` is asked before each block.
pub fn sum_of(source: &mut dyn Source, size: u64, block: u64, go_on: &dyn Fn() -> DResult<()>) -> DResult<u64> {
    let (mut at, mut sum, mut buf) = (0, 0, Vec::new());
    while at < size {
        go_on()?;
        buf.resize(block.min(size - at) as usize, 0);
        source.read_at(at, &mut buf)?;
        sum = add_up(sum, &buf);
        at += buf.len() as u64;
    }
    Ok(sum)
}

/// Every block was read once, one after the other, and `sum` is theirs. Now no program has the file open to write, and then
/// every block is read again. When all are the same, each of them was there at the moment in between: what was sent is one
/// version of the file, and not a mixture of two.
fn still_the_same(source: &mut dyn Source, size: u64, block: u64, sum: u64, go_on: &dyn Fn() -> DResult<()>) -> DResult<()> {
    if source.is_kept() {
        return Ok(());
    }
    source.at_rest()?;
    if sum_of(source, size, block, go_on)? != sum {
        return Err(DavError::Changed);
    }
    source.was_sent(block, sum);
    Ok(())
}

/// The content of a file that goes up in one request. The last block is handed on only when `still_the_same` has said so:
/// the server stores nothing of a request that ends too early.
struct Whole<'a> {
    source: &'a mut dyn Source,
    size: u64,
    at: u64,
    sum: u64,
    block: Vec<u8>,
    used: usize,
}

impl Whole<'_> {
    const BLOCK: u64 = 1024 * 1024;

    fn fill(&mut self) -> DResult<()> {
        self.used = 0;
        self.block.resize(Self::BLOCK.min(self.size - self.at) as usize, 0);
        self.source.read_at(self.at, &mut self.block)?;
        self.at += self.block.len() as u64;
        self.sum = add_up(self.sum, &self.block);
        if self.at == self.size {
            still_the_same(self.source, self.size, Self::BLOCK, self.sum, &|| Ok(()))?;
        }
        Ok(())
    }
}

impl Read for Whole<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.used == self.block.len() && self.at < self.size {
            if let Err(e) = self.fill() {
                self.block.clear();
                return Err(std::io::Error::other(e));
            }
        }
        let n = buf.len().min(self.block.len() - self.used);
        buf[..n].copy_from_slice(&self.block[self.used..self.used + n]);
        self.used += n;
        Ok(n)
    }
}

#[cfg(windows)]
pub use crate::engine::guard::{MayDelete, MayReplace};
/// (The engine, which gives the permits, is for Windows. Elsewhere this file is only tested.)
#[cfg(not(windows))]
mod permits {
    pub struct MayDelete(Option<String>);
    impl MayDelete {
        pub fn if_match(&self) -> Option<&str> {
            self.0.as_deref()
        }
    }
    pub struct MayReplace(String);
    impl MayReplace {
        pub fn etag(&self) -> &str {
            &self.0
        }
    }
}
#[cfg(not(windows))]
pub use permits::{MayDelete, MayReplace};

/// What an upload may replace on the server.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pre<'a> {
    /// Only the version with this ETag (an edit of it): If-Match.
    Match(&'a str),
    /// Nothing: the name must be free (a new file): If-None-Match: *.
    Create,
}

/// What an upload sends, at the speed that is allowed. It ends with an error as soon as the client is stopped, and some
/// seconds after a pause began.
struct Outgoing<'a, R> {
    from: R,
    stopped: &'a AtomicBool,
    control: &'a Control,
    transfer: Option<&'a Transfer>,
    sent: u64,
    /// Why `from` could not be read.
    failed: Option<DavError>,
}

impl<R> Outgoing<'_, R> {
    /// The library gives one kind of error for a line that broke and a file that can't be read. Before, one such file
    /// here made Cloud Sync say that it is offline, and held back every other upload.
    fn blame(&mut self, e: DavError) -> DavError {
        self.failed.take().unwrap_or(e)
    }
}

impl<R: Read> Read for Outgoing<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(std::io::Error::other(STOPPED));
        }
        if self.control.is_cut() {
            return Err(std::io::Error::other("paused"));
        }
        // (The library measures the time of each write to the network, and not the wait in here.)
        let most = self.control.up.piece(buf.len());
        let n = self.from.read(&mut buf[..most]).map_err(|e| {
            let text = e.to_string();
            let why = e.into_inner().and_then(|e| e.downcast::<DavError>().ok()).map_or(DavError::Local(text), |e| *e);
            self.failed = Some(why);
            std::io::Error::other("the file can't be read")
        })?;
        self.sent += n as u64;
        if let Some(t) = self.transfer {
            t.add(n as u64);
        }
        self.control.up.pay(n);
        Ok(n)
    }
}

const STOPPED: &str = "Cloud Sync is stopping";

impl Dav {
    pub fn new(user: &str, user_id: &str, password: &str) -> Dav {
        Dav::with_server(&config::server_url(), user, user_id, password)
    }

    pub(crate) fn with_server(server: &str, user: &str, user_id: &str, password: &str) -> Dav {
        Dav {
            names: Names::default(),
            agent: agent(120),
            slow: agent(3600),
            up: agent(UPLOAD_ANSWER),
            dl: download_agent(DOWNLOAD_STALL),
            stall: DOWNLOAD_STALL,
            auth: Arc::new(RwLock::new(basic(user, password))),
            stopped: Arc::default(),
            user_id: user_id.to_string(),
            server: server.trim_end_matches('/').to_string(),
            control: Arc::default(),
        }
    }

    /// The same client with another limit for a stalled download.
    #[cfg(test)]
    pub(crate) fn with_stall(self, stall: Duration) -> Dav {
        Dav { dl: download_agent(stall), stall, ..self }
    }

    /// The same client with another limit for the answer to an upload.
    #[cfg(test)]
    pub(crate) fn with_upload_answer(self, secs: u64) -> Dav {
        Dav { up: agent(secs), ..self }
    }

    /// A new login for the same account (its password was revoked or has expired).
    pub fn set_login(&self, user: &str, password: &str) {
        *self.auth.write().unwrap_or_else(|e| e.into_inner()) = basic(user, password);
    }

    /// Sign-out and quit: ends the uploads and downloads that are under way, and refuses every new request.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// The name of the account's owner, as the server shows it. None: it has none.
    pub fn display_name(&self) -> DResult<Option<String>> {
        let auth = self.auth.read().unwrap_or_else(|e| e.into_inner()).clone();
        let a = account(&self.server, &auth)?;
        let name = ["display-name", "displayname"].iter().find_map(|k| a[k].as_str()).map(str::trim);
        Ok(name.filter(|n| !n.is_empty()).map(str::to_string))
    }

    /// Has the server forget the app password of this client: at the sign-out, nobody uses it after that. (Nextcloud's own
    /// call for it: DELETE /ocs/v2.php/core/apppassword with that very password, see the developer manual, "Login Flow".)
    /// It also works for a client that is stopped, and waits some seconds at most. The error never has the password in it.
    ///
    /// Before, the password stayed valid on the server for ever.
    pub fn revoke_password(&self) -> DResult<()> {
        let auth = self.auth.read().unwrap_or_else(|e| e.into_inner()).clone();
        let resp = agent(10)
            .delete(format!("{}/ocs/v2.php/core/apppassword", self.server))
            .header("Authorization", auth)
            .header("OCS-APIRequest", "true")
            .call()
            .map_err(net)?;
        check(resp.status().as_u16(), &[200])
    }

    fn files_base(&self) -> String {
        format!("{}/remote.php/dav/files/{}", self.server, utf8_percent_encode(&self.user_id, UNRESERVED))
    }

    pub fn url(&self, rel: &str) -> String {
        self.files_base() + &encode_path(&self.names.there(rel))
    }

    fn req(&self, method: &str, url: &str) -> http::request::Builder {
        let auth = self.auth.read().unwrap_or_else(|e| e.into_inner()).clone();
        http::Request::builder().method(method).uri(url).header("Authorization", auth)
    }

    fn run(&self, r: http::Request<impl ureq::AsSendBody>) -> DResult<http::Response<Body>> {
        self.run_on(&self.agent, r)
    }

    fn run_on(&self, agent: &Agent, r: http::Request<impl ureq::AsSendBody>) -> DResult<http::Response<Body>> {
        if self.is_stopped() {
            return Err(DavError::Unreachable(STOPPED.into()));
        }
        agent.run(r).map_err(net)
    }

    // MARK: Metadata

    /// The item, and what is in it. An error when the server gives no details of one of them: for whoever takes what is not
    /// in the list for something that is not there.
    pub fn propfind(&self, rel: &str, depth: u8) -> DResult<Vec<Entry>> {
        let mut list = self.list(rel, depth)?;
        match list.unclear.pop() {
            Some(p) => Err(DavError::Unclear(p)),
            None => Ok(list.entries),
        }
    }

    /// The same, for whoever deals with the items of which the server gives no details.
    pub fn list(&self, rel: &str, depth: u8) -> DResult<Listing> {
        const BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><d:getlastmodified/><d:getetag/><d:getcontentlength/><d:resourcetype/><oc:fileid/><oc:size/></d:prop></d:propfind>"#;
        let r = self
            .req("PROPFIND", &self.url(rel))
            .header("Depth", depth.to_string())
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(BODY.as_bytes())
            .map_err(|e| DavError::Bad(e.to_string()))?;
        let resp = self.run(r)?;
        check_list(resp.status().as_u16())?;
        // Read while it arrives: the answer for a very large folder does not fit in memory as one text.
        let body = resp.into_body().into_with_config().limit(512 * 1024 * 1024).reader();
        let mut list = read_listing(body, &format!("/remote.php/dav/files/{}", self.user_id))?;
        self.names.to_ours(rel, &mut list);
        // The server names the item itself in each answer. One that does not have it says nothing, and not that there is nothing.
        //
        // Before, only some of those who ask looked at that: for the others an empty answer was a folder with nothing in it, or
        // one that is not there any more.
        if !list.entries.iter().any(|e| e.path == rel) && !list.unclear.iter().any(|p| p == rel) {
            return Err(DavError::Bad(format!("the answer for {rel:?} does not have the item itself")));
        }
        Ok(list)
    }

    pub fn stat(&self, rel: &str) -> DResult<Entry> {
        self.propfind(rel, 0)?.into_iter().find(|e| e.path == rel).ok_or(DavError::Bad("empty PROPFIND".into()))
    }

    /// The item, and what this account may do with it, a letter for each right (`oc:permissions`: W = write the file, C =
    /// make files in the folder). None: the server does not say.
    pub fn rights(&self, rel: &str) -> DResult<(Entry, Option<String>)> {
        const BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><d:getlastmodified/><d:getetag/><d:getcontentlength/><d:resourcetype/><oc:fileid/><oc:size/><oc:permissions/></d:prop></d:propfind>"#;
        let r = self
            .req("PROPFIND", &self.url(rel))
            .header("Depth", "0")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(BODY.as_bytes())
            .map_err(|e| DavError::Bad(e.to_string()))?;
        let resp = self.run(r)?;
        check_list(resp.status().as_u16())?;
        let mut found = None;
        crate::propfind::read(resp.into_body().into_reader(), |mut r| {
            let rights = r.props.remove("permissions");
            found = found.take().or(entry(r, &format!("/remote.php/dav/files/{}", self.user_id)).and_then(Result::ok).map(|e| (Entry { path: rel.into(), ..e }, rights)));
        })
        .map_err(|e| match e {
            crate::propfind::Error::Transport(s) => DavError::Unreachable(s),
            crate::propfind::Error::Syntax(s) => DavError::Bad(s),
        })?;
        found.ok_or(DavError::Bad("empty PROPFIND".into()))
    }

    /// Asked before a large file is sent: would the server take it? Some((path, letter)): no, this account does not have the
    /// right `letter` for the item at `path` (see `rights`). An error is the one that the upload would end with.
    pub fn refuses_upload(&self, rel: &str, pre: Pre) -> DResult<Option<(String, char)>> {
        let (path, right, rights) = match (self.rights(rel), pre) {
            (Ok((now, rights)), Pre::Match(e)) if now.etag == e && !e.is_empty() => (rel, 'W', rights),
            (Err(DavError::NotFound), Pre::Create | Pre::Match("")) => {
                let folder = crate::store::parent_of(rel);
                match self.rights(folder) {
                    Ok((_, rights)) => (folder, 'C', rights),
                    Err(DavError::NotFound) => return Err(DavError::Http(409)),
                    Err(e) => return Err(e),
                }
            }
            (Ok(_) | Err(DavError::NotFound), _) => return Err(DavError::Precondition),
            (Err(e), _) => return Err(e),
        };
        Ok(rights.filter(|r| !r.contains(right)).map(|_| (path.to_string(), right)))
    }

    // MARK: Content

    /// Streams bytes [start, end) of the version with the ETag `version` to `sink(data, offset)`. Returns the
    /// server's full file size. The server has another version by now: `DavError::Precondition`, so what the caller
    /// has is always of one version. (`version` empty: not known, whatever the server has.)
    ///
    /// A connection that breaks on the way is made again and the download goes on where it was, for as long as bytes
    /// keep coming. Before, a break at 3.9 of 4 GB failed the whole download.
    pub fn get_range(
        &self,
        rel: &str,
        start: u64,
        end: u64,
        expect_total: u64,
        version: &str,
        mut sink: impl FnMut(&[u8], u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        let mut pos = start;
        let mut last_byte = Instant::now();
        let mut pause = Duration::from_millis(250);
        loop {
            let from = pos;
            let e = match self.get_part(rel, &mut pos, end, expect_total, version, &mut last_byte, &mut sink) {
                Ok(total) => return Ok(total),
                Err(e) => e,
            };
            if pos > from {
                pause = Duration::from_millis(250);
            }
            // Only for a download that had begun, of a version the server can be asked for again.
            let broke = matches!(e.downcast_ref::<DavError>(), Some(DavError::Unreachable(_) | DavError::Broken(_)));
            if !broke || pos == start || version.is_empty() || self.is_stopped() || last_byte.elapsed() + pause > self.stall {
                return Err(e);
            }
            crate::logf!("download {rel}: {e} at {pos} of {end}; going on from there");
            std::thread::sleep(pause);
            pause *= 2;
        }
    }

    /// One request of `get_range`: from `*next` on. `*next` moves with what `sink` took.
    #[allow(clippy::too_many_arguments)]
    fn get_part(
        &self,
        rel: &str,
        next: &mut u64,
        end: u64,
        expect_total: u64,
        version: &str,
        last_byte: &mut Instant,
        sink: &mut impl FnMut(&[u8], u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        let start = *next;
        let mut r = self
            .req("GET", &self.url(rel))
            .header("Range", format!("bytes={}-{}", start, end.saturating_sub(1)))
            .header("Accept-Encoding", "identity");
        if !version.is_empty() {
            r = r.header("If-Match", format!("\"{version}\""));
        }
        let r = r.body(()).map_err(|e| DavError::Bad(e.to_string()))?;
        let resp = self.run_on(&self.dl, r)?;
        let status = resp.status().as_u16();
        check(status, &[200, 206])?;
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
        // Not only asked for: a server or proxy that takes no notice of If-Match would hand over another version.
        let got = header("ETag").map(normalize_etag).unwrap_or_default();
        if !version.is_empty() && !got.is_empty() && got != version {
            return Err(DavError::Precondition.into());
        }
        let total = if status == 206 {
            let range = header("Content-Range").unwrap_or("");
            let (from, total) = content_range(range).ok_or_else(|| DavError::Bad(format!("a part of a file with the range {range:?}")))?;
            if from != start {
                return Err(DavError::Bad(format!("asked for the bytes from {start} on, got those from {from} on")).into());
            }
            total
        } else {
            header("Content-Length").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
        };
        // With no ETag only the size says that it is this file. A page that something else shows in place of the server has
        // neither. (Before, its text became the content of the file here.)
        if status == 200 && got.is_empty() && !version.is_empty() && (total == 0 || (expect_total != 0 && total != expect_total)) {
            return Err(DavError::Broken("it does not say which file it is".into()).into());
        }
        if total != 0 && expect_total != 0 && total != expect_total {
            return Err(SizeMismatch(total).into());
        }
        let mut reader = resp.into_body().into_reader();
        // A server that ignores Range sends the whole file: skip to `start`.
        let mut pos = if status == 206 { start } else { 0 };
        let mut buf = vec![0u8; 256 * 1024];
        while pos < end {
            if self.is_stopped() {
                return Err(DavError::Unreachable(STOPPED.into()).into());
            }
            let most = self.control.down.piece(buf.len());
            let n = reader.read(&mut buf[..most]).map_err(|e| DavError::Broken(e.to_string()))?;
            if n == 0 {
                return Err(DavError::Broken(format!("download ended early at {pos} of {end}")).into());
            }
            *last_byte = Instant::now();
            let chunk_start = pos;
            let chunk_end = pos + n as u64;
            pos = chunk_end;
            if chunk_end <= start {
                self.control.down.pay(n);
                continue;
            }
            let from = start.saturating_sub(chunk_start) as usize;
            let to = (end.min(chunk_end) - chunk_start) as usize;
            sink(&buf[from..to], chunk_start + from as u64)?;
            *next = end.min(chunk_end);
            // The wait for a limit comes after the bytes were handed on, and is about a second at most: whoever waits
            // for the file sees that it goes on.
            self.control.down.pay(n);
        }
        Ok(total)
    }

    /// The server's version `now` of `rel` has exactly the content of `file`. Its bytes are fetched for that, up to the
    /// first that differs: the server gives no checksum of a file that every client can count on.
    ///
    /// Err: it could not be found out now (no connection, a server error). A server that hands over something else than
    /// `now` (another version or size, other bytes than asked for), or does not allow the download, will do so again:
    /// then nothing shows that it is the same. Before, that was an error too, and the upload was tried again for ever.
    pub fn has_content(&self, rel: &str, now: &Entry, file: &mut dyn Source, size: u64) -> anyhow::Result<bool> {
        #[derive(Debug)]
        struct Differs;
        impl std::fmt::Display for Differs {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "another content")
            }
        }
        impl std::error::Error for Differs {}

        if now.is_dir || now.etag.is_empty() || size != now.size {
            return Ok(false); // (with no ETag nothing says which version the bytes are of)
        }
        if now.size == 0 {
            return Ok(true);
        }
        let mut mine = Vec::new();
        let r = self.get_range(rel, 0, now.size, now.size, &now.etag, |theirs, at| {
            mine.resize(theirs.len(), 0);
            file.read_at(at, &mut mine)?;
            anyhow::ensure!(mine == theirs, Differs);
            anyhow::ensure!(!self.control.is_cut(), DavError::Paused);
            Ok(())
        });
        match r {
            Ok(_) => Ok(true),
            Err(e) if e.downcast_ref::<Differs>().is_some() => Ok(false),
            Err(e) if e.downcast_ref::<SizeMismatch>().is_some() => Ok(false),
            Err(e) if matches!(e.downcast_ref::<DavError>(), Some(DavError::Precondition | DavError::Bad(_) | DavError::Forbidden)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Uploads a local file. `pre`: what it may replace on the server; a server that has something else
    /// there answers 412 (`Precondition`), and nothing is replaced.
    #[cfg(test)]
    pub fn put(&self, rel: &str, file: &mut File, size: u64, mtime: i64, pre: Pre) -> DResult<()> {
        self.put_as(rel, file, size, mtime, pre, &mut Sending::default())
    }

    #[cfg(test)]
    pub fn put_with(&self, rel: &str, file: &mut dyn Source, size: u64, mtime: i64, pre: Pre, how: &mut Sending) -> DResult<()> {
        self.put_as(rel, file, size, mtime, pre, how)
    }

    /// Uploads a file. `over`: the permit to replace one version of the server's (engine_guard.rs); without it the name must be
    /// free there. Nothing else in the program sends the content of a file.
    pub fn put_allowed(&self, rel: &str, file: &mut dyn Source, size: u64, mtime: i64, over: Option<&MayReplace>, how: &mut Sending) -> DResult<()> {
        self.put_as(rel, file, size, mtime, over.map_or(Pre::Create, |o| Pre::Match(o.etag())), how)
    }

    /// With what goes with it. A pause ends it with `DavError::Paused`: a big file goes on later from the last
    /// part the server has, a smaller one is sent anew.
    fn put_as(&self, rel: &str, file: &mut dyn Source, size: u64, mtime: i64, pre: Pre, how: &mut Sending) -> DResult<()> {
        let pre = match pre {
            Pre::Match("") => Pre::Create, // no known version: only if new
            p => p,
        };
        how.etag = None;
        if size >= CHUNK_THRESHOLD {
            return self.put_chunked(rel, file, size, mtime, pre, how);
        }
        match self.put_whole(rel, file, size, mtime, pre, how, false) {
            // The line broke in the middle of it: that is also what a server does that refuses the file (too large) and
            // does not wait for its end. So it is asked once more, and this time it answers before anything is sent.
            // Before, that reason was never seen: Cloud Sync said "offline" and sent the file again and again.
            Err((DavError::Unreachable(_), sent)) if size > 1024 * 1024 && 0 < sent && sent < size && !self.is_stopped() => {
                self.put_whole(rel, file, size, mtime, pre, how, true)
            }
            r => r,
        }
        .map_err(|(e, _)| e)
    }

    /// Err: with the number of bytes that were sent. `ask`: the server says first whether it wants the file.
    #[allow(clippy::too_many_arguments)]
    fn put_whole(&self, rel: &str, file: &mut dyn Source, size: u64, mtime: i64, pre: Pre, how: &mut Sending, ask: bool) -> Result<(), (DavError, u64)> {
        if let Some(t) = how.transfer {
            t.at(0);
        }
        let mut b = self
            .req("PUT", &self.url(rel))
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", size.to_string())
            .header("OC-Total-Length", size.to_string());
        if takes_time(mtime) {
            b = b.header("X-OC-Mtime", mtime.to_string());
        }
        if ask {
            b = b.header("Expect", "100-continue");
        }
        let b = match pre {
            Pre::Match(e) => b.header("If-Match", format!("\"{e}\"")),
            Pre::Create => b.header("If-None-Match", "*"),
        };
        let mut body = self.outgoing(Whole { source: file, size, at: 0, sum: 0, block: Vec::new(), used: 0 }, how.transfer);
        let r = b.body(SendBody::from_reader(&mut body)).map_err(|e| (DavError::Bad(e.to_string()), 0))?;
        let r = self.send(r);
        let resp = r.map_err(|e| (body.blame(e), body.sent))?;
        check(resp.status().as_u16(), &[201, 204]).map_err(|e| (e, body.sent))?;
        how.etag = etag_of(&resp);
        Ok(())
    }

    fn outgoing<'a, R: Read>(&'a self, from: R, transfer: Option<&'a Transfer>) -> Outgoing<'a, R> {
        Outgoing { from, stopped: &self.stopped, control: &self.control, transfer, sent: 0, failed: None }
    }

    /// A request with content of a file.
    fn send(&self, r: http::Request<impl ureq::AsSendBody>) -> DResult<http::Response<Body>> {
        self.run_on(&self.up, r).map_err(|e| if self.control.is_cut() && !self.is_stopped() { DavError::Paused } else { e })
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
    fn put_chunked(&self, rel: &str, file: &mut dyn Source, size: u64, mtime: i64, pre: Pre, how: &mut Sending) -> DResult<()> {
        match self.put_chunked_once(rel, file, size, mtime, pre, how) {
            Err(DavError::NotFound) => match (self.stat(rel), pre) {
                (Ok(_), Pre::Create) => Err(DavError::Precondition), // someone created it meanwhile
                (Err(DavError::NotFound), Pre::Match(_)) => Err(DavError::Precondition), // edit of something that is gone
                (Ok(_), Pre::Match(_)) | (Err(DavError::NotFound), Pre::Create) => {
                    crate::logf!("chunked upload of {rel}: the server lost the upload folder (404); starting it again");
                    match self.put_chunked_once(rel, file, size, mtime, pre, how) {
                        Err(DavError::NotFound) if matches!(pre, Pre::Match(_)) => Err(DavError::Precondition),
                        r => r,
                    }
                }
                (Err(e), _) => Err(e),
            },
            r => r,
        }
    }

    /// An upload that a pause or a lost connection broke off leaves its parts on the server, and the next try goes on
    /// after them when the file is still the same.
    fn put_chunked_once(&self, rel: &str, file: &mut dyn Source, size: u64, mtime: i64, pre: Pre, how: &mut Sending) -> DResult<()> {
        let now = chrono::Utc::now().timestamp();
        let same = |p: &Parts| (p.rel.as_str(), p.size, p.mtime, p.usn) == (rel, size, mtime, how.usn) && p.usn != 0 && p.sum.is_some();
        // (First this: when the question gets no answer, the parts are still there for the next try.)
        self.still_matches(rel, pre)?;
        let old = how.parts.take();
        let before = old.clone().filter(|p| same(p) && now - p.at < PARTS_LIVE && p.done <= size);
        let folder = |upload: &str| format!("{}/remote.php/dav/uploads/{}/{upload}", self.server, utf8_percent_encode(&self.user_id, UNRESERVED));
        // The file is another one by now: its old parts are of no use. (Not when all were there: the server can still be joining
        // them.) Before, they stayed on the server until it cleaned up by itself, each time as much as the file is large.
        if let Some(p) = old.filter(|p| before.is_none() && p.done < p.size) {
            if let Ok(r) = self.req("DELETE", &folder(&p.upload)).body(()) {
                let _ = self.agent.run(r);
            }
        }
        let dest = self.url(rel);
        // The number keeps two uploads that start at the same moment apart.
        static UPLOADS: AtomicU64 = AtomicU64::new(0);
        let fresh = before.is_none();
        let mut parts = before.unwrap_or_else(|| Parts {
            upload: format!("cloudsync-{}-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0), UPLOADS.fetch_add(1, Ordering::Relaxed)),
            rel: rel.into(),
            size,
            mtime,
            usn: how.usn,
            done: 0,
            sum: Some(0),
            at: now,
        });
        let dir = folder(&parts.upload);
        if fresh {
            let r = self.req("MKCOL", &dir).header("Destination", &dest).body(()).unwrap();
            check(self.run(r)?.status().as_u16(), &[201])?;
        } else {
            crate::logf!("upload of {rel}: going on after {} of {size} bytes", parts.done);
        }
        let chunk_size = chunk_size(size);
        let mut joining = false;
        let result = (|| {
            while parts.done < size {
                if self.control.is_paused() {
                    return Err(DavError::Paused);
                }
                if let Some(t) = how.transfer {
                    t.at(parts.done);
                }
                let index = parts.done / chunk_size + 1;
                let want = chunk_size.min(size - parts.done) as usize;
                let mut chunk = vec![0u8; want];
                file.read_at(parts.done, &mut chunk)?;
                let mut body = self.outgoing(chunk.as_slice(), how.transfer);
                let r = self
                    .req("PUT", &format!("{dir}/{index:05}"))
                    .header("Destination", &dest)
                    .header("Content-Length", want.to_string())
                    .header("OC-Total-Length", size.to_string())
                    .header("Content-Type", "application/octet-stream")
                    .body(SendBody::from_reader(&mut body))
                    .unwrap();
                check(self.send(r)?.status().as_u16(), &[201, 204])?;
                parts.done += want as u64;
                parts.sum = parts.sum.map(|s| add_up(s, &chunk));
                if let Some(save) = how.save.filter(|_| how.usn != 0) {
                    save(&parts);
                }
            }
            if let Some(t) = how.transfer {
                t.at(size);
            }
            let go_on = || match () {
                _ if self.is_stopped() => Err(DavError::Unreachable(STOPPED.into())),
                _ if self.control.is_paused() => Err(DavError::Paused),
                _ => Ok(()),
            };
            still_the_same(file, size, chunk_size, parts.sum.unwrap_or(0), &go_on)?;
            self.still_matches(rel, pre)?;
            joining = true;
            let mut b = self
                .req("MOVE", &format!("{dir}/.file"))
                .header("Destination", &dest)
                .header("OC-Total-Length", size.to_string());
            if takes_time(mtime) {
                b = b.header("X-OC-Mtime", mtime.to_string());
            }
            let b = match pre {
                Pre::Match(e) => b.header("If", format!("<{dest}> ([\"{e}\"])")).header("Overwrite", "T"),
                Pre::Create => b.header("Overwrite", "F"),
            };
            let resp = self.run_on(&self.slow, b.body(()).unwrap())?;
            check(resp.status().as_u16(), &[201, 204])?;
            how.etag = etag_of(&resp);
            Ok(())
        })();
        // The parts that are there stay good when the server has no time, wants a new sign-in, or somebody has the file
        // locked (it can also be this very upload that the server still joins, after a proxy gave up on it), and when the
        // app ends. Before, each of these threw them away: a locked file of 10 GB was sent anew every half minute, and
        // one that takes longer than the PC is on never arrived. (No space, or parts that can't be joined: they go.)
        let passes = match &result {
            Err(DavError::Paused | DavError::Unreachable(_) | DavError::Broken(_) | DavError::Unauthorized | DavError::Http(423) | DavError::InUse) => true,
            Err(DavError::Http(s)) => !joining && *s >= 500 && *s != 507,
            _ => false,
        };
        let goes_on = passes && how.usn != 0 && parts.done > 0;
        if goes_on {
            how.parts = Some(parts);
        } else if result.is_err() {
            if let Ok(r) = self.req("DELETE", &dir).body(()) {
                let _ = self.agent.run(r); // also when stopped: no half upload is left on the server
            }
        }
        result
    }

    // MARK: Namespace

    pub fn mkcol(&self, rel: &str) -> DResult<()> {
        let r = self.req("MKCOL", &self.url(rel)).body(()).unwrap();
        check(self.run(r)?.status().as_u16(), &[201])
    }

    /// `version`: files only, the ETag of the file that is meant; `Precondition` when another one has the name by now. (Never for
    /// a folder: see `delete_as`.) That is also the answer when the new name is taken.
    pub fn mv(&self, from: &str, to: &str, version: Option<&str>) -> DResult<()> {
        let mut r = self.req("MOVE", &self.url(from)).header("Destination", self.url(to)).header("Overwrite", "F");
        if let Some(e) = version.filter(|e| !e.is_empty()) {
            r = r.header("If-Match", format!("\"{e}\""));
        }
        let r = r.body(()).unwrap();
        check(self.run(r)?.status().as_u16(), &[201, 204])
    }

    /// Deletes what the permit is for (engine_guard.rs). Nothing else in the program deletes on the server.
    pub fn delete_allowed(&self, rel: &str, permit: &MayDelete) -> DResult<()> {
        self.delete_as(rel, permit.if_match())
    }

    #[cfg(test)]
    pub fn delete(&self, rel: &str, if_match: Option<&str>) -> DResult<()> {
        self.delete_as(rel, if_match)
    }

    /// DELETE (Nextcloud keeps it in its trash bin). `if_match`: files only, the version this PC deletes.
    /// Never for a folder: Nextcloud (Sabre) answers 412 to any If-Match on a collection; folders are
    /// checked with `list_by_levels` + `unknown_below` instead.
    fn delete_as(&self, rel: &str, if_match: Option<&str>) -> DResult<()> {
        if rel.is_empty() {
            return Err(DavError::Forbidden); // never the account root
        }
        let mut b = self.req("DELETE", &self.url(rel));
        if let Some(e) = if_match.filter(|e| !e.is_empty()) {
            b = b.header("If-Match", format!("\"{e}\""));
        }
        // (A folder with very much in it takes the server a while.)
        let agent = if if_match.is_none() { &self.up } else { &self.agent };
        check(self.run_on(agent, b.body(()).unwrap())?.status().as_u16(), &[204])
    }
}

/// The ETag of a stored file in the answer to its upload.
fn etag_of(resp: &http::Response<Body>) -> Option<String> {
    let tag = ["OC-ETag", "ETag"].iter().find_map(|h| resp.headers().get(*h))?;
    Some(normalize_etag(tag.to_str().ok()?)).filter(|t| !t.is_empty())
}

/// What the server has now, `now`, is what was just sent to it. `etag`: what it said that it stored. None: it can't be
/// told from that alone.
///
/// Before, this was not looked at. When another device saved its version between the upload and the question for what
/// became of it, that version's ETag was written down for the text here: the file never got the other version, and the
/// next save here replaced it with nobody asking.
pub fn is_what_was_sent(now: &Entry, etag: Option<&str>, size: u64, mtime: i64) -> Option<bool> {
    if etag.is_some_and(|t| t == now.etag) || now.etag.is_empty() {
        return Some(true);
    }
    let looks_so = may_be_same_upload(now, size, mtime);
    match etag {
        None => Some(looks_so),
        Some(_) if !looks_so => Some(false),
        Some(_) => None,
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

/// The search for items that were moved lists at most this many folders before it gives up.
pub const MAX_TREE_FOLDERS: usize = 2000;
/// A folder deletion lists at most this many folders before it gives up (and refuses). Only a server that makes up folders
/// without end comes to that.
///
/// Before, it was 2,000: a folder with more in it could not be deleted here, and came back each time.
pub const MAX_DELETE_FOLDERS: usize = 1_000_000;
/// So many folders are listed at the same time.
const LISTS_AT_ONCE: usize = 4;

/// Everything below the folder `top` with the file id `top_id` (its own entry first), listed folder by folder
/// with `list` (Depth 1). Each sub-folder's own entry must have the ETag and id its parent's listing gave it:
/// a folder that changed or vanished while it was walked gives `None`, and so do another folder now at `top`
/// and a tree of more than `max_folders` folders (the caller refuses the deletion). Errors of the top
/// folder's listing are returned as they are (404: the folder is gone).
#[cfg(test)]
pub fn list_by_levels(
    top: &str,
    top_id: &str,
    max_folders: usize,
    mut list: impl FnMut(&str) -> DResult<Vec<Entry>>,
) -> DResult<Option<Vec<Entry>>> {
    let mut walk = Walk::new(top, top_id, max_folders);
    while let Some(one) = walk.next() {
        let entries = list(&one.0);
        if !walk.took(one, entries)? {
            return Ok(None);
        }
    }
    Ok(Some(walk.out))
}

/// A folder to list: its path, its id, and the ETag that the list of the folder above gave it.
type ToList = (String, String, Option<String>);

/// The work of `list_by_levels`, which can be broken off and gone on with: a folder with thousands of folders in it takes
/// minutes.
pub struct Walk {
    pub top: String,
    top_id: String,
    max_folders: usize,
    listed: usize,
    todo: Vec<ToList>,
    out: Vec<Entry>,
}

impl Walk {
    pub fn new(top: &str, top_id: &str, max_folders: usize) -> Walk {
        Walk { top: top.into(), top_id: top_id.into(), max_folders, listed: 0, todo: vec![(top.into(), top_id.into(), None)], out: Vec::new() }
    }

    fn next(&mut self) -> Option<ToList> {
        let one = self.todo.pop()?;
        self.listed += 1;
        Some(one)
    }

    /// The answer for a folder. Ok(false): the tree is not to be trusted (see `list_by_levels`). Err: the folder is still to
    /// be listed.
    fn took(&mut self, one: ToList, entries: DResult<Vec<Entry>>) -> DResult<bool> {
        if self.listed > self.max_folders {
            return Ok(false);
        }
        let (dir, id, etag) = &one;
        let entries = match entries {
            Ok(e) => e,
            Err(DavError::NotFound) if etag.is_some() => return Ok(false),
            Err(e) => {
                self.todo.push(one);
                self.listed -= 1;
                return Err(e);
            }
        };
        let Some(me) = entries.iter().find(|e| e.path == *dir) else { return Ok(false) };
        if me.id != *id || !me.is_dir || etag.as_ref().is_some_and(|t| *t != me.etag) {
            return Ok(false);
        }
        if etag.is_none() {
            self.out.push(me.clone());
        }
        for e in entries {
            if e.path == *dir {
                continue;
            }
            if crate::store::parent_of(&e.path) != dir || e.id == self.top_id {
                return Ok(false);
            }
            if e.is_dir {
                self.todo.push((e.path.clone(), e.id.clone(), Some(e.etag.clone())));
            }
            self.out.push(e);
        }
        Ok(true)
    }

    /// Goes on until the end, or until `enough`. Ok(None): not at the end yet. Ok(Some(None)): not to be trusted.
    /// Ok(Some(Some(tree))): what `list_by_levels` returns. After an error it can go on where it was.
    #[allow(clippy::type_complexity)]
    pub fn go(&mut self, dav: &Dav, enough: impl Fn() -> bool) -> DResult<Option<Option<Vec<Entry>>>> {
        while !self.todo.is_empty() {
            if enough() {
                return Ok(None);
            }
            if dav.control.is_paused() {
                return Err(DavError::Paused);
            }
            let some: Vec<ToList> = (0..LISTS_AT_ONCE).map_while(|_| self.next()).collect();
            let answers: Vec<DResult<Vec<Entry>>> = std::thread::scope(|s| {
                let jobs: Vec<_> = some.iter().skip(1).map(|one| s.spawn(|| dav.propfind(&one.0, 1))).collect();
                let first = dav.propfind(&some[0].0, 1);
                let rest = jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err(DavError::Bad("internal error".into()))));
                std::iter::once(first).chain(rest).collect()
            });
            // (All of them are taken first: what one error leaves out must not get lost.)
            let mut failed = None;
            for (one, answer) in some.into_iter().zip(answers) {
                match self.took(one, answer) {
                    Ok(true) => {}
                    Ok(false) => return Ok(Some(None)),
                    Err(e) => failed = Some(e),
                }
            }
            if let Some(e) = failed {
                return Err(e);
            }
        }
        Ok(Some(Some(std::mem::take(&mut self.out))))
    }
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

/// The server's entry may be this PC's own file, whose upload landed earlier (a later step failed and the retry
/// carries a stale precondition): a file of the same size and modification time (`X-OC-Mtime` is sent with
/// every upload). Only `Dav::has_content` says that it is: some programs (encrypted containers) change a file and keep
/// both.
pub fn may_be_same_upload(server: &Entry, size: u64, mtime: i64) -> bool {
    !server.is_dir && server.size == size && (server.mtime == mtime || !takes_time(mtime))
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
    // (Before, `out` was looked through for each item: with 100,000 of them that took minutes.)
    let mut taken: std::collections::HashSet<&str> = Default::default();
    for e in tree.iter().filter(|e| e.path.starts_with(&prefix)) {
        if listed(&e.path).is_some() {
            continue;
        }
        let parent = crate::store::parent_of(&e.path);
        if parent == top || listed(parent) == Some(false) || taken.contains(parent) {
            taken.insert(&e.path);
            out.push(e.clone());
        }
    }
    out
}

pub(crate) fn basic(user: &str, password: &str) -> String {
    use base64_lite::encode;
    format!("Basic {}", encode(format!("{user}:{password}").as_bytes()))
}

/// GET /status.php without auth: the server answers and is not in maintenance.
#[cfg(test)]
pub fn server_up() -> bool {
    let a = agent(6);
    let Ok(resp) = a.get(format!("https://{}/status.php", config::HOST)).call() else { return false };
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
        .post(format!("{}/index.php/login/v2", config::server_url()))
        .send_empty()
        .map_err(net)?;
    check(resp.status().as_u16(), &[200])?;
    let text = resp.into_body().read_to_string().map_err(net)?;
    let j: serde_json::Value = serde_json::from_str(&text).map_err(|e| DavError::Bad(e.to_string()))?;
    login_flow(&j, &config::server_url())
}

/// Both addresses come from the server, and the password for this app comes through one of them. A server behind a proxy
/// that it does not know of says "http" here: Before, that was used, and the password came over the line unencrypted.
/// (Nextcloud's own app refuses that too.) The other one is opened by Windows, so it must be a web address.
fn login_flow(j: &serde_json::Value, server: &str) -> DResult<LoginFlow> {
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let flow = LoginFlow { login_url: text(&j["login"]), endpoint: text(&j["poll"]["endpoint"]), token: text(&j["poll"]["token"]) };
    let scheme = server.split_inclusive("://").next().unwrap_or("https://");
    if [&flow.login_url, &flow.endpoint].iter().any(|u| !u.starts_with(scheme)) {
        return Err(DavError::Bad(format!("the server's addresses for the sign-in do not begin with {scheme}")));
    }
    Ok(flow)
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
    account(&config::server_url(), &basic(user, password))?["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or(DavError::Bad("no user id".into()))
}

/// What the server knows of the account.
fn account(server: &str, auth: &str) -> DResult<serde_json::Value> {
    let a = agent(20);
    let resp = a
        .get(format!("{server}/ocs/v2.php/cloud/user?format=json"))
        .header("Authorization", auth)
        .header("OCS-APIRequest", "true")
        .header("Accept", "application/json")
        .call()
        .map_err(net)?;
    check(resp.status().as_u16(), &[200])?;
    let text = resp.into_body().read_to_string().map_err(net)?;
    let mut j: serde_json::Value = serde_json::from_str(&text).map_err(|e| DavError::Bad(e.to_string()))?;
    Ok(j["ocs"]["data"].take())
}

// MARK: - PROPFIND parsing

/// The entries of a PROPFIND answer that is held as text.
#[cfg(test)]
pub fn parse_propfind(xml: &str, prefix: &str) -> DResult<Vec<Entry>> {
    read_listing(xml.as_bytes(), prefix).map(|l| l.entries)
}

/// What the server has in a folder.
#[derive(Debug, Default)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// The paths of items that are there, and of which the server does not say what they are: the answer has their name, and
    /// "not found" or "not available" for the rest.
    ///
    /// Before, they were left out. They counted as deleted on the server then, and were removed here; and a folder that had
    /// one in it was deleted on the server with it.
    pub unclear: Vec<String>,
}

/// What a PROPFIND answer says, read while it arrives. An answer that is cut or broken gives an error, never
/// a shorter list: a caller takes an item that is not in the list for deleted on the server.
pub fn read_listing(body: impl std::io::Read, prefix: &str) -> DResult<Listing> {
    let mut out = Listing::default();
    crate::propfind::read(body, |r| match entry(r, prefix) {
        Some(Ok(e)) => out.entries.push(e),
        Some(Err(path)) => out.unclear.push(path),
        None => {}
    }).map_err(|e| match e {
        crate::propfind::Error::Transport(s) => DavError::Unreachable(s),
        crate::propfind::Error::Syntax(s) => DavError::Bad(s),
    })?;
    Ok(out)
}

/// Err: the path of an item without an id, or of a file without a size. None: no name either.
fn entry(r: crate::propfind::Response, prefix: &str) -> Option<Result<Entry, String>> {
    let (href, props, is_dir) = (r.href?, r.props, r.is_dir);
    let mut path = percent_decode_str(&href).decode_utf8_lossy().to_string();
    if let Some(i) = path.find("/remote.php/") {
        path = path[i..].to_string();
    }
    let path = path
        .strip_prefix(prefix)
        .unwrap_or(&path)
        .trim_matches('/')
        .to_string();
    let Some(id) = props.get("fileid").filter(|i| !i.is_empty()).cloned() else { return Some(Err(path)) };
    if !is_dir && !["getcontentlength", "size"].iter().any(|s| props.get(s).is_some_and(|s| s.parse::<u64>().is_ok())) {
        return Some(Err(path));
    }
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
    Some(Ok(Entry {
        path,
        id,
        etag: normalize_etag(props.get("getetag").map(String::as_str).unwrap_or("")),
        is_dir,
        size,
        mtime,
    }))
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
        let me = "<d:response><d:href>/remote.php/dav/files/uid/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype>\
                  <oc:fileid>9999</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>";
        let items: String = std::iter::once(me.to_string()).chain((0..3000).map(item)).collect();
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
        let all = d.propfind("", 1).unwrap().split_off(1);
        assert_eq!(all.len(), 3000);
        assert_eq!((all[2999].path.as_str(), all[2999].etag.as_str(), all[2999].size), ("f2999.txt", "e2999", 2999));
        assert_eq!(all[2999].id, "2999");
        assert!(matches!(d.propfind("", 1), Err(DavError::Unreachable(_))), "closed early");
        assert!(matches!(d.propfind("", 1), Err(DavError::Unreachable(_))), "fewer bytes than promised");
        assert!(matches!(d.propfind("", 1), Err(DavError::Bad(_))), "not XML");
        h.join().unwrap();
    }

    /// An answer with the status of a list that is empty, or has other items only, is no list: what is not in it would count as
    /// deleted, or the folder as gone.
    #[test]
    fn a_list_without_the_folder_itself_is_no_list() {
        let none = || (207, r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"></d:multistatus>"#.to_string());
        let (d, h) = server(vec![none(), none(), propfind("d/a.txt", "e"), none(), propfind("other", "e"), propfind("d", "e"), propfind("", "e")]);
        assert!(matches!(d.list("d", 1), Err(DavError::Bad(_))), "empty");
        assert!(matches!(d.list("", 1), Err(DavError::Bad(_))), "empty, the top folder");
        assert!(matches!(d.list("d", 1), Err(DavError::Bad(_))), "only what is in it");
        assert!(matches!(d.stat("d"), Err(DavError::Bad(_))), "one item, empty");
        assert!(matches!(d.stat("d"), Err(DavError::Bad(_))), "one item, another one");
        assert_eq!(d.list("d", 1).unwrap().entries.len(), 1);
        assert_eq!(d.list("", 1).unwrap().entries.len(), 1);
        h.join().unwrap();
    }

    /// A page to sign in to, shown with "200 OK" in place of the server's answer.
    #[test]
    fn a_page_with_status_200_is_not_taken_for_success() {
        let page = "<html>Please sign in to go on</html>";
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n";
        let sized = || format!("{head}Content-Length: {}\r\n\r\n{page}", page.len()).into_bytes();
        let open = || format!("{head}\r\n{page}").into_bytes();
        let (d, h) = raw_server(vec![sized(), sized(), sized(), sized(), sized(), sized(), open(), sized()]);
        let away = |r: DResult<()>, what: &str| assert!(matches!(r, Err(DavError::Broken(_))), "{what}: {r:?}");
        let (p, mut f) = small_file();
        away(d.put("a.txt", &mut f, 5, 0, Pre::Match("e1")), "upload");
        let _ = std::fs::remove_file(p);
        away(d.delete("a.txt", Some("e1")), "delete");
        away(d.delete("folder", None), "delete of a folder");
        away(d.mv("a.txt", "b.txt", None), "move");
        away(d.mkcol("folder"), "new folder");
        // (The check of the server is over with it: every other answer would be such a page too.)
        assert!(matches!(d.list("folder", 1), Err(DavError::Unreachable(_))), "list");
        for what in ["no length", "another length"] {
            let mut got = Vec::new();
            let r = d.get_range("a.txt", 0, 5, 5, "e1", |b, _| Ok(got.extend_from_slice(b)));
            assert!(r.is_err() && got.is_empty(), "download, {what}: {:?}", String::from_utf8_lossy(&got));
            // (Not "the file has another size now": nothing was said about the file.)
            assert!(matches!(r.unwrap_err().downcast_ref::<DavError>(), Some(DavError::Broken(_))), "download, {what}");
        }
        h.join().unwrap();
    }

    /// A server or proxy that ends an answer too early, and one that packs answers and marks the ETag.
    #[test]
    fn a_short_download_is_an_error_and_a_marked_etag_is_the_same_version() {
        let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n";
        let (d, h) = raw_server(vec![
            format!("{head}ETag: \"e1\"\r\n\r\nhel").into_bytes(),
            format!("{head}ETag: W/\"e1-gzip\"\r\nContent-Length: 5\r\n\r\nhello").into_bytes(),
        ]);
        // (All of it is asked for at once, and a part that came is no whole file.)
        assert!(d.get_range("a.txt", 0, 5, 5, "e1", |_, _| anyhow::bail!("the disk is full")).is_err());
        let mut got = Vec::new();
        assert_eq!(d.get_range("a.txt", 0, 5, 5, "e1", |b, _| Ok(got.extend_from_slice(b))).unwrap(), 5);
        assert_eq!(got, b"hello");
        h.join().unwrap();
        for (sent, is) in [("\"abc-gzip\"", "abc"), ("\"abc-br\"", "abc"), ("W/\"abc\"", "abc"), ("\"a-gzip-b\"", "a-gzip-b")] {
            assert_eq!(normalize_etag(sent), is);
        }
    }

    #[test]
    fn move_sends_if_match_only_when_given() {
        let (d, h) = server(vec![ok(201), ok(201), ok(412)]);
        d.mv("folder", "new", None).unwrap();
        d.mv("a.txt", "b.txt", Some("e1")).unwrap();
        assert!(matches!(d.mv("a.txt", "b.txt", Some("e1")), Err(DavError::Precondition)));
        let seen = h.join().unwrap();
        assert!(!seen[0].0.contains("if-match") && seen[1].0.contains("if-match: \"e1\""));
        assert!(seen.iter().all(|s| s.0.contains("overwrite: f")));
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

    use crate::fake::{Fake, Line};

    /// `n` bytes that differ from place to place.
    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8 ^ seed ^ (i >> 16) as u8).collect()
    }

    fn whole(d: &Dav, rel: &str, version: &str, size: usize) -> anyhow::Result<Vec<u8>> {
        let mut got = Vec::new();
        d.get_range(rel, 0, size as u64, size as u64, version, |b, at| {
            assert_eq!(at as usize, got.len(), "every byte once, in order");
            got.extend_from_slice(b);
            Ok(())
        })?;
        Ok(got)
    }

    /// The limit is for a line that is silent, not for the whole download. (In the app: 60 s without a byte. Before,
    /// a download that took more than 10 minutes in all always failed.)
    #[test]
    fn a_slow_download_that_takes_longer_than_the_limit_arrives_whole() {
        let s = Fake::start();
        let data = pattern(600_000, 0);
        s.put("slow.bin", &data);
        let d = s.dav().with_stall(Duration::from_secs(1));
        let etag = d.stat("slow.bin").unwrap().etag;
        s.line("GET", "slow.bin", Line::Slow(50_000, Duration::from_millis(300)), 1);
        let began = Instant::now();
        assert!(whole(&d, "slow.bin", &etag, data.len()).unwrap() == data);
        assert!(began.elapsed() > Duration::from_secs(3), "slower than the limit in all: {:?}", began.elapsed());
        assert_eq!(s.requests().iter().filter(|r| *r == "GET slow.bin").count(), 1, "in one request");
    }

    #[test]
    fn a_stalled_download_ends() {
        let s = Fake::start();
        s.put("stuck.bin", &pattern(600_000, 0));
        let d = s.dav().with_stall(Duration::from_secs(1));
        let etag = d.stat("stuck.bin").unwrap().etag;
        s.line("GET", "stuck.bin", Line::Stall(100_000, Duration::from_secs(20)), 1);
        let began = Instant::now();
        let e = whole(&d, "stuck.bin", &etag, 600_000).unwrap_err();
        assert!(matches!(e.downcast_ref::<DavError>(), Some(DavError::Broken(_))), "{e:#}");
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
    }

    #[test]
    fn a_download_goes_on_where_the_connection_broke() {
        let s = Fake::start();
        let size = 70 * 1024 * 1024;
        let data = pattern(size, 0);
        s.put("big.bin", &data);
        let d = s.dav();
        let etag = d.stat("big.bin").unwrap().etag;
        for after in [1_000_000, 30_000_000, 5] {
            s.line("GET", "big.bin", Line::Cut(after), 1);
        }
        assert!(whole(&d, "big.bin", &etag, size).unwrap() == data, "every byte is right");
        assert_eq!(s.requests().iter().filter(|r| *r == "GET big.bin").count(), 4);
        // A server that is not there at all: one try, the program that waits is told at once.
        s.line("GET", "big.bin", Line::Cut(0), 1);
        let before = s.requests().len();
        assert!(whole(&d, "big.bin", &etag, size).is_err());
        assert_eq!(s.requests().len(), before + 1);
    }

    /// The file is saved on the server with the same size, after the connection broke and before the rest is asked
    /// for. The rest must not come from the new version.
    #[test]
    fn a_download_never_mixes_two_versions() {
        let s = Fake::start();
        let (old, new) = (pattern(500_000, 0), pattern(500_000, 99));
        s.put("f.bin", &old);
        let d = s.dav();
        let etag = d.stat("f.bin").unwrap().etag;
        s.line("GET", "f.bin", Line::Cut(200_000), 1);
        let (other, data) = (s.clone(), new.clone());
        s.before_answer("GET", "f.bin", move || other.put("f.bin", &data));
        let mut got = Vec::new();
        let r = d.get_range("f.bin", 0, 500_000, 500_000, &etag, |b, _| Ok(got.extend_from_slice(b)));
        assert!(matches!(r.unwrap_err().downcast_ref::<DavError>(), Some(DavError::Precondition)));
        assert!(!got.is_empty() && got == old[..got.len()], "only bytes of the old version were handed over");
        let etag = d.stat("f.bin").unwrap().etag;
        assert!(whole(&d, "f.bin", &etag, 500_000).unwrap() == new);
    }

    #[test]
    fn a_reply_of_another_version_or_place_is_refused() {
        let s = Fake::start();
        let (old, new) = (pattern(500_000, 0), pattern(500_000, 99));
        s.put("f.bin", &old);
        s.ignore_if_match();
        let d = s.dav();
        let etag = d.stat("f.bin").unwrap().etag;
        // The line breaks, the file changes meanwhile, and the server takes no notice of If-Match.
        s.line("GET", "f.bin", Line::Cut(200_000), 1);
        let (other, data) = (s.clone(), new.clone());
        s.before_answer("GET", "f.bin", move || other.put("f.bin", &data));
        let mut got = Vec::new();
        let r = d.get_range("f.bin", 0, 500_000, 500_000, &etag, |b, _| Ok(got.extend_from_slice(b)));
        assert!(matches!(r.unwrap_err().downcast_ref::<DavError>(), Some(DavError::Precondition)));
        assert!(got == old[..got.len()], "no byte of the new version was handed over");
        // Bytes from another place than the one asked for.
        let etag = d.stat("f.bin").unwrap().etag;
        s.line("GET", "f.bin", Line::Shifted(7), 1);
        let r = d.get_range("f.bin", 1000, 2000, 500_000, &etag, |_, _| panic!("nothing is handed over"));
        assert!(matches!(r.unwrap_err().downcast_ref::<DavError>(), Some(DavError::Bad(_))));
        assert_eq!((content_range("bytes 5-9/20"), content_range("bytes 5-9/*"), content_range(""), content_range("bytes */20")), (Some((5, 20)), Some((5, 0)), None, None));
    }

    #[test]
    fn the_same_size_and_time_are_not_the_same_content() {
        let s = Fake::start();
        let d = s.dav();
        let p = std::env::temp_dir().join(format!("cs-win-same-{}", std::process::id()));
        let mine = pattern(600_000, 0);
        std::fs::write(&p, &mine).unwrap();
        let f = File::open(&p).unwrap();
        let mut last = mine.clone();
        *last.last_mut().unwrap() ^= 1;
        for (data, same) in [(&mine, true), (&last, false), (&mine[1..].to_vec(), false)] {
            s.put("f.bin", data);
            assert_eq!(d.has_content("f.bin", &d.stat("f.bin").unwrap(), &mut f.try_clone().unwrap(), f.metadata().unwrap().len()).unwrap(), same);
        }
        // It could not be read: no answer, not "the same".
        s.put("f.bin", &mine);
        let now = d.stat("f.bin").unwrap();
        s.fail_once("GET", "f.bin", 500);
        assert!(d.has_content("f.bin", &now, &mut f.try_clone().unwrap(), f.metadata().unwrap().len()).is_err());
        s.line("GET", "f.bin", Line::Lost, 1);
        assert!(d.has_content("f.bin", &now, &mut f.try_clone().unwrap(), f.metadata().unwrap().len()).is_err());
        // The server hands over something else than its list says: that will not get better, so it is "not the same".
        s.line("GET", "f.bin", Line::Shifted(7), 1);
        assert!(!d.has_content("f.bin", &now, &mut f.try_clone().unwrap(), f.metadata().unwrap().len()).unwrap());
        s.put("f.bin", &mine); // (another version by now)
        assert!(!d.has_content("f.bin", &now, &mut f.try_clone().unwrap(), f.metadata().unwrap().len()).unwrap());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_stopped_client_breaks_off_what_runs_and_sends_nothing_more() {
        let s = Fake::start();
        s.put("down.bin", &pattern(4_000_000, 0));
        let d = s.dav();
        let etag = d.stat("down.bin").unwrap().etag;
        s.line("GET", "down.bin", Line::Slow(50_000, Duration::from_millis(200)), 1);
        s.line("PUT", "up.bin", Line::SlowUpload(50_000, Duration::from_millis(200)), 1);
        s.line("PUT", "chunked.bin", Line::SlowUpload(50_000, Duration::from_millis(200)), 1);
        let p = std::env::temp_dir().join(format!("cs-win-stop-{}", std::process::id()));
        std::fs::write(&p, pattern(40_000_000, 0)).unwrap();
        let (big, bf) = big_file("stop");
        let put = |rel: &'static str, file: File, size: u64| {
            let (d, mut file) = (d.clone(), file);
            std::thread::spawn(move || d.put(rel, &mut file, size, 0, Pre::Create).is_err())
        };
        let jobs = [put("up.bin", File::open(&p).unwrap(), 40_000_000), put("chunked.bin", bf, CHUNK_THRESHOLD), {
            let d = d.clone();
            std::thread::spawn(move || whole(&d, "down.bin", &etag, 4_000_000).is_err())
        }];
        std::thread::sleep(Duration::from_secs(1));
        let began = Instant::now();
        d.stop();
        for j in jobs {
            assert!(j.join().unwrap(), "it ends with an error");
        }
        assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
        let _ = (std::fs::remove_file(p), std::fs::remove_file(big));
        let before = s.requests().len();
        assert!(matches!(d.stat(""), Err(DavError::Unreachable(_))));
        assert_eq!(s.requests().len(), before);
        assert!(!s.has("up.bin") && !s.has("chunked.bin"), "half a file is never put in place");
    }

    #[test]
    fn a_big_file_goes_up_in_pieces_and_an_empty_one_too() {
        let s = Fake::start();
        let d = s.dav();
        let size = CHUNK_THRESHOLD as usize + 12_345;
        let data = pattern(size, 7);
        let p = std::env::temp_dir().join(format!("cs-win-pieces-{}", std::process::id()));
        std::fs::write(&p, &data).unwrap();
        let mut f = File::open(&p).unwrap();
        d.put("big.bin", &mut f, size as u64, 1_780_000_077, Pre::Create).unwrap();
        assert!(s.get("big.bin").unwrap() == data);
        let e = d.stat("big.bin").unwrap();
        assert_eq!((e.size, e.mtime), (size as u64, 1_780_000_077));
        // An edit of a version the server no longer has is refused, and leaves no pieces behind.
        s.put("big.bin", b"another device");
        assert!(matches!(d.put("big.bin", &mut f, size as u64, 1_780_000_078, Pre::Match(&e.etag)), Err(DavError::Precondition)));
        assert_eq!((s.get("big.bin").unwrap().as_slice(), s.pieces()), (b"another device".as_slice(), 0));
        std::fs::write(&p, b"").unwrap();
        d.put("empty.txt", &mut File::open(&p).unwrap(), 0, 5, Pre::Create).unwrap();
        assert_eq!(s.get("empty.txt").unwrap(), b"");
        let _ = std::fs::remove_file(p);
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
        let mut e = Entry { path: "a".into(), id: "1".into(), etag: "x".into(), is_dir: false, size: 5, mtime: 900_100 };
        assert!(may_be_same_upload(&e, 5, 900_100));
        assert!(!may_be_same_upload(&e, 6, 900_100) && !may_be_same_upload(&e, 5, 900_101));
        e.is_dir = true;
        assert!(!may_be_same_upload(&e, 5, 900_100));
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
        let total = d.get_range(&f.path, 4096, 8192, f.size, &f.etag, |b, off| { assert_eq!(off as usize, 4096 + got.len()); got.extend_from_slice(b); Ok(()) }).unwrap();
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

#[cfg(test)]
#[path = "dav_transfer_tests.rs"]
mod transfer_tests;
