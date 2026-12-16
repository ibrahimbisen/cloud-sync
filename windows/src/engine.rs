//! The sync engine: Windows Cloud Files callbacks (placeholders, download on open, delete, rename,
//! "Free up space"), a worker that uploads local changes, and a poller that applies server changes.
//! Modeled on the cloud-filter crate's SFTP example, with Nextcloud WebDAV as the backing store.

use std::{
    collections::{HashMap, HashSet, VecDeque},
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
    store::{join, parent_of, Store},
};

/// Data handed to Windows per write: a multiple of 4 KiB.
const TRANSFER_CHUNK: usize = 1024 * 1024;

// MARK: - Status (read by the tray)

#[derive(Default)]
pub struct Status {
    pub uploading: AtomicUsize,
    pub downloading: AtomicUsize,
    pub queued: AtomicUsize,
    pub offline: AtomicBool,
    pub auth_failed: AtomicBool,
    pub last_poll: AtomicI64,
    pub skipped_names: AtomicUsize,
    pub last_error: Mutex<Option<String>>,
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
    /// new local path -> old local path, until the server MOVE succeeded.
    renames: Mutex<HashMap<PathBuf, PathBuf>>,
    tx: Mutex<Option<Sender<Work>>>,
}

#[derive(Debug)]
pub enum Work {
    Sync(PathBuf),
    DeleteFile(PathBuf),
    DeleteDirectory { path: PathBuf, id: i64 },
    Rename { source: PathBuf, target: PathBuf },
}

impl Work {
    fn touches(&self, path: &Path) -> bool {
        match self {
            Work::Sync(_) => false,
            Work::DeleteFile(s) | Work::DeleteDirectory { path: s, .. } => path.starts_with(s),
            Work::Rename { source, target } => path.starts_with(source) || path.starts_with(target),
        }
    }
}

fn cloud_error(e: impl std::fmt::Display) -> CloudErrorKind {
    logf!("error: {e}");
    CloudErrorKind::Unsuccessful
}

/// Windows can't show these names (the Mac and the server can): skip them and count them.
pub fn windows_name_ok(name: &str) -> bool {
    if name.is_empty() || name.ends_with(' ') || name.ends_with('.') {
        return false;
    }
    if name.chars().any(|c| (c as u32) < 32 || "<>:\"/\\|?*".contains(c)) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
        "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    !RESERVED.contains(&stem.as_str())
}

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
            renames: Mutex::default(),
            tx: Mutex::default(),
        })
    }

    pub fn enqueue(&self, w: Work) {
        if let Some(tx) = self.tx.lock().unwrap().as_ref() {
            let _ = tx.send(w);
        }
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

    /// Children Windows can show: not blocked, a legal name, no name differing only in case.
    fn visible(&self, dir_rel: &str, entries: &[Entry]) -> Vec<(Entry, String)> {
        let bl = self.block.current();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut skipped = 0;
        for e in entries {
            if e.path == dir_rel || parent_of(&e.path) != dir_rel {
                continue;
            }
            let name = e.path.rsplit('/').next().unwrap_or("").to_string();
            if bl.is_blocked(&e.path, e.is_dir) {
                continue;
            }
            if !windows_name_ok(&name) || !seen.insert(name.to_lowercase()) {
                skipped += 1;
                logf!("skipped (name not allowed on Windows): {}", e.path);
                continue;
            }
            out.push((e.clone(), name));
        }
        if skipped > 0 {
            self.status.skipped_names.fetch_add(skipped, Ordering::Relaxed);
        }
        out
    }

    /// Creates placeholders for a folder's server children (outside a fetch_placeholders callback).
    fn populate(&self, rel: &str) -> anyhow::Result<()> {
        let entries = self.dav.propfind(rel, 1)?;
        let dir = self.local_of(rel);
        let kids = self.visible(rel, &entries);
        {
            let st = self.store.lock().unwrap();
            if let Some(me) = entries.iter().find(|e| e.path == rel) {
                st.upsert(me, Some(true));
            }
            for (k, _) in &kids {
                st.upsert(k, None);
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
        let known = self.store.lock().unwrap().get("");
        let listed = known.as_ref().is_some_and(|k| k.listed);
        if listed && known.as_ref().is_some_and(|k| k.e.etag == root.etag) {
            self.status.last_poll.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
            return Ok(());
        }
        if listed {
            self.poll_dir("")?;
        }
        self.status.last_poll.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        Ok(())
    }

    fn poll_dir(&self, rel: &str) -> anyhow::Result<()> {
        let entries = self.dav.propfind(rel, 1)?;
        let me = entries.iter().find(|e| e.path == rel).cloned().context("folder missing in listing")?;
        let kids = self.visible(rel, &entries);
        let mut known: HashMap<String, crate::store::Item> = self
            .store
            .lock()
            .unwrap()
            .children(rel)
            .into_iter()
            .map(|i| (i.e.path.clone(), i))
            .collect();
        let dir = self.local_of(rel);
        let mut recurse = Vec::new();
        let mut retry = false;
        for (k, name) in &kids {
            let local = dir.join(name);
            match known.remove(&k.path) {
                None => {
                    // Renamed on the server within this folder: rename the local copy instead of re-creating it.
                    let old = self.store.lock().unwrap().by_id(&k.id).filter(|o| o.e.path != k.path);
                    let old_local = old.as_ref().map(|o| self.local_of(&o.e.path));
                    if let (Some(o), Some(from)) = (old, old_local) {
                        if from.exists() && !local.exists() && fs::rename(&from, &local).is_ok() {
                            logf!("renamed locally (server): {} -> {}", o.e.path, k.path);
                            let st = self.store.lock().unwrap();
                            st.rename_tree(&o.e.path, &k.path);
                            st.upsert(k, None);
                            known.remove(&o.e.path);
                            continue;
                        }
                    }
                    if !local.exists() {
                        if let Err(e) = create_info(k, name).create(&dir) {
                            logf!("create placeholder {}: {e}", k.path);
                            continue;
                        }
                    }
                    self.store.lock().unwrap().upsert(k, Some(false));
                }
                Some(old) => {
                    if k.is_dir {
                        if old.e.etag != k.etag && old.listed {
                            recurse.push(k.path.clone());
                        }
                        if old.e.etag == k.etag || !old.listed {
                            self.store.lock().unwrap().upsert(k, None);
                        }
                    } else if old.e.etag != k.etag {
                        // One file that can't be refreshed (open, locked, an error of its own) must not stop the
                        // folder: the files after it, new ones included, were never created. It is retried next check.
                        match self.refresh_file(&local, k) {
                            Ok(true) => self.store.lock().unwrap().upsert(k, None),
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
            if self.block.current().is_blocked(&path, old.e.is_dir) {
                continue;
            }
            if remove_local_if_clean(&local) {
                logf!("removed locally (deleted on server): {path}");
                self.store.lock().unwrap().delete_tree(&path);
            }
        }
        // A sub-folder that fails (listing refused, an error of its own) must not hide the others' changes: the rest
        // are still checked. Only a failure of the whole server ends it at once.
        let mut first_error = None;
        for r in recurse {
            if let Err(e) = self.poll_dir(&r) {
                if e.downcast_ref::<crate::dav::DavError>().is_some_and(|d| matches!(d, crate::dav::DavError::Unauthorized | crate::dav::DavError::Unreachable(_))) {
                    return Err(e);
                }
                logf!("check {r}: {e:#}");
                first_error.get_or_insert(e);
            }
        }
        if let Some(e) = first_error {
            return Err(e); // this folder keeps its old ETag: listed again on the next check
        }
        if retry {
            return Ok(()); // same: not marked as checked
        }
        // Only now: a failure above retries this folder on the next check.
        self.store.lock().unwrap().upsert(&me, None);
        Ok(())
    }

    /// A file changed on the server: replace the local copy's metadata and drop its old contents.
    /// Returns false to retry later (file open, or local edits not uploaded yet).
    fn refresh_file(&self, local: &Path, e: &Entry) -> anyhow::Result<bool> {
        if !local.exists() {
            return Ok(true);
        }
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
            if self.store.lock().unwrap().get(&cur).is_some_and(|i| i.e.is_dir) {
                continue;
            }
            let created = match self.dav.mkcol(&cur) {
                Ok(()) => true,
                Err(DavError::Exists) => false,
                Err(e) => return Err(e.into()),
            };
            let e = self.dav.stat(&cur)?;
            ensure!(e.is_dir, "server has a file named {cur}");
            self.store.lock().unwrap().upsert(&e, created.then_some(true));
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
            let e = self.dav.stat(rel)?;
            if info.is_none() {
                ph.convert_to_placeholder(ConvertOptions::default().blob(e.id.as_bytes().to_vec()), None)?;
            }
            ph.mark_in_sync(true, None)?;
            self.store.lock().unwrap().upsert(&e, Some(true));
            logf!("folder synced: {rel}");
        }
        // "Always keep on this device" on a folder: fill in its contents and keep them downloaded.
        if info.as_ref().is_some_and(|i| i.pin_state() == PinState::Pinned) {
            if !self.store.lock().unwrap().get(rel).is_some_and(|i| i.listed) {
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
        let _busy = Counter::new(&self.status.uploading);
        self.ensure_remote_dir(parent_of(rel))?;
        let known = self.store.lock().unwrap().get(rel);
        let based_on = dav::based_on(info.as_ref().map(|i| i.blob()), known.as_ref().map(|k| &k.e));
        let md = source.metadata()?;
        let size = md.len();
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let usn = source.usn()?;
        let mut conflict = false;
        let pre = based_on.as_deref().map_or(Pre::Create, Pre::Match);
        match self.dav.put(rel, &mut source, size, mtime, pre) {
            Ok(()) => {}
            Err(DavError::Precondition) => match self.dav.stat(rel) {
                // Deleted on the server meanwhile: the edit wins, as a new file.
                Err(DavError::NotFound) => self.dav.put(rel, &mut source, size, mtime, Pre::Create)?,
                // An earlier try of this very upload landed (a later step failed, so the version this
                // retry is based on is stale): nothing to send, the server's ETag is adopted below.
                Ok(cur) if dav::is_same_upload(&cur, size, mtime) => {
                    logf!("{rel}: already on the server from an earlier try (same size and time); not a conflict");
                }
                // Changed on both sides (or a new file whose name the server has): keep the server
                // version, save this one next to it.
                Ok(_) => {
                    let c = self.put_conflict_copy(rel, &mut source, size, mtime)?;
                    logf!("conflict: {rel} changed on the server too; this PC's version saved as {c}");
                    conflict = true;
                }
                Err(e) => {
                    self.net_error(&e);
                    return Err(e.into());
                }
            },
            Err(e) => {
                self.net_error(&e);
                return Err(e.into());
            }
        }
        self.note_ok();
        ensure!(source.usn()? == usn, "file changed during upload");
        let mut e = self.dav.stat(rel)?;
        if info.is_none() {
            ph.convert_to_placeholder(ConvertOptions::default().blob(e.id.as_bytes().to_vec()), None)?;
        } else if info.as_ref().is_some_and(|i| i.blob() != e.id.as_bytes()) {
            ph.update(UpdateOptions::default().blob(e.id.as_bytes()), None)?;
        }
        ph.mark_in_sync(true, None)?;
        if conflict {
            e.etag.clear(); // next check replaces the local copy with the server version
        }
        self.store.lock().unwrap().upsert(&e, None);
        drop(source);
        logf!("uploaded {rel} ({size} bytes)");
        Ok(())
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
                let server_size = self.store.lock().unwrap().get(rel).map(|i| i.e.size);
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
                let mut renames = self.renames.lock().unwrap();
                let from = self.rel_of(source).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                let to = self.rel_of(target).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                self.ensure_remote_dir(parent_of(&to))?;
                match self.dav.mv(&from, &to) {
                    Ok(()) => logf!("moved on server: {from} -> {to}"),
                    // Never uploaded, or already moved (a server rename applied here): nothing to do.
                    Err(DavError::NotFound) => {}
                    Err(DavError::Precondition) if matches!(self.dav.stat(&from), Err(DavError::NotFound)) => {}
                    Err(e) => return Err(e.into()),
                }
                renames.remove(target);
                drop(renames);
                self.store.lock().unwrap().rename_tree(&from, &to);
                self.enqueue(Work::Sync(target.clone()));
            }
            Work::Sync(_) => unreachable!(),
        }
        Ok(true)
    }

    /// A file or folder deleted on this PC. A file goes with If-Match (the version this PC has). A folder
    /// goes without (Nextcloud answers 412 to any If-Match on a folder), and only when everything the
    /// server has in it, at every level, is known here as it is. Otherwise the deletion is refused and the
    /// item comes back here from the server.
    fn delete_remote(&self, rel: &str) -> anyhow::Result<()> {
        ensure!(!rel.is_empty(), "never delete the account root");
        let known = self.store.lock().unwrap().get(rel);
        let Some(known) = known else {
            self.store.lock().unwrap().delete_tree(rel); // never on the server as far as this PC knows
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
        self.store.lock().unwrap().delete_tree(rel);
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
            let st = self.store.lock().unwrap();
            dav::unknown_below(tree, rel, |p| st.get(p).map(|i| i.e))
        };
        let Some(first) = unknown(&tree) else { return Ok(None) };
        // A folder this PC never opened has no rows for what the server has in it. Record those items
        // (only in folders never opened here), then check once more against a fresh listing: anything
        // that is still unknown or changed since is another device's and refuses the deletion.
        let unseen = {
            let st = self.store.lock().unwrap();
            dav::unseen_below(&tree, rel, |p| st.get(p).map(|i| i.listed))
        };
        if unseen.is_empty() {
            return Ok(Some(format!("the server has an item in it this PC doesn't have as it is: {first}")));
        }
        logf!("{rel}: never opened on this PC; recording its {} server items before the deletion check", unseen.len());
        {
            let st = self.store.lock().unwrap();
            for e in &unseen {
                st.upsert(e, Some(false));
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
                self.store.lock().unwrap().delete_tree(rel);
                return Ok(());
            }
            Err(e) => {
                self.net_error(&e);
                return Err(e.into());
            }
        };
        {
            let st = self.store.lock().unwrap();
            st.delete_tree(rel);
            st.upsert(&e, Some(false));
        }
        let local = self.local_of(rel);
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
    let new = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({tag}).{ext}"),
        _ => format!("{name} ({tag})"),
    };
    join(parent, &new)
}

/// Deletes a local file or folder only when nothing in it has unsynced edits.
fn remove_local_if_clean(path: &Path) -> bool {
    fn clean(p: &Path) -> bool {
        let Ok(md) = fs::symlink_metadata(p) else { return true };
        if md.is_dir() {
            match fs::read_dir(p) {
                Ok(it) => it.flatten().all(|c| clean(&c.path())),
                Err(_) => false,
            }
        } else {
            open_placeholder(p)
                .ok()
                .and_then(|ph| ph.info().ok().flatten())
                .is_some_and(|i| i.is_in_sync() && i.modified_data_size() == 0)
        }
    }
    let Ok(md) = fs::symlink_metadata(path) else { return true };
    if !clean(path) {
        return false;
    }
    let r = if md.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    r.is_ok()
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

// MARK: - Worker (uploads, deletes, renames; retried until they work)

pub fn start_worker(core: Arc<Core>) {
    let (tx, rx) = mpsc::channel();
    *core.tx.lock().unwrap() = Some(tx);
    thread::Builder::new().name("worker".into()).spawn(move || run_worker(core, rx)).unwrap();
}

fn run_worker(core: Arc<Core>, rx: Receiver<Work>) {
    let interval = Duration::from_millis(500);
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut changes: VecDeque<Work> = VecDeque::new();
    let mut errors: HashMap<PathBuf, (String, Instant)> = HashMap::new();
    let mut change_error: Option<String> = None;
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
                c => changes.push_back(c),
            }
        }
        if Instant::now() < next {
            continue;
        }
        core.status.queued.store(pending.len() + changes.len(), Ordering::Relaxed);
        // Name changes first, in order; a failed one stays at the front and is retried.
        while let Some(c) = changes.front() {
            match core.apply_change(c) {
                Ok(true) => {
                    changes.pop_front();
                    change_error = None;
                }
                Ok(false) => break,
                Err(e) => {
                    let m = format!("{e:#}");
                    if change_error.as_ref() != Some(&m) {
                        logf!("{c:?}: {m}; will retry");
                        *core.status.last_error.lock().unwrap() = Some(m.clone());
                        change_error = Some(m);
                    }
                    break;
                }
            }
        }
        for path in std::mem::take(&mut pending) {
            if changes.iter().any(|c| c.touches(&path)) {
                pending.insert(path);
                continue;
            }
            // Back off a failing path (30 s) instead of hammering the server.
            if errors.get(&path).is_some_and(|(_, t)| t.elapsed() < Duration::from_secs(30)) {
                pending.insert(path);
                continue;
            }
            match core.sync_path(&path) {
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
            if let Err(e) = core.poll() {
                logf!("check failed: {e:#}");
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
        match result {
            Ok(_) => {
                if !buf.is_empty() {
                    ticket.write_at(&buf, buf_start).map_err(cloud_error)?;
                }
                core.note_ok();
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
            let st = core.store.lock().unwrap();
            if let Some(me) = entries.iter().find(|e| e.path == rel) {
                st.upsert(me, Some(true));
            }
            for (k, _) in &kids {
                st.upsert(k, None);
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
            (true, true) => self.check_path(&target)?,
            (true, false) => {} // moved out of Cloud Sync: the server copy stays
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
        let size = self.core.store.lock().unwrap().get(&rel).map(|i| i.e.size);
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
