//! The sync engine: Windows Cloud Files callbacks (placeholders, download on open, delete, rename,
//! "Free up space"), a worker that uploads local changes, and a poller that applies server changes.
//! Modeled on the cloud-filter crate's SFTP example, with Nextcloud WebDAV as the backing store.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context};
use cloud_filter::{
    error::{CResult, CloudErrorKind},
    ext::FileExt,
    filter::{info, ticket, Request, StateWatchEvent, SyncFilter},
    metadata::Metadata,
    placeholder::{ConvertOptions, PinOptions, PinState, Placeholder, UpdateOptions},
    placeholder_create_info::PlaceholderCreateInfo,
    utility::{FileTime, WriteAt},
};
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ},
};

use crate::{
    blocklist::BlocklistStore,
    dav::{self, Dav, DavError, Entry, Pre},
    logf,
    census::{Finding, Row, Seen},
    names::{Gone, LocalKind, Place},
    queue::{Changes, Tried},
    store::{join, parent_of, Store},
};

/// Data handed to Windows per write: a multiple of 4 KiB.
const TRANSFER_CHUNK: usize = 1024 * 1024;

/// How long an item that Windows let leave the folder may still be at its place with no download running,
/// before it counts as "did not leave after all".
const MOVE_OUT_WAIT: Duration = Duration::from_secs(15);

// MARK: - Status (read by the tray)

#[derive(Default)]
pub struct Status {
    pub uploading: AtomicUsize,
    pub downloading: AtomicUsize,
    pub queued: AtomicUsize,
    pub offline: AtomicBool,
    pub auth_failed: AtomicBool,
    pub last_poll: AtomicI64,
    /// When a download for Windows last started or ended (Unix seconds).
    pub last_fetch: AtomicI64,
    pub skipped_names: AtomicUsize,
    pub last_error: Mutex<Option<String>>,
    /// Why the last check of the server failed (None = it worked): shown in the tray.
    pub poll_error: Mutex<Option<String>>,
}

struct Counter<'a>(&'a AtomicUsize);
impl<'a> Counter<'a> {
    fn new(c: &'a AtomicUsize) -> Self {
        c.fetch_add(1, Ordering::Relaxed);
        Counter(c)
    }
}
impl Drop for Counter<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

// MARK: - Core

pub struct Core {
    pub root: PathBuf,
    pub dav: Dav,
    pub store: Mutex<Store>,
    pub block: BlocklistStore,
    pub status: Status,
    /// Server paths Windows can't show (counted once each, not once per listing).
    skipped: Mutex<HashSet<String>>,
    /// new local path -> old local path, until the server MOVE succeeded.
    renames: Mutex<HashMap<PathBuf, PathBuf>>,
    /// new local path -> the file that was there when Windows said "about to be renamed to this path": the
    /// rename took its place (see `delete_replaced`).
    replaced: Mutex<HashMap<PathBuf, Replaced>>,
    tx: Mutex<Option<Sender<Work>>>,
}

/// What the server answered to a rename or move made on this PC.
#[derive(Debug, PartialEq)]
enum Moved {
    /// It has the item under the new name now.
    Done,
    /// It has no item under the old name: one that was never uploaded, or one that another device deleted.
    NotThere,
    /// It refuses, and will each time: why.
    Refused(String),
}

/// A file that a rename on this PC took the place of.
#[derive(Debug, Clone)]
struct Replaced {
    /// The server's id of it (what its placeholder carried).
    server_id: String,
    /// Its NTFS id.
    local_id: i64,
}

#[derive(Debug)]
pub enum Work {
    Sync(PathBuf),
    DeleteFile(PathBuf),
    DeleteDirectory { path: PathBuf, id: i64 },
    Rename { source: PathBuf, target: PathBuf },
    /// Windows let the item (NTFS id `id`) leave the Cloud Sync folder: to the Recycle Bin, or to another
    /// folder of the drive.
    MovedOut { path: PathBuf, id: i64, since: Instant },
}

impl Work {
    fn touches(&self, path: &Path) -> bool {
        match self {
            Work::Sync(_) => false,
            Work::DeleteFile(s) | Work::DeleteDirectory { path: s, .. } | Work::MovedOut { path: s, .. } => path.starts_with(s),
            Work::Rename { source, target } => path.starts_with(source) || path.starts_with(target),
        }
    }

    /// Every path the change has to do with (see queue.rs).
    fn paths(&self) -> Vec<String> {
        let text = |p: &PathBuf| p.to_string_lossy().into_owned();
        match self {
            Work::Sync(p) | Work::DeleteFile(p) | Work::DeleteDirectory { path: p, .. } | Work::MovedOut { path: p, .. } => vec![text(p)],
            Work::Rename { source, target } => vec![text(source), text(target)],
        }
    }
}

fn cloud_error(e: impl std::fmt::Display) -> CloudErrorKind {
    logf!("error: {e}");
    CloudErrorKind::Unsuccessful
}

pub use crate::names::windows_name_ok;

pub fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    // Callbacks use DOS/UNC paths, so keep canonical paths in the same form.
    let Some(Component::Prefix(prefix)) = path.components().next() else { return Ok(path) };
    let mut normalized = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:\\", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => PathBuf::from(r"\\").join(server).join(share),
        _ => return Ok(path),
    };
    normalized.extend(path.components().skip(2));
    Ok(normalized)
}

pub fn open_placeholder(path: &Path) -> std::io::Result<Placeholder> {
    fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)
        .map(Placeholder::from)
}

fn create_info(e: &Entry, name: &str) -> PlaceholderCreateInfo {
    let t = FileTime::from_unix_time(e.mtime.max(0), 0).unwrap_or_default();
    let md = if e.is_dir { Metadata::directory() } else { Metadata::file().size(e.size) };
    PlaceholderCreateInfo::new(name)
        .metadata(md.written(t).created(t).changed(t))
        .mark_in_sync()
        .blob(e.id.as_bytes().to_vec())
}

impl Core {
    pub fn new(root: PathBuf, dav: Dav, store: Store) -> Arc<Core> {
        Arc::new(Core {
            root,
            dav,
            store: Mutex::new(store),
            block: BlocklistStore::new(),
            status: Status::default(),
            skipped: Mutex::default(),
            renames: Mutex::default(),
            replaced: Mutex::default(),
            tx: Mutex::default(),
        })
    }

    /// The store; a panic of another thread while it held the lock must not stop every later check.
    pub fn st(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn enqueue(&self, w: Work) {
        if let Some(tx) = self.tx.lock().unwrap().as_ref() {
            let _ = tx.send(w);
        }
    }

    /// Ends the worker of this engine (sign-out, quit): it finishes the item it is at and takes no more.
    ///
    /// Before, the worker of an account that was signed out lived on, with that account's password in memory.
    /// What was still queued (an upload that kept failing) was tried again every 30 seconds until the app quit,
    /// also after another account was signed in.
    pub fn stop_worker(&self) {
        *self.tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Server path ("a/b") of a local path under the root.
    pub fn rel_of(&self, path: &Path) -> CResult<String> {
        let r = path.strip_prefix(&self.root).map_err(|_| CloudErrorKind::NotUnderSyncRoot)?;
        let mut parts = Vec::new();
        for c in r.components() {
            match c {
                Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
                _ => return Err(CloudErrorKind::InvalidRequest),
            }
        }
        Ok(parts.join("/"))
    }

    pub fn local_of(&self, rel: &str) -> PathBuf {
        rel.split('/').filter(|s| !s.is_empty()).fold(self.root.clone(), |p, s| p.join(s))
    }

    /// Server path to read from: follows a pending local rename (the server still has the old name).
    fn source_rel(&self, path: &Path) -> CResult<String> {
        let renames = self.renames.lock().unwrap();
        let source = path
            .ancestors()
            .find_map(|target| {
                let old = renames.get(target)?;
                path.strip_prefix(target).ok().map(|rel| old.join(rel))
            })
            .unwrap_or_else(|| path.to_owned());
        drop(renames);
        self.rel_of(&source)
    }

    fn rename_pending(&self, path: &Path) -> bool {
        self.renames
            .lock()
            .unwrap()
            .iter()
            .any(|(t, s)| [s, t].into_iter().any(|e| path.starts_with(e) || e.starts_with(path)))
    }

    fn net_error(&self, e: &DavError) -> CloudErrorKind {
        match e {
            DavError::Unreachable(_) => {
                self.status.offline.store(true, Ordering::Relaxed);
                CloudErrorKind::NetworkUnavailable
            }
            DavError::Unauthorized => {
                self.status.auth_failed.store(true, Ordering::Relaxed);
                CloudErrorKind::AuthenticationFailed
            }
            DavError::NotFound => CloudErrorKind::NotInSync,
            DavError::Forbidden => CloudErrorKind::AccessDenied,
            _ => CloudErrorKind::Unsuccessful,
        }
    }

    fn note_ok(&self) {
        self.status.offline.store(false, Ordering::Relaxed);
        self.status.auth_failed.store(false, Ordering::Relaxed);
    }

    /// Children Windows can show: not blocked, a legal name, no name differing only in case (of such names the one
    /// this PC already has is shown, see `case_twins_hidden`).
    fn visible(&self, dir_rel: &str, entries: &[Entry]) -> Vec<(Entry, String)> {
        let bl = self.block.current();
        let mut out = Vec::new();
        let mut skipped = Vec::new();
        let name_of = |e: &Entry| e.path.rsplit('/').next().unwrap_or("").to_string();
        let shown: Vec<&Entry> = entries
            .iter()
            .filter(|e| e.path != dir_rel && parent_of(&e.path) == dir_rel && !bl.is_blocked(&e.path, e.is_dir))
            .collect();
        let legal = || shown.iter().filter(|e| windows_name_ok(&name_of(e)));
        let mut lower = HashSet::new();
        let hidden = if legal().all(|e| lower.insert(name_of(e).to_lowercase())) {
            HashSet::new() // no two names differ only in case (nearly always): the store is not asked
        } else {
            let known: HashSet<String> = self.st().children(dir_rel).into_iter().map(|i| i.e.path).collect();
            crate::names::case_twins_hidden(legal().map(|e| e.path.as_str()), &known)
        };
        for e in shown {
            let name = name_of(e);
            if !windows_name_ok(&name) || hidden.contains(&e.path) {
                skipped.push(e.path.clone());
                continue;
            }
            out.push((e.clone(), name));
        }
        if !skipped.is_empty() {
            let mut seen = self.skipped.lock().unwrap_or_else(|e| e.into_inner());
            for p in skipped {
                if seen.insert(p.clone()) {
                    logf!("skipped (name not allowed on Windows): {p}");
                }
            }
            self.status.skipped_names.store(seen.len(), Ordering::Relaxed);
        }
        out
    }

    /// Creates placeholders for a folder's server children (outside a fetch_placeholders callback).
    fn populate(&self, rel: &str) -> anyhow::Result<()> {
        let entries = self.dav.propfind(rel, 1)?;
        let dir = self.local_of(rel);
        let kids = self.visible(rel, &entries);
        {
            let st = self.st();
            if let Some(me) = entries.iter().find(|e| e.path == rel) {
                st.upsert(me, Some(true))?;
            }
            for (k, _) in &kids {
                st.upsert(k, None)?;
            }
        }
        for (k, name) in &kids {
            if !dir.join(name).exists() {
                if let Err(e) = create_info(k, name).create(&dir) {
                    logf!("create placeholder {}: {e}", k.path);
                }
            }
        }
        if dir != self.root {
            open_placeholder(&dir)?.update(UpdateOptions::default().has_no_children(), None)?;
        }
        Ok(())
    }

    // MARK: What happened while the app was not running

    /// Looks at the folder before Windows is connected: what was renamed, moved or removed in it while Cloud Sync
    /// was not running. Windows reports nothing about that time. The rules are in census.rs; in short:
    ///
    /// - An item's placeholder at another place: the server is asked to move it (queued like a rename made now).
    /// - An item that is gone, and the file that was its local copy is an entry of the Recycle Bin: the user
    ///   deleted it. Its server copy is deleted, through the guards of every delete (`delete_remote`).
    /// - An item that is gone and nothing shows where to: no delete. Its row is dropped and its folder is listed
    ///   again at the next check, so it comes back from the server as a placeholder.
    ///
    /// Before, none of this was done. A delete or rename made while the app was closed never reached the
    /// server, the store kept the old row, and this PC showed neither the old item nor (for a rename of a
    /// cloud-only file) a file that could be opened.
    ///
    /// An error (a folder that can't be read, the database) ends the look with nothing concluded.
    pub fn census(&self) -> anyhow::Result<()> {
        // The NTFS ids in the store are those of the folder they were written down in. Another folder at this
        // path (made anew, restored, on another drive): none of them counts.
        let root = root_identity(&self.root)?;
        if self.st().meta("root").as_deref() != Some(root.as_str()) {
            let st = self.st();
            st.clear_local_ids()?;
            st.set_meta("root", &root)?;
        }
        if !self.st().get("").is_some_and(|r| r.listed) {
            return Ok(()); // a new or lost database knows nothing to compare with
        }
        let seen = self.seen()?;
        let rows: Vec<Row> = self
            .st()
            .all()?
            .into_iter()
            .map(|i| Row { rel: i.e.path, id: i.e.id, is_dir: i.e.is_dir, listed: i.listed, local_id: i.local_id })
            .collect();
        let bl = self.block.current();
        let mut ids = Vec::new();
        for finding in crate::census::compare(&rows, &seen, &|rel, dir| bl.is_blocked(rel, dir)) {
            match finding {
                Finding::Here { rel, local_id } => ids.push((rel, local_id)),
                Finding::Moved { from, to } => {
                    logf!("renamed or moved while Cloud Sync was not running: {from} -> {to}");
                    let (source, target) = (self.local_of(&from), self.local_of(&to));
                    self.renames.lock().unwrap().insert(target.clone(), source.clone());
                    self.enqueue(Work::Rename { source, target });
                }
                Finding::Missing { rel, local_id } => {
                    let path = self.local_of(&rel);
                    let in_bin = match local_id {
                        Some(id) => self.place_of(id, &path)? == Some(Place::RecycleBin),
                        None => false,
                    };
                    if let (true, Some(id)) = (in_bin, local_id) {
                        logf!("sent to the Recycle Bin while Cloud Sync was not running: {rel}");
                        self.enqueue(Work::MovedOut { path, id, since: Instant::now() });
                    } else {
                        logf!("{rel}: not on this PC any more, and nothing shows that it was deleted here; it comes back from the server");
                        let st = self.st();
                        st.delete_tree(&rel)?;
                        st.relist(parent_of(&rel))?;
                    }
                }
            }
        }
        self.st().set_local_ids(&ids)?;
        Ok(())
    }

    /// Every item on the disk below the Cloud Sync folder, down through each folder that is filled here.
    fn seen(&self) -> std::io::Result<Vec<Seen>> {
        let mut out = Vec::new();
        let mut todo = vec![(self.root.clone(), String::new())];
        while let Some((dir, rel)) = todo.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let (path, child) = (entry.path(), join(&rel, &entry.file_name().to_string_lossy()));
                let one = || -> std::io::Result<Seen> {
                    let kind = entry.file_type()?;
                    if kind.is_symlink() {
                        return Ok(Seen { rel: child.clone(), is_dir: false, server_id: None, local_id: None, filled: false });
                    }
                    let ph = open_placeholder(&path)?;
                    let info = ph.info().map_err(std::io::Error::other)?;
                    let partial = ph.state().map_err(std::io::Error::other)?.is_some_and(|s| s.partial());
                    Ok(Seen {
                        rel: child.clone(),
                        is_dir: kind.is_dir(),
                        server_id: info.as_ref().map(|i| String::from_utf8_lossy(i.blob()).into_owned()),
                        local_id: info.as_ref().map(|i| i.file_id()),
                        filled: kind.is_dir() && !partial,
                    })
                };
                match one() {
                    Ok(s) => {
                        if s.filled {
                            todo.push((path, child));
                        }
                        out.push(s);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // removed while this ran
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(out)
    }

    // MARK: Server -> PC

    /// Checks the server for changes (cheap when nothing changed: one request).
    pub fn poll(&self) -> anyhow::Result<()> {
        let root = match self.dav.stat("") {
            Ok(r) => r,
            Err(e) => {
                self.net_error(&e);
                return Err(e.into());
            }
        };
        self.note_ok();
        let known = self.st().get("");
        let listed = known.as_ref().is_some_and(|k| k.listed);
        if listed && known.as_ref().is_some_and(|k| k.e.etag == root.etag) {
            self.status.last_poll.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
            return Ok(());
        }
        // (Ok(false): something could not be applied yet. The top folder is then not stored as checked, and the
        // next check lists it again.)
        if listed {
            self.poll_dir("")?;
        } else {
            // The store has no listed root although Windows may already have populated it (database new or
            // lost): Windows won't ask again, so without this no server change would ever show up.
            logf!("root not listed in the store; adopting what is here");
            self.adopt_folder("", 0)?;
        }
        self.status.last_poll.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        Ok(())
    }

    /// Applies what changed on the server in the folder `rel` and below. Ok(true): all of it is applied, and the
    /// folder is stored as checked (with the ETag of this listing). Ok(false): something has to be tried again
    /// (a file that is open, a placeholder that could not be made); the folder keeps its old ETag.
    ///
    /// The folders above must then keep theirs too. A check starts at the top and goes into a folder only when its
    /// ETag differs from the stored one. Before, a folder whose sub-folder had something left to try was stored
    /// as checked: the top looked unchanged at the next check, and the change that waited (the new version of a
    /// file that was open in a program) was not applied until something else changed on the server.
    fn poll_dir(&self, rel: &str) -> anyhow::Result<bool> {
        // What this PC knows, read BEFORE the server is asked: an item in it that the answer does not have was
        // on the server before the question and is gone now.
        //
        // Before, it was read after the answer. A file made here and uploaded while the answer was on its way
        // was then "known, and not in the listing": its local copy was removed as "deleted on the server".
        let mut known: HashMap<String, crate::store::Item> =
            self.st().children(rel).into_iter().map(|i| (i.e.path.clone(), i)).collect();
        let entries = self.dav.propfind(rel, 1)?;
        let me = entries.iter().find(|e| e.path == rel).cloned().context("folder missing in listing")?;
        let kids = self.visible(rel, &entries);
        let dir = self.local_of(rel);
        let mut recurse = Vec::new();
        let mut retry = false;
        for (k, name) in &kids {
            let local = dir.join(name);
            // (Not in what was read before the listing, but in the store now: uploaded by this PC meanwhile.)
            match known.remove(&k.path).or_else(|| self.st().get(&k.path)) {
                None => {
                    // Renamed on the server within this folder: rename the local copy instead of re-creating it.
                    let old = self.st().by_id(&k.id).filter(|o| o.e.path != k.path);
                    let old_local = old.as_ref().map(|o| self.local_of(&o.e.path));
                    if let (Some(o), Some(from)) = (old, old_local) {
                        // A rename that only changes letter case is one and the same local file on Windows.
                        let renamable = !local.exists() || crate::names::case_only_rename(&o.e.path, &k.path);
                        if from.exists() && renamable && fs::rename(&from, &local).is_ok() {
                            logf!("renamed locally (server): {} -> {}", o.e.path, k.path);
                            let st = self.st();
                            st.rename_tree(&o.e.path, &k.path)?;
                            st.upsert(k, None)?;
                            known.remove(&o.e.path);
                            continue;
                        }
                    }
                    // The local item of this name belongs to a known item whose name differs only in letter case
                    // and that is gone from the server (another client renamed it as delete + create). It is not
                    // this item: taken as "already here", this item had a row and no local copy once the old one
                    // was removed below, and the PC showed nothing in its place, for good. It gets its placeholder
                    // below ("Gone from the server"), when the old local item is removed.
                    if known.keys().any(|p| crate::names::case_only_rename(p, &k.path)) {
                        continue;
                    }
                    // A rename made on this PC that the server does not have yet has to do with this name: the
                    // item here may be the renamed one, not this item. It is decided at the next check.
                    //
                    // Before, the renamed item was taken for the server's item of that name. When the server then
                    // refused the rename (the name was taken), the store had this item with no copy of it here.
                    if self.rename_pending(&local) {
                        retry = true;
                        continue;
                    }
                    if !local.exists() {
                        if let Err(e) = create_info(k, name).create(&dir) {
                            // Not stored and the folder not marked as checked: tried again at the next check.
                            logf!("create placeholder {}: {e}", k.path);
                            retry = true;
                            continue;
                        }
                    } else if k.is_dir && folder_state(&local) == FolderState::Filled {
                        // A folder of this name is here with its content on this disk (kept from before the
                        // server deleted and got it again, or made here and synced), and the store has no row
                        // for it. Windows never asks for the list of such a folder: stored as it was before
                        // ("not listed"), nothing the server has in it ever showed up. It is taken over now.
                        match self.adopt_folder(&k.path, 0) {
                            Ok(true) => {}
                            Ok(false) => retry = true,
                            Err(e) if e.downcast_ref::<DavError>().is_some_and(|d| matches!(d, DavError::Unauthorized | DavError::Unreachable(_))) => return Err(e),
                            Err(e) => {
                                logf!("adopt {}: {e:#}", k.path);
                                retry = true;
                            }
                        }
                        continue;
                    } else if !k.is_dir && !is_placeholder(&local) {
                        // A plain local file of the same name that the server never had: not the server's file.
                        // Without a known ETag the upload creates it only if the name is free, else a conflict copy.
                        logf!("{}: a local file of that name exists; keeping both", k.path);
                        let mut unknown = k.clone();
                        unknown.etag.clear();
                        self.st().upsert(&unknown, Some(false))?;
                        self.enqueue(Work::Sync(local));
                        continue;
                    }
                    self.st().upsert(k, Some(false))?;
                }
                Some(old) => {
                    // The row as it is now, when the answer differs from the one read before it: an upload of
                    // this PC that landed in between is not taken for a change of the server.
                    let old = if old.e.etag != k.etag { self.st().get(&k.path).unwrap_or(old) } else { old };
                    if k.is_dir {
                        if old.e.etag != k.etag && old.listed {
                            recurse.push(k.path.clone());
                        }
                        if old.e.etag == k.etag || !old.listed {
                            self.st().upsert(k, None)?;
                        }
                    } else if old.e.etag != k.etag && !local.exists() {
                        // Not here (deleted on this PC, its delete still queued, or moved away): the old ETag stays,
                        // so a queued delete is refused if it would remove a version this PC never saw.
                    } else if old.e.etag != k.etag {
                        // One file that can't be refreshed (open, locked, an error of its own) must not stop the
                        // folder: the files after it, new ones included, were never created. It is retried next check.
                        match self.refresh_file(&local, k) {
                            Ok(true) => self.st().upsert(k, None)?,
                            Ok(false) => retry = true,
                            Err(e) => {
                                logf!("refresh {}: {e:#}", k.path);
                                retry = true;
                            }
                        }
                    }
                }
            }
        }
        // Gone from the server.
        for (path, old) in known {
            let local = self.local_of(&path);
            let bl = self.block.current();
            if bl.is_blocked(&path, old.e.is_dir) {
                continue;
            }
            // Renamed on this PC, and the server does not have the rename yet: the item is here under its new
            // name. Looked at again when the rename is done (its rows are under the new name then).
            //
            // Before, its rows were dropped here as "nothing left of it". The renamed item then had no row: a
            // file that was only in the cloud could not be opened any more, under a name the server never got.
            if self.rename_pending(&local) {
                retry = true;
                continue;
            }
            // Still the row that was read before the listing? If this PC changed it meanwhile (a rename that
            // went to the server, a new file under the old name), the listing says nothing about it: next check.
            if self.st().get(&path).is_none_or(|now| now.e.id != old.e.id || now.e.etag != old.e.etag) {
                retry = true;
                continue;
            }
            let mut removed = Vec::new();
            let outcome = crate::names::remove_gone(&mut Disk { only_cloud: false }, &local, &path, &|r, dir| bl.is_blocked(r, dir), &mut removed);
            if outcome == Gone::Failed {
                // What did go has no row any more; the rest keeps its rows and is looked at again.
                let st = self.st();
                for r in &removed {
                    st.delete_tree(r)?;
                }
                logf!("could not remove {path} (in use?); trying again at the next check");
                retry = true;
                continue;
            }
            // The server has nothing of it: no row of it stays. What was kept (a file made or edited here) uploads
            // on its own as a new file, into a folder that is made again; a file of the block list just stays.
            self.st().delete_tree(&path)?;
            if outcome == Gone::Kept {
                // (An item of the same name in another letter case then stays hidden, like any second name
                // Windows cannot show.)
                logf!("deleted on the server: {path}; {} of its items removed here, what is only on this PC stays", removed.len());
                continue;
            }
            logf!("removed locally (deleted on server): {path}");
            // The item the server has under the same name in another letter case (left out above) takes
            // its place now. Not stored when that fails: the next check takes it as new.
            if let Some((k, name)) = kids.iter().find(|(k, _)| crate::names::case_only_rename(&k.path, &path)) {
                match create_info(k, name).create(&dir) {
                    Ok(_) => self.st().upsert(k, Some(false))?,
                    Err(e) => {
                        logf!("create placeholder {}: {e}", k.path);
                        retry = true;
                    }
                }
            }
        }
        // A sub-folder that fails (listing refused, an error of its own) must not hide the others' changes: the rest
        // are still checked. Only a failure of the whole server ends it at once.
        let mut first_error = None;
        for r in recurse {
            match self.poll_dir(&r) {
                Ok(true) => {}
                Ok(false) => retry = true, // it keeps its old ETag, so this folder must keep its own too
                Err(e) => {
                    if e.downcast_ref::<crate::dav::DavError>().is_some_and(|d| matches!(d, crate::dav::DavError::Unauthorized | crate::dav::DavError::Unreachable(_))) {
                        return Err(e);
                    }
                    logf!("check {r}: {e:#}");
                    first_error.get_or_insert(e);
                }
            }
        }
        if let Some(e) = first_error {
            return Err(e); // this folder keeps its old ETag: listed again on the next check
        }
        if retry {
            return Ok(false); // same: not marked as checked
        }
        // Only now: a failure above retries this folder on the next check.
        self.st().upsert(&me, None)?;
        Ok(true)
    }

    /// The store has no row for this folder, but Windows may have filled it already. Creates the missing
    /// placeholders, takes over every folder that is already filled here as listed (so later changes inside it are
    /// found), and for files already here compares size and time with the server: a different one is refreshed,
    /// one that can't be is stored without an ETag, so it is never uploaded over the server's version.
    ///
    /// Ok(false): something in it, or below it, is left to do. The folder is then stored without an ETag, and the
    /// caller must see to it that the folders above are listed again too (see `poll_dir`).
    fn adopt_folder(&self, rel: &str, depth: usize) -> anyhow::Result<bool> {
        let entries = self.dav.propfind(rel, 1)?;
        let me = entries.iter().find(|e| e.path == rel).cloned().context("folder missing in listing")?;
        let dir = self.local_of(rel);
        let mut incomplete = false;
        for (k, name) in &self.visible(rel, &entries) {
            let local = dir.join(name);
            if !local.exists() {
                match create_info(k, name).create(&dir) {
                    Ok(_) => self.st().upsert(k, Some(false))?,
                    Err(e) => {
                        logf!("create placeholder {}: {e}", k.path);
                        incomplete = true;
                    }
                }
            } else if k.is_dir {
                let partial = open_placeholder(&local)
                    .ok()
                    .and_then(|p| p.state().ok().flatten())
                    .is_some_and(|s| s.partial());
                if partial || depth >= 64 {
                    self.st().upsert(k, Some(false))?;
                } else {
                    match self.adopt_folder(&k.path, depth + 1) {
                        Ok(true) => {}
                        Ok(false) => incomplete = true,
                        Err(e) => {
                            if e.downcast_ref::<DavError>().is_some_and(|d| matches!(d, DavError::Unauthorized | DavError::Unreachable(_))) {
                                return Err(e);
                            }
                            logf!("adopt {}: {e:#}", k.path);
                            self.st().upsert(k, Some(false))?;
                            incomplete = true;
                        }
                    }
                }
            } else {
                let same = fs::metadata(&local).ok().is_some_and(|m| {
                    let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
                    crate::names::same_version(m.len(), t.map_or(-1, |d| d.as_secs() as i64), k)
                });
                let mut row = k.clone();
                if !same {
                    match self.refresh_file(&local, k) {
                        Ok(true) => {}
                        _ => {
                            row.etag.clear();
                            incomplete = true;
                            if !is_placeholder(&local) {
                                self.enqueue(Work::Sync(local));
                            }
                        }
                    }
                }
                self.st().upsert(&row, Some(false))?;
            }
        }
        // What is here and not on the server (in no letter case, shown or not). With no row for it, nothing
        // says that it was ever in sync with this server, so only what holds no data goes: a placeholder of a
        // file that is only in the cloud, a folder placeholder with nothing in it. The server deleted those
        // while the store was lost; left here, they open with "not in sync with the cloud" for ever. A file
        // with data on this disk stays, whatever it is.
        let on_server: HashSet<String> =
            entries.iter().filter(|e| e.path != rel).map(|e| e.path.rsplit('/').next().unwrap_or("").to_lowercase()).collect();
        let bl = self.block.current();
        for c in fs::read_dir(&dir)?.flatten() {
            let name = c.file_name().to_string_lossy().into_owned();
            // (A rename that has not reached the server yet: the server has it under the old name.)
            if on_server.contains(&name.to_lowercase()) || self.rename_pending(&c.path()) {
                continue;
            }
            let child = join(rel, &name);
            // In the store by now, and not in the list: this PC sent it to the server after the list was made (a
            // folder made here, an empty file uploaded). It is not "gone from the server". This folder is listed
            // again at the next check, which decides with the list of then.
            if self.st().get(&child).is_some() {
                incomplete = true;
                continue;
            }
            let mut removed = Vec::new();
            let outcome = crate::names::remove_gone(&mut Disk { only_cloud: true }, &c.path(), &child, &|r, d| bl.is_blocked(r, d), &mut removed);
            if !removed.is_empty() {
                logf!("{child}: the server no longer has it; removed {} placeholder(s) that held no data", removed.len());
            }
            if outcome == Gone::Failed {
                incomplete = true;
            }
        }
        let mut me = me;
        if incomplete {
            me.etag.clear(); // the next check lists this folder again
        }
        self.st().upsert(&me, Some(true))?;
        Ok(!incomplete)
    }

    /// A file changed on the server: replace the local copy's metadata and drop its old contents.
    /// Returns false to retry later (file open, or local edits not uploaded yet).
    fn refresh_file(&self, local: &Path, e: &Entry) -> anyhow::Result<bool> {
        let info = open_placeholder(local)?.info()?;
        let Some(info) = info else { return Ok(false) };
        if !info.is_in_sync() || info.modified_data_size() != 0 {
            return Ok(false); // the upload will find the server copy changed and keep both
        }
        let pinned = info.pin_state() == PinState::Pinned;
        let t = FileTime::from_unix_time(e.mtime.max(0), 0).unwrap_or_default();
        let opened = Placeholder::options().exclusive().write_access().open(local);
        let Ok(mut ph) = opened else { return Ok(false) };
        let r = ph.update(
            UpdateOptions::default()
                .metadata(Metadata::file().size(e.size).written(t).changed(t))
                .blob(e.id.as_bytes())
                .mark_in_sync()
                .dehydrate(),
            None,
        );
        if let Err(err) = r {
            logf!("refresh {}: {err}", e.path);
            return Ok(false);
        }
        logf!("updated from server: {}", e.path);
        if pinned {
            self.enqueue(Work::Sync(local.to_owned()));
        }
        Ok(true)
    }

    // MARK: PC -> server

    fn ensure_remote_dir(&self, rel: &str) -> anyhow::Result<()> {
        if rel.is_empty() {
            return Ok(());
        }
        let mut cur = String::new();
        for part in rel.split('/') {
            cur = join(&cur, part);
            if self.st().get(&cur).is_some_and(|i| i.e.is_dir) {
                continue;
            }
            let created = match self.dav.mkcol(&cur) {
                Ok(()) => true,
                Err(DavError::Exists) => false,
                // The folder above is gone on the server though the store lists it.
                Err(DavError::Http(409)) if !parent_of(&cur).is_empty() => {
                    self.remake_remote_dir(parent_of(&cur))?;
                    match self.dav.mkcol(&cur) {
                        Ok(()) => true,
                        Err(DavError::Exists) => false,
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(e) => return Err(e.into()),
            };
            let e = self.dav.stat(&cur)?;
            ensure!(e.is_dir, "server has a file named {cur}");
            self.st().upsert(&e, created.then_some(true))?;
        }
        Ok(())
    }

    /// The server answered 409: a folder the store lists is gone there (another device deleted it and this PC
    /// has not checked since). Makes `rel` and each folder above it again where the server has none. Such a
    /// folder is stored without an ETag, so the next check of the server lists it: what it held before and the
    /// server no longer has is then removed here (its rows are still in the store).
    fn remake_remote_dir(&self, rel: &str) -> anyhow::Result<()> {
        let mut cur = String::new();
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            cur = join(&cur, part);
            match self.dav.stat(&cur) {
                Ok(e) => {
                    ensure!(e.is_dir, "server has a file named {cur}");
                    continue; // still there: its stored ETag stays as the last check left it
                }
                Err(DavError::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
            match self.dav.mkcol(&cur) {
                Ok(()) | Err(DavError::Exists) => {}
                Err(e) => return Err(e.into()),
            }
            let mut e = self.dav.stat(&cur)?;
            ensure!(e.is_dir, "server has a file named {cur}");
            e.etag.clear();
            self.st().upsert(&e, None)?;
            logf!("made again on the server: {cur}");
        }
        Ok(())
    }

    fn sync_path(&self, path: &Path) -> anyhow::Result<bool> {
        if self.rename_pending(path) {
            return Ok(false);
        }
        let md = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e.into()),
        };
        if md.file_type().is_symlink() {
            return Ok(true);
        }
        let path = canonical_path(path)?;
        let Ok(rel) = self.rel_of(&path) else { return Ok(true) };
        if !rel.is_empty() && self.block.current().is_blocked(&rel, md.is_dir()) {
            return Ok(true);
        }
        if md.is_dir() {
            self.sync_directory(&path, &rel).context("sync folder")?;
        } else if md.is_file() {
            self.upload(&path, &rel).context("upload")?;
            self.apply_pin_state(&path, &rel)?;
        }
        Ok(true)
    }

    fn sync_directory(&self, path: &Path, rel: &str) -> anyhow::Result<()> {
        if path == self.root {
            return Ok(());
        }
        let mut ph = open_placeholder(path)?;
        let info = ph.info()?;
        if !info.as_ref().is_some_and(|i| i.is_in_sync()) {
            self.ensure_remote_dir(rel)?;
            if info.is_none() {
                let e = self.dav.stat(rel)?;
                ph.convert_to_placeholder(ConvertOptions::default().blob(e.id.as_bytes().to_vec()), None)?;
            }
            ph.mark_in_sync(true, None)?;
            // The folder's row is the one `ensure_remote_dir` left: a folder this PC made on the server is
            // listed (it was empty), a known one keeps the ETag of its last listing.
            //
            // Before, the row was written here as "listed" with the ETag the server has right now, in every
            // case. A folder made here under a name the server already had (made on another device at the same
            // time) then counted as listed though its server content was never fetched, and never was. And a
            // known folder got the server's newest ETag without being listed: a change another device made in it
            // since the last check was skipped until the next change.
            if !self.st().get(rel).is_some_and(|i| i.listed) && folder_state(path) != FolderState::Partial {
                // The server had this folder already and this PC has never listed it: take it over now. When
                // something in it is left to do, the folders above are listed again at the next check, down to it.
                if !self.adopt_folder(rel, 0)? {
                    self.st().relist(parent_of(rel))?;
                }
            }
            self.note_local_id(rel, &ph);
            logf!("folder synced: {rel}");
        }
        // "Always keep on this device" on a folder: fill in its contents and keep them downloaded.
        if info.as_ref().is_some_and(|i| i.pin_state() == PinState::Pinned) {
            if !self.st().get(rel).is_some_and(|i| i.listed) {
                self.populate(rel)?;
            }
            for c in fs::read_dir(path)? {
                let c = c?.path();
                if let Ok(mut p) = open_placeholder(&c) {
                    if p.info().ok().flatten().is_some_and(|i| i.pin_state() != PinState::Pinned) {
                        let _ = p.mark_pin(PinState::Pinned, PinOptions::default());
                    }
                }
                self.enqueue(Work::Sync(c));
            }
        }
        Ok(())
    }

    fn upload(&self, path: &Path, rel: &str) -> anyhow::Result<()> {
        // Appends can leave InSync set with modified data: either one means "upload".
        if open_placeholder(path)?.info()?.is_some_and(|i| i.is_in_sync() && i.modified_data_size() == 0) {
            return Ok(());
        }
        // Refuse an active writer and block new writers while uploading; keep it until marked in sync.
        let mut source = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(path)?;
        if self.rename_pending(path) {
            return Ok(());
        }
        let mut ph = open_placeholder(path)?;
        let info = ph.info()?;
        if info.as_ref().is_some_and(|i| i.is_in_sync() && i.modified_data_size() == 0) {
            return Ok(());
        }
        let known = self.st().get(rel);
        let md = source.metadata()?;
        let size = md.len();
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // Renamed or moved, content untouched: nothing to send. Windows takes a file out of "in sync" when its
        // name changes. It is the server's file (its id), no byte of it was written since, and size and time are
        // the ones of the version this PC knows.
        //
        // Before, such a file was uploaded again. For a file that was only in the cloud that meant: download all
        // of it, then upload all of it, for a rename (seen on the Windows runner).
        if let (Some(i), Some(k)) = (info.as_ref(), known.as_ref()) {
            let same_file = i.blob() == k.e.id.as_bytes() && !k.e.etag.is_empty();
            if same_file && i.modified_data_size() == 0 && crate::names::same_version(size, mtime, &k.e) {
                ph.mark_in_sync(true, None)?;
                return Ok(());
            }
        }
        let _busy = Counter::new(&self.status.uploading);
        self.ensure_remote_dir(parent_of(rel))?;
        let based_on = dav::based_on(info.as_ref().map(|i| i.blob()), known.as_ref().map(|k| &k.e));
        let usn = source.usn()?;
        let conflict = match self.send(rel, &mut source, size, mtime, based_on.as_deref()) {
            // 409: the folder of the file is gone on the server (deleted by another device) while the store
            // still lists it. It is made again and the file is sent once more.
            //
            // Before, only the first request was looked at for this. An edit of a known file gets 412 first
            // (the file is gone too), and the request after it got the 409 with nobody to handle it: the edit
            // was tried again every 30 seconds and never reached the server. And the answer to a 409 was to
            // forget every row of the folder, which left its other placeholders here for good.
            Err(e) if e.downcast_ref::<DavError>().is_some_and(|d| matches!(d, DavError::Http(409))) && !parent_of(rel).is_empty() => {
                logf!("{rel}: the server has no folder {} any more; making it again", parent_of(rel));
                self.remake_remote_dir(parent_of(rel))?;
                self.send(rel, &mut source, size, mtime, based_on.as_deref())?
            }
            r => r?,
        };
        self.note_ok();
        ensure!(source.usn()? == usn, "file changed during upload");
        let mut e = self.dav.stat(rel)?;
        if info.is_none() {
            ph.convert_to_placeholder(ConvertOptions::default().blob(e.id.as_bytes().to_vec()), None)?;
        } else if info.as_ref().is_some_and(|i| i.blob() != e.id.as_bytes()) {
            ph.update(UpdateOptions::default().blob(e.id.as_bytes()), None)?;
        }
        if conflict {
            e.etag.clear(); // next check replaces the local copy with the server version
        }
        // The row first: when it can't be written, the file stays "not in sync" and this upload is tried again
        // (the server then has it already, which is seen by size and time). The other way round, the file
        // counted as done with the old version in the store, and the next check took the upload for a change
        // of the server.
        self.st().upsert(&e, None)?;
        ph.mark_in_sync(true, None)?;
        self.note_local_id(rel, &ph);
        drop(source);
        logf!("uploaded {rel} ({size} bytes)");
        Ok(())
    }

    /// Writes down the NTFS id of an item's local copy (see `census`). Not vital: without it, an item removed
    /// while the app is closed comes back from the server instead of being deleted there.
    fn note_local_id(&self, rel: &str, ph: &Placeholder) {
        if let Ok(Some(info)) = ph.info() {
            if let Err(e) = self.st().set_local_id(rel, info.file_id()) {
                logf!("id of {rel} not written down: {e}");
            }
        }
    }

    /// Sends the file to the server. `based_on`: the version it may replace (None: only if the name is free).
    /// Ok(true): the server had another version, so this PC's went up beside it as a conflict copy.
    fn send(&self, rel: &str, source: &mut File, size: u64, mtime: i64, based_on: Option<&str>) -> anyhow::Result<bool> {
        let sent = match self.dav.put(rel, source, size, mtime, based_on.map_or(Pre::Create, Pre::Match)) {
            Err(DavError::Precondition) => match self.dav.stat(rel) {
                // Deleted on the server meanwhile: the edit wins, as a new file.
                Err(DavError::NotFound) => self.dav.put(rel, source, size, mtime, Pre::Create),
                // An earlier try of this very upload landed (a later step failed, so the version this
                // retry is based on is stale): nothing to send, the server's ETag is adopted by the caller.
                Ok(cur) if dav::is_same_upload(&cur, size, mtime) => {
                    logf!("{rel}: already on the server from an earlier try (same size and time); not a conflict");
                    Ok(())
                }
                // Changed on both sides (or a new file whose name the server has): keep the server
                // version, save this one next to it.
                Ok(_) => {
                    let c = self.put_conflict_copy(rel, source, size, mtime)?;
                    logf!("conflict: {rel} changed on the server too; this PC's version saved as {c}");
                    return Ok(true);
                }
                Err(e) => Err(e),
            },
            r => r,
        };
        match sent {
            Ok(()) => Ok(false),
            Err(e) => {
                self.net_error(&e);
                Err(e.into())
            }
        }
    }

    /// Uploads this PC's version under a free conflict name (create only: never over another file).
    fn put_conflict_copy(&self, rel: &str, source: &mut File, size: u64, mtime: i64) -> anyhow::Result<String> {
        for n in 1..=20 {
            let c = conflict_name(rel, n);
            match self.dav.put(&c, source, size, mtime, Pre::Create) {
                Ok(()) => return Ok(c),
                Err(DavError::Precondition) => continue,
                Err(e) => {
                    self.net_error(&e);
                    return Err(e.into());
                }
            }
        }
        anyhow::bail!("no free name for a conflict copy of {rel}")
    }

    /// "Always keep on this device" -> download; "Free up space" -> drop the local copy.
    fn apply_pin_state(&self, path: &Path, rel: &str) -> anyhow::Result<()> {
        let len = match fs::metadata(path) {
            Ok(m) if m.is_file() => m.len(),
            _ => return Ok(()),
        };
        let mut ph = open_placeholder(path)?;
        let Some(info) = ph.info()? else { return Ok(()) };
        match info.pin_state() {
            PinState::Pinned if info.on_disk_data_size() < len as i64 => {
                ph.hydrate(..).context("download pinned file")?;
                logf!("downloaded (always keep): {rel}");
            }
            PinState::Unpinned if info.on_disk_data_size() > 0 && info.is_in_sync() && info.modified_data_size() == 0 => {
                let server_size = self.st().get(rel).map(|i| i.e.size);
                ensure!(server_size == Some(len), "server size differs; not freeing space");
                drop(ph);
                let f = fs::OpenOptions::new().access_mode(0).share_mode(0).open(path)?;
                f.dehydrate(..).context("free up space")?;
                logf!("freed up space: {rel}");
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_change(&self, w: &Work) -> anyhow::Result<bool> {
        match w {
            Work::DeleteFile(path) => {
                let rel = self.rel_of(path).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                // Never the item whose own placeholder is at its place right now (put back, or the row is that
                // of an item that was moved here since).
                if self.is_here(path, &rel) {
                    logf!("{rel}: it is here; not deleted on the server");
                    return Ok(true);
                }
                self.delete_remote(&rel)?;
            }
            Work::DeleteDirectory { path, id } => {
                // Directories have no close callback: wait for deleting handles, then check the original ID.
                match open_by_id(&self.root, *id, false) {
                    Ok(_) => return Ok(true), // still there (undeleted): keep the server folder
                    Err(e) if e.raw_os_error() == Some(32) => return Ok(false),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(87) => {}
                    Err(e) => return Err(e.into()),
                }
                let rel = self.rel_of(path).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                self.delete_remote(&rel)?;
            }
            Work::Rename { source, target } => {
                let from = self.rel_of(source).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                let to = self.rel_of(target).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                let moved = match self.move_remote(&from, &to, target)? {
                    Moved::Refused(why) => return self.undo_rename(source, target, &from, &to, &why),
                    moved => moved,
                };
                // The rows first: when they can't be moved, this change is tried again (the server then answers
                // "not found", which is taken as done), and reads still go to the old name until then.
                {
                    let st = self.st();
                    let known = st.get(&from).is_some();
                    st.rename_tree(&from, &to)?;
                    // The store has the item and the server has it no more: another device deleted it. The folder
                    // it is in now is listed again at the next check, which removes here what the server no
                    // longer has.
                    //
                    // Before, only a check of the folder it came from saw that, and the item was not there any
                    // more. Moved to another folder, it stayed for good: shown as in sync, not on the server,
                    // and not to be opened when it was only in the cloud.
                    if known && moved == Moved::NotThere {
                        st.relist(parent_of(&to))?;
                    }
                }
                self.renames.lock().unwrap().remove(target);
                self.replaced.lock().unwrap().remove(target);
                self.enqueue(Work::Sync(target.clone()));
            }
            Work::MovedOut { path, id, since } => {
                if self.place_of(*id, path)? == Some(Place::Same) {
                    // Not gone yet (Windows downloads a cloud-only file before it lets it leave), or not gone
                    // after all (the move failed, or the item was put back).
                    let idle = chrono::Utc::now().timestamp() - self.status.last_fetch.load(Ordering::Relaxed);
                    let busy = self.status.downloading.load(Ordering::Relaxed) > 0 || idle < MOVE_OUT_WAIT.as_secs() as i64;
                    if since.elapsed() < MOVE_OUT_WAIT || busy {
                        return Ok(false);
                    }
                    logf!("{}: it did not leave the folder; the server keeps it", path.display());
                    return Ok(true);
                }
                if fs::symlink_metadata(path).is_ok() {
                    return Ok(true); // another item has its place now: that one is synced as what it is
                }
                let rel = self.rel_of(path).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                logf!("moved out of Cloud Sync: {rel}");
                self.delete_remote(&rel)?;
            }
            Work::Sync(_) => unreachable!(),
        }
        Ok(true)
    }

    /// The placeholder of the server item that the store has at `rel` is at `path` on this PC right now.
    fn is_here(&self, path: &Path, rel: &str) -> bool {
        let Some(row) = self.st().get(rel) else { return false };
        open_placeholder(path).ok().and_then(|p| p.info().ok().flatten()).is_some_and(|i| i.blob() == row.e.id.as_bytes())
    }

    /// Windows is about to rename an item (NTFS id `moving`) to `target`. When a file of the server is at that
    /// place, the rename puts the item in its place ("Replace"): written down for `delete_replaced`. Windows
    /// tells nothing more about the file that was there.
    fn note_replaced(&self, target: &Path, moving: i64) {
        let mut replaced = self.replaced.lock().unwrap();
        replaced.remove(target);
        if !fs::symlink_metadata(target).is_ok_and(|m| m.is_file()) {
            return; // nothing there (an ordinary rename), or a folder
        }
        let Some(info) = open_placeholder(target).ok().and_then(|p| p.info().ok().flatten()) else { return };
        if info.file_id() == moving {
            return; // a rename in letter case only: the item at the new name is the item itself
        }
        let server_id = String::from_utf8_lossy(info.blob()).into_owned();
        replaced.insert(target.to_owned(), Replaced { server_id, local_id: info.file_id() });
    }

    /// Tells the server about a rename or move made on this PC. `Moved::Refused`: the server refuses it and will
    /// each time (`undo_rename`). Err: to be tried again.
    fn move_remote(&self, from: &str, to: &str, target: &Path) -> anyhow::Result<Moved> {
        const NOT_ALLOWED: &str = "the server does not allow it";
        const NAME_TAKEN: &str = "the server has another item of that name";
        if let Err(e) = self.ensure_remote_dir(parent_of(to)) {
            return match e.downcast_ref::<DavError>() {
                Some(DavError::Forbidden) => Ok(Moved::Refused(NOT_ALLOWED.into())),
                _ => Err(e),
            };
        }
        let fail = |e: DavError| -> anyhow::Result<Moved> {
            self.net_error(&e);
            Err(e.into())
        };
        match self.dav.mv(from, to) {
            Ok(()) => logf!("moved on server: {from} -> {to}"),
            // Never uploaded, or gone on the server (deleted by another device): nothing to move.
            Err(DavError::NotFound) => return Ok(Moved::NotThere),
            Err(DavError::Forbidden) => return Ok(Moved::Refused(NOT_ALLOWED.into())),
            Err(DavError::Precondition) => {
                match self.dav.stat(from) {
                    Ok(_) => {}
                    Err(DavError::NotFound) => return Ok(Moved::NotThere),
                    Err(e) => return fail(e),
                }
                // The server has an item under the new name.
                if !self.delete_replaced(to, target)? {
                    return Ok(Moved::Refused(NAME_TAKEN.into()));
                }
                match self.dav.mv(from, to) {
                    Ok(()) => logf!("moved on server: {from} -> {to}"),
                    Err(DavError::NotFound) => return Ok(Moved::NotThere),
                    Err(DavError::Forbidden) => return Ok(Moved::Refused(NOT_ALLOWED.into())),
                    Err(DavError::Precondition) => return Ok(Moved::Refused(NAME_TAKEN.into())),
                    Err(e) => return fail(e),
                }
            }
            Err(e) => return fail(e),
        }
        Ok(Moved::Done)
    }

    /// The server has an item under the name `to`, the new name of an item that was renamed or moved on this PC.
    /// When the rename took the place of a file that was here (a file moved over a file: "Replace"), the server
    /// still has that file under the name. It is deleted there, if all of this holds: Windows said before the
    /// rename that the file was at the place (`note_replaced`), the store has it there, that local file is no
    /// more (not renamed away, not in the Recycle Bin), and the server has the version this PC knew (If-Match).
    /// Ok(true): deleted, the move can be asked for again. Ok(false): the rename is refused.
    ///
    /// Before, a file moved over another file was never moved on the server: the request was refused each time
    /// ("the name is taken") and tried again without end.
    fn delete_replaced(&self, to: &str, target: &Path) -> anyhow::Result<bool> {
        let Some(old) = self.replaced.lock().unwrap().get(target).cloned() else { return Ok(false) };
        let Some(row) = self.st().get(to) else { return Ok(false) };
        if row.e.is_dir || row.e.id != old.server_id || row.e.etag.is_empty() {
            return Ok(false);
        }
        if path_of_id(&self.root, old.local_id)?.is_some() {
            return Ok(false); // that file still is somewhere: nothing took its place
        }
        match self.dav.delete(to, Some(&row.e.etag)) {
            Ok(()) | Err(DavError::NotFound) => {
                logf!("replaced on this PC by another file: {to}; the file that was there is deleted on the server");
                self.st().delete_tree(to)?;
                Ok(true)
            }
            // Changed on the server since this PC saw it, or no right to delete it: it stays.
            Err(DavError::Precondition) | Err(DavError::Forbidden) => Ok(false),
            Err(e) => {
                self.net_error(&e);
                Err(e.into())
            }
        }
    }

    /// The server refuses a rename or move made on this PC, and will each time: no right to it, or another
    /// device has put an item under the new name. The item gets its old name and place back here. What the
    /// server has under the new name shows up at the next check.
    ///
    /// Before, the rename was asked for again without end. While it waited the item could not be renamed or
    /// deleted here ("in use"), its edits were not uploaded, and no later delete or rename made on this PC
    /// reached the server.
    fn undo_rename(&self, source: &Path, target: &Path, from: &str, to: &str, why: &str) -> anyhow::Result<bool> {
        let here = fs::symlink_metadata(target).is_ok();
        if here {
            // Never over an item that has the old name by now: then this fails and is tried again later.
            move_no_replace(target, source).with_context(|| format!("rename refused ({why}); putting {to} back as {from}"))?;
            logf!("rename refused ({why}): {to} is {from} again");
        } else {
            // Not at the new place any more. The server has the item where it was: it comes back from there.
            logf!("rename refused ({why}): {to} is not here any more; {from} comes back from the server");
            self.st().delete_tree(from)?;
        }
        {
            // Nothing of the server is at the new name on this PC now: no row says so, and the folders are
            // listed again at the next check.
            let st = self.st();
            st.delete_tree(to)?;
            st.relist(parent_of(to))?;
            st.relist(parent_of(from))?;
        }
        self.renames.lock().unwrap().remove(target);
        self.replaced.lock().unwrap().remove(target);
        if here {
            self.enqueue(Work::Sync(source.to_owned()));
        }
        Ok(true)
    }

    /// Where the item with the NTFS id `id`, which was at `was`, is now. None: the file is gone.
    fn place_of(&self, id: i64, was: &Path) -> std::io::Result<Option<Place>> {
        Ok(path_of_id(&self.root, id)?
            .map(|now| crate::names::place(&self.root.to_string_lossy(), &was.to_string_lossy(), &now.to_string_lossy())))
    }

    /// A file or folder deleted on this PC. A file goes with If-Match (the version this PC has). A folder
    /// goes without (Nextcloud answers 412 to any If-Match on a folder), and only when everything the
    /// server has in it, at every level, is known here as it is. Otherwise the deletion is refused and the
    /// item comes back here from the server.
    fn delete_remote(&self, rel: &str) -> anyhow::Result<()> {
        ensure!(!rel.is_empty(), "never delete the account root");
        let known = self.st().get(rel);
        let Some(known) = known else {
            self.st().delete_tree(rel)?; // never on the server as far as this PC knows
            return Ok(());
        };
        if self.block.current().is_blocked(rel, known.e.is_dir) {
            return Ok(());
        }
        let refused = if known.e.is_dir {
            self.folder_delete_refusal(rel, &known.e.id)?
        } else if known.e.etag.is_empty() {
            // E.g. right after a conflict: the server's version was never on this PC.
            Some("this PC doesn't have the server's version".to_string())
        } else {
            None
        };
        let refused = match refused {
            Some(why) => Some(why),
            None => {
                let if_match = Some(known.e.etag.as_str()).filter(|_| !known.e.is_dir);
                match self.dav.delete(rel, if_match) {
                    Ok(()) | Err(DavError::NotFound) => None,
                    Err(DavError::Precondition) => Some("changed on the server since this PC saw it".to_string()),
                    // No right to delete it (an item shared without that right). Before, the delete was asked for
                    // again without end, and the item stayed away from this PC though the server kept it.
                    Err(DavError::Forbidden) => Some("the server does not allow it".to_string()),
                    Err(e) => {
                        self.net_error(&e);
                        return Err(e.into());
                    }
                }
            }
        };
        if let Some(why) = refused {
            return self.restore_from_server(rel, &why);
        }
        logf!("deleted on server: {rel}");
        self.st().delete_tree(rel)?;
        Ok(())
    }

    /// Why the folder `rel` (file id `id`) must not be deleted on the server, or None.
    fn folder_delete_refusal(&self, rel: &str, id: &str) -> anyhow::Result<Option<String>> {
        let tree = match dav::list_by_levels(rel, id, dav::MAX_TREE_FOLDERS, |d| self.dav.propfind(d, 1)) {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(Some("it changed on the server while it was listed, or is too big to check".into())),
            Err(DavError::NotFound) => return Ok(None), // already gone: the DELETE answers 404
            Err(e) => {
                self.net_error(&e);
                return Err(e.into());
            }
        };
        let unknown = |tree: &[Entry]| {
            let st = self.st();
            dav::unknown_below(tree, rel, |p| st.get(p).map(|i| i.e))
        };
        let Some(first) = unknown(&tree) else { return Ok(None) };
        // A folder this PC never opened has no rows for what the server has in it. Record those items
        // (only in folders never opened here), then check once more against a fresh listing: anything
        // that is still unknown or changed since is another device's and refuses the deletion.
        let unseen = {
            let st = self.st();
            dav::unseen_below(&tree, rel, |p| st.get(p).map(|i| i.listed))
        };
        if unseen.is_empty() {
            return Ok(Some(format!("the server has an item in it this PC doesn't have as it is: {first}")));
        }
        logf!("{rel}: never opened on this PC; recording its {} server items before the deletion check", unseen.len());
        {
            let st = self.st();
            for e in &unseen {
                st.upsert(e, Some(false))?;
            }
        }
        let tree = match dav::list_by_levels(rel, id, dav::MAX_TREE_FOLDERS, |d| self.dav.propfind(d, 1)) {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(Some("it changed on the server while it was listed, or is too big to check".into())),
            Err(DavError::NotFound) => return Ok(None),
            Err(e) => {
                self.net_error(&e);
                return Err(e.into());
            }
        };
        Ok(unknown(&tree).map(|u| {
            logf!("{rel}: still not safe to delete after recording: {u}");
            format!("the server has an item in it this PC doesn't have as it is: {u}")
        }))
    }

    /// A refused deletion: the server's item comes back here as a placeholder (a folder unlisted, so its
    /// current contents are fetched when it is opened).
    fn restore_from_server(&self, rel: &str, why: &str) -> anyhow::Result<()> {
        logf!("deletion refused, kept on the server ({why}): {rel}");
        let e = match self.dav.stat(rel) {
            Ok(e) => e,
            Err(DavError::NotFound) => {
                self.st().delete_tree(rel)?;
                return Ok(());
            }
            Err(e) => {
                self.net_error(&e);
                return Err(e.into());
            }
        };
        let local = self.local_of(rel);
        // Another file has its place on this PC by now (saved after the delete). The row must not say that this
        // PC has the server's version: the new file would then be uploaded over it. Without an ETag it goes up
        // only if the name is free, else beside the server's version as a conflict copy.
        //
        // Before, a program that saves by "delete, then write anew" overwrote the version another device had
        // saved meanwhile: the delete was refused (rightly), and the new file then replaced that version.
        let mut row = e.clone();
        if !e.is_dir && fs::symlink_metadata(&local).is_ok() {
            row.etag.clear();
        }
        {
            let st = self.st();
            st.delete_tree(rel)?;
            st.upsert(&row, Some(false))?;
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        match local.parent() {
            Some(dir) if dir.is_dir() && !local.exists() => match create_info(&e, name).create(dir) {
                Ok(_) => logf!("restored from the server: {rel}"),
                Err(err) => logf!("restore {rel}: {err}"),
            },
            // Its folder is gone too: that folder's own deletion is refused and restored.
            _ => {}
        }
        Ok(())
    }
}

fn conflict_name(rel: &str, n: u32) -> String {
    let stamp = chrono::Local::now().format("%Y-%m-%d %H%M");
    let pc = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into());
    let tag = if n > 1 { format!("conflict {pc} {stamp} {n}") } else { format!("conflict {pc} {stamp}") };
    let (parent, name) = (parent_of(rel), rel.rsplit('/').next().unwrap_or(rel));
    join(parent, &crate::names::conflict_file_name(name, &tag))
}

/// The folder on this disk, as `names::remove_gone` sees it.
struct Disk {
    /// Only a placeholder that holds no data on this disk counts as "the server's copy" (see `adopt_folder`).
    only_cloud: bool,
}

impl crate::names::LocalTree for Disk {
    fn kind(&self, path: &Path) -> std::io::Result<Option<LocalKind>> {
        let md = match fs::symlink_metadata(path) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let is_link = md.file_type().is_symlink(); // a link: never followed, never removed
        let held = match is_link {
            true => None,
            false => open_placeholder(path)?.info().map_err(std::io::Error::other)?.map(|i| crate::names::Held {
                in_sync: i.is_in_sync(),
                modified: i.modified_data_size(),
                on_disk: i.on_disk_data_size(),
                len: md.len(),
            }),
        };
        Ok(Some(crate::names::local_kind(is_link, md.is_dir(), held, self.only_cloud)))
    }

    fn children(&self, path: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
        fs::read_dir(path)?.map(|e| e.map(|e| e.file_name())).collect()
    }

    fn remove_file(&mut self, path: &Path) -> std::io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_folder(&mut self, path: &Path) -> std::io::Result<()> {
        fs::remove_dir(path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderState {
    /// A placeholder Windows has not filled yet: it asks for the list when the folder is opened.
    Partial,
    /// A placeholder with its content on this disk: Windows does not ask for its list again.
    Filled,
    /// A folder made here that is no placeholder yet (or one that can't be read).
    Plain,
}

fn folder_state(path: &Path) -> FolderState {
    let Ok(ph) = open_placeholder(path) else { return FolderState::Plain };
    match ph.state().ok().flatten() {
        Some(s) if s.partial() => FolderState::Partial,
        _ if ph.info().ok().flatten().is_some() => FolderState::Filled,
        _ => FolderState::Plain,
    }
}

/// The local item is a Cloud Files placeholder (a plain file or folder is not).
fn is_placeholder(path: &Path) -> bool {
    open_placeholder(path).ok().and_then(|p| p.info().ok()).is_some_and(|i| i.is_some())
}

/// Renames or moves `from` to `to` (same drive). Fails when an item has the name `to`: nothing is ever replaced.
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS},
    };
    // (With `\\?\` in front, a path may be longer than 260 characters.)
    let wide = |p: &Path| -> Vec<u16> {
        let w: Vec<u16> = p.as_os_str().encode_wide().collect();
        let has = |prefix: &str| w.len() >= prefix.len() && prefix.encode_utf16().zip(&w).all(|(x, y)| x == *y);
        let mut out: Vec<u16> = match (has(r"\\?\"), has(r"\\")) {
            (true, _) => w.clone(),
            (false, true) => r"\\?\UNC".encode_utf16().chain(w[1..].iter().copied()).collect(),
            (false, false) => r"\\?\".encode_utf16().chain(w.iter().copied()).collect(),
        };
        out.push(0);
        out
    };
    let (a, b) = (wide(from), wide(to));
    unsafe { MoveFileExW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr()), MOVE_FILE_FLAGS(0)) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xffff))
}

fn open_by_id(root: &Path, id: i64, share_delete: bool) -> std::io::Result<File> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::Storage::FileSystem::*;
    let volume = fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(root)?;
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: id },
    };
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | if share_delete { FILE_SHARE_DELETE } else { FILE_SHARE_MODE(0) };
    let handle = unsafe {
        OpenFileById(
            HANDLE(volume.as_raw_handle()),
            &descriptor,
            0,
            share,
            None,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    }
    .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

/// The drive and the folder itself: the volume's serial number and the folder's NTFS id. Another folder at the
/// same path (made anew, restored, on another drive) has another one.
fn root_identity(root: &Path) -> std::io::Result<String> {
    use windows::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let dir = fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(root)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(dir.as_raw_handle()), &mut info) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
    Ok(format!("{:08x}:{:08x}{:08x}", info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
}

/// The path of the file with the NTFS id `id` on the drive of `root`. None: there is no such file any more.
fn path_of_id(root: &Path, id: i64) -> std::io::Result<Option<PathBuf>> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED};
    let file = match open_by_id(root, id, true) {
        Ok(f) => f,
        // 87 (invalid parameter) is what Windows answers for an id that no file has any more.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(87) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut buf = vec![0u16; 1024];
    loop {
        let n = unsafe { GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buf, FILE_NAME_NORMALIZED) } as usize;
        if n == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n < buf.len() {
            return Ok(Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))));
        }
        buf.resize(n + 1, 0); // too small: `n` is the size it needs
    }
}

// MARK: - Worker (uploads, deletes, renames; retried until they work)

pub fn start_worker(core: Arc<Core>) {
    let (tx, rx) = mpsc::channel();
    *core.tx.lock().unwrap() = Some(tx);
    thread::Builder::new().name("worker".into()).spawn(move || run_worker(core, rx)).unwrap();
}

/// Runs until the engine's sender is dropped (`Core::stop_worker`).
fn run_worker(core: Arc<Core>, rx: Receiver<Work>) {
    let interval = Duration::from_millis(500);
    let mut pending: HashSet<PathBuf> = HashSet::new();
    // Deletes, renames and items moved out. A failed one is tried again after 2 s, 4 s, 8 s, 16 s, then every
    // 30 s, and holds back only the changes that have to do with the same item (queue.rs).
    let mut changes: Changes<Work> = Changes::new();
    let mut errors: HashMap<PathBuf, (String, Instant)> = HashMap::new();
    let mut next = Instant::now() + interval;
    loop {
        let w = match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(w) => Some(w),
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => None,
        };
        for w in w.into_iter().chain(rx.try_iter().take(4096)) {
            match w {
                Work::Sync(p) => {
                    pending.insert(p);
                }
                c => {
                    let paths = c.paths();
                    changes.push(c, &paths, Instant::now());
                }
            }
        }
        if Instant::now() < next {
            continue;
        }
        core.status.queued.store(pending.len() + changes.len(), Ordering::Relaxed);
        // Name changes first, each in its order with the changes it has to do with.
        let news = changes.round(&Instant::now, |c| {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| core.apply_change(c)))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error (see the log)")));
            match r {
                Ok(true) => Tried::Done,
                Ok(false) => Tried::NotYet,
                Err(e) => Tried::Failed {
                    why: format!("{e:#}"),
                    // The server as a whole (no connection, sign-in refused): every other change would fail too.
                    server_down: e.downcast_ref::<DavError>().is_some_and(|d| matches!(d, DavError::Unreachable(_) | DavError::Unauthorized)),
                },
            }
        });
        for (change, why) in news {
            logf!("{change}: {why}; will retry");
            *core.status.last_error.lock().unwrap() = Some(why);
        }
        for path in std::mem::take(&mut pending) {
            if changes.works().any(|c| c.touches(&path)) {
                pending.insert(path);
                continue;
            }
            // Back off a failing path (30 s) instead of hammering the server.
            if errors.get(&path).is_some_and(|(_, t)| t.elapsed() < Duration::from_secs(30)) {
                pending.insert(path);
                continue;
            }
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| core.sync_path(&path)))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error (see the log)")));
            match r {
                Ok(true) => {
                    errors.remove(&path);
                }
                Ok(false) => {
                    pending.insert(path);
                }
                Err(e) => {
                    let m = format!("{e:#}");
                    if errors.get(&path).map(|x| &x.0) != Some(&m) {
                        logf!("sync {}: {m}; will retry", path.display());
                        *core.status.last_error.lock().unwrap() = Some(m.clone());
                    }
                    errors.insert(path.clone(), (m, Instant::now()));
                    pending.insert(path);
                }
            }
        }
        core.status.queued.store(pending.len() + changes.len(), Ordering::Relaxed);
        if pending.is_empty() && changes.is_empty() {
            *core.status.last_error.lock().unwrap() = None;
        }
        next = Instant::now() + interval;
    }
}

// MARK: - Poller (server changes every 60 s, or right away for "Sync now")

pub fn start_poller(core: Arc<Core>) -> Sender<()> {
    let (tx, rx) = mpsc::channel::<()>();
    thread::Builder::new()
        .name("poller".into())
        .spawn(move || loop {
            // A panic in one check must not end the poller for good (no server change would show up again).
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| core.poll()))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error while checking the server (see the log)")));
            match r {
                Ok(()) => *core.status.poll_error.lock().unwrap_or_else(|e| e.into_inner()) = None,
                Err(e) => {
                    logf!("check failed: {e:#}");
                    *core.status.poll_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{e:#}"));
                }
            }
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        })
        .unwrap();
    tx
}

// MARK: - Cloud Files callbacks

pub struct Filter {
    pub core: Arc<Core>,
    deleting_dirs: Mutex<HashSet<i64>>,
}

impl Filter {
    pub fn new(core: Arc<Core>) -> Filter {
        Filter { core, deleting_dirs: Mutex::default() }
    }

    fn check_path(&self, path: &Path) -> CResult<()> {
        match self.core.rel_of(path) {
            Ok(r) if !r.is_empty() => Ok(()),
            _ => Err(CloudErrorKind::InvalidRequest),
        }
    }
}

impl SyncFilter for Filter {
    /// A file was opened: download the requested bytes.
    fn fetch_data(&self, request: Request, ticket: ticket::FetchData, info: info::FetchData) -> CResult<()> {
        let core = &self.core;
        let rel = core.source_rel(&request.path())?;
        let range = info.required_file_range();
        let size = request.file_size();
        let _busy = Counter::new(&core.status.downloading);
        core.status.last_fetch.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        let mut buf: Vec<u8> = Vec::with_capacity(TRANSFER_CHUNK);
        let mut buf_start = range.start;
        let total_len = range.end - range.start;
        let result = core.dav.get_range(&rel, range.start, range.end, size, |data, _off| {
            buf.extend_from_slice(data);
            while buf.len() >= TRANSFER_CHUNK {
                ticket.write_at(&buf[..TRANSFER_CHUNK], buf_start)?;
                buf.drain(..TRANSFER_CHUNK);
                buf_start += TRANSFER_CHUNK as u64;
                let _ = ticket.report_progress(total_len, buf_start - range.start);
            }
            Ok(())
        });
        core.status.last_fetch.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        match result {
            Ok(_) => {
                if !buf.is_empty() {
                    ticket.write_at(&buf, buf_start).map_err(cloud_error)?;
                }
                core.note_ok();
                // The file is on this disk now, so the Delete key sends it to the Recycle Bin: its NTFS id is
                // written down for `census`.
                let _ = core.st().set_local_id(&rel, request.file_id());
                logf!("downloaded {rel} [{}..{}]", range.start, range.end);
                Ok(())
            }
            Err(e) => {
                logf!("download {rel}: {e:#}");
                if e.downcast_ref::<crate::dav::SizeMismatch>().is_some() {
                    return Err(CloudErrorKind::NotInSync); // the next server check refreshes it
                }
                Err(match e.downcast_ref::<DavError>() {
                    Some(d) => core.net_error(d),
                    None => CloudErrorKind::Unsuccessful,
                })
            }
        }
    }

    /// A folder was opened for the first time: list it on the server and create its placeholders.
    fn fetch_placeholders(
        &self,
        request: Request,
        ticket: ticket::FetchPlaceholders,
        _info: info::FetchPlaceholders,
    ) -> CResult<()> {
        let core = &self.core;
        let client = request.path();
        let rel = core.rel_of(&client)?;
        let src = core.source_rel(&client)?;
        let entries = core.dav.propfind(&src, 1).map_err(|e| {
            logf!("list {src}: {e}");
            core.net_error(&e)
        })?;
        core.note_ok();
        let kids = core.visible(&src, &entries);
        if src == rel {
            let st = core.st();
            // A row that can't be written fails the listing: Windows asks again when the folder is opened again.
            // Before, the folder was filled here but not known as listed, and no later change of the server
            // inside it ever showed up.
            if let Some(me) = entries.iter().find(|e| e.path == rel) {
                st.upsert(me, Some(true)).map_err(cloud_error)?;
                st.set_local_id(&rel, request.file_id()).map_err(cloud_error)?;
            }
            for (k, _) in &kids {
                st.upsert(k, None).map_err(cloud_error)?;
            }
        }
        let mut placeholders = Vec::new();
        for (k, name) in &kids {
            if client.join(name).try_exists().map_err(cloud_error)? {
                continue;
            }
            placeholders.push(create_info(k, name));
        }
        ticket.pass_with_placeholders(&mut placeholders).map_err(cloud_error)?;
        logf!("listed {} ({} items)", if rel.is_empty() { "/" } else { &rel }, placeholders.len());
        Ok(())
    }

    fn delete(&self, request: Request, ticket: ticket::Delete, info: info::Delete) -> CResult<()> {
        if !info.is_undelete() {
            let path = request.path();
            self.check_path(&path)?;
            if self.core.rename_pending(&path) {
                return Err(CloudErrorKind::InUse);
            }
        }
        if info.is_directory() {
            let mut d = self.deleting_dirs.lock().unwrap();
            if info.is_undelete() {
                d.remove(&request.file_id());
            } else {
                d.insert(request.file_id());
            }
        }
        let r = ticket.pass().map_err(cloud_error);
        if r.is_err() {
            self.deleting_dirs.lock().unwrap().remove(&request.file_id());
        }
        r
    }

    fn deleted(&self, request: Request, _info: info::Deleted) {
        // Only folders: files are handled when their deleting handle closes.
        if self.deleting_dirs.lock().unwrap().remove(&request.file_id()) {
            self.core.enqueue(Work::DeleteDirectory { path: request.path(), id: request.file_id() });
        }
    }

    fn rename(&self, request: Request, ticket: ticket::Rename, info: info::Rename) -> CResult<()> {
        let source = request.path();
        let target = info.target_path();
        self.check_path(&source)?;
        if self.core.rename_pending(&source) || self.core.rename_pending(&target) {
            return Err(CloudErrorKind::InUse);
        }
        match (info.source_in_scope(), info.target_in_scope()) {
            (true, true) => {
                self.check_path(&target)?;
                self.core.note_replaced(&target, request.file_id());
            }
            // Out of Cloud Sync: to the Recycle Bin (what the Delete key does to a file that is on this disk), or
            // to another folder of the drive. Windows sends no "renamed" after it, so it is taken up here, and
            // the worker removes the server's copy once the item has really left (`Work::MovedOut`).
            //
            // Before, nothing was done: the server kept the item, the store kept its row, and this PC never
            // showed it again. A file the user deleted stayed on the server and on every other device.
            (true, false) => {
                let (id, since) = (request.file_id(), Instant::now());
                ticket.pass().map_err(cloud_error)?;
                self.core.enqueue(Work::MovedOut { path: source, id, since });
                return Ok(());
            }
            (false, true) => return Err(CloudErrorKind::NotSupported),
            (false, false) => return Err(CloudErrorKind::InvalidRequest),
        }
        ticket.pass().map_err(cloud_error)
    }

    fn renamed(&self, request: Request, info: info::Renamed) {
        let source = info.source_path();
        let target = request.path();
        if self.check_path(&source).is_err() || self.check_path(&target).is_err() {
            return;
        }
        self.core.renames.lock().unwrap().insert(target.clone(), source.clone());
        self.core.enqueue(Work::Rename { source, target });
    }

    /// Windows wants to free up space: allow it when the server still has this exact file.
    fn dehydrate(&self, request: Request, ticket: ticket::Dehydrate, _info: info::Dehydrate) -> CResult<()> {
        let rel = self.core.source_rel(&request.path())?;
        let size = self.core.st().get(&rel).map(|i| i.e.size);
        if size != Some(request.file_size()) {
            return Err(CloudErrorKind::NotInSync);
        }
        ticket.pass().map_err(cloud_error)
    }

    fn closed(&self, request: Request, info: info::Closed) {
        self.core.enqueue(if info.deleted() { Work::DeleteFile(request.path()) } else { Work::Sync(request.path()) });
    }

    /// Local changes (writes, new files, pin/unpin): queue them; scan folders that are fully here.
    fn state_changed(&self, event: StateWatchEvent) {
        match event {
            StateWatchEvent::Changed(mut paths) => {
                let mut seen = HashSet::new();
                while let Some(path) = paths.pop() {
                    if !seen.insert(path.clone()) {
                        continue;
                    }
                    let Ok(md) = fs::symlink_metadata(&path) else { continue };
                    if md.file_type().is_symlink() {
                        continue;
                    }
                    self.core.enqueue(Work::Sync(path.clone()));
                    if md.is_dir() {
                        // Never list a folder that is still only in the cloud: that would download its listing.
                        let partial = open_placeholder(&path)
                            .ok()
                            .and_then(|p| p.state().ok().flatten())
                            .is_some_and(|s| s.partial());
                        if partial {
                            continue;
                        }
                        if let Ok(it) = fs::read_dir(&path) {
                            paths.extend(it.flatten().map(|e| e.path()));
                        }
                    }
                }
            }
            StateWatchEvent::Stopped(e) => {
                logf!("folder watcher stopped: {e}; restart Cloud Sync to resume uploads");
                *self.core.status.last_error.lock().unwrap() = Some("Restart Cloud Sync to resume uploads".into());
            }
        }
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod on_this_pc;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names() {
        assert!(windows_name_ok("a.txt"));
        assert!(!windows_name_ok("Reach Earn Platform Website "));
        assert!(!windows_name_ok("a:b"));
        assert!(!windows_name_ok("CON.txt"));
        assert!(conflict_name("a/b.txt", 1).starts_with("a/b (conflict "));
        assert!(conflict_name("a/b.txt", 2).ends_with(" 2).txt"));
    }
}
