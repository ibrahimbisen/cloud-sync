//! The sync engine: Windows Cloud Files callbacks (placeholders, download on open, delete, rename,
//! "Free up space"), a worker that uploads local changes, and a poller that applies server changes.
//! Modeled on the cloud-filter crate's SFTP example, with Nextcloud WebDAV as the backing store.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::{self, File},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Condvar, Mutex, RwLock,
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
    Storage::FileSystem::{
        FileDispositionInfoEx, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ATTRIBUTE_READONLY, FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, WRITE_DAC,
    },
};

use crate::{
    plain::{plain, Refused},
    blocklist::{BlocklistStore, Blocks},
    dav::{self, Dav, DavError, Entry, Pre, Sending, Walk},
    feed::{self, Did, Feed, Problem},
    lanes::{Job, Lane, Lanes, Outcome, Stamp, Todo, DOWNLOADS_AT_ONCE, LARGE_UPLOADS_AT_ONCE, UPLOADS_AT_ONCE},
    logf,
    census::{Finding, Row, Seen},
    names::{mass_delete_reason, Gone, LocalKind, Place, Removals, REMOVALS_DAY},
    prefs,
    progress::{Transfers, Way},
    queue::{Changes, Tried},
    store::{join, parent_of, CopyNote, Noted, Store},
};

/// Data handed to Windows per write: a multiple of 4 KiB.
const TRANSFER_CHUNK: usize = 1024 * 1024;

/// How long an item that Windows let leave the folder may still be at its place with no download running,
/// before it counts as "did not leave after all".
const MOVE_OUT_WAIT: Duration = Duration::from_secs(15);

/// How long the delete of a file that was just saved here waits for the program to write it again (see `stand_in_gone`).
const SAVE_WAIT: Duration = Duration::from_secs(10);

/// For so long after a file came back from the server in the place of a deleted one, what is written there counts as made
/// without knowledge of it (see `Core::upload`).
const RESTORED_WAIT: Duration = Duration::from_secs(60);

/// In the store: "1" while deletions of the server wait for the user's answer. They go on waiting after a restart.
const HELD: &str = "removals_held";

/// In the store: the lines that count, or did since they were last dealt with (`blocklist::Blocks::ever`).
const BLOCKED: &str = "blocked";
/// In the store: "1" when they were written down with `[` and `\` as they count now (see `blocklist::as_they_were`).
const BLOCKED_SETS: &str = "blocked_sets";

/// In the store: the name of the account's owner, as the server shows it.
const OWNER: &str = "display_name";

/// A file of this size or more is only sent when the account may write there: the server is asked first.
const ASK_FIRST: u64 = 4 * 1024 * 1024;

/// So long the worker itself looks through a folder that is to be deleted. What takes longer goes on beside it, and other
/// changes and uploads do not wait for it.
const WALK_HERE: Duration = Duration::from_millis(300);
/// So many of them go on beside it at the same time.
const WALKS_AT_ONCE: usize = 2;

/// In the store, before the id of a folder that is being deleted: the ETag that it had when what is in it was written down.
const DELETING: &str = "deleting:";

/// In the store, with the server's id of an item: the NTFS ids of what was here as that item, and whose delete was refused
/// (`Core::refused_before`).
const REFUSED: &str = "refused:";

/// So long after a delete Windows has to tell that the file was closed (see `Core::send_unclosed`).
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// So many folders are listed at most to find a file that another device has renamed or moved. (It goes on as if the file were
/// deleted there then: what was changed here goes up as a new file, and nothing is lost.)
const FILE_SEARCH: usize = 200;

/// So long the names in a folder of the server are known (or 20 times as long as the answer took): see `Core::twin_there`.
const NAMES_FOR: Duration = if cfg!(test) { Duration::from_secs(3) } else { Duration::from_secs(20) };

/// So long it counts where a folder was found on the server.
const FOUND_FOR: Duration = Duration::from_secs(10);

/// Up to this size a file is read in one go and sent from memory. A larger one is read while it is sent (see `dav::Source`).
const IN_MEMORY: u64 = 16 * 1024 * 1024;

/// So long a delete, a rename or the first look into a folder waits for the look at the start (see `connect`). Windows gives
/// up after 60 seconds.
const LOOK_WAIT: Duration = Duration::from_secs(40);

/// How many waiting changes the window lists.
const MOST_SHOWN: usize = 20;

// MARK: - Status (read by the tray)

#[derive(Default)]
pub struct Status {
    pub uploading: AtomicUsize,
    pub downloading: AtomicUsize,
    /// Changes that wait: looked at, and not on the server yet (or, for a file to keep here, not downloaded yet).
    pub queued: AtomicUsize,
    /// Items that are still to be looked at. Most of them turn out to have nothing to send.
    pub checking: AtomicUsize,
    pub offline: AtomicBool,
    pub auth_failed: AtomicBool,
    pub last_poll: AtomicI64,
    /// When a download for Windows last started or ended (Unix seconds).
    pub last_fetch: AtomicI64,
    pub skipped_names: AtomicUsize,
    pub last_error: Mutex<Option<String>>,
    /// Why the last check of the server failed (None = it worked): shown in the tray.
    pub poll_error: Mutex<Option<String>>,
    /// How many items the server says are deleted, and that are kept here until the user agrees (0: none). See
    /// `Core::may_remove`.
    pub held_removals: AtomicUsize,
    /// Jobs, checks of the server and looks through the folder that run now. (An update waits for them.)
    pub working: AtomicUsize,
    /// When a program last asked for a file or the list of a folder, or got it (Unix seconds).
    pub last_asked: AtomicI64,
}

/// A program asks Windows, and Windows this app, for a file or a list.
struct Asked<'a>(&'a Status);
impl<'a> Asked<'a> {
    fn new(s: &'a Status) -> Self {
        s.last_asked.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        Asked(s)
    }
}
impl Drop for Asked<'_> {
    fn drop(&mut self) {
        self.0.last_asked.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
    }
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

/// One of the places for a big upload, taken until this is dropped.
struct LargePlace<'a>(&'a AtomicUsize);
impl<'a> LargePlace<'a> {
    fn take(n: &'a AtomicUsize) -> Option<Self> {
        let before = n.fetch_add(1, Ordering::SeqCst);
        let place = LargePlace(n); // (given back at once when there was none left)
        (before < LARGE_UPLOADS_AT_ONCE).then_some(place)
    }
}
impl Drop for LargePlace<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A place in the engine at which a test can let something happen (a save by the user, a panic).
#[cfg(not(test))]
#[inline(always)]
fn moment(_point: &str, _rel: &str) {}

#[cfg(test)]
fn moment(point: &str, rel: &str) {
    let what = {
        let mut m = MOMENTS.lock().unwrap_or_else(|e| e.into_inner());
        m.iter().position(|(p, r, _)| *p == point && r == rel).map(|i| m.remove(i).2)
    };
    if let Some(what) = what {
        what();
    }
}

/// Not 0: Windows refuses the next new start of a download (tests only).
#[cfg(test)]
static REFUSED_RESTARTS: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
fn restart_is_refused() -> bool {
    REFUSED_RESTARTS.swap(0, Ordering::SeqCst) > 0
}

#[cfg(not(test))]
#[inline(always)]
fn restart_is_refused() -> bool {
    false
}

/// (point, server path or file name, what happens there, once)
#[cfg(test)]
type Moment = (&'static str, String, Box<dyn FnOnce() + Send>);
#[cfg(test)]
static MOMENTS: Mutex<Vec<Moment>> = Mutex::new(Vec::new());

// MARK: - Core

/// See `Core::unclosed`.
struct Unclosed {
    path: PathBuf,
    /// The server's.
    id: String,
    since: Instant,
    sent: bool,
}

pub struct Core {
    pub root: PathBuf,
    pub dav: Dav,
    pub store: Mutex<Store>,
    block: BlocklistStore,
    pub status: Status,
    /// Server paths Windows can't show (counted once each, not once per listing).
    skipped: Mutex<BTreeSet<String>>,
    /// Links that were found here: nothing is synced through them.
    links: Mutex<BTreeSet<String>>,
    /// Items of the server that got a name here that is not synced (see `stays_here`), by that name.
    only_here: Mutex<BTreeSet<String>>,
    /// Renames whose item is being downloaded first (see `stays_here`), by their step.
    fetching: Mutex<HashMap<u64, Fetching>>,
    /// The files that the last search on the server came across (see `find_file`), and when.
    files_there: Mutex<Option<(Instant, HashMap<String, String>)>>,
    /// What a folder of the server has in it: when that was asked and how long the answer took, and the names. See `twin_there`.
    names_there: Mutex<HashMap<String, (Instant, Duration, Vec<Entry>)>>,
    /// Folders that were never opened here and have changed on the server since the start: something may have been moved there. (Their
    /// rows have the new ETag.)
    changed_unopened: Mutex<HashSet<String>>,
    /// The NTFS ids of files that stand for one of the server (`stand_ins`): server id -> file.
    stand_in_files: Mutex<HashMap<String, i64>>,
    me: std::sync::Weak<Core>,
    /// What was renamed here, until the server MOVE succeeded.
    renames: Mutex<Renames>,
    /// A rename was put back: later ones have other paths now (see `Renames::undone`).
    rewritten: AtomicBool,
    tx: Mutex<Option<Sender<Event>>>,
    /// How many threads of this engine still run (see `wait_stopped`).
    alive: AtomicUsize,
    /// How many big files go up right now.
    large: AtomicUsize,
    /// Held while folders are made on the server: two uploads into one new folder must not both make it.
    making_folders: Mutex<()>,
    /// The downloads that run for Windows, by the NTFS id of the file (see `Fetch`).
    fetches: Mutex<HashMap<i64, Fetch>>,
    /// What the server deleted and is kept here until the user agrees: what the menu shows. With a name for exactly this
    /// list: an answer to another one does not count.
    held: Mutex<Option<(Arc<RemovedItems>, String)>>,
    /// The user agreed that exactly these items are removed here too. The next check takes it, whatever comes of it.
    approved: Mutex<Option<Arc<RemovedItems>>>,
    /// Folder lists read to find out where items were moved to: path -> (ETag, list). Kept while items are held.
    looked_into: Mutex<HashMap<String, (String, Vec<Entry>)>>,
    /// Folders that were looked for on the server by their id (see `find_folder`): when, and where they were.
    found: Mutex<HashMap<String, (Instant, Option<String>)>>,
    /// Downloads that were started over: NTFS id of the file -> the version (see `Filter::start_over`).
    restarted: Mutex<HashMap<i64, String>>,
    /// Folders that are looked through before they are deleted on the server, by their id.
    walks: Arc<Mutex<HashMap<String, Looking>>>,
    /// What was not sent because the account may not write there: (server path, the right that is missing) -> the files.
    read_only: Mutex<HashMap<(String, char), BTreeSet<String>>>,
    /// What `adopt_folder` found here and not on the server, and could not deal with (open in a program): the next check
    /// tries again.
    leftovers: Mutex<BTreeSet<String>>,
    /// The files that are on their way, byte by byte.
    pub transfers: Arc<Transfers>,
    /// What happened lately, and what needs the user.
    pub feed: Feed,
    /// What waits, as the worker last wrote it down.
    board: Mutex<Board>,
    /// The name of the account's owner.
    owner: Mutex<Option<String>>,
    /// The list of problems has the expired sign-in.
    sign_in_noted: AtomicBool,
    /// The worker has ended, and everything it knew is in the database.
    saved: AtomicBool,
    /// Something new is on the server that this PC put there and does not show yet (a conflict copy).
    check_soon: AtomicBool,
    /// Items were taken off the block list: the folder is to be looked through for what is to be sent now.
    look_soon: AtomicBool,
    /// Files that a program put in the place of the server's file, and that are not sent yet: path (as `queue::key` gives
    /// it) -> the server's id of the file. Windows says nothing when such a file is deleted or renamed.
    stand_ins: Mutex<HashMap<String, String>>,
    /// Files of the server that are nowhere on this PC any more, though Windows told no delete: server id -> (where it was,
    /// since when). See `is_nowhere`.
    nowhere: Mutex<HashMap<String, (PathBuf, Instant)>>,
    /// Paths where something is gone, and which item that was could not be told yet (see `Core::find_vanished`).
    vanished: Mutex<Vec<(PathBuf, Instant)>>,
    /// NTFS ids of what Windows told a delete or a move out of the folder of, a while ago at most.
    told_gone: Mutex<HashMap<i64, Instant>>,
    /// What this app removed here itself, because the server no longer has it there. See `RemovedHere`.
    removed_here: Mutex<RemovedHere>,
    /// Server ids of files that got a name of the block list here, and have it on the server too since then: a program saves,
    /// and takes longer than `SAVE_WAIT` for it. When such a helper is deleted here, the server's goes too.
    helpers: Mutex<HashSet<String>>,
    /// Files of which Windows told the delete, and not that the last program closed them. See `send_unclosed`.
    unclosed: Mutex<HashMap<i64, Unclosed>>,
    /// Files that came back from the server because their delete was refused (path as `queue::key` gives it), and when.
    restored: Mutex<HashMap<String, (Instant, String)>>,
    /// Server ids of files that a program deleted here a moment after they had come back: nobody has seen that version. See
    /// `came_back_just_now`.
    unseen: Mutex<HashMap<String, Instant>>,
    /// Server ids of files that were not in the folder at the start, though their NTFS ids were never written down: nothing says
    /// where they went. See `census`.
    lost_track: Mutex<HashSet<String>>,
    /// The NTFS ids of what was in a folder whose delete was refused, by server id: its rows are gone (see `record_unseen`).
    left_ids: Mutex<HashMap<String, i64>>,
    /// Items that are here under a name of which Windows has not told yet, by their server id: since when (`name_not_told`).
    untold: Mutex<HashMap<String, Instant>>,
    /// Held while a folder made here becomes that of the server (see `sync_directory`).
    converting: Mutex<()>,
    /// Closed while the folder is looked through at the start (see `connect`).
    gate: Gate,
    /// The files that are being sent: NTFS id -> path (as `path_key` gives it). Programs may do with them what they like
    /// meanwhile, but the app itself leaves them where they are.
    on_the_way: Mutex<HashMap<i64, String>>,
    /// What the server has and this PC does not show yet, and why. From the last check of the server.
    behind: Mutex<Vec<(String, Behind)>>,
    /// The folder is watched by `watch.rs`, because the watcher of the library has ended.
    watching: AtomicBool,
}

/// Why a change of the server is not shown here yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behind {
    /// The file is open in a program, or was changed here and is not sent yet.
    InUse,
    /// The server lists the item and gives no details of it.
    Unclear,
    /// Something else came in between: the next check sees to it.
    Later,
}

/// Lets nothing pass while it is closed.
#[derive(Default)]
struct Gate {
    closed: Mutex<usize>,
    opened: Condvar,
}

impl Gate {
    /// Closed until what is returned is dropped.
    fn close(&self) -> Closed<'_> {
        *locked(&self.closed) += 1;
        Closed(self)
    }

    /// Waits until it is open, for `limit` at most. Whether it is.
    fn pass(&self, limit: Duration) -> bool {
        let closed = locked(&self.closed);
        let (closed, _) = self.opened.wait_timeout_while(closed, limit, |n| *n > 0).unwrap_or_else(|e| e.into_inner());
        *closed == 0
    }
}

struct Closed<'a>(&'a Gate);
impl Drop for Closed<'_> {
    fn drop(&mut self) {
        *locked(&self.0.closed) -= 1;
        self.0.opened.notify_all();
    }
}

/// Connects the folder with Windows (`connect`), and finds out what was done in it while Cloud Sync was not running.
///
/// The connection comes first, and from then on Windows asks before anything of the server is deleted or renamed here. The
/// answer waits until the look (`Core::census`) is over. So nothing can happen that neither the look sees nor Windows tells:
/// what was done before the connection is there for the look, and what comes later is told after it, in its order. Nothing is
/// sent to the server and no change of the server is applied before the look is over.
///
/// Before, the look came first. What was renamed or deleted between the two was never noticed; a file that was only in the
/// cloud and got another name in that moment lost its content on the server to a new file of the old name.
pub fn connect<C, E>(core: &Core, connect: impl FnOnce() -> Result<C, E>) -> Result<C, E> {
    let look = core.gate.close();
    let connection = connect()?;
    moment("connected", "");
    if let Err(e) = core.census() {
        logf!("the look at the folder at the start failed; nothing was concluded from it: {e:#}");
    }
    moment("looked through", "");
    drop(look);
    Ok(connection)
}

/// A file here that is being sent. Nothing keeps programs from it: it is opened only for the moments in which it is read.
struct Outbound {
    root: PathBuf,
    /// Where it is, as far as is known; by its NTFS id it is found under another name too.
    path: PathBuf,
    id: i64,
    size: u64,
    /// The time of the last change, as Windows has it.
    written: u64,
    /// The number of the last change when all of it was there as it was sent.
    usn: i64,
    /// All of it, when it is small.
    kept: Option<Vec<u8>>,
    /// The size of the blocks and the sum of what was sent, when it is not.
    sent: Option<(u64, u64)>,
}

impl Outbound {
    /// `file`: open, so that no program can write to it.
    fn new(root: &Path, path: &Path, file: &File) -> anyhow::Result<Outbound> {
        let md = file.metadata()?;
        let mut kept = None;
        if md.len() <= IN_MEMORY {
            let mut all = vec![0; md.len() as usize];
            read_exact_at(file, 0, &mut all)?;
            kept = Some(all);
        }
        Ok(Outbound {
            root: root.to_owned(),
            path: path.to_owned(),
            id: file_id(file)?,
            size: md.len(),
            written: std::os::windows::fs::MetadataExt::last_write_time(&md),
            usn: file.usn()?,
            kept,
            sent: None,
        })
    }

    /// Opens it wherever it is now. `share`: what other programs may do with it meanwhile.
    fn open(&mut self, share: u32) -> dav::DResult<File> {
        for _ in 0..3 {
            match fs::OpenOptions::new().read(true).share_mode(share).open(&self.path) {
                Ok(f) if file_id(&f).is_ok_and(|id| id == self.id) => {
                    let md = f.metadata().map_err(|e| DavError::Local(e.to_string()))?;
                    let same = md.len() == self.size && std::os::windows::fs::MetadataExt::last_write_time(&md) == self.written;
                    return if same { Ok(f) } else { Err(DavError::Changed) };
                }
                Ok(_) => {}
                Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => return Err(DavError::InUse),
                // (Access denied is also the answer for a file that is being deleted.)
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => {}
                Err(e) => return Err(DavError::Local(e.to_string())),
            }
            match self.place() {
                Some(p) => self.path = p,
                None => return Err(DavError::Changed), // deleted, or not in the folder any more
            }
        }
        Err(DavError::Changed)
    }

    /// Where it is in the folder now.
    fn place(&self) -> Option<PathBuf> {
        let now = path_of_id(&self.root, self.id).ok().flatten()?;
        canonical_path(&now).ok().filter(|p| p.starts_with(&self.root))
    }

    /// It is there, exactly as it was sent: open, so that no program can write to it, rename or delete it. None: it is not, or
    /// a program has it open to write.
    fn hold(&mut self) -> Option<File> {
        let mut file = None;
        for n in 0..5 {
            match self.open(FILE_SHARE_READ.0) {
                Ok(f) => {
                    file = Some(f);
                    break;
                }
                Err(DavError::InUse) if n < 4 => thread::sleep(Duration::from_millis(100)),
                Err(_) => return None,
            }
        }
        let file = file?;
        let same = match (&self.kept, self.sent) {
            (Some(kept), _) => {
                let mut now = vec![0; kept.len()];
                read_exact_at(&file, 0, &mut now).is_ok() && now == *kept
            }
            // (A new name changes the number too.)
            (None, sent) => {
                let (usn, size) = (file.usn().is_ok_and(|n| n == self.usn), self.size);
                usn || sent.is_some_and(|(block, sum)| dav::sum_of(self, size, block, &|| Ok(())).is_ok_and(|s| s == sum))
            }
        };
        same.then_some(file)
    }
}

impl dav::Source for Outbound {
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> dav::DResult<()> {
        if let Some(kept) = &self.kept {
            let part = kept.get(at as usize..at as usize + buf.len()).ok_or(DavError::Changed)?;
            buf.copy_from_slice(part);
            return Ok(());
        }
        let file = self.open((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)?;
        read_exact_at(&file, at, buf).map_err(|e| match (e.kind(), e.raw_os_error()) {
            (std::io::ErrorKind::UnexpectedEof, _) => DavError::Changed,
            (_, Some(33)) => DavError::InUse, // a part of it is locked
            _ => DavError::Local(e.to_string()),
        })
    }

    fn is_kept(&self) -> bool {
        self.kept.is_some()
    }

    fn at_rest(&mut self) -> dav::DResult<()> {
        let file = self.open((FILE_SHARE_READ | FILE_SHARE_DELETE).0)?;
        self.usn = file.usn().map_err(|e| DavError::Local(e.to_string()))?;
        Ok(())
    }

    fn was_sent(&mut self, block: u64, sum: u64) {
        self.sent = Some((block, sum));
    }
}

fn read_exact_at(file: &File, mut at: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(file, buf, at)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => {
                at += n as u64;
                buf = &mut buf[n..];
            }
        }
    }
    Ok(())
}

/// A file is in `Core::on_the_way` until this is dropped.
struct OnTheWay<'a>(&'a Core, i64);
impl<'a> OnTheWay<'a> {
    /// None: it is being sent already (under the name that it had before).
    fn begin(core: &'a Core, id: i64, path: &Path) -> Option<Self> {
        match locked(&core.on_the_way).entry(id) {
            std::collections::hash_map::Entry::Occupied(_) => None,
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(path_key(path));
                Some(OnTheWay(core, id))
            }
        }
    }
}
impl Drop for OnTheWay<'_> {
    fn drop(&mut self) {
        locked(&self.0.on_the_way).remove(&self.1);
    }
}

/// The item at `path`, or something in it, is one of these.
fn is_among(files: &HashMap<i64, String>, path: &Path) -> bool {
    let key = path_key(path);
    files.values().any(|f| f.starts_with(&key))
}

/// What waits for the server, for the window. The worker writes it down twice a second.
#[derive(Debug, Clone, Default)]
pub struct Board {
    /// Files that are to be sent or downloaded, without those that run and those that failed, and their bytes.
    pub files: usize,
    pub bytes: u64,
    /// Deletes and renames that wait.
    pub changes: usize,
    /// Every change that waits, and the first of them.
    pub count: usize,
    /// Not everything is done: something waits, is worked on, or failed and waits for its next try.
    pub unfinished: bool,
    pub first: Vec<Waits>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitsFor {
    Upload,
    Delete,
    Rename,
}

#[derive(Debug, Clone)]
pub struct Waits {
    pub rel: String,
    pub what: WaitsFor,
    /// Unix seconds.
    pub since: i64,
}

/// One item that was renamed or moved on this PC.
#[derive(Debug, Clone)]
struct Step {
    /// What was found together (the look at the folder at the start), or one rename.
    group: u64,
    target: PathBuf,
    source: PathBuf,
    /// The server's id of the item; empty: it has none.
    id: String,
    /// Its NTFS id: wherever it is by now, this finds it (`Core::whereabouts`).
    local_id: Option<i64>,
    since: Instant,
}

/// What was renamed on this PC and not on the server yet, in the order in which it was done: the same item can be
/// renamed several times while Cloud Sync is paused.
///
/// The paths are looked up in lists of their own. Before, each question went through every rename, once for each:
/// with 4,000 renames in a pause it took 0.16 s to find out what a file is on the server.
#[derive(Default)]
struct Renames {
    all: BTreeMap<u64, Step>,
    last: u64,
    group: u64,
    /// The new path of each (as `queue::key` gives it) -> (group, number).
    targets: HashMap<String, BTreeSet<(u64, u64)>>,
    /// The old path of each -> numbers.
    sources: HashMap<String, BTreeSet<u64>>,
    /// Every old and new path, and how often.
    ends: BTreeMap<String, usize>,
    /// The last ones as they were made (old path, new path), also those that the server has by now (see `Core::find_vanished`).
    past: VecDeque<(PathBuf, PathBuf)>,
}

fn path_key(path: &Path) -> String {
    crate::queue::key(&path.to_string_lossy())
}

/// The key itself and those of the folders above it, the lowest first.
fn upwards(key: &str) -> impl Iterator<Item = &str> {
    key.rmatch_indices('\\').map(|(i, _)| &key[..=i])
}

/// `path` with `new` in the place of its beginning `old`. None: it does not begin with that.
fn put_in_place(path: &Path, old: &Path, new: &Path) -> Option<PathBuf> {
    if !path_key(path).starts_with(&path_key(old)) {
        return None;
    }
    Some(path.components().skip(old.components().count()).fold(new.to_owned(), |p, c| p.join(c)))
}

impl Renames {
    /// `moves`: (new path, old path, server id). Returns the number of each.
    fn add(&mut self, moves: Vec<(PathBuf, PathBuf, String)>) -> Vec<u64> {
        self.group += 1;
        let add = |(target, source, id)| {
            self.last += 1;
            self.past.push_back((PathBuf::clone(&source), PathBuf::clone(&target)));
            if self.past.len() > 60 {
                self.past.pop_front();
            }
            let step = Step { group: self.group, target, source, id, local_id: None, since: Instant::now() };
            self.index(self.last, &step, true);
            self.all.insert(self.last, step);
            self.last
        };
        moves.into_iter().map(add).collect()
    }

    fn index(&mut self, no: u64, step: &Step, there: bool) {
        let (target, source) = (path_key(&step.target), path_key(&step.source));
        let steps = self.targets.entry(target.clone()).or_default();
        if there {
            steps.insert((step.group, no));
        } else {
            steps.remove(&(step.group, no));
            if steps.is_empty() {
                self.targets.remove(&target);
            }
        }
        let numbers = self.sources.entry(source.clone()).or_default();
        if there {
            numbers.insert(no);
        } else {
            numbers.remove(&no);
            if numbers.is_empty() {
                self.sources.remove(&source);
            }
        }
        for end in [target, source] {
            let n = self.ends.entry(end.clone()).or_default();
            *n = if there { *n + 1 } else { *n - 1 };
            if *n == 0 {
                self.ends.remove(&end);
            }
        }
    }

    fn take(&mut self, no: u64) -> Option<Step> {
        let step = self.all.remove(&no)?;
        self.index(no, &step, false);
        Some(step)
    }

    fn change(&mut self, no: u64, what: impl FnOnce(&mut Step)) {
        if let Some(mut step) = self.take(no) {
            what(&mut step);
            self.index(no, &step, true);
            self.all.insert(no, step);
        }
    }

    /// The old and the new path of the rename, as they are by now (see `undone`).
    fn get(&self, no: u64) -> Option<(PathBuf, PathBuf)> {
        self.all.get(&no).map(|s| (s.source.clone(), s.target.clone()))
    }

    /// Where the item that is at `path` now is on the server: back through the steps, the last one first.
    fn source_of(&self, path: &Path) -> PathBuf {
        self.source_between(path, 0, u64::MAX)
    }

    /// The same, back through the steps after the number `after` and before the group `below` alone.
    fn source_between(&self, path: &Path, after: u64, mut below: u64) -> PathBuf {
        let mut at = path.to_owned();
        loop {
            // The last step before `below` that moved the item or a folder above it; of one group, the one deepest down.
            let key = path_key(&at);
            let mut hit: Option<(u64, u64)> = None;
            for above in upwards(&key) {
                let last = self.targets.get(above).and_then(|s| s.range(..(below, 0)).next_back()).copied().filter(|l| l.1 > after);
                if last.is_some_and(|l| hit.is_none_or(|h| l.0 > h.0)) {
                    hit = last;
                }
            }
            let Some(step) = hit.and_then(|(_, no)| self.all.get(&no)) else { return at };
            below = step.group;
            at = put_in_place(&at, &step.target, &step.source).unwrap_or(at);
        }
    }

    /// The other way round: where the item is by now that was at `path` when the step `after` was done (0: where the server has
    /// it), through all later steps, of the item itself and of every folder above it. A path of a change that waits says where
    /// something was at that moment, and nothing else: whoever looks for the item asks here, or `Core::whereabouts`.
    ///
    /// `id`: the item's. Without it a step of any item at that very path counts.
    fn now_of(&self, path: &Path, id: Option<&str>, after: u64) -> PathBuf {
        self.way_of(path, id, after).0
    }

    /// `now_of`, and the numbers of the steps that took it there.
    fn way_of(&self, path: &Path, id: Option<&str>, after: u64) -> (PathBuf, Vec<u64>) {
        let (mut at, mut last, mut way) = (path.to_owned(), after, Vec::new());
        while !self.all.is_empty() {
            let key = path_key(&at);
            let mine = |above: &str, n: &u64| above.len() < key.len() || id.is_none_or(|id| self.all.get(n).is_some_and(|s| s.id == id));
            let next = upwards(&key).filter_map(|above| self.sources.get(above)?.range(last + 1..).find(|n| mine(above, n)).copied()).min();
            let Some((n, step)) = next.and_then(|n| Some((n, self.all.get(&n)?))) else { break };
            last = n;
            way.push(n);
            at = put_in_place(&at, &step.source, &step.target).unwrap_or(at);
        }
        (at, way)
    }

    /// Where the place `path` itself is by now: only its folders count, and not what became of the item that was there.
    fn place_now(&self, path: &Path, after: u64) -> PathBuf {
        match (path.parent(), path.file_name()) {
            (Some(dir), Some(name)) => self.now_of(dir, None, after).join(name),
            _ => path.to_owned(),
        }
    }

    /// The places that the folder `path` can have by now, by the last renames: Windows tells late that something is gone from a path, and
    /// not at which moment.
    fn later_places(&self, path: &Path) -> Vec<PathBuf> {
        let mut all = vec![path.to_owned()];
        for first in 0..self.past.len() {
            let to = |at: PathBuf, (from, to): &(PathBuf, PathBuf)| put_in_place(&at, from, to).unwrap_or(at);
            let at = self.past.iter().skip(first).fold(path.to_owned(), to);
            if !all.contains(&at) {
                all.push(at);
            }
        }
        all
    }

    /// A rename that waits has to do with `path`: with the item itself, or one above or below it.
    fn touches(&self, path: &Path) -> bool {
        if self.all.is_empty() {
            return false;
        }
        let key = path_key(path);
        upwards(&key).any(|k| self.ends.contains_key(k)) || self.ends.range(key.clone()..).next().is_some_and(|(k, _)| k.starts_with(&key))
    }

    /// The server has it.
    fn done(&mut self, no: u64) {
        let Some(done) = self.take(no) else { return };
        // What was found together is written down with the names of before: those below it are elsewhere now.
        let below: Vec<u64> = self.all.iter().filter(|(_, s)| s.group == done.group && put_in_place(&s.source, &done.source, &done.target).is_some()).map(|(n, _)| *n).collect();
        for other in below {
            self.change(other, |s| s.source = put_in_place(&s.source, &done.source, &done.target).unwrap_or_default());
        }
    }

    /// The later renames that have to do with the item at the new place of `no`, up to the one that takes it (or a
    /// folder above it) to yet another name. (their numbers, whether there is such a one)
    fn after(&self, no: u64) -> (Vec<u64>, bool) {
        let Some(step) = self.all.get(&no) else { return (vec![], false) };
        let target = path_key(&step.target);
        let mut inner = Vec::new();
        for (n, later) in self.all.range(no + 1..).filter(|(_, l)| l.group > step.group) {
            let (from, to) = (path_key(&later.source), path_key(&later.target));
            if from == target {
                if later.id == step.id {
                    inner.push(*n);
                    return (inner, true);
                }
                break; // another item has the name by then
            }
            if to == target {
                break;
            }
            if from.starts_with(&target) || to.starts_with(&target) {
                inner.push(*n);
            }
        }
        (inner, false)
    }

    /// The next rename of the same item.
    fn next_of(&self, no: u64, own: &Step) -> Option<u64> {
        let same = |s: &Step| !own.id.is_empty() && s.id == own.id || own.local_id.is_some() && s.local_id == own.local_id;
        self.all.range(no + 1..).find(|(_, s)| same(s)).map(|(n, _)| *n)
    }

    /// Nobody has changed the rename since `own` was read, and `next` is the next one of its item. (Two threads can put the same
    /// one right in the same moment.)
    fn is_as_seen(&self, no: u64, own: &Step, next: Option<u64>) -> bool {
        self.all.get(&no).is_some_and(|s| s.source == own.source && s.target == own.target) && self.next_of(no, own) == next
    }

    /// The rename went to `target` in truth. The later ones that began with its old target begin with that place.
    fn redirect(&mut self, no: u64, target: &Path) {
        let (later, _) = self.after(no);
        let Some(old) = self.all.get(&no).map(|s| s.target.clone()) else { return };
        for n in later {
            self.change(n, |s| {
                s.source = put_in_place(&s.source, &old, target).unwrap_or_else(|| s.source.clone());
                s.target = put_in_place(&s.target, &old, target).unwrap_or_else(|| s.target.clone());
            });
        }
        self.change(no, |s| s.target = target.to_owned());
    }

    /// The server does not do it, and the item is at `at` there. The later renames that began with the new name begin
    /// with that place instead.
    ///
    /// Before, they stayed as they were. After "a to b, b to c" with a "b" of another device on the server, the second
    /// one gave that device's file the name c, and this PC's file could not be opened any more.
    fn undone(&mut self, no: u64, at: &Path) {
        let (later, _) = self.after(no);
        let Some(step) = self.take(no) else { return };
        for n in later {
            self.change(n, |s| {
                s.source = put_in_place(&s.source, &step.target, at).unwrap_or_else(|| s.source.clone());
                s.target = put_in_place(&s.target, &step.target, at).unwrap_or_else(|| s.target.clone());
            });
        }
    }
}

/// Where an item is on this PC now.
#[derive(Debug, PartialEq)]
enum Now {
    At(PathBuf),
    /// Deleted, or out of the Cloud Sync folder (the Recycle Bin, too).
    Gone,
    /// Not where it is to be, and nothing says more.
    Unsure,
}

/// The folders above an item, made here (`Core::know_folders`).
enum Folders {
    /// The server has them, and Windows tells their next names.
    Known,
    /// One of them has another name by now.
    Renamed,
    /// One of them is gone, and the item is gone too or has left it.
    Gone,
}

/// What a rename turned out to be (`Core::was_a_save`).
enum Save {
    No,
    /// The new version of the file is at this place.
    Yes(PathBuf),
    /// Not to be told yet: the program is still at it.
    Wait,
    /// The file is gone, under the name of a helper.
    Deleted,
}

/// Items the server no longer has: (server path, file id).
pub type RemovedItems = HashSet<(String, String)>;

/// The value, also after a panic of another thread that held the lock. Before, one internal error at such a moment
/// made every later upload, rename and download fail, until Cloud Sync was started again.
fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Which version of a file the running downloads of it are for: a number that goes up when they start over with a
/// new version. A download writes only while the number is still the one it began with, and holds the lock for
/// reading while it writes.
type Fetch = Arc<RwLock<u64>>;

/// The file starts over with another version: what this download still gets is void.
#[derive(Debug)]
struct Void;
impl std::fmt::Display for Void {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the download started over with a newer version")
    }
}
impl std::error::Error for Void {}

/// A folder that is to be deleted is still looked through: the change waits.
#[derive(Debug)]
struct StillLooking;
impl std::fmt::Display for StillLooking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the folder is still being looked through")
    }
}
impl std::error::Error for StillLooking {}

/// How far the look through such a folder is.
enum Looking {
    /// It waits: for a free place, or after an error.
    Waits(Walk),
    /// A thread is at it.
    Runs,
    /// The thread has ended with this (None: not to be trusted).
    Ended(Walk, dav::DResult<Option<Vec<Entry>>>),
}

/// One check of the server.
#[derive(Default)]
struct Pass {
    /// What the user agreed to remove.
    approved: Option<Arc<RemovedItems>>,
    /// What it may remove here (see `Core::may_remove`); None: nothing is gone so far, so it was not looked for.
    survey: Option<Survey>,
    /// Folders that are new or changed and were never opened here: an item that is gone may have been moved there.
    unopened: Vec<String>,
    /// What could not be shown here yet.
    behind: Vec<(String, Behind)>,
}

/// Everything the server no longer has, found before any of it is removed here.
#[derive(Default)]
struct Survey {
    /// What may go now: its path, and how many items it is that count (see `names::Removals`).
    allowed: HashMap<String, usize>,
    /// What stays until the user agrees.
    held: RemovedItems,
}

/// What the server answered to a rename or move made on this PC.
#[derive(Debug, PartialEq)]
enum Moved {
    /// It has the item under the new name now.
    Done,
    /// It has no item under the old name: one that was never uploaded, or one that another device deleted.
    NotThere,
    /// It refuses, and will each time: why.
    Refused(Refused),
}

/// The content of an item that got a name here that is not synced (`Core::stays_here`).
enum Fetching {
    /// A thread downloads it.
    Runs,
    Ended(anyhow::Result<()>),
}

/// Where the server has a file that is not under its old name any more (`Core::find_file`).
#[derive(Debug, PartialEq)]
enum Whither {
    /// Under this name.
    There(String),
    /// Nowhere, or it was not found within the limit.
    Nowhere,
    /// Another search is under way: asked again a moment later.
    Later,
}

/// What became of a file that was sent (`Core::send`).
#[derive(Debug, PartialEq)]
enum Sent {
    /// Not sent: another device has given the server's file another name or place, this one.
    Elsewhere(String),
    /// Not sent, for now.
    NotNow,
    /// It is the server's version now.
    New,
    /// The server had it already, from an earlier try: this version.
    Same(Entry),
    /// The server had another version, so this PC's went up beside it as a conflict copy: under this name.
    Copy(String),
}

/// A file that a rename on this PC took the place of.
#[derive(Debug, Clone, PartialEq)]
pub struct Replaced {
    /// The server's id of it (what its placeholder carried).
    server_id: String,
    /// Its NTFS id.
    local_id: i64,
}

#[derive(Debug)]
pub enum Work {
    Sync(PathBuf),
    /// The same for a file of which so many bytes are to be sent or downloaded, and what the file is like now.
    Send(PathBuf, u64, Stamp),
    /// The user wants it tried again now.
    Retry(PathBuf),
    /// The same for a folder that the server has already: nothing in it waits for this.
    Folder(PathBuf),
    /// A deletion or rename made on this PC. The paths are those of that moment. `id`: the server's id of the item, as its
    /// placeholder said at that moment (empty: it had none). Later the names can belong to other items: what is done on
    /// the server is done to the item with this id, and to no other.
    ///
    /// `local_id`: its NTFS id. (Of a file: when Windows named it.)
    ///
    /// `since`: a program may be saving the file anew right now, so the delete waits a little (see `Core::stand_in_gone`).
    /// `guess`: Windows did not tell of a delete. The file is just nowhere (`Core::is_nowhere`), or its new version is gone again.
    DeleteFile { path: PathBuf, id: String, local_id: Option<i64>, since: Option<Instant>, guess: bool },
    DeleteDirectory { path: PathBuf, id: String, local_id: i64 },
    /// `step`: its number in `Renames`. `replaced`: the file whose place the item took.
    Rename { step: u64, source: PathBuf, target: PathBuf, id: String, replaced: Option<Replaced> },
    /// Windows let the item (NTFS id `local_id`) leave the Cloud Sync folder: to the Recycle Bin, or to another
    /// folder of the drive.
    MovedOut { path: PathBuf, id: String, local_id: i64, since: Instant },
    /// The server has another version of the file than the one its placeholder stands for: put it in place.
    Refresh(PathBuf),
}

/// What the worker is told.
enum Event {
    Work(Work),
    /// A lane has finished a job.
    Over(Job, Outcome),
    /// The changes up to this number in the journal are in the line again, under new numbers.
    Taken(i64),
    Stop,
}

impl Work {
    fn touches(&self, path: &Path) -> bool {
        match self {
            Work::Sync(_) | Work::Send(..) | Work::Retry(_) | Work::Folder(_) | Work::Refresh(_) => false,
            Work::DeleteFile { path: s, .. } | Work::DeleteDirectory { path: s, .. } | Work::MovedOut { path: s, .. } => path.starts_with(s),
            Work::Rename { source, target, .. } => path.starts_with(source) || path.starts_with(target),
        }
    }

    /// Every path the change has to do with (see queue.rs).
    fn paths(&self) -> Vec<String> {
        let text = |p: &PathBuf| p.to_string_lossy().into_owned();
        match self {
            Work::Sync(p) | Work::Send(p, ..) | Work::Retry(p) | Work::Folder(p) | Work::Refresh(p) | Work::DeleteFile { path: p, .. } | Work::DeleteDirectory { path: p, .. } | Work::MovedOut { path: p, .. } => vec![text(p)],
            Work::Rename { source, target, .. } => vec![text(source), text(target)],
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
        let (events, problems) = store.feed().unwrap_or_else(|e| {
            logf!("the lists of what happened lately and of the problems can't be read: {e}");
            Default::default()
        });
        let feed = Feed::new(events, problems);
        for key in [feed::WATCHER, feed::UNCLEAR, feed::CHECK, feed::CHANGES] {
            feed.solved(key); // (said again when it is still so)
        }
        let owner = store.meta(OWNER).ok().flatten();
        let mut ever = store.meta(BLOCKED).ok().flatten().and_then(|l| serde_json::from_str(&l).ok());
        if matches!(store.meta(BLOCKED_SETS), Ok(None)) {
            let lines = crate::blocklist::as_they_were(ever);
            let noted = store.set_meta(BLOCKED, &serde_json::to_string(&lines).unwrap_or_default()).and_then(|()| store.set_meta(BLOCKED_SETS, "1"));
            if let Err(e) = noted {
                logf!("the lines of the block list were not written down: {e}");
            }
            ever = Some(lines);
        }
        let unsure = store.unsure().unwrap_or_else(|e| {
            logf!("which items were taken off the block list can't be read: {e}");
            Default::default()
        });
        let block = BlocklistStore::new(ever, unsure);
        let names = |key: &str| Mutex::new(feed.all().into_iter().filter(|p| p.key == key).flat_map(|p| p.items).collect::<BTreeSet<String>>());
        let (skipped, links, only_here) = (names(feed::HIDDEN), names(feed::LINKS), names(feed::ONLY_HERE));
        let hidden = AtomicUsize::new(locked(&skipped).len());
        dav.names.take_over(&store);
        let mut store = store;
        store.names = dav.names.clone();
        Arc::new_cyclic(|me| Core {
            me: me.clone(),
            links,
            only_here,
            fetching: Mutex::default(),
            files_there: Mutex::default(),
            names_there: Mutex::default(),
            stand_in_files: Mutex::default(),
            changed_unopened: Mutex::default(),
            root,
            dav,
            store: Mutex::new(store),
            block,
            look_soon: AtomicBool::new(false),
            stand_ins: Mutex::default(),
            nowhere: Mutex::default(),
            vanished: Mutex::default(),
            told_gone: Mutex::default(),
            removed_here: Mutex::default(),
            helpers: Mutex::default(),
            unclosed: Mutex::default(),
            restored: Mutex::default(),
            unseen: Mutex::default(),
            lost_track: Mutex::default(),
            untold: Mutex::default(),
            left_ids: Mutex::default(),
            converting: Mutex::default(),
            gate: Gate::default(),
            on_the_way: Mutex::default(),
            behind: Mutex::default(),
            watching: AtomicBool::new(false),
            status: Status { skipped_names: hidden, ..Status::default() },
            skipped,
            renames: Mutex::default(),
            rewritten: AtomicBool::new(false),
            tx: Mutex::default(),
            alive: AtomicUsize::new(0),
            large: AtomicUsize::new(0),
            making_folders: Mutex::default(),
            fetches: Mutex::default(),
            held: Mutex::default(),
            approved: Mutex::default(),
            looked_into: Mutex::default(),
            found: Mutex::default(),
            restarted: Mutex::default(),
            walks: Arc::default(),
            read_only: Mutex::default(),
            leftovers: Mutex::default(),
            transfers: Arc::default(),
            sign_in_noted: AtomicBool::new(feed.all().iter().any(|p| p.key == feed::SIGN_IN)),
            feed,
            board: Mutex::default(),
            owner: Mutex::new(owner),
            saved: AtomicBool::new(false),
            check_soon: AtomicBool::new(false),
        })
    }

    /// The store; a panic of another thread while it held the lock must not stop every later check.
    pub fn st(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn enqueue(&self, w: Work) {
        // The top folder is always on the server. As a job it held up everything in it.
        if matches!(&w, Work::Sync(p) | Work::Folder(p) if *p == self.root) {
            return;
        }
        if let Some(tx) = locked(&self.tx).as_ref() {
            let _ = tx.send(Event::Work(w));
        }
    }

    /// A rename that was made or found: until it is sent, a file is read under the name that the server has.
    fn enqueue_rename(&self, source: PathBuf, target: PathBuf, id: String, replaced: Option<Replaced>, local_id: Option<i64>) -> u64 {
        {
            // What stands for a file of the server stands for it under its new name too.
            let (from, to) = (path_key(&source), path_key(&target));
            let mut notes = locked(&self.stand_ins);
            let moved: Vec<String> = notes.keys().filter(|k| k.starts_with(&from)).cloned().collect();
            for k in moved {
                if let Some(id) = notes.remove(&k) {
                    notes.insert(format!("{to}{}", &k[from.len()..]), id);
                }
            }
            // A new file took the place of one of the server ("write it beside, then replace"): it stands for that one from now
            // on. Before, that was only seen when the file was looked at, and one that was deleted at once stayed on the server.
            if let Some(old) = replaced.as_ref().filter(|r| id.is_empty() && !r.server_id.is_empty()) {
                if let Some(file) = local_id {
                    locked(&self.stand_in_files).insert(old.server_id.clone(), file);
                }
                notes.insert(to, old.server_id.clone());
            }
        }
        let step = {
            let mut renames = locked(&self.renames);
            let step = renames.add(vec![(target.clone(), source.clone(), id.clone())])[0];
            renames.change(step, |s| s.local_id = local_id);
            step
        };
        self.enqueue(Work::Rename { step, source, target, id, replaced });
        step
    }

    /// The item `id`, which the server got under the name `was`, is `now` by now, and Windows did not tell that. It is the last
    /// rename that waits, so it begins where the ones before it leave the item: its folder can have another name since.
    ///
    /// Before, it began with the old name of the folder, which was gone on the server by then. The file kept its old name there.
    fn enqueue_found(&self, was: &Path, now: &Path, id: &str, local_id: Option<i64>) {
        let from = locked(&self.renames).now_of(was, Some(id), 0);
        if path_key(&from) == path_key(now) {
            return;
        }
        let last = self.enqueue_rename(from.clone(), now.to_owned(), id.to_string(), None, local_id);
        // What was moved into the folder before it got that name may have been put right for it already (`put_right`, in this very
        // moment): the server has the folder under its first name, and this rename takes everything in it along.
        //
        // Before, the server made a second folder with the new name for it, the rename was refused then, and what was in the
        // folder was at two places.
        let mut renames = locked(&self.renames);
        let (inside, below) = (path_key(now), |p: &Path| path_key(p) != path_key(now));
        let wrong: Vec<u64> = renames.all.range(..last).filter(|(_, s)| path_key(&s.target).starts_with(&inside) && below(&s.target)).map(|(n, _)| *n).collect();
        for n in wrong {
            let Some((target, id)) = renames.all.get(&n).map(|s| (s.target.clone(), s.id.clone())) else { continue };
            // (Not one that went into another folder of that name, which has left it since.)
            let still = path_key(&renames.now_of(&target, Some(&id), n)).starts_with(&inside);
            if let Some(first) = put_in_place(&target, now, &from).filter(|_| still) {
                renames.redirect(n, &first);
                self.rewritten.store(true, Ordering::Relaxed);
            }
        }
    }

    /// What was done while the app was closed, in the order in which it is sent: (old path, new path or None: it is in the
    /// Recycle Bin, server id, NTFS id). Each path is the one the item has when those before it are done, as if the user
    /// had done them now, one after the other.
    fn enqueue_in_order(&self, all: Vec<(PathBuf, Option<PathBuf>, String, Option<i64>)>) {
        let work: Vec<Work> = {
            let mut renames = locked(&self.renames);
            let one = |(source, target, id, local_id): (PathBuf, Option<PathBuf>, String, Option<i64>)| match (target, local_id) {
                (Some(target), _) => {
                    let step = renames.add(vec![(target.clone(), source.clone(), id.clone())])[0];
                    renames.change(step, |s| s.local_id = local_id);
                    Some(Work::Rename { step, source, target, id, replaced: None })
                }
                (None, Some(local_id)) => Some(Work::MovedOut { path: source, id, local_id, since: Instant::now() }),
                (None, None) => None,
            };
            all.into_iter().filter_map(one).collect()
        };
        work.into_iter().for_each(|w| self.enqueue(w));
    }

    pub fn is_paused(&self) -> bool {
        self.dav.control.is_paused()
    }

    /// For the loops of a check of the server: Err when it is to end.
    fn go_on(&self) -> anyhow::Result<()> {
        ensure!(!self.dav.is_stopped(), "Cloud Sync is stopping");
        ensure!(!self.is_paused(), DavError::Paused);
        Ok(())
    }

    pub fn board(&self) -> Board {
        locked(&self.board).clone()
    }

    pub fn owner(&self) -> Option<String> {
        locked(&self.owner).clone()
    }

    /// Asks the server for the name of the account's owner. (Not vital.)
    fn ask_owner(&self) {
        match self.dav.display_name() {
            Ok(name) => {
                let _ = self.st().set_meta(OWNER, name.as_deref().unwrap_or(""));
                *locked(&self.owner) = name;
            }
            Err(e) => logf!("the name of the account's owner is not known: {e}"),
        }
    }

    /// Writes down what happened lately and the problems. (Only the worker does, and nobody waits for it.)
    fn save_feed(&self) {
        let new = self.feed.unsaved();
        if !new.is_empty() {
            if let Err(e) = self.st().save_feed(&new) {
                logf!("what happened lately was not written down: {e}");
            }
        }
    }

    /// Waits, for `limit` at most, until everything that this engine knew is in the database (after `stop_worker`).
    pub fn wait_saved(&self, limit: Duration) {
        let end = Instant::now() + limit;
        while !self.saved.load(Ordering::SeqCst) && self.alive.load(Ordering::SeqCst) > 0 && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// What counts as blocked now. (Not to be asked for while the store is held.)
    fn blocks(&self) -> Blocks {
        let (now, grown) = self.block.current();
        // Written down before anything is left undone because of a new line: also when that line is gone again at the
        // next start, the items it kept back are known then.
        if grown {
            self.note_lines(&now.ever);
        }
        now
    }

    fn note_lines(&self, ever: &[String]) {
        if let Err(e) = self.st().set_meta(BLOCKED, &serde_json::to_string(ever).unwrap_or_default()) {
            logf!("the lines of the block list were not written down: {e}");
        }
    }

    /// The user changed the list of blocked files: dealt with at the next check of the server, which comes at once.
    pub fn list_changed(&self) {
        self.blocks();
        self.check_soon.store(true, Ordering::Relaxed);
    }

    /// Finds what is to be sent now. It is the look that every start does.
    pub fn look_everywhere(self: &Arc<Self>) {
        let alive = Alive::new(self);
        let look = move || alive.0.look_for_changes(&alive.0.root);
        if let Err(e) = thread::Builder::new().name("look".into()).spawn(look) {
            logf!("the folder was not looked at: {e}");
        }
    }

    /// The user wants the file of this problem tried again now. false: there is no such problem, or nothing to try.
    pub fn retry(&self, id: i64) -> bool {
        let Some(rel) = self.feed.get(id).filter(|p| matches!(p.kind, feed::Kind::UploadFailed | feed::Kind::Error)).and_then(|p| p.rel) else { return false };
        self.enqueue(Work::Retry(self.local_of(&rel)));
        true
    }

    /// How many bytes of the file are to be sent, or downloaded to keep it here. None: nothing, as far as can be seen
    /// without a look into it.
    fn to_move(&self, path: &Path, md: &fs::Metadata) -> Option<u64> {
        let rel = self.rel_of(path).ok()?;
        if !md.is_file() || self.blocks().is_blocked(&rel, false) {
            return None;
        }
        let Some(info) = open_placeholder(path).ok()?.info().ok()? else { return Some(md.len()) };
        if info.modified_data_size() != 0 {
            return Some(md.len());
        }
        if info.is_in_sync() {
            let missing = md.len() as i64 - info.on_disk_data_size();
            return (info.pin_state() == PinState::Pinned && missing > 0).then_some(missing as u64);
        }
        // Windows takes a file out of "in sync" when it gets another name, too: nothing of it is sent then.
        if self.rename_pending(path) {
            return None;
        }
        let row = self.st().get(&rel).ok()?;
        let same = row.is_some_and(|r| r.e.id.as_bytes() == info.blob() && is_version(path, &r.e));
        (!same).then_some(md.len())
    }

    /// A file made here is at `path`, where the store has `row`: it is the new version of that file.
    fn note_stand_in(&self, path: &Path, row: Option<&crate::store::Item>) {
        // (Not when the server's file has another name here, which the server does not know yet: this one has nothing to do with
        // it. Before, deleting such a file deleted the renamed one on the server.)
        if let Some(row) = row.filter(|r| !r.e.is_dir && self.now_here(r) == path) {
            self.stands_in(path, &row.e.id);
        }
    }

    fn stands_in(&self, path: &Path, id: &str) {
        locked(&self.stand_ins).insert(path_key(path), id.to_string());
        if let Ok(file) = fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path).and_then(|f| file_id(&f)) {
            locked(&self.stand_in_files).insert(id.to_string(), file);
        }
    }

    /// The file that stood for the server's `id`, and is gone from its place: it has a name now that is not synced. So it was not
    /// deleted, and the server's stays (see `stays_here`).
    fn stand_in_stays_here(&self, id: &str) -> Option<PathBuf> {
        let file = *locked(&self.stand_in_files).get(id)?;
        let at = path_of_id(&self.root, file).ok()??;
        let at = canonical_path(&at).ok().filter(|p| p.starts_with(&self.root))?;
        self.rel_of(&at).is_ok_and(|r| self.blocks().is_listed(&r, false)).then_some(at)
    }

    /// The place on this PC of an item that the store has, by the renames that the server does not know yet.
    fn now_here(&self, row: &crate::store::Item) -> PathBuf {
        locked(&self.renames).now_of(&self.local_of(&row.e.path), Some(&row.e.id), 0)
    }

    /// Where the server's item `id` is on this PC now. `local_id`: its NTFS id, if it is known, which finds it wherever it is.
    /// `expected`: where the renames that are known say it is (`Renames::now_of`).
    ///
    /// Everything that decides because an item "is not there any more" asks here. Before, such places looked at the path that a
    /// change was made with. When a folder above it had got another name since, the item counted as gone: a new file of the old
    /// name was sent as the next version of it, and a file that was only in the cloud had no row any more.
    fn whereabouts(&self, id: &str, local_id: Option<i64>, expected: &Path) -> Now {
        if has_id(expected, id) {
            return Now::At(expected.to_owned());
        }
        let Some(local_id) = local_id else { return Now::Unsure };
        match path_of_id(&self.root, local_id) {
            // (Not when the whole folder can't be reached: its drive was taken out.)
            Ok(None) if !fs::symlink_metadata(&self.root).is_ok_and(|m| m.is_dir()) => Now::Unsure,
            Ok(None) => Now::Gone,
            // (One that was deleted and is still open in a program has a path that can't be opened.)
            Ok(Some(p)) => match canonical_path(&p) {
                Ok(p) if p.starts_with(&self.root) => {
                    let other = open_placeholder(&p).ok().and_then(|h| h.info().ok().flatten()).is_some_and(|i| i.blob() != id.as_bytes());
                    if other { Now::Unsure } else { Now::At(p) }
                }
                Ok(_) => Now::Gone,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Now::Gone,
                Err(_) if crate::names::place(&self.root.to_string_lossy(), "", &p.to_string_lossy()) != Place::InRoot => Now::Gone,
                Err(_) => Now::Unsure,
            },
            Err(_) => Now::Unsure,
        }
    }

    /// Windows says nothing when a folder gets another name that is no placeholder yet ("New folder", and its real name a moment
    /// later). What was moved into it before has another target then than its rename says. The target is put right here, by
    /// where the item is now.
    ///
    /// Before, the server got the item in "New folder", and what was only in the cloud could not be opened here.
    ///
    /// What a rename says is found out by the later ones of its folders. So those are put right first, the last one first. Before,
    /// a file that got another name just before its folder went into "New folder" had the right target, and its folder did not: the
    /// server had that folder at two places then.
    fn put_right(&self, step: u64) {
        let later = {
            let renames = locked(&self.renames);
            renames.all.get(&step).map(|s| renames.way_of(&s.target, Some(&s.id), step).1).unwrap_or_default()
        };
        for n in later.into_iter().rev().chain([step]) {
            // (Again when something was renamed meanwhile: what was found out can be wrong by then.)
            for _ in 0..5 {
                let last = locked(&self.renames).last;
                if self.put_right_once(n, last) {
                    break;
                }
            }
        }
    }

    /// `last`: the last rename that is known. false: there was another one meanwhile, and nothing was changed.
    fn put_right_once(&self, step: u64, last: u64) -> bool {
        let (own, next) = {
            let renames = locked(&self.renames);
            let Some(own) = renames.all.get(&step).cloned() else { return true };
            let next = renames.next_of(step, &own).and_then(|n| Some((n, renames.all.get(&n)?))).map(|(n, s)| (n, s.source.clone(), s.group));
            (own, next)
        };
        let until = next.as_ref().map(|(n, ..)| *n);
        // Where it was just before its next rename, or is now.
        let (at, below) = match next {
            Some((_, at, group)) => (at, group),
            None => {
                let expected = locked(&self.renames).now_of(&own.target, Some(&own.id), step);
                match self.whereabouts(&own.id, own.local_id, &expected) {
                    Now::At(p) => (p, u64::MAX),
                    _ => return true,
                }
            }
        };
        let right = locked(&self.renames).source_between(&at, step, below);
        if !right.starts_with(&self.root) {
            return true;
        }
        // Into itself, as its rename says: its new folder has its old name.
        let into_itself = path_key(&own.target) != path_key(&own.source) && path_key(&own.target).starts_with(&path_key(&own.source));
        if path_key(&right) == path_key(&own.target) {
            if into_itself {
                return self.by_way_of(step, &own, &at, &right, step, until, last);
            }
            return true;
        }
        // The highest folder of the old target that is not there any more. When the server never had it, Windows says nothing about
        // it: also when it was moved and has the same name. (Before, that one was not seen: "T/P" that is "P" now.)
        let unknown = {
            let gone = own.target.ancestors().skip(1).take_while(|d| *d != self.root && d.starts_with(&self.root));
            let renames = locked(&self.renames);
            let gone = gone.filter(|d| !renames.place_now(d, step).is_dir()).last().map(|d| renames.source_between(d, 0, own.group));
            drop(renames);
            gone.is_some_and(|d| self.rel_of(&d).is_ok_and(|r| self.st().get(&r).is_ok_and(|r| r.is_none())))
        };
        // The folder that has another name: what the two paths do not have in common at their end.
        let same = right.components().rev().zip(own.target.components().rev()).take_while(|(a, b)| a == b).count();
        let folder: PathBuf = right.components().take(right.components().count() - same).collect();
        if same == 0 || folder == self.root && !unknown {
            return true;
        }
        // Only one that Windows says nothing about. (Any other rename is told in a moment.)
        let now = locked(&self.renames).place_now(&folder, step);
        let silent = unknown || match open_placeholder(&now).ok().and_then(|p| p.info().ok()) {
            Some(None) => true,
            Some(Some(i)) => self.rel_of(&folder).ok().and_then(|r| self.st().get(&r).ok().flatten()).is_some_and(|r| r.e.id.as_bytes() == i.blob()),
            None => false,
        };
        if silent {
            logf!("{}: its folder got another name before the server had it: {}", own.target.display(), right.display());
            // The server still has another folder under that name, and gets the other name of that one later. Or it is this
            // very item. (Before, it went into the old folder there, and was at two places in the end; or it got the name of a
            // conflict copy.)
            let taken = {
                let (key, renames) = (path_key(&right), locked(&self.renames));
                let left = upwards(&key).skip(1).filter_map(|above| renames.sources.get(above)?.range(step..).next_back().copied()).max();
                left
            };
            if let Some(left) = taken {
                return self.by_way_of(step, &own, &at, &right, left, until, last);
            } else {
                let mut renames = locked(&self.renames);
                if renames.last != last {
                    return false;
                }
                if renames.is_as_seen(step, &own, until) {
                    renames.redirect(step, &right);
                    self.rewritten.store(true, Ordering::Relaxed);
                }
            }
        }
        true
    }

    /// The item of the rename `step` gets a name in between first, in the folder that both places are in, and its real place
    /// `at` when everything that waits so far is done. With `until`, its next rename, that one takes it on from there.
    ///
    /// `right`: its real place in the names of just after its rename. `left`: the rename by which the other folder left that name.
    /// `last` and the answer: as in `put_right_once`.
    #[allow(clippy::too_many_arguments)]
    fn by_way_of(&self, step: u64, own: &Step, at: &Path, right: &Path, left: u64, until: Option<u64>, last: u64) -> bool {
        let Ok(from) = self.rel_of(&own.source) else { return true };
        let name = from.rsplit('/').next().unwrap_or(&from);
        // The lowest folder that both places are in. (Both are named as of the moment of the rename.)
        //
        // Before, it was the folder where the server has it. When that one was deleted here, its delete came before the item
        // left it for good: the item was deleted on the server with it.
        let to = self.rel_of(right).unwrap_or_default();
        let above = std::iter::successors(Some(parent_of(&from)), |d| (!d.is_empty()).then(|| parent_of(d)))
            .find(|d| d.is_empty() || to.starts_with(&format!("{d}/")))
            .unwrap_or("");
        let free = |n: &usize| {
            let rel = join(above, &crate::names::name_in_between(name, *n));
            let path = self.local_of(&rel);
            let unknown = !locked(&self.renames).touches(&path) && fs::symlink_metadata(&path).is_err() && self.st().get(&rel).is_ok_and(|r| r.is_none());
            unknown.then_some(path)
        };
        let Some(between) = (1..=1000).find_map(|n| free(&n)) else { return true };
        let work = {
            let mut renames = locked(&self.renames);
            if renames.last != last {
                return false;
            }
            if !renames.is_as_seen(step, own, until) {
                return true;
            }
            renames.redirect(step, &between);
            // What was renamed in it since is written down with the real place, which it gets on the server last of all.
            let since: Vec<u64> = renames.all.range(left.max(step) + 1..).map(|(n, _)| *n).take_while(|n| until.is_none_or(|u| *n <= u)).collect();
            for n in since {
                renames.change(n, |s| {
                    s.source = put_in_place(&s.source, right, &between).unwrap_or_else(|| s.source.clone());
                    s.target = put_in_place(&s.target, right, &between).unwrap_or_else(|| s.target.clone());
                });
            }
            // (Under the same lock: its next rename by the user comes after this one.)
            until.is_none().then(|| {
                let (source, target, id) = (renames.now_of(&between, Some(&own.id), step), at.to_owned(), own.id.clone());
                let step = renames.add(vec![(target.clone(), source.clone(), id.clone())])[0];
                renames.change(step, |s| s.local_id = own.local_id);
                Work::Rename { step, source, target, id, replaced: None }
            })
        };
        self.rewritten.store(true, Ordering::Relaxed);
        work.into_iter().for_each(|w| self.enqueue(w));
        true
    }

    /// Nothing is at these paths any more: folders into which something was moved can have another name (see `put_right`).
    fn folders_gone(&self, gone: &[PathBuf]) {
        let steps: Vec<u64> = {
            let renames = locked(&self.renames);
            let gone: Vec<String> = gone.iter().map(|p| path_key(p)).collect();
            renames.all.iter().filter(|(_, s)| gone.iter().any(|g| path_key(&s.target).starts_with(g.as_str()))).map(|(n, _)| *n).collect()
        };
        steps.into_iter().for_each(|n| self.put_right(n));
    }

    /// Nothing is at `path` any more. When the new version of a file of the server was there, and was not sent yet, the user
    /// has deleted that file, or gave it another name (under which it is sent as a new one). The server's goes, if it still
    /// is the version that this PC knew.
    ///
    /// Some programs delete a file and write it again a moment later. So the delete waits for `SAVE_WAIT`: a file that is back
    /// by then is the new version of the same file, with its shares and earlier versions.
    ///
    /// Before, nothing was done: the server kept the old version, and this PC did not show it until the next start.
    fn stand_in_gone(&self, path: &Path) {
        let later = || {
            let mut all = locked(&self.vanished);
            if all.len() < 2000 {
                all.push((path.to_owned(), Instant::now()));
            }
        };
        if !path.parent().is_some_and(Path::is_dir) {
            // (Its folder is gone, or has another name: then the note goes along.)
            if !locked(&self.renames).past.is_empty() {
                later();
            }
            return;
        }
        let Some(id) = locked(&self.stand_ins).remove(&path_key(path)) else {
            if let Some(row) = self.is_nowhere(path) {
                locked(&self.nowhere).insert(row.e.id, (path.to_owned(), Instant::now()));
            } else if locked(&self.renames).touches(path) {
                later();
            }
            return;
        };
        let known = self.st().all_by_id(&id).is_ok_and(|r| r.len() == 1);
        if known && !self.is_blocked_here(path, false) {
            self.enqueue(Work::DeleteFile { path: path.to_owned(), id, local_id: None, since: Some(Instant::now()), guess: true });
        }
    }

    /// A file of the server was at `path`, and it is nowhere on this PC now. Windows tells the delete of such a file, but not that
    /// another file took its place, and nothing of that one: "write it beside, replace, delete", all in a moment, looks like
    /// this. Its NTFS id must be known, and no file may have it any more.
    ///
    /// Before, the server kept the file, and this PC did not show it.
    ///
    /// Never one that this app removed itself: the watcher tells of that too, and the rows go only after the last file of a folder.
    /// Before, a large folder that another device had moved took longer than `SAVE_WAIT` to go here, and its files were deleted on
    /// the server at their new place.
    fn is_nowhere(&self, path: &Path) -> Option<crate::store::Item> {
        // (The path that the server has: a rename of it, or of a folder above it, can wait.)
        let rel = self.source_rel(path).ok()?;
        let row = self.st().get(&rel).ok()??;
        let local_id = row.local_id.filter(|_| !row.e.is_dir)?;
        if locked(&self.removed_here).has(&row.e.id, local_id) {
            return None;
        }
        if locked(&self.told_gone).contains_key(&local_id) || self.now_here(&row) != path || self.is_blocked_here(path, false) {
            return None;
        }
        let nothing = fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) && path.parent().is_some_and(Path::is_dir);
        (nothing && self.whereabouts(&row.e.id, Some(local_id), path) == Now::Gone).then_some(row)
    }

    /// A file was gone from a path in a folder that got another name in the same moment: by now it can be told which one it was.
    /// It has to be nowhere, as in `is_nowhere`, or a new version that is noted as such.
    ///
    /// Before, a file that was replaced and deleted just before its folder was renamed stayed on the server, and came back.
    fn find_vanished(&self) {
        let due: Vec<PathBuf> = {
            let mut all = locked(&self.vanished);
            let n = all.iter().take_while(|(_, t)| t.elapsed() >= SAVE_WAIT).count();
            all.drain(..n).map(|(p, _)| p).collect()
        };
        if due.is_empty() {
            return;
        }
        let steps: Vec<u64> = locked(&self.renames).all.keys().copied().collect();
        steps.into_iter().for_each(|n| self.put_right(n));
        // (Once for each folder: thousands of files can go with one.)
        let mut dirs: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        for path in due {
            let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { continue };
            let places = dirs.entry(dir.to_owned()).or_insert_with(|| {
                let mut places = locked(&self.renames).later_places(dir);
                places.retain(|d| d.is_dir());
                places
            });
            for place in places.iter().map(|d| d.join(name)) {
                if fs::symlink_metadata(&place).is_ok() {
                    continue;
                }
                if locked(&self.stand_ins).contains_key(&path_key(&place)) {
                    self.stand_in_gone(&place);
                    break;
                }
                if let Some(row) = self.is_nowhere(&place) {
                    logf!("{}: replaced and deleted here", place.display());
                    self.enqueue(Work::DeleteFile { path: place, id: row.e.id, local_id: row.local_id, since: None, guess: true });
                    break;
                }
            }
        }
    }

    /// What was nowhere for `SAVE_WAIT`, and still is, was deleted here. (A program that saves can write it again until then. What
    /// this app removes itself is no delete, however long its row stays: see `is_nowhere`.)
    fn send_nowhere(&self) {
        let due: Vec<(String, PathBuf)> = {
            let mut all = locked(&self.nowhere);
            let due: Vec<(String, PathBuf)> = all.iter().filter(|(_, (_, t))| t.elapsed() >= SAVE_WAIT).map(|(id, (p, _))| (id.clone(), p.clone())).collect();
            due.iter().for_each(|(id, _)| drop(all.remove(id)));
            due
        };
        for (id, _) in due {
            // (Its folder can have another name since.)
            let rows = self.st().all_by_id(&id).unwrap_or_default();
            let [row] = rows.as_slice() else { continue };
            let path = self.now_here(row);
            if let Some(row) = self.is_nowhere(&path).filter(|r| r.e.id == id) {
                logf!("{}: replaced and deleted here", path.display());
                self.enqueue(Work::DeleteFile { path, id, local_id: row.local_id, since: None, guess: true });
            }
        }
    }

    /// Something was changed at these places: made, written, renamed, removed.
    fn changed_here(&self, paths: Vec<PathBuf>) {
        moment("events", "");
        // (While the folder is looked through at the start: after that. They stay in their order.)
        while !self.gate.pass(Duration::from_millis(200)) {
            if self.dav.is_stopped() {
                return;
            }
        }
        let gone: Vec<PathBuf> = paths.iter().filter(|p| fs::symlink_metadata(p).is_err()).cloned().collect();
        if !gone.is_empty() {
            self.folders_gone(&gone);
        }
        let mut seen = HashSet::new();
        for path in paths {
            if !seen.insert(path.clone()) {
                continue;
            }
            let md = match fs::symlink_metadata(&path) {
                Ok(md) => md,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        self.stand_in_gone(&path);
                    }
                    continue;
                }
            };
            if md.file_type().is_symlink() {
                self.note_links(self.rel_of(&path).into_iter().collect());
                continue;
            }
            self.look_at(path.clone());
            if md.is_dir() {
                // Never list a folder that is still only in the cloud: that would download its listing.
                let partial = open_placeholder(&path)
                    .ok()
                    .and_then(|p| p.state().ok().flatten())
                    .is_some_and(|s| s.partial());
                if !partial {
                    self.look_for_changes(&path);
                }
            }
        }
    }

    /// The watcher of the library has ended. From now on the folder is watched here (watch.rs), until the engine ends, and
    /// what was changed meanwhile is looked for.
    ///
    /// Before, no change of this PC was noticed any more until Cloud Sync was started again.
    fn watch_anew(self: &Arc<Self>) {
        if self.watching.swap(true, Ordering::SeqCst) {
            return;
        }
        let alive = Alive::new(self);
        let run = move || {
            let core = &alive.0;
            let stopped = || core.dav.is_stopped();
            while !stopped() {
                let r = crate::watch::run(&core.root, &stopped, &mut |paths| match paths {
                    Some(paths) => core.changed_here(paths),
                    None => {
                        logf!("changes on this PC may have been missed: everything is looked through");
                        core.changed_here(vec![core.root.clone()]);
                        core.look_for_vanished();
                        core.feed.solved(feed::WATCHER);
                    }
                });
                if let Err(e) = r {
                    logf!("the folder can't be watched: {e}; tried again");
                    core.feed.may_pass(Problem::watcher());
                    for _ in 0..50 {
                        if stopped() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        };
        if let Err(e) = thread::Builder::new().name("watcher".into()).spawn(run) {
            logf!("the folder can't be watched: {e}");
            self.watching.store(false, Ordering::SeqCst);
            self.feed.problem(Problem::watcher());
        }
    }

    /// Files that were here at the last look and are not any more, when nothing told it: see `is_nowhere`. (Of the others
    /// Windows told the delete.)
    fn look_for_vanished(&self) {
        let mut todo = vec![self.root.clone()];
        while let Some(dir) = todo.pop() {
            if self.dav.is_stopped() {
                return;
            }
            let (Ok(rel), Ok(found)) = (self.rel_of(&dir), crate::listing::read(&dir)) else { continue };
            let names: HashSet<String> = found.iter().map(|f| f.name.to_string_lossy().to_lowercase()).collect();
            for row in self.st().children(&rel).unwrap_or_default() {
                let name = row.e.path.rsplit('/').next().unwrap_or("");
                if !row.e.is_dir && !names.contains(&name.to_lowercase()) {
                    self.stand_in_gone(&dir.join(name));
                }
            }
            todo.extend(found.iter().filter(|f| f.is_filled_dir()).map(|f| dir.join(&f.name)));
        }
    }

    /// The delete of a file is sent when Windows tells that its last program closed it. It does not tell so when that was this
    /// program: it reads what it uploads, and looks at files. Such a delete is sent when no file has the NTFS id any more.
    ///
    /// Before, it was never sent. The server kept the file, and it came back at the next start.
    fn send_unclosed(&self) {
        let due: Vec<(i64, PathBuf, String)> = {
            let mut all = locked(&self.unclosed);
            all.retain(|_, u| !u.sent || u.since.elapsed() < Duration::from_secs(600));
            all.iter().filter(|(_, u)| !u.sent && u.since.elapsed() >= CLOSE_WAIT).map(|(l, u)| (*l, u.path.clone(), u.id.clone())).collect()
        };
        for (local_id, path, id) in due {
            let gone = match path_of_id(&self.root, local_id) {
                Ok(None) => fs::symlink_metadata(&self.root).is_ok_and(|m| m.is_dir()),
                Ok(Some(p)) if p.starts_with(&self.root) => {
                    locked(&self.unclosed).remove(&local_id); // (not deleted after all)
                    continue;
                }
                _ => false, // still open in a program
            };
            // (Marked under the lock: `closed` can come in this moment.)
            let send = gone && locked(&self.unclosed).get_mut(&local_id).is_some_and(|u| !std::mem::replace(&mut u.sent, true));
            if send {
                logf!("{}: deleted here", path.display());
                self.enqueue(Work::DeleteFile { path, id, local_id: Some(local_id), since: None, guess: false });
            }
        }
    }

    /// The item at `path` is deleted now, or leaves the folder. A file that came back from the server a moment ago, at `path` or
    /// below it, goes with it: nobody has seen it, and it is not to be deleted on the server. A program that deletes a folder
    /// looks for what is left in it, and deletes that too.
    ///
    /// Before, the version of another device came back, was deleted by the program that was still at it, and that counted as a
    /// delete of a version that the user knew: the server's was deleted.
    ///
    /// The note in `unseen` is for the guard. Without it that version was deleted with its folder all the same, when it was
    /// downloaded on its way to the Recycle Bin: its row had an ETag again then.
    fn came_back_just_now(&self, path: &Path) {
        let key = path_key(path);
        let unseen: Vec<String> = locked(&self.restored).iter().filter(|(k, (t, _))| k.starts_with(&key) && t.elapsed() < SAVE_WAIT).map(|(_, (_, id))| id.clone()).collect();
        for id in unseen {
            locked(&self.unseen).insert(id.clone(), Instant::now());
            let st = self.st();
            for row in st.all_by_id(&id).unwrap_or_default() {
                logf!("{}: came back a moment ago, and is deleted by a program that was at it already; it is kept", row.e.path);
                if let Err(e) = st.upsert(&Entry { etag: String::new(), ..row.e }, None) {
                    logf!("that was not written down: {e}");
                }
            }
        }
    }

    /// Windows told that this item is deleted, or leaves the folder.
    fn note_told_gone(&self, local_id: i64) {
        let mut all = locked(&self.told_gone);
        if all.len() > 1000 {
            all.retain(|_, t| t.elapsed() < Duration::from_secs(60));
        }
        all.insert(local_id, Instant::now());
    }

    /// The item at `path` may have something to send, or a download or a freeing of space to do.
    fn look_at(&self, path: PathBuf) {
        if let Ok(md) = fs::symlink_metadata(&path) {
            if let Some(n) = self.to_move(&path, &md) {
                if md.is_file() && !is_placeholder(&path) {
                    let row = self.rel_of(&path).ok().and_then(|rel| self.st().get(&rel).ok().flatten());
                    self.note_stand_in(&path, row.as_ref());
                }
                let time = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
                return self.enqueue(Work::Send(path, n, (md.len(), time)));
            }
        }
        let folder = || {
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                return None;
            }
            let info = open_placeholder(&path).ok()?.info().ok()??;
            let row = self.st().get(&self.rel_of(&path).ok()?).ok()??;
            (row.e.is_dir && row.e.id.as_bytes() == info.blob()).then_some(info)
        };
        match folder() {
            Some(info) if info.is_in_sync() && info.pin_state() != PinState::Pinned => {} // as the server has it
            Some(_) => self.enqueue(Work::Folder(path)),
            None => self.enqueue(Work::Sync(path)),
        }
    }

    /// Ends the work of this engine (sign-out, quit): nothing new is begun, and the uploads and downloads that are
    /// under way are broken off. That is safe: the server puts an upload in place only when all of it has arrived,
    /// and a file counts as synced here only after that. `wait_stopped` waits for the end.
    ///
    /// Before, the worker looked for this only between two rounds, and a round was every file that waited: after a
    /// sign-out it went on uploading, while the database was emptied under it.
    pub fn stop_worker(&self) {
        self.dav.stop();
        if let Some(tx) = locked(&self.tx).take() {
            let _ = tx.send(Event::Stop);
        }
    }

    /// Waits until every thread of this engine has ended. Ok to go on after `limit` too: a thread that still waits
    /// for an answer of the server can send nothing more, and after `close_store` it can write nothing down.
    pub fn wait_stopped(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while self.alive.load(Ordering::SeqCst) > 0 {
            if Instant::now() > end {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// The database is let go: from here on this engine reads and writes nothing in it.
    pub fn close_store(&self) {
        match Store::closed() {
            Ok(none) => *self.st() = none,
            Err(e) => logf!("the database could not be closed: {e}"),
        }
    }

    /// The user signed in again to the same account: every request goes with the new login from now on.
    pub fn set_login(&self, user: &str, password: &str) {
        self.dav.set_login(user, password);
        self.note_ok();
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

    /// Where the server's item `id` is on this PC, or was when it was last seen here. None: not known for certain.
    fn place_of_server_id(&self, id: &str) -> Option<PathBuf> {
        if id.is_empty() {
            return None;
        }
        if let Some(step) = locked(&self.renames).all.values().rev().find(|s| s.id == id) {
            return Some(step.target.clone());
        }
        let mut rows = self.st().all_by_id(id).ok()?;
        if rows.len() == 1 { rows.pop().map(|r| self.local_of(&r.e.path)) } else { None }
    }

    /// Server path to read from: follows a pending local rename (the server still has the old name).
    fn source_rel(&self, path: &Path) -> CResult<String> {
        let source = locked(&self.renames).source_of(path);
        self.rel_of(&source)
    }

    /// The same for an item that carries the id `blob`: when the store has another item at that path, or none, the row with
    /// this id says where the server has it.
    fn source_by_id(&self, path: &Path, blob: &[u8]) -> CResult<String> {
        let rel = self.source_rel(path)?;
        let st = self.st();
        if blob.is_empty() || st.get(&rel).map_err(cloud_error)?.is_some_and(|r| r.e.id.as_bytes() == blob) {
            return Ok(rel);
        }
        let rows = st.all_by_id(&String::from_utf8_lossy(blob)).map_err(cloud_error)?;
        Ok(if let [one] = rows.as_slice() { one.e.path.clone() } else { rel })
    }

    fn rename_pending(&self, path: &Path) -> bool {
        locked(&self.renames).touches(path)
    }

    fn net_error(&self, e: &DavError) -> CloudErrorKind {
        match e {
            DavError::Unreachable(_) => {
                self.status.offline.store(true, Ordering::Relaxed);
                CloudErrorKind::NetworkUnavailable
            }
            DavError::Unauthorized => {
                self.status.auth_failed.store(true, Ordering::Relaxed);
                if !self.sign_in_noted.swap(true, Ordering::SeqCst) {
                    self.feed.problem(Problem::sign_in());
                }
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
        if self.sign_in_noted.swap(false, Ordering::SeqCst) {
            self.feed.solved(feed::SIGN_IN);
        }
    }

    /// Children Windows can show: not blocked, a legal name, no name differing only in case (of such names the one
    /// this PC already has is shown, see `case_twins_hidden`).
    fn visible(&self, dir_rel: &str, entries: &[Entry]) -> rusqlite::Result<Vec<(Entry, String)>> {
        let bl = self.blocks();
        let mut out = Vec::new();
        let mut skipped = Vec::new();
        let name_of = |e: &Entry| e.path.rsplit('/').next().unwrap_or("").to_string();
        let mut hides = false;
        self.note_there(dir_rel, entries);
        let shown: Vec<&Entry> = entries
            .iter()
            .filter(|e| e.path != dir_rel && parent_of(&e.path) == dir_rel)
            .filter(|e| {
                let blocked = bl.is_blocked(&e.path, e.is_dir);
                hides |= blocked;
                !blocked
            })
            .collect();
        self.st().set_hides(dir_rel, hides)?;
        let legal = || shown.iter().filter(|e| windows_name_ok(&name_of(e)));
        let mut lower = HashSet::new();
        let hidden = if legal().all(|e| lower.insert(name_of(e).to_lowercase())) {
            HashSet::new() // no two names differ only in case (nearly always): the store is not asked
        } else {
            let known: HashSet<String> = self.st().children(dir_rel)?.into_iter().map(|i| i.e.path).collect();
            crate::names::case_twins_hidden(legal().map(|e| e.path.as_str()), &known)
        };
        for e in shown {
            let name = name_of(e);
            if !windows_name_ok(&name) || hidden.contains(&e.path) {
                // (Nobody misses what macOS puts into folders by itself.)
                if guard::counts(e) {
                    skipped.push(e.path.clone());
                }
                continue;
            }
            out.push((e.clone(), name));
        }
        let changed = {
            let mut seen = locked(&self.skipped);
            let before: Vec<String> = seen.iter().filter(|p| parent_of(p) == dir_rel).cloned().collect();
            for p in skipped.iter().filter(|p| !before.contains(p)) {
                logf!("skipped (name not allowed on Windows): {p}");
            }
            seen.retain(|p| parent_of(p) != dir_rel);
            seen.extend(skipped.iter().cloned());
            before.len() != skipped.len() || before.iter().any(|p| !seen.contains(p))
        };
        if changed {
            self.tell_hidden();
        }
        Ok(out)
    }

    /// The window lists what is online and not shown here, and what has another name there that Windows can't show.
    fn tell_hidden(&self) {
        let all: BTreeSet<String> = locked(&self.skipped).iter().cloned().chain(self.dav.names.theirs()).collect();
        self.status.skipped_names.store(all.len(), Ordering::Relaxed);
        self.feed.names(feed::HIDDEN, &all);
    }

    /// Links are not synced: the window says so (as the Mac app does). Not of those on the block list.
    fn note_links(&self, found: Vec<String>) {
        let bl = self.blocks();
        let new: Vec<String> = found.into_iter().filter(|l| !bl.is_blocked(l, false) && !bl.is_blocked(l, true)).collect();
        let mut all = locked(&self.links);
        let before = all.len();
        all.extend(new);
        if all.len() != before {
            self.feed.names(feed::LINKS, &all);
        }
    }

    /// What the lists of names have in them and is not so any more goes out of them.
    fn check_names(&self) {
        let bl = self.blocks();
        {
            let mut links = locked(&self.links);
            links.retain(|l| !bl.is_blocked(l, false) && !bl.is_blocked(l, true) && fs::symlink_metadata(self.local_of(l)).is_ok_and(|m| m.file_type().is_symlink()));
            self.feed.names(feed::LINKS, &links);
        }
        {
            let mut only = locked(&self.only_here);
            only.retain(|p| fs::symlink_metadata(self.local_of(p)).is_ok_and(|m| bl.is_blocked(p, m.is_dir())));
            self.feed.names(feed::ONLY_HERE, &only);
        }
        {
            let st = self.st();
            locked(&self.skipped).retain(|p| matches!(st.get(parent_of(p)), Ok(Some(_)) | Err(_)));
        }
        self.tell_hidden();
    }

    /// Writes down the item `k` of a folder list, for an item that is at its place on this PC already. Ok(false):
    /// what is here is not (or may not be) the version in the list. Then the store does not say that it is, and the
    /// folder has to be listed again: the next check of the server brings the item up to date.
    ///
    /// Before, the version in the list was written down in every case. A file here that was out of date then
    /// counted as current, and its new version did not arrive until it changed once more; the same for the
    /// changes in a sub-folder.
    fn note_present(&self, k: &Entry, local: &Path) -> anyhow::Result<bool> {
        if self.is_other_kind(local, k) {
            return Ok(false); // the next check sees to it (`take_place`)
        }
        if k.is_dir {
            let taken = match self.st().get(&k.path)? {
                Some(old) => old.e.is_dir && !old.listed,
                None => folder_state(local) == FolderState::Partial,
            };
            if taken {
                self.stands_for(local, &k.id);
            }
        }
        let st = self.st();
        match st.get(&k.path)? {
            Some(old) if old.e.id == k.id && old.e.etag == k.etag => Ok(true),
            Some(old) if k.is_dir && old.e.is_dir && !old.listed => {
                st.upsert(k, None)?;
                Ok(true)
            }
            Some(_) => Ok(false),
            None if k.is_dir && folder_state(local) == FolderState::Partial => {
                st.upsert(k, Some(false))?;
                Ok(true)
            }
            None if k.is_dir => Ok(false), // filled here already: taken over by the next check (`adopt_folder`)
            None => {
                let current = has_id(local, &k.id) && is_version(local, k);
                let mut row = k.clone();
                if !current {
                    row.etag.clear();
                }
                st.upsert(&row, Some(false))?;
                Ok(current)
            }
        }
    }

    /// What is at `path` here is what the server has at `rel`, as far as names tell: no rename that still waits has put
    /// another item there.
    fn is_in_place(&self, path: &Path, rel: &str) -> bool {
        self.source_rel(path).is_ok_and(|s| s == rel)
    }

    /// The folder at `local` is the server's folder `id` from now on (it was deleted there and made again): its
    /// placeholder says so too. A delete or rename made here is one of the item that the placeholder names. Returns
    /// whether it has that id now. (To be asked for only when `is_in_place`, and not while the store is held.)
    ///
    /// Before, only the row got the new id. A delete or rename of such a folder did not reach the server then, and the
    /// folder was not shown here any more.
    fn stands_for(&self, local: &Path, id: &str) -> bool {
        if id.is_empty() || !fs::symlink_metadata(local).is_ok_and(|m| m.is_dir()) {
            return false;
        }
        let Ok(mut ph) = open_placeholder(local) else { return false };
        match ph.info() {
            Ok(Some(i)) if i.blob() == id.as_bytes() => return true,
            Ok(Some(_)) => {}
            _ => return false, // made here, and no placeholder yet
        }
        let r = ph.update(UpdateOptions::default().blob(id.as_bytes()), None).map(|_| ());
        if let Err(e) = &r {
            logf!("{}: its placeholder does not get its new id: {e}", local.display());
        }
        r.is_ok()
    }

    /// An item was deleted or renamed here, and the store has another one at its path `rel`. When that one is not here
    /// either, it comes back at the next check: before, it was on the server and nothing showed it here.
    fn bring_back(&self, rel: &str) -> rusqlite::Result<()> {
        let local = self.local_of(rel);
        let Some(row) = self.st().get(rel)? else { return Ok(()) };
        let gone = fs::symlink_metadata(&local).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if rel.is_empty() || !gone || self.rename_pending(&local) || self.blocks().is_blocked(rel, row.e.is_dir) {
            return Ok(());
        }
        logf!("{rel}: the server has another item there than the one that was here; it comes back");
        let st = self.st();
        st.delete_tree(rel)?;
        st.relist(parent_of(rel))?;
        self.check_soon.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// The server has a file at the place of a folder that is here, or a folder at the place of a file.
    fn is_other_kind(&self, local: &Path, k: &Entry) -> bool {
        fs::symlink_metadata(local).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir() != k.is_dir)
    }

    /// What is at the place of the server's item `rel` here is of the other kind, and stays: it gets a name of its own,
    /// and is sent as new. (What of it is only in the cloud goes: this is not the server's item any more.)
    ///
    /// Before, neither of the two moved: the server's item never showed up, and the one here was never sent, though both
    /// were tried again and again.
    fn make_way(&self, local: &Path, rel: &str) -> anyhow::Result<()> {
        for n in 1..=20 {
            let new = conflict_name(rel, n);
            let to = self.local_of(&new);
            let moved = {
                let sent = locked(&self.on_the_way);
                ensure!(!is_among(&sent, local), "what is at the place of {rel} here is being sent");
                move_no_replace(local, &to)
            };
            match moved {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("another item has the place of {rel} here")),
            }
            logf!("{rel}: the server has a file there and this PC a folder, or the other way round; what is here is {new} from now on");
            if let Err(e) = self.make_new(&to, &new) {
                logf!("{new}: {e:#}");
            }
            if fs::symlink_metadata(&to).is_ok() {
                self.feed.did(Did::Conflict, rel);
                self.feed.problem(Problem::conflict(rel, &new));
                self.enqueue(Work::Sync(to));
                self.look_soon.store(true, Ordering::Relaxed);
            }
            return Ok(());
        }
        anyhow::bail!("no free name for what is at the place of {rel} here")
    }

    /// `make_way`, for an item in the list of a folder, and the placeholder of the server's item. Ok(false): not now.
    fn take_place(&self, k: &Entry, name: &str, dir: &Path) -> anyhow::Result<bool> {
        let local = dir.join(name);
        if self.blocks().is_blocked(&k.path, !k.is_dir) {
            return Ok(true); // what is here is on the block list ("name/" is for folders only): it stays
        }
        if locked(&self.renames).touches(&local) {
            return Ok(false);
        }
        let new = self.make_way(&local, &k.path).and_then(|()| Ok(create_info(k, name).create(dir).map(|_| ())?));
        if let Err(e) = new {
            logf!("{}: {e:#}; the next check tries again", k.path);
            return Ok(false);
        }
        let st = self.st();
        st.delete_tree(&k.path)?;
        st.upsert(k, Some(false))?;
        drop(st);
        self.note_made_one(&local, &k.path);
        Ok(true)
    }

    /// Creates placeholders for a folder's server children (outside a fetch_placeholders callback).
    fn populate(&self, rel: &str) -> anyhow::Result<()> {
        let dav::Listing { entries, unclear } = self.dav.list(rel, 1)?;
        let dir = self.local_of(rel);
        let mut complete = unclear.is_empty();
        for (k, name) in &self.visible(rel, &entries)? {
            let local = dir.join(name);
            if local.exists() {
                complete &= self.is_in_place(&local, &k.path) && self.note_present(k, &local)?;
                continue;
            }
            // Before, an item whose placeholder could not be made was written down all the same. It then counted as
            // known, no check made it again, and it stayed missing here.
            match create_info(k, name).create(&dir) {
                Ok(_) => self.st().upsert(k, Some(false))?,
                Err(e) => {
                    logf!("create placeholder {}: {e}; the next check tries again", k.path);
                    complete = false;
                }
            }
        }
        if let Some(me) = entries.iter().find(|e| e.path == rel) {
            self.note_listed(me, complete)?;
        }
        self.note_made(&dir, rel);
        if dir != self.root {
            open_placeholder(&dir)?.update(UpdateOptions::default().has_no_children(), None)?;
        }
        Ok(())
    }

    /// The folder `me` is listed here from now on. Not `complete`: it, and the folders above it, are listed again at
    /// the next check of the server.
    fn note_listed(&self, me: &Entry, complete: bool) -> rusqlite::Result<()> {
        locked(&self.changed_unopened).remove(&me.path);
        let st = self.st();
        st.upsert(me, Some(true))?;
        if !complete {
            st.relist(&me.path)?;
        }
        Ok(())
    }

    // MARK: What happened while the app was not running

    /// Looks at the folder at the start: what was renamed, moved or removed in it while Cloud Sync was not running.
    /// Windows reports nothing about that time, and holds back every new delete and rename meanwhile (see `connect`). The rules are in census.rs; in short:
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
    /// An item that can't be read says nothing, and nothing is concluded about it or about what is in it. Before, one
    /// such item ended the whole look: while it stayed unreadable, no rename or delete made while the app was closed
    /// was ever found. An error of the Cloud Sync folder itself or of the database still ends it.
    fn census(&self) -> anyhow::Result<()> {
        // The NTFS ids in the store are those of the folder they were written down in. Another folder at this
        // path (made anew, restored, on another drive): none of them counts.
        let root = root_identity(&self.root)?;
        if self.st().meta("root")?.as_deref() != Some(root.as_str()) {
            let st = self.st();
            st.clear_local_ids()?;
            st.set_meta("root", &root)?;
            st.forget_changes(i64::MAX)?;
        }
        if !self.st().get("")?.is_some_and(|r| r.listed) {
            self.st().forget_changes(i64::MAX)?;
            return Ok(()); // a new or lost database knows nothing to compare with
        }
        let (all, noted) = {
            let st = self.st();
            (st.all()?, st.journal()?)
        };
        let rows: Vec<Row> = all
            .into_iter()
            .map(|i| Row { rel: i.e.path, id: i.e.id, is_dir: i.e.is_dir, listed: i.listed, local_id: i.local_id })
            .collect();
        // First the changes that waited for the server when the app ended (paused, offline), in their order.
        let last = noted.last().map(|(n, _)| *n);
        let here = |rel: &str, id: &str| {
            let info = open_placeholder(&self.local_of(rel)).ok().and_then(|p| p.info().ok().flatten());
            info.is_some_and(|i| i.blob() == id.as_bytes())
        };
        let crate::census::Replayed { rows, stored, waiting } = crate::census::replay(rows, noted.into_iter().map(|(_, n)| n).collect(), &here);
        let first = locked(&self.renames).all.keys().next_back().map_or(0, |n| n + 1);
        for n in waiting {
            logf!("goes on after the start: {n:?}");
            let local = |rel: &str| self.local_of(rel);
            // (Each with the id it had: by now the names can belong to other items. Before, the id was looked up anew, and
            // after a second start a change was that of another item.)
            match n {
                Noted::Rename { from, to, id, replaced, local_id } => {
                    let replaced = replaced.map(|(server_id, local_id)| Replaced { server_id, local_id });
                    self.enqueue_rename(local(&from), local(&to), id, replaced, local_id);
                }
                Noted::DeleteFile { path, id, local_id, guess } => self.enqueue(Work::DeleteFile { path: local(&path), id, local_id, since: None, guess }),
                Noted::DeleteDirectory { path, id, local_id } => self.enqueue(Work::DeleteDirectory { path: local(&path), id, local_id }),
                Noted::MovedOut { path, id, local_id } => self.enqueue(Work::MovedOut { path: local(&path), id, local_id, since: Instant::now() }),
            }
        }
        // (A folder that was new then can have got its real name while the app was closed.)
        let steps: Vec<u64> = locked(&self.renames).all.range(first..).map(|(n, _)| *n).collect();
        steps.into_iter().for_each(|n| self.put_right(n));
        if let (Some(last), Some(tx)) = (last, locked(&self.tx).as_ref()) {
            let _ = tx.send(Event::Taken(last));
        }
        let in_store = |rel: &str| stored.get(rel).cloned().unwrap_or_else(|| rel.to_string());
        let seen = self.seen(&rows.iter().map(|r| (r.rel.as_str(), r)).collect())?;
        let bl = self.blocks();
        // Folders that are filled here though the store does not have them as listed: Windows never asks for their list
        // again, and without this no change in them, on either side, would ever be seen. The next check takes them over.
        // (Before, a folder that was opened for the first time below a rename that waited became one.)
        let by_rel: HashMap<&str, &Row> = rows.iter().map(|r| (r.rel.as_str(), r)).collect();
        for s in seen.iter().filter(|s| s.is_dir && s.filled && s.server_id.is_some() && !bl.is_blocked(&s.rel, true)) {
            if by_rel.get(s.rel.as_str()).is_none_or(|r| !r.listed && Some(&r.id) == s.server_id.as_ref()) {
                self.st().relist(&in_store(parent_of(&s.rel)))?;
            }
        }
        {
            // Files whose NTFS id the store does not have, and that are not here: they can be anywhere on this drive.
            let there: HashSet<&str> = seen.iter().filter_map(|s| s.server_id.as_deref()).collect();
            *locked(&self.lost_track) = rows.iter().filter(|r| !r.is_dir && r.local_id.is_none() && !there.contains(r.id.as_str())).map(|r| r.id.clone()).collect();
        }
        let mut ids = Vec::new();
        // (old path, new path; None: it is in the Recycle Bin)
        let mut told: Vec<crate::census::Told> = Vec::new();
        let mut missing = Vec::new();
        for finding in crate::census::compare(&rows, &seen, &|rel, dir| bl.is_blocked(rel, dir)) {
            match finding {
                Finding::Here { rel, local_id } => ids.push((in_store(&rel), local_id)),
                Finding::Moved { from, to } => {
                    // (A rename that waits says so already: see `put_right`.)
                    let row = by_rel.get(from.as_str());
                    if row.is_some_and(|r| locked(&self.renames).now_of(&self.local_of(&in_store(&from)), Some(&r.id), 0) == self.local_of(&to)) {
                        continue;
                    }
                    logf!("renamed or moved while Cloud Sync was not running: {from} -> {to}");
                    told.push((from, Some(to)));
                }
                Finding::Missing { rel, local_id } => {
                    let path = self.local_of(&rel);
                    let place = match local_id.map(|id| self.place_of(id, &path)).transpose() {
                        Ok(p) => p.flatten(),
                        Err(e) => {
                            logf!("{rel}: not at its place, and where it went can't be read ({e}); looked at again at the next start");
                            continue;
                        }
                    };
                    // In a folder that got another name while it was looked through, or that can't be read.
                    let row = by_rel.get(rel.as_str());
                    let now = local_id.filter(|_| place == Some(Place::InRoot)).and_then(|id| path_of_id(&self.root, id).ok().flatten());
                    let now = now.and_then(|p| canonical_path(&p).ok()).filter(|p| row.is_some_and(|r| has_id(p, &r.id)));
                    if let Some(to) = now.and_then(|p| self.rel_of(&p).ok()).filter(|to| *to != rel) {
                        logf!("renamed or moved while Cloud Sync was not running: {rel} -> {to}");
                        told.push((rel, Some(to)));
                        continue;
                    }
                    if place == Some(Place::InRoot) {
                        // Somewhere in the folder, where it could not be read: not deleted, and it must not come
                        // back from the server beside itself.
                        logf!("{rel}: moved to a place in the folder that can't be read; looked at again at the next start");
                        continue;
                    }
                    if place == Some(Place::RecycleBin) {
                        logf!("sent to the Recycle Bin while Cloud Sync was not running: {rel}");
                        told.push((rel, None));
                    } else {
                        logf!("{rel}: not on this PC any more, and nothing shows that it was deleted here; it comes back from the server");
                        missing.push(rel);
                    }
                }
            }
        }
        // Folders that were deleted online and made again there: up to 4.5.19 their placeholders kept the id of the old one.
        // (It is the folder of the row: the store has no NTFS id of another one there, and the id that it carries belongs to
        // no item that is at its own place.)
        let placed: HashMap<&str, &Seen> = seen.iter().map(|s| (s.rel.as_str(), s)).collect();
        let owns_its_id = |id: &str| rows.iter().any(|r| r.id == id && placed.get(r.rel.as_str()).is_none_or(|s| s.server_id.as_deref() != Some(id)));
        for s in seen.iter().filter(|s| s.is_dir) {
            let (Some(id), Some(row)) = (&s.server_id, by_rel.get(s.rel.as_str())) else { continue };
            let same_folder = row.local_id.is_none() || row.local_id == s.local_id;
            let path = self.local_of(&s.rel);
            if !row.is_dir || row.id == *id || !same_folder || owns_its_id(id) || self.rename_pending(&path) {
                continue;
            }
            if self.stands_for(&path, &row.id) {
                logf!("{}: has the id of the server's folder now", s.rel);
                ids.extend(s.local_id.map(|l| (in_store(&s.rel), l)));
            }
        }
        {
            // (What was moved out of such a folder is still that item: its row stays for the move.)
            // The same for one that was moved out before, by a rename that still waits. (Before, its row went, and it could not
            // be opened when it was only in the cloud.)
            let gone = |rel: &str| missing.iter().any(|m| rel == m || rel.strip_prefix(m.as_str()).is_some_and(|r| r.starts_with('/')));
            let waits = stored.iter().filter(|(rel, _)| !gone(rel)).map(|(_, was)| was.clone());
            let moved: Vec<String> = told.iter().filter(|(_, to)| to.is_some()).map(|(from, _)| in_store(from)).chain(waits).collect();
            let moved: HashSet<&str> = moved.iter().map(String::as_str).collect();
            let st = self.st();
            for rel in missing.iter().map(|m| in_store(m)) {
                st.delete_tree_but(&rel, &moved)?;
                st.relist(parent_of(&rel))?;
            }
        }
        let mut n = 0;
        let mut between = |path: &str| loop {
            n += 1;
            let name = join(parent_of(path), &crate::names::name_in_between(path.rsplit('/').next().unwrap_or(path), n));
            if !by_rel.contains_key(name.as_str()) && fs::symlink_metadata(self.local_of(&name)).is_err() {
                return name;
            }
        };
        let steps = crate::census::in_order(&told, &mut between).into_iter().map(|(i, from, to)| {
            let row = by_rel.get(told[i].0.as_str());
            (self.local_of(&from), to.map(|t| self.local_of(&t)), row.map(|r| r.id.clone()).unwrap_or_default(), row.and_then(|r| r.local_id))
        });
        self.enqueue_in_order(steps.collect());
        self.st().set_local_ids(&ids)?;
        Ok(())
    }

    /// Every item on the disk below the Cloud Sync folder, down through each folder that is filled here.
    ///
    /// `rows`: what the store has. An item at its place with the NTFS id the store has for it is the very file or
    /// folder it was, so it is not opened to read which item of the server it is. That spares nearly all of them.
    fn seen(&self, rows: &HashMap<&str, &Row>) -> std::io::Result<Vec<Seen>> {
        let mut out = Vec::new();
        let mut todo = vec![(self.root.clone(), String::new())];
        // What can't be read is there, and no more is known of it.
        let unknown = |rel: String, is_dir: bool| Seen { rel, is_dir, server_id: None, local_id: None, filled: false };
        while let Some((dir, rel)) = todo.pop() {
            let entries = match crate::listing::read(&dir) {
                Ok(e) => e,
                Err(e) if rel.is_empty() => return Err(e),
                Err(e) => {
                    logf!("{rel}: its content can't be read ({e}); nothing is concluded about it");
                    if let Some(s) = out.iter_mut().find(|s: &&mut Seen| s.rel == rel) {
                        *s = unknown(rel, true);
                    }
                    continue;
                }
            };
            for entry in entries {
                let (path, child) = (dir.join(&entry.name), join(&rel, &entry.name.to_string_lossy()));
                let one = || -> std::io::Result<Seen> {
                    if entry.is_link {
                        return Ok(Seen { rel: child.clone(), is_dir: false, server_id: None, local_id: None, filled: false });
                    }
                    let row = rows.get(child.as_str()).filter(|r| r.is_dir == entry.is_dir && r.local_id == Some(entry.local_id));
                    let (server_id, local_id) = match (entry.placeholder, row) {
                        (None, _) => (None, None),
                        (Some(_), Some(row)) => (Some(row.id.clone()), Some(entry.local_id)),
                        (Some(_), None) => {
                            let info = open_placeholder(&path)?.info().map_err(std::io::Error::other)?;
                            (info.as_ref().map(|i| String::from_utf8_lossy(i.blob()).into_owned()), info.as_ref().map(|i| i.file_id()))
                        }
                    };
                    Ok(Seen { rel: child.clone(), is_dir: entry.is_dir, server_id, local_id, filled: entry.is_filled_dir() })
                };
                match one() {
                    Ok(s) => {
                        if s.filled {
                            todo.push((path, child));
                        }
                        out.push(s);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // removed while this ran
                    Err(e) => {
                        logf!("{child}: can't be read ({e}); nothing is concluded about it");
                        out.push(unknown(child, entry.is_dir));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Writes down the NTFS id of each item in the folder `dir` that is another one than the store has, or that it has none of.
    /// `rows`: what the store has in it, by path.
    fn note_ids(&self, dir: &Path, rel: &str, found: &[crate::listing::Found], rows: &HashMap<String, crate::store::Item>) {
        let new: Vec<(String, i64)> = found
            .iter()
            .filter(|f| f.placeholder.is_some() && !f.is_link)
            .filter_map(|f| Some((f, rows.get(&join(rel, &f.name.to_string_lossy())).filter(|r| r.local_id != Some(f.local_id) && r.e.is_dir == f.is_dir)?)))
            .filter(|(f, r)| has_id(&dir.join(&f.name), &r.e.id))
            .map(|(f, r)| (r.e.path.clone(), f.local_id))
            .collect();
        for (path, local_id) in &new {
            if let Some(r) = rows.get(path) {
                locked(&self.removed_here).back(&r.e.id, *local_id);
            }
        }
        if let Err(e) = self.st().set_local_ids(&new) {
            logf!("{rel}: the ids of what is in it were not written down: {e}");
        }
    }

    /// The placeholders in the folder `dir` were just made: their NTFS ids are written down at once.
    ///
    /// Before, that was done when Windows told about them, a moment later. When Cloud Sync was quit in that moment, nothing
    /// said at the next start where a file had gone that was moved out of the folder meanwhile: a new file with its name went
    /// over it on the server, which had its only copy.
    fn note_made(&self, dir: &Path, rel: &str) {
        let rows = match self.st().children(rel) {
            Ok(r) => r.into_iter().map(|i| (i.e.path.clone(), i)).collect(),
            Err(e) => return logf!("{rel}: the ids of what is in it were not written down: {e}"),
        };
        match crate::listing::read(dir) {
            Ok(found) => self.note_ids(dir, rel, &found, &rows),
            Err(e) => logf!("{rel}: the ids of what is in it were not written down: {e}"),
        }
    }

    /// The same for one item.
    fn note_made_one(&self, local: &Path, rel: &str) {
        if let Ok(ph) = open_placeholder(local) {
            self.note_local_id(rel, &ph);
        }
    }

    /// Looks through the folder `dir` and everything below it that is filled here, and has every item looked at that
    /// may have changed: new, edited, to be downloaded or freed. Not the ones that are as the store has them.
    ///
    /// Before, every item was put in the line, at every start and each time a folder changed: with 443,000 items the
    /// tray said "292,868 changes waiting" when there was nothing to send, and what had changed waited among them.
    fn look_for_changes(&self, dir: &Path) {
        let _busy = Counter::new(&self.status.working);
        let mut todo = vec![dir.to_owned()];
        let bl = self.blocks();
        while let Some(dir) = todo.pop() {
            if self.dav.is_stopped() {
                return;
            }
            let Ok(rel) = self.rel_of(&dir) else { continue };
            let found = match crate::listing::read(&dir) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    logf!("{rel}: its content can't be read ({e}); changes in it are not seen");
                    continue;
                }
            };
            // (A store that can't be read says nothing about them: then each one is looked at.)
            let rows: HashMap<String, crate::store::Item> =
                self.st().children(&rel).unwrap_or_default().into_iter().map(|i| (i.e.path.clone(), i)).collect();
            let keep = !rel.is_empty() && open_placeholder(&dir).ok().and_then(|p| p.info().ok().flatten()).is_some_and(|i| i.pin_state() == PinState::Pinned);
            if keep && found.iter().any(|f| !f.pinned && !f.is_link) {
                self.look_at(dir.clone()); // "Always keep on this device" is to reach what is new in it
            }
            // The NTFS ids of what was listed since the last start: by them an item is found under any name (`whereabouts`).
            self.note_ids(&dir, &rel, &found, &rows);
            if found.iter().any(|f| f.is_link) {
                self.note_links(found.iter().filter(|f| f.is_link).map(|f| join(&rel, &f.name.to_string_lossy())).collect());
            }
            for f in found {
                let (path, child) = (dir.join(&f.name), join(&rel, &f.name.to_string_lossy()));
                if bl.is_blocked(&child, f.is_dir) {
                    continue; // nothing in it is synced
                }
                if f.placeholder.is_none() && !f.is_dir && !f.is_link {
                    self.note_stand_in(&path, rows.get(&child));
                    self.enqueue(Work::Send(path.clone(), f.size, (f.size, f.mtime)));
                } else if f.needs_a_look(rows.get(&child)) {
                    self.look_at(path.clone());
                }
                if f.is_filled_dir() {
                    todo.push(path);
                }
            }
        }
    }

    // MARK: Server -> PC

    /// Items were taken off the block list. While they were blocked, nothing that was done here or online was carried
    /// over, and their rows are as old as that. Each is compared with this PC and with the server, before anything else
    /// is concluded from its row:
    ///
    /// - Here, and not on the server any more: this PC's copy is sent as a new file.
    /// - On the server, and not here any more: the row goes, and the item comes back at the next check.
    /// - On both: it is synced from now on like any other.
    ///
    /// So nothing is deleted on either side. Until an item is compared, it counts as blocked (`blocklist::Blocks`), also
    /// after a restart, and whether the list was changed in the window or in the file.
    ///
    /// Before, the old rows counted at once. The only copy of a file that was deleted online meanwhile was removed here,
    /// and what was removed here only was deleted on the server.
    fn settle_unblocked(&self) -> anyhow::Result<()> {
        let bl = self.blocks();
        if bl.lines_went() {
            let rows = self.st().all()?;
            let free = rows.into_iter().filter(|i| !i.e.path.is_empty() && bl.was_listed(&i.e.path, i.e.is_dir) && !bl.is_listed(&i.e.path, i.e.is_dir));
            let free = topmost(free.map(|i| i.e.path).collect());
            logf!("taken off the block list: {} items (and what is in them) are compared with the server", free.len());
            let unsure = {
                let st = self.st();
                st.add_unsure(&free)?;
                st.unsure()?
            };
            self.block.set_unsure(unsure);
            // Also what was never here, because it was blocked when its folder was listed. (In this order: the folders are
            // not listed by the old list again, and when the app ends in between, the lines are dealt with once more.)
            //
            // Before, such an item showed up only when something else changed in its folder on the server.
            let ever = self.block.dealt_with(&bl);
            self.st().relist_hiding()?;
            self.note_lines(&ever);
            self.look_soon.store(true, Ordering::Relaxed); // also for what never had a row: made here while it was blocked
        }
        let mut by_parent: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for path in self.st().unsure()? {
            by_parent.entry(parent_of(&path).to_string()).or_default().push(path);
        }
        for (parent, paths) in by_parent {
            self.go_on()?;
            // (A rename that waits: the item is not at its place here. After that.)
            if self.rename_pending(&self.local_of(&parent)) || paths.iter().any(|p| self.rename_pending(&self.local_of(p))) {
                continue;
            }
            let dav::Listing { entries: there, unclear } = match self.dav.list(&parent, 1) {
                Ok(l) => l,
                Err(DavError::NotFound) => Default::default(), // the folder is gone, and they with it
                Err(e) if ends_a_check(&e) => return Err(e.into()),
                Err(e) => {
                    logf!("{parent}: what was taken off the block list in it can't be compared yet: {e}");
                    continue;
                }
            };
            for path in paths.iter().filter(|p| !unclear.contains(p)) {
                match self.compare_unblocked(path, there.iter().find(|e| e.path == *path)) {
                    Ok(()) => {}
                    Err(e) if e.downcast_ref::<DavError>().is_some_and(ends_a_check) => return Err(e),
                    Err(e) => {
                        logf!("{path}: taken off the block list, and can't be compared yet: {e:#}");
                        continue;
                    }
                }
                let unsure = {
                    let st = self.st();
                    st.drop_unsure(path)?;
                    st.relist(&parent)?;
                    st.unsure()?
                };
                self.block.set_unsure(unsure);
                self.look_soon.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// One of these items, with what is in it. `there`: what the server has at its path.
    fn compare_unblocked(&self, rel: &str, there: Option<&Entry>) -> anyhow::Result<()> {
        self.go_on()?;
        let Some(row) = self.st().get(rel)? else { return Ok(()) };
        if self.blocks().is_listed(rel, row.e.is_dir) {
            return Ok(()); // by another line
        }
        let local = self.local_of(rel);
        match fs::symlink_metadata(&local) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                logf!("{rel}: removed here while it was blocked; it comes back if the server still has it");
                let st = self.st();
                st.delete_tree(rel)?;
                st.relist(parent_of(rel))?;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        }
        let mine = has_id(&local, &row.e.id);
        let Some(there) = there.filter(|e| e.id == row.e.id && e.is_dir == row.e.is_dir) else {
            logf!("{rel}: the server does not have it any more; what is on this PC is sent as new");
            // (First the files, then the rows: when it ends in between, the rest is done at the next check.)
            self.make_new(&local, rel)?;
            self.st().delete_tree(rel)?;
            return Ok(());
        };
        if !mine {
            // Another item has its place. A file made here goes up as the new version of it, like any that is saved in the
            // place of another; everything else is on its own.
            if row.e.is_dir || is_placeholder(&local) {
                if is_placeholder(&local) {
                    self.make_new(&local, rel)?;
                }
                self.st().delete_tree(rel)?;
            }
            return Ok(());
        }
        if !row.e.is_dir {
            return Ok(());
        }
        let known = self.st().children(rel)?;
        // The same ETag: nothing in it changed on the server, however deep.
        let list = if there.etag == row.e.etag && !row.e.etag.is_empty() { None } else { Some(self.dav.propfind(rel, 1)?) };
        for child in known {
            let there = match &list {
                None => Some(&child.e),
                Some(l) => l.iter().find(|e| e.path == child.e.path),
            };
            self.compare_unblocked(&child.e.path, there)?;
        }
        if list.is_some() {
            self.st().relist(rel)?;
        }
        Ok(())
    }

    /// The server does not have the item at `path` (or below it) any more, and this PC keeps it: it counts as made here,
    /// and is sent. A placeholder that holds nothing goes: its content is nowhere.
    fn make_new(&self, path: &Path, rel: &str) -> anyhow::Result<()> {
        self.make_new_but(path, rel, &|r, dir| self.blocks().is_listed(r, dir)).map(|_| ())
    }

    /// The same, but not for what is below `path` and `skip(rel, is_folder)`. What it did not find as new yet, and what it
    /// could not deal with.
    fn make_new_but(&self, path: &Path, rel: &str, skip: &dyn Fn(&str, bool) -> bool) -> anyhow::Result<Made> {
        let mut made = Made::default();
        let md = fs::symlink_metadata(path)?;
        if md.file_type().is_symlink() {
            return Ok(made);
        }
        let mut disk = Disk { only_cloud: true, notes: &self.removed_here };
        if md.is_dir() {
            if folder_state(path) == FolderState::Partial {
                made.failed |= crate::names::remove_gone(&mut disk, path, rel, &|_, _| false, &mut Vec::new()) == Gone::Failed;
                return Ok(made);
            }
            for c in fs::read_dir(path)? {
                let c = c?;
                let child = join(rel, &c.file_name().to_string_lossy());
                if !skip(&child, c.file_type().is_ok_and(|t| t.is_dir())) {
                    let below = self.make_new_but(&c.path(), &child, skip)?;
                    made = Made { new: made.new + below.new, failed: made.failed || below.failed };
                }
            }
        }
        let mut ph = open_placeholder(path)?;
        let Some(info) = ph.info()? else { return Ok(made) }; // made here, and never sent
        if md.is_file() && info.modified_data_size() == 0 && info.on_disk_data_size() < md.len() as i64 {
            drop(ph);
            logf!("{rel}: was only in the cloud, or not all of it was here, and the server does not have it any more");
            made.failed |= crate::names::remove_gone(&mut disk, path, rel, &|_, _| false, &mut Vec::new()) == Gone::Failed;
            return Ok(made);
        }
        if info.is_in_sync() {
            ph.mark_in_sync(false, None)?;
            made.new += 1;
        }
        Ok(made)
    }

    /// The item at `rel` is here, the server does not have it, and the store has no row for it or for what is in it: the
    /// database is a new one. What is on this disk as a whole goes up as new, under a name that is free there.
    ///
    /// Before, a file that was deleted online while the database was lost stayed here as "in sync" for good: it was never
    /// sent and never removed, and no other device had it.
    fn take_leftover(&self, rel: &str) {
        let path = self.local_of(rel);
        let bl = self.blocks();
        // (Known by now: the server has it after all, or this PC has sent it.)
        let known = |r: &str| self.st().get(r).map_or(true, |row| row.is_some_and(|row| !row.e.is_dir));
        let skip = |r: &str, dir: bool| bl.is_blocked(r, dir) || self.rename_pending(&self.local_of(r)) || known(r);
        let Ok(md) = fs::symlink_metadata(&path) else { return };
        if skip(rel, md.is_dir()) {
            return;
        }
        let made = self.make_new_but(&path, rel, &skip).unwrap_or_else(|e| {
            logf!("{rel}: only on this PC, and it can't be sent yet: {e:#}");
            Made { new: 1, failed: true } // (some of it may be done)
        });
        if made.failed {
            locked(&self.leftovers).insert(rel.into());
        }
        if made.new > 0 {
            logf!("{rel}: the server does not have it, and it is on this PC: it is sent as new");
            self.enqueue(Work::Sync(path));
            self.look_soon.store(true, Ordering::Relaxed);
        }
    }

    /// Checks the server for changes (cheap when nothing changed: one request).
    pub fn poll(&self) -> anyhow::Result<()> {
        let _busy = Counter::new(&self.status.working);
        // First what was taken off the block list: until then its rows are not to be trusted.
        if let Err(e) = self.settle_unblocked() {
            if let Some(d) = e.downcast_ref::<DavError>().filter(|d| ends_a_check(d)) {
                self.net_error(d);
                return Err(e);
            }
            // (These items count as blocked for another while.)
            logf!("what was taken off the block list is not compared yet: {e:#}");
        }
        // Taken here, so that it is used up also when this check fails.
        let approved = locked(&self.approved).take();
        let r = self.check(approved.clone());
        if r.is_ok() {
            self.check_names();
            self.ask_read_only();
            for rel in std::mem::take(&mut *locked(&self.leftovers)) {
                self.take_leftover(&rel);
            }
        }
        // (Not when the user paused in the middle of it: the answer counts for the check after the pause.)
        if approved.is_some() && r.as_ref().is_err_and(is_paused) {
            locked(&self.approved).get_or_insert_with(|| approved.unwrap_or_default());
        }
        r
    }

    /// Files that were not sent because the account may not write there: tried again as soon as it may. One question for a
    /// folder, however many files it is about.
    fn ask_read_only(&self) {
        let all: Vec<(String, char)> = locked(&self.read_only).keys().cloned().collect();
        for key in all {
            if self.go_on().is_err() {
                return;
            }
            match self.dav.rights(&key.0) {
                Ok((_, Some(rights))) if !rights.contains(key.1) => {
                    // (Only for as long as there is something to send.)
                    let mut map = locked(&self.read_only);
                    if let Some(files) = map.get_mut(&key) {
                        files.retain(|f| fs::symlink_metadata(self.local_of(f)).is_ok());
                        if files.is_empty() {
                            map.remove(&key);
                        }
                    }
                }
                Ok(_) | Err(DavError::NotFound) => {
                    logf!("{}: the permissions have changed; what waits for that is sent", key.0);
                    for f in locked(&self.read_only).remove(&key).into_iter().flatten() {
                        self.enqueue(Work::Retry(self.local_of(&f)));
                    }
                }
                Err(e) => logf!("{}: the permissions are not known: {e}", key.0),
            }
        }
    }

    fn check(&self, approved: Option<Arc<RemovedItems>>) -> anyhow::Result<()> {
        let root = match self.dav.stat("") {
            Ok(r) => r,
            Err(e) => {
                self.net_error(&e);
                return Err(e.into());
            }
        };
        self.note_ok();
        let known = self.st().get("")?;
        let listed = known.as_ref().is_some_and(|k| k.listed);
        if listed && known.as_ref().is_some_and(|k| k.e.etag == root.etag) {
            self.hold_removals(None)?;
            self.note_behind(vec![]);
            self.status.last_poll.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
            return Ok(());
        }
        // (Ok(false): something could not be applied yet. The top folder is then not stored as checked, and the
        // next check lists it again.)
        if listed {
            let mut pass = Pass { approved, ..Pass::default() };
            let applied = self.poll_dir("", &mut pass);
            let held = pass.survey.map(|s| s.held).filter(|h| !h.is_empty());
            // The next check has to find these folders as new again, to know what was moved there.
            if held.is_some() || !matches!(applied, Ok(true)) {
                let st = self.st();
                for folder in &pass.unopened {
                    st.relist(folder)?;
                }
            }
            if held.is_some() || applied.is_ok() {
                self.hold_removals(held)?;
            }
            if applied.is_ok() {
                self.note_behind(std::mem::take(&mut pass.behind));
            }
            applied?;
        } else {
            // The store has no listed root although Windows may already have populated it (database new or
            // lost): Windows won't ask again, so without this no server change would ever show up.
            logf!("root not listed in the store; adopting what is here");
            let all = self.adopt_folder("", 0)?;
            self.note_behind(if all { vec![] } else { vec![(String::new(), Behind::Later)] });
        }
        self.status.last_poll.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        Ok(())
    }

    /// What the server has and this PC does not show yet, after a check. The window says so, and the log.
    ///
    /// Before, such a check counted as successful, and the window said "Up to date" while the new version of a file waited for
    /// a program to close the old one.
    fn note_behind(&self, now: Vec<(String, Behind)>) {
        let before = std::mem::replace(&mut *locked(&self.behind), now.clone());
        for (rel, why) in now.iter().filter(|n| !before.contains(n)) {
            match why {
                Behind::InUse => logf!("{rel}: changed on the server; it waits here, because the file is open in a program or was changed on this PC"),
                Behind::Unclear => logf!("{rel}: the server lists it and gives no details of it; what is known of it stays as it is"),
                Behind::Later => {}
            }
        }
        // What only came at the wrong moment is looked at again at once, one time.
        if before.is_empty() && now.iter().any(|(_, w)| *w == Behind::Later) {
            self.check_soon.store(true, Ordering::Relaxed);
        }
        let unclear: Vec<&str> = now.iter().filter(|(_, w)| *w == Behind::Unclear).map(|(r, _)| r.as_str()).collect();
        match unclear.first() {
            Some(first) => self.feed.may_pass(Problem::unclear(first, unclear.len())),
            None => self.feed.solved(feed::UNCLEAR),
        }
    }

    /// What of the server is not shown here yet, for the window.
    pub fn behind(&self) -> Vec<(String, Behind)> {
        locked(&self.behind).clone()
    }

    /// What waits for the user's answer from now on (None: nothing).
    fn hold_removals(&self, items: Option<RemovedItems>) -> rusqlite::Result<()> {
        let n = items.as_ref().map_or(0, |i| i.len());
        self.st().set_meta(HELD, if n > 0 { "1" } else { "" })?;
        if n == 0 {
            locked(&self.looked_into).clear();
        }
        {
            // The same items as before keep their name.
            static LISTS: AtomicUsize = AtomicUsize::new(0);
            let mut held = locked(&self.held);
            let same = matches!((held.as_ref(), items.as_ref()), (Some((old, _)), Some(new)) if **old == *new);
            if !same {
                let name = || format!("{:x}-{}", chrono::Utc::now().timestamp_micros(), LISTS.fetch_add(1, Ordering::Relaxed));
                *held = items.filter(|i| !i.is_empty()).map(|i| (Arc::new(i), name()));
            }
        }
        match n {
            0 => self.feed.solved(feed::HELD),
            n => self.feed.problem(Problem::held(n)),
        }
        if self.status.held_removals.swap(n, Ordering::Relaxed) != n && n > 0 {
            logf!("the server no longer has {n} items; they stay here until you agree to remove them (menu)");
        }
        Ok(())
    }

    /// The user has agreed to removals, and no check has carried that out yet. (A restart would ask again.)
    pub fn has_answer(&self) -> bool {
        locked(&self.approved).is_some()
    }

    /// The items here that the server no longer has and that wait for the user's answer, and the name of this very list.
    pub fn held_list(&self) -> Option<(Arc<RemovedItems>, String)> {
        locked(&self.held).clone()
    }

    /// The user agreed to remove these items here. That is for them alone and for the next check alone: what the
    /// server loses after the user looked is asked about again.
    ///
    /// Before, it was a number that stayed until a check had nothing left to do. A second mass delete within that
    /// time was carried out without a question.
    pub fn approve_removals(&self, items: Arc<RemovedItems>) {
        logf!("removing {} items that the server no longer has: agreed", items.len());
        *locked(&self.approved) = Some(items);
    }

    /// The server no longer has the item at `path`: may it, and everything below it, be removed here now? Some(how
    /// many items that are): yes.
    ///
    /// The first time in a check, everything the server deleted is looked for. When that is much more than people
    /// usually delete, or the server answers with an empty account, nothing of it is removed until the user agrees
    /// (`names::mass_delete_reason`). A server restored from an old backup or a wrong storage mount look like that.
    fn may_remove(&self, pass: &mut Pass, path: &str) -> anyhow::Result<Option<usize>> {
        if pass.survey.is_none() {
            pass.survey = Some(self.survey(pass.approved.as_deref(), &pass.unopened)?);
        }
        // (Not in it: deleted after the survey. The next check sees to it.)
        Ok(pass.survey.as_ref().and_then(|s| s.allowed.get(path).copied()))
    }

    /// Finds what this PC has and the server no longer has (the way `poll_dir` does, with nothing changed), and
    /// decides what of it may go. What was moved on the server does not count, however much it is.
    ///
    /// `unopened`: see `Pass`.
    fn survey(&self, approved: Option<&RemovedItems>, unopened: &[String]) -> anyhow::Result<Survey> {
        let bl = self.blocks();
        let mut gone: Vec<crate::store::Item> = Vec::new();
        // What the server has that this PC did not know there, by its file id.
        let mut there: HashMap<String, Vec<Entry>> = HashMap::new();
        let mut unopened: Vec<(String, String)> = {
            let st = self.st();
            let etag = |p: &String| Some((p.clone(), st.get(p).transpose()?.map(|i| i.e.etag)));
            unopened.iter().filter_map(etag).map(|(p, e)| Ok((p, e?))).collect::<rusqlite::Result<_>>()?
        };
        let mut empty = Vec::new();
        let mut todo = vec![String::new()];
        while let Some(rel) = todo.pop() {
            self.go_on()?;
            let known = self.st().children(&rel)?;
            let dav::Listing { entries, unclear } = match self.dav.list(&rel, 1) {
                Ok(e) => e,
                Err(e @ (DavError::Unreachable(_) | DavError::Unauthorized | DavError::Paused)) => return Err(e.into()),
                Err(_) if !rel.is_empty() => continue, // the check itself says so, and leaves it as it is
                Err(e) => return Err(e.into()),
            };
            if entries.iter().all(|e| e.path == rel) && unclear.is_empty() {
                empty.push(rel.clone());
            }
            let mut on_server: HashMap<&str, &Entry> = entries.iter().filter(|e| e.path != rel).map(|e| (e.path.as_str(), e)).collect();
            for k in known.into_iter().filter(|k| !unclear.contains(&k.e.path)) {
                let there = on_server.remove(k.e.path.as_str());
                if let Some(e) = there.filter(|e| e.is_dir != k.e.is_dir) {
                    on_server.insert(e.path.as_str(), e); // not the one that was here, which is gone
                }
                match there.filter(|e| e.is_dir == k.e.is_dir) {
                    Some(e) if e.is_dir && e.etag != k.e.etag && k.listed => todo.push(k.e.path),
                    Some(e) if e.is_dir && e.etag != k.e.etag => unopened.push((e.path.clone(), e.etag.clone())),
                    Some(_) => {}
                    None if bl.is_blocked(&k.e.path, k.e.is_dir) || self.rename_pending(&self.local_of(&k.e.path)) => {}
                    None => gone.push(k),
                }
            }
            for e in on_server.into_values() {
                if e.is_dir {
                    unopened.push((e.path.clone(), e.etag.clone()));
                }
                there.entry(e.id.clone()).or_default().push(e.clone());
            }
        }

        let (known, before, held) = {
            let st = self.st();
            (st.count()?, st.removed_since(chrono::Utc::now().timestamp() - REMOVALS_DAY)?, st.meta(HELD)?.is_some_and(|h| h == "1"))
        };
        let mut deleted = self.not_moved(&gone, &there)?;
        // (An approval plays no part in this: it lets through what the user was shown, and what the server lost since
        // then is looked at as if there were none. Before, it made room for more: 700 agreed to, and 400 that nobody
        // had seen went with them.)
        let reason = |deleted: &[Vec<(String, String)>]| {
            let counts: Vec<&str> = deleted.iter().flatten().map(|(p, _)| p.as_str()).collect();
            // How many of them were in each folder that is gone or empty now.
            let folders = gone.iter().filter(|g| g.e.is_dir).map(|g| g.e.path.as_str()).chain(empty.iter().filter(|e| !e.is_empty()).map(String::as_str));
            let mut folders: HashMap<&str, usize> = folders.map(|f| (f, 0)).collect();
            for path in &counts {
                for (i, _) in path.match_indices('/') {
                    if let Some(n) = folders.get_mut(&path[..i]) {
                        *n += 1;
                    }
                }
            }
            let removals = Removals {
                now: counts.len(),
                before,
                known,
                server_empty: empty.iter().any(|e| e.is_empty()),
                emptied: folders.into_iter().max_by_key(|(_, n)| *n).map(|(f, n)| (f.to_string(), n)),
            };
            let waits = || (held && removals.now > 0).then(|| "earlier deletions still wait for an answer".to_string());
            mass_delete_reason(&removals).or_else(waits)
        };
        let mut why = reason(&deleted);
        if why.is_some() && !unopened.is_empty() {
            // Before the user is asked: were the items moved into a folder that nobody has opened here?
            self.look_into(unopened, &mut there)?;
            deleted = self.not_moved(&gone, &there)?;
            why = reason(&deleted);
        }
        if let Some(why) = why.as_ref().filter(|_| self.status.held_removals.load(Ordering::Relaxed) == 0) {
            logf!("the check of the server: {why}");
        }
        let mut out = Survey::default();
        for (g, items) in gone.into_iter().zip(deleted) {
            let new = items.iter().filter(|i| !approved.is_some_and(|a| a.contains(*i))).count();
            if new > 0 && why.is_some() {
                out.held.extend(items);
            } else {
                out.allowed.insert(g.e.path, new);
            }
        }
        Ok(out)
    }

    /// For each item of `gone`: what the server really deleted of it and of what is below it. An item that the server
    /// has at another place now was moved: a file with the same id, size and time, a folder with the same id. (The id
    /// alone is not enough. A server restored from a backup gives the ids of the lost files to new ones.)
    fn not_moved(&self, gone: &[crate::store::Item], there: &HashMap<String, Vec<Entry>>) -> rusqlite::Result<Vec<Vec<(String, String)>>> {
        let st = self.st();
        let trees = gone.iter().map(|g| st.tree(&g.e.path)).collect::<rusqlite::Result<Vec<_>>>()?;
        let paths: HashSet<&str> = trees.iter().flatten().map(|i| i.e.path.as_str()).collect();
        let same = |a: &Entry, b: &Entry| a.is_dir == b.is_dir && (a.is_dir || (a.size, a.mtime) == (b.size, b.mtime));
        let mut out = Vec::new();
        for tree in &trees {
            let mut deleted = Vec::new();
            for i in tree {
                let new_place = there.get(&i.e.id).is_some_and(|l| l.iter().any(|e| same(e, &i.e)));
                // (Seen by an earlier check already: it has a second row, at its new place.)
                if !new_place && !st.all_by_id(&i.e.id)?.iter().any(|o| !paths.contains(o.e.path.as_str()) && same(&o.e, &i.e)) {
                    deleted.push((i.e.path.clone(), i.e.id.clone()));
                }
            }
            out.push(deleted);
        }
        Ok(out)
    }

    /// Adds what is in these folders of the server, (path, ETag), and below them. It gives up after many folders:
    /// what is not found counts as deleted, and the user is asked.
    fn look_into(&self, mut todo: Vec<(String, String)>, there: &mut HashMap<String, Vec<Entry>>) -> anyhow::Result<()> {
        let mut lists = 0;
        let mut seen = HashSet::new();
        while let Some((rel, etag)) = todo.pop() {
            self.go_on()?;
            if !seen.insert(rel.clone()) {
                continue;
            }
            // While items are held this runs at every check: a folder is only asked for again when it changed.
            let before = locked(&self.looked_into).get(&rel).filter(|(e, _)| *e == etag && !etag.is_empty()).map(|(_, l)| l.clone());
            let list = match before {
                Some(l) => l,
                None if lists >= dav::MAX_TREE_FOLDERS => continue,
                None => {
                    lists += 1;
                    let list = match self.dav.list(&rel, 1) {
                        Ok(l) => l.entries,
                        Err(e @ (DavError::Unreachable(_) | DavError::Unauthorized | DavError::Paused)) => return Err(e.into()),
                        Err(_) => continue,
                    };
                    let own = list.iter().find(|e| e.path == rel).map(|e| e.etag.clone()).unwrap_or_default();
                    locked(&self.looked_into).insert(rel.clone(), (own, list.clone()));
                    list
                }
            };
            for e in list.into_iter().filter(|e| e.path != rel) {
                if e.is_dir {
                    todo.push((e.path.clone(), e.etag.clone()));
                }
                there.entry(e.id.clone()).or_default().push(e);
            }
        }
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
    fn poll_dir(&self, rel: &str, pass: &mut Pass) -> anyhow::Result<bool> {
        // What this PC knows, read BEFORE the server is asked: an item in it that the answer does not have was
        // on the server before the question and is gone now.
        //
        // Before, it was read after the answer. A file made here and uploaded while the answer was on its way
        // was then "known, and not in the listing": its local copy was removed as "deleted on the server".
        let mut known: HashMap<String, crate::store::Item> =
            self.st().children(rel)?.into_iter().map(|i| (i.e.path.clone(), i)).collect();
        let dav::Listing { entries, unclear } = self.dav.list(rel, 1)?;
        ensure!(!unclear.iter().any(|p| p == rel), DavError::Unclear(rel.into()));
        let noted = pass.behind.len();
        // It is there, and that is all that is known: what this PC has of it stays, also when it is a folder. This folder is
        // listed again at each check until the server says more; everything else in it goes on.
        for p in unclear.iter().filter(|p| !self.blocks().is_blocked(p, known.get(*p).is_some_and(|k| k.e.is_dir))) {
            pass.behind.push((p.clone(), Behind::Unclear));
        }
        unclear.iter().for_each(|p| drop(known.remove(p)));
        let me = entries.iter().find(|e| e.path == rel).cloned().context("folder missing in listing")?;
        let kids = self.visible(rel, &entries)?;
        let dir = self.local_of(rel);
        // The folder was deleted on the server and made again: this one is the new one from now on. Its ETag stays the old
        // one until everything in it is applied. (Not before this moment: the old folder can have another name on the
        // server by now, and is renamed here first.)
        if !rel.is_empty() && self.st().get(rel)?.is_some_and(|r| r.e.id != me.id) && self.is_in_place(&dir, rel) && self.stands_for(&dir, &me.id) {
            let st = self.st();
            if let Some(row) = st.get(rel)?.filter(|r| r.e.is_dir) {
                st.upsert(&Entry { id: me.id.clone(), ..row.e }, None)?;
                if let Some(id) = row.local_id {
                    st.set_local_id(rel, id)?; // (it is the same folder on this disk)
                }
            }
        }
        let mut recurse = Vec::new();
        let mut retry = !unclear.is_empty();
        // A folder is here with its content on this disk, and the store does not have it as listed. Windows never asks for
        // the list of such a folder. Ok(false): something is left to do.
        let adopt = |k: &Entry| -> anyhow::Result<bool> {
            match self.adopt_folder(&k.path, 0) {
                Err(e) if !e.downcast_ref::<DavError>().is_some_and(ends_a_check) => {
                    logf!("adopt {}: {e:#}", k.path);
                    Ok(false)
                }
                r => r,
            }
        };
        for (k, name) in &kids {
            self.go_on()?;
            let local = dir.join(name);
            // (Not in what was read before the listing, but in the store now: uploaded by this PC meanwhile.)
            let row = match known.remove(&k.path) {
                // A file is a folder now, or the other way round: the one that was there is gone (below), and then the new
                // one takes its place.
                Some(row) if row.e.is_dir != k.is_dir => {
                    known.insert(k.path.clone(), row);
                    continue;
                }
                Some(row) => Some(row),
                None => self.st().get(&k.path)?,
            };
            if row.as_ref().is_none_or(|r| r.e.etag != k.etag) && self.is_other_kind(&local, k) && !known.keys().any(|p| crate::names::case_only_rename(p, &k.path)) {
                retry |= !self.take_place(k, name, &dir)?;
                if k.is_dir {
                    pass.unopened.push(k.path.clone());
                }
                continue;
            }
            match row {
                None => {
                    // Renamed on the server within this folder: rename the local copy instead of re-creating it.
                    // The same file, not only the same id: a server restored from a backup gives the ids of the files
                    // it lost to new ones. (Before, this PC's copy of the lost file got the name of the new one, and
                    // counted as its content.)
                    //
                    // When it was changed here and is not sent yet, its id is enough: the row keeps the version that this PC knows,
                    // and the upload finds out whether both go to one file or one goes beside the other (as `follow_file`).
                    let old = self.st().by_id(&k.id)?;
                    let edited = old.as_ref().is_some_and(|o| !k.is_dir && self.has_unsent(&self.local_of(&o.e.path), &o.e));
                    let same = |o: &Entry| o.path != k.path && o.is_dir == k.is_dir && (k.is_dir || edited || (o.size, o.mtime) == (k.size, k.mtime));
                    let old = old.filter(|o| same(&o.e));
                    let old_local = old.as_ref().map(|o| self.local_of(&o.e.path));
                    // A rename made on this PC that the server does not have yet has to do with one of the two names: the
                    // item here may be another one. It is decided at the next check.
                    //
                    // Before, the renamed item was taken for the server's item of that name. When the server then
                    // refused the rename (the name was taken), the store had this item with no copy of it here.
                    if self.rename_pending(&local) || old_local.as_ref().is_some_and(|o| self.rename_pending(o)) {
                        retry = true;
                        continue;
                    }
                    if let (Some(o), Some(from)) = (old, old_local) {
                        // A rename that only changes letter case is one and the same local file on Windows.
                        let renamable = !local.exists() || crate::names::case_only_rename(&o.e.path, &k.path);
                        // (Not while something in it is being sent: that is on its way to the old name.)
                        let sent = locked(&self.on_the_way);
                        if is_among(&sent, &from) {
                            retry = true;
                            continue;
                        }
                        if from.exists() && renamable && move_no_replace(&from, &local).is_ok() {
                            self.st().rename_tree(&o.e.path, &k.path, &[])?;
                            drop(sent);
                            logf!("renamed locally (server): {} -> {}", o.e.path, k.path);
                            self.feed.gone(&o.e.path);
                            self.feed.did(Did::Renamed, &k.path);
                            if edited {
                                known.remove(&o.e.path);
                                retry = true;
                                self.enqueue(Work::Sync(local));
                                continue;
                            }
                            if k.is_dir {
                                self.look_for_changes(&local); // (what was not sent yet waited under the old name)
                            }
                            let st = self.st();
                            if k.is_dir && o.listed && o.e.etag != k.etag {
                                recurse.push(k.path.clone()); // something in it changed too
                            } else {
                                st.upsert(k, None)?;
                            }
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
                        retry |= !adopt(k)?;
                        continue;
                    } else if !k.is_dir && !is_placeholder(&local) {
                        // (Its upload has just taken it there, and its row: see `follow_file`. Before, it was taken for another
                        // file then, and went up as a conflict copy beside itself.)
                        let followed = {
                            let _sent = locked(&self.on_the_way);
                            self.st().get(&k.path)?.is_some_and(|r| r.e.id == k.id)
                        };
                        if followed {
                            retry = true;
                            continue;
                        }
                        // A plain local file of the same name that the server never had: not the server's file.
                        // Without a known ETag the upload creates it only if the name is free, else a conflict copy.
                        logf!("{}: a local file of that name exists; keeping both", k.path);
                        let mut unknown = k.clone();
                        unknown.etag.clear();
                        self.st().upsert(&unknown, Some(false))?;
                        self.enqueue(Work::Sync(local));
                        continue;
                    } else if !k.is_dir && !(has_id(&local, &k.id) && is_version(&local, k)) {
                        // Its placeholder is here with no row for it, and stands for another version or file: it is
                        // written down as current only once it is.
                        let mut unknown = k.clone();
                        unknown.etag.clear();
                        self.st().upsert(&unknown, Some(false))?;
                        if !self.refresh_file(&local, k).unwrap_or(false) {
                            retry = true;
                            continue;
                        }
                    }
                    if k.is_dir {
                        self.stands_for(&local, &k.id);
                        pass.unopened.push(k.path.clone());
                    }
                    self.st().upsert(k, Some(false))?;
                    self.note_made_one(&local, &k.path);
                }
                Some(old) => {
                    // The row as it is now, when the answer differs from the one read before it: an upload of
                    // this PC that landed in between is not taken for a change of the server.
                    let old = if old.e.etag != k.etag { self.st().get(&k.path)?.unwrap_or(old) } else { old };
                    let unlisted = k.is_dir && !old.listed;
                    if (old.e.etag != k.etag || unlisted) && self.rename_pending(&local) {
                        // Renamed here, and the server does not have that yet: the item is at another place, and another
                        // one may be here. Before, the folder counted as checked all the same: what another device had
                        // changed in it did not show up after the rename.
                        retry = true;
                    } else if unlisted && folder_state(&local) == FolderState::Filled {
                        retry |= !adopt(k)?;
                    } else if unlisted && old.e.id == k.id && old.e.etag != k.etag && !local.exists() {
                        // Not here, and its delete can still wait: as for a file (below), the ETag stays the one of the time
                        // when it was here (see `folder_delete_refusal`).
                        retry = true;
                    } else if k.is_dir {
                        if old.e.etag != k.etag && old.listed {
                            recurse.push(k.path.clone());
                        }
                        if old.e.etag != k.etag && !old.listed {
                            pass.unopened.push(k.path.clone());
                        }
                        if old.e.etag == k.etag || !old.listed {
                            if old.e.id != k.id {
                                self.stands_for(&local, &k.id);
                            }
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
                            Ok(false) => {
                                pass.behind.push((k.path.clone(), Behind::InUse));
                                retry = true;
                            }
                            Err(e) => {
                                logf!("refresh {}: {e:#}", k.path);
                                pass.behind.push((k.path.clone(), Behind::Later));
                                retry = true;
                            }
                        }
                    }
                }
            }
        }
        // Gone from the server.
        if !known.is_empty() {
            locked(&self.changed_unopened).extend(pass.unopened.iter().cloned());
        }
        for (path, old) in known {
            self.go_on()?;
            let local = self.local_of(&path);
            let bl = self.blocks();
            if bl.is_blocked(&path, old.e.is_dir) {
                continue;
            }
            // The server still has it, in this very folder, with a name that Windows can't show: here it keeps the one it has, and
            // what is done to it goes to the server's (see `dav::Names`).
            //
            // Before, it was removed here, and what was changed in it was sent as a new item with the old name.
            let mine = |e: &&Entry| e.id == old.e.id && e.is_dir == old.e.is_dir && e.path != rel && !windows_name_ok(e.path.rsplit('/').next().unwrap_or(""));
            if let Some(e) = entries.iter().find(mine).filter(|_| fs::symlink_metadata(&local).is_ok() && !self.rename_pending(&local) && self.is_in_place(&local, &path)) {
                // (Also with a new content at the same time: the next check brings that. Before, the file was removed here then.)
                logf!("{path}: it is {} on the server now, a name that Windows can't show; it keeps its name here", e.path);
                let st = self.st();
                self.dav.names.set(&st, &path, &old.e.id, e.path.rsplit('/').next().unwrap_or(""))?;
                drop(st);
                self.tell_hidden();
                if self.has_unsent(&local, &old.e) {
                    self.enqueue(Work::Sync(local));
                }
                self.check_soon.store(true, Ordering::Relaxed);
                retry = true;
                continue;
            }
            // It was changed here and is not sent yet: its upload finds out where the server has it now, if it does (`find_file`).
            // Before, its row went, and with it the server's id: it was sent as a new file with the old name.
            // (Not when another item has the name there now, a folder or one in other capitals: then it makes way, below.)
            let taken = kids.iter().any(|(k, _)| k.path == path || crate::names::case_only_rename(&k.path, &path));
            if !taken && self.has_unsent(&local, &old.e) && !old.e.etag.is_empty() && self.is_in_place(&local, &path) {
                self.enqueue(Work::Sync(local));
                retry = true;
                continue;
            }
            // The same for what is in a folder that another device has moved.
            if old.e.is_dir && self.unsent_below(&path)? {
                if let Some(new) = self.find_folder(&path, &old.e.id)?.filter(|p| *p != path) {
                    match self.follow_folder(&local, &path, &new) {
                        Ok(true) => {
                            retry = true;
                            continue;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            logf!("{path}: it is {new} on the server; {e:#}");
                            retry = true;
                            continue;
                        }
                    }
                }
            }
            let Some(counted) = self.may_remove(pass, &path)? else {
                retry = true;
                continue;
            };
            moment("before the removal", &path);
            // (These two after `may_remove`, which may have asked the server a lot: this PC goes on meanwhile.)
            //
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
            if self.st().get(&path)?.is_none_or(|now| now.e.id != old.e.id || now.e.etag != old.e.etag) {
                retry = true;
                continue;
            }
            // Another file of the server is at its place here: the row is not about that one. It goes, and nothing else.
            if !old.e.is_dir && open_placeholder(&local).ok().and_then(|p| p.info().ok().flatten()).is_some_and(|i| i.blob() != old.e.id.as_bytes()) {
                logf!("deleted on the server: {path}; another file has its place on this PC, which stays");
                self.st().delete_tree(&path)?;
                retry = true;
                continue;
            }
            // Written down first, and put right after it: when the app ends in between, too many count and not too few.
            let now = chrono::Utc::now().timestamp();
            let note = self.st().note_removed(now, counted, now - REMOVALS_DAY)?;
            let mut removed = Vec::new();
            let outcome = crate::names::remove_gone(&mut Disk { only_cloud: false, notes: &self.removed_here }, &local, &path, &|r, dir| bl.is_blocked(r, dir), &mut removed);
            if let Some(note) = note.filter(|_| removed.len() < counted) {
                self.st().correct_removed(note, removed.len())?;
            }
            if outcome == Gone::Failed {
                // What did go has no row any more; the rest keeps its rows and is looked at again.
                let st = self.st();
                for r in &removed {
                    st.delete_tree(r)?;
                }
                logf!("could not remove {path} (in use?); trying again at the next check");
                pass.behind.push((path, Behind::InUse));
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
                retry |= kids.iter().any(|(k, _)| k.path == path); // (a new item of the other kind has the name)
                continue;
            }
            logf!("removed locally (deleted on server): {path}");
            self.feed.gone(&path);
            self.feed.did(Did::Deleted, &path);
            // The item the server has under the same name in another letter case, or one of the other kind (left out
            // above), takes its place now. Not stored when that fails: the next check takes it as new.
            if let Some((k, name)) = kids.iter().find(|(k, _)| k.path == path || crate::names::case_only_rename(&k.path, &path)) {
                match create_info(k, name).create(&dir) {
                    Ok(_) => {
                        self.st().upsert(k, Some(false))?;
                        self.note_made_one(&dir.join(name), &k.path);
                    }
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
            match self.poll_dir(&r, pass) {
                Ok(true) => {}
                Ok(false) => retry = true, // it keeps its old ETag, so this folder must keep its own too
                Err(e) => {
                    if e.downcast_ref::<DavError>().is_some_and(ends_a_check) {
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
            if pass.behind.len() == noted {
                pass.behind.push((rel.into(), Behind::Later));
            }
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
        let dav::Listing { entries, unclear } = self.dav.list(rel, 1)?;
        ensure!(!unclear.iter().any(|p| p == rel), DavError::Unclear(rel.into()));
        let me = entries.iter().find(|e| e.path == rel).cloned().context("folder missing in listing")?;
        let dir = self.local_of(rel);
        let mut incomplete = !unclear.is_empty();
        for (k, name) in &self.visible(rel, &entries)? {
            let local = dir.join(name);
            // Renamed here, and the server does not have that yet: the item is at another place, or another one is here.
            if self.rename_pending(&local) {
                incomplete = true;
                continue;
            }
            if self.is_other_kind(&local, k) {
                incomplete |= !self.take_place(k, name, &dir)?;
                continue;
            }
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
                    self.stands_for(&local, &k.id);
                    self.st().upsert(k, Some(false))?;
                } else {
                    match self.adopt_folder(&k.path, depth + 1) {
                        Ok(true) => {}
                        Ok(false) => incomplete = true,
                        Err(e) => {
                            if e.downcast_ref::<DavError>().is_some_and(ends_a_check) {
                                return Err(e);
                            }
                            logf!("adopt {}: {e:#}", k.path);
                            self.st().upsert(k, Some(false))?;
                            incomplete = true;
                        }
                    }
                }
            } else {
                let same = is_version(&local, k) && (has_id(&local, &k.id) || !is_placeholder(&local));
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
            entries.iter().map(|e| &e.path).chain(&unclear).filter(|p| *p != rel).map(|p| p.rsplit('/').next().unwrap_or("").to_lowercase()).collect();
        let bl = self.blocks();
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
            if self.st().get(&child)?.is_some() {
                incomplete = true;
                continue;
            }
            let mut removed = Vec::new();
            let outcome = crate::names::remove_gone(&mut Disk { only_cloud: true, notes: &self.removed_here }, &c.path(), &child, &|r, d| bl.is_blocked(r, d), &mut removed);
            if !removed.is_empty() {
                logf!("{child}: the server no longer has it; removed {} placeholder(s) that held no data", removed.len());
            }
            if outcome == Gone::Failed {
                incomplete = true;
            }
            if outcome != Gone::Removed {
                self.take_leftover(&child);
            }
        }
        let mut me = me;
        if incomplete {
            me.etag.clear(); // the next check lists this folder again
        }
        if !rel.is_empty() && self.is_in_place(&dir, rel) {
            self.stands_for(&dir, &me.id);
        }
        self.st().upsert(&me, Some(true))?;
        self.note_made(&dir, rel);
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
        moment("before the refresh", &e.path);
        // A read-only file can't be opened to write. (Before, such a file never got the server's new version, and every
        // check tried again.) Its mark stays.
        let read_only = std::os::windows::fs::MetadataExt::file_attributes(&fs::symlink_metadata(local)?) & FILE_ATTRIBUTE_READONLY.0;
        let opened = if read_only == 0 {
            Placeholder::options().exclusive().write_access().open(local).ok()
        } else {
            let mut options = fs::OpenOptions::new();
            options.access_mode(WRITE_DAC.0 | FILE_READ_ATTRIBUTES.0).share_mode(0).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
            options.open(local).ok().map(Placeholder::from)
        };
        let Some(mut ph) = opened else { return Ok(false) };
        moment("in the refresh", &e.path);
        // Looked at once more, now that no program can open the file. Before, a file that was saved between the look
        // above and this moment lost what was saved.
        let clean = ph.info()?.is_some_and(|i| i.is_in_sync() && i.modified_data_size() == 0);
        if !clean {
            return Ok(false);
        }
        let r = ph.update(
            UpdateOptions::default()
                .metadata(Metadata::file().attributes(read_only).size(e.size).written(t).changed(t))
                .blob(e.id.as_bytes())
                .update_if_in_sync()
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

    /// A program could not open the file because its new version on the server has another size. Puts that version in
    /// place. Ok(false): not yet (still open).
    fn refresh_path(&self, path: &Path) -> anyhow::Result<bool> {
        if self.rename_pending(path) {
            return Ok(false);
        }
        let Ok(rel) = self.rel_of(path) else { return Ok(true) };
        let Some(row) = self.st().get(&rel)? else { return Ok(true) };
        let Ok(md) = fs::symlink_metadata(path) else { return Ok(true) };
        // Edited or replaced here: its upload finds the server's new version, and keeps both.
        let clean = open_placeholder(path)?.info()?.is_some_and(|i| i.is_in_sync() && i.modified_data_size() == 0);
        if !md.is_file() || !clean {
            return Ok(true);
        }
        let now = match self.dav.stat(&rel) {
            Ok(now) if !now.is_dir => now,
            Ok(_) | Err(DavError::NotFound) => return Ok(true), // the next check sees to it
            Err(e) => return Err(e.into()),
        };
        if row.e.etag == now.etag && md.len() == now.size {
            return Ok(true); // a check of the server was faster
        }
        if !self.refresh_file(path, &now)? {
            return Ok(false);
        }
        self.st().upsert(&now, None)?;
        Ok(true)
    }

    // MARK: PC -> server

    /// Every folder of `rel` is known to be on the server.
    fn has_remote_dir(&self, rel: &str) -> rusqlite::Result<bool> {
        let st = self.st();
        let mut cur = rel;
        while !cur.is_empty() {
            if !st.get(cur)?.is_some_and(|i| i.e.is_dir) {
                return Ok(false);
            }
            cur = parent_of(cur);
        }
        Ok(true)
    }

    fn ensure_remote_dir(&self, rel: &str) -> anyhow::Result<()> {
        if self.has_remote_dir(rel)? {
            return Ok(());
        }
        let _one = locked(&self.making_folders);
        let mut cur = String::new();
        for part in rel.split('/') {
            cur = join(&cur, part);
            if self.st().get(&cur)?.is_some_and(|i| i.e.is_dir) {
                continue;
            }
            if let Some(twin) = self.twin_there(&cur)? {
                self.take_twin(&cur, &twin)?;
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
            if !e.is_dir {
                return Err(self.other_kind_there(&cur, "file"));
            }
            self.st().upsert(&e, created.then_some(true))?;
            if created {
                locked(&self.names_there).insert(cur.clone(), (Instant::now(), Duration::ZERO, vec![]));
            }
            // (A folder of that name can be here since before the server deleted its own.)
            let local = self.local_of(&cur);
            if self.is_in_place(&local, &cur) {
                self.stands_for(&local, &e.id);
            }
        }
        Ok(())
    }

    /// The server has an item of the other kind at `rel`. The next check, which comes at once, sees to it (`take_place`).
    fn other_kind_there(&self, rel: &str, kind: &str) -> anyhow::Error {
        if let Err(e) = self.st().relist(rel) {
            return e.into();
        }
        self.check_soon.store(true, Ordering::Relaxed);
        anyhow::anyhow!("the server has a {kind} named {rel}")
    }

    /// Where the server has the folder now that this PC knows as `rel`, with the id `id`: another device can have renamed or
    /// moved it, or one above it. None: it is not there any more.
    ///
    /// It is looked for where it was, where another row has it, and in every folder that has changed since this PC saw it (one
    /// that something was moved into has).
    fn find_folder(&self, rel: &str, id: &str) -> anyhow::Result<Option<String>> {
        let is_it = |path: &str| -> anyhow::Result<bool> {
            match self.dav.stat(path) {
                Ok(e) => Ok(e.is_dir && e.id == id),
                Err(DavError::NotFound) => Ok(false),
                Err(e) => {
                    self.net_error(&e);
                    Err(e.into())
                }
            }
        };
        if rel.is_empty() || id.is_empty() || is_it(rel)? {
            return Ok(Some(rel.to_string()));
        }
        let before = locked(&self.found).get(id).filter(|(at, _)| at.elapsed() < FOUND_FOR).map(|(_, p)| p.clone());
        match before {
            Some(None) => return Ok(None),
            Some(Some(p)) if is_it(&p)? => return Ok(Some(p)),
            _ => {}
        }
        let (mut place, mut unsure) = (None, None);
        for row in self.st().all_by_id(id)? {
            if row.e.path != rel && is_it(&row.e.path)? {
                place = Some(row.e.path);
                break;
            }
        }
        let (mut todo, mut lists) = (vec![String::new()], 0);
        while let Some(dir) = todo.pop().filter(|_| place.is_none()) {
            self.go_on()?;
            lists += 1;
            ensure!(lists <= dav::MAX_TREE_FOLDERS, "the folder {rel} has another name on the server, and was not found there");
            let list = match self.dav.list(&dir, 1) {
                Ok(l) => {
                    unsure = unsure.or(l.unclear.into_iter().next());
                    l.entries
                }
                Err(DavError::NotFound) if !dir.is_empty() => continue, // moved meanwhile
                Err(e) => {
                    self.net_error(&e);
                    return Err(e.into());
                }
            };
            place = list.iter().find(|e| e.is_dir && e.id == id).map(|e| e.path.clone());
            let changed = locked(&self.changed_unopened).clone();
            let st = self.st();
            for e in list.iter().filter(|e| e.is_dir && e.path != dir) {
                if changed.contains(&e.path) || st.get(&e.path)?.is_none_or(|r| r.e.id != e.id || r.e.etag != e.etag) {
                    todo.push(e.path.clone());
                }
            }
        }
        if let (None, Some(p)) = (&place, unsure) {
            return Err(DavError::Unclear(p).into()); // (it can be this one)
        }
        match &place {
            Some(p) => logf!("{rel}: another device has renamed or moved this folder; the server has it as {p}"),
            None => logf!("{rel}: the server does not have this folder any more"),
        }
        let mut found = locked(&self.found);
        found.retain(|_, (at, _)| at.elapsed() < FOUND_FOR);
        found.insert(id.to_string(), (Instant::now(), place.clone()));
        Ok(place)
    }

    /// Whether another device has given this folder another name or place, which this PC does not know yet: nothing is sent
    /// under the old name then. The next check, which comes at once, gives it the new one here too, and it is sent there.
    ///
    /// Before, only a folder that was gone was noticed. When a new one had the old name by then, it got what was made or
    /// edited here in the renamed one.
    fn folder_moved_there(&self, rel: &str) -> anyhow::Result<bool> {
        let Some(row) = self.st().get(rel)?.filter(|r| !rel.is_empty() && r.e.is_dir) else { return Ok(false) };
        let known = |t: &(Instant, Option<String>)| t.0.elapsed() < FOUND_FOR && t.1.as_deref() == Some(rel);
        if locked(&self.found).get(&row.e.id).is_some_and(known) {
            return Ok(false); // (asked a moment ago: not for each of many files)
        }
        let there = self.find_folder(rel, &row.e.id)?;
        if there.as_deref().is_some_and(|p| p != rel) {
            self.check_soon.store(true, Ordering::Relaxed);
            return Ok(true);
        }
        if there.is_some() {
            locked(&self.found).insert(row.e.id, (Instant::now(), there));
        }
        Ok(false)
    }

    /// The path of the server's folder `rel` as it is now (see `find_folder`); a folder with no row is taken as it is named.
    fn folder_there(&self, rel: &str) -> anyhow::Result<Option<String>> {
        let row = if rel.is_empty() { None } else { self.st().get(rel)?.filter(|r| r.e.is_dir) };
        match row {
            Some(row) => self.find_folder(rel, &row.e.id),
            None => Ok(Some(rel.to_string())),
        }
    }

    /// (The caller holds `making_folders`.)
    ///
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
            // Another device has given it another name: this PC follows with the next check, which comes at once. Before, it was
            // made again under the old name, beside the renamed one.
            if let Some(there) = self.folder_there(&cur)?.filter(|p| *p != cur) {
                self.check_soon.store(true, Ordering::Relaxed);
                anyhow::bail!("the folder {cur} is {there} on the server now");
            }
            match self.dav.mkcol(&cur) {
                Ok(()) | Err(DavError::Exists) => {}
                Err(e) => return Err(e.into()),
            }
            let mut e = self.dav.stat(&cur)?;
            ensure!(e.is_dir, "server has a file named {cur}");
            e.etag.clear();
            self.st().upsert(&e, None)?;
            let local = self.local_of(&cur);
            if self.is_in_place(&local, &cur) {
                self.stands_for(&local, &e.id);
            }
            logf!("made again on the server: {cur}");
        }
        Ok(())
    }

    /// One job of a lane (see lanes.rs).
    fn work_on(&self, path: &Path, todo: Todo) -> anyhow::Result<Outcome> {
        let fresh = !todo.refresh || self.refresh_path(path)?;
        let outcome = if todo.sync {
            self.sync_path(path)?
        } else if todo.download {
            self.keep_on_device(path)?
        } else {
            Outcome::Done
        };
        Ok(if fresh { outcome } else { Outcome::Later(Duration::from_secs(1)) })
    }

    fn sync_path(&self, path: &Path) -> anyhow::Result<Outcome> {
        if self.rename_pending(path) {
            return Ok(Outcome::Later(Duration::ZERO));
        }
        let md = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Ok(rel) = self.rel_of(path) {
                    let st = self.st();
                    st.set_parts(&rel, None)?; // an upload that was broken off: it never goes on
                    st.set_copy_note(&rel, None)?;
                }
                return Ok(Outcome::Done);
            }
            Err(e) => return Err(e.into()),
        };
        if md.file_type().is_symlink() {
            return Ok(Outcome::Done);
        }
        let path = canonical_path(path)?;
        let Ok(rel) = self.rel_of(&path) else { return Ok(Outcome::Done) };
        moment("work", &rel);
        if !rel.is_empty() && self.blocks().is_blocked(&rel, md.is_dir()) {
            return Ok(Outcome::Done);
        }
        if md.is_dir() {
            self.sync_directory(&path, &rel).context("sync folder")?;
        } else if md.is_file() {
            if !self.upload(&path, &rel).context("upload")? {
                return Ok(Outcome::Later(Duration::from_secs(1)));
            }
            // (By now it can have another name, or be gone.)
            if fs::symlink_metadata(&path).is_err() {
                return Ok(Outcome::Done);
            }
            if let Some(n) = self.apply_pin_state(&path, &rel)? {
                return Ok(Outcome::Download(n));
            }
        }
        Ok(Outcome::Done)
    }

    fn sync_directory(&self, path: &Path, rel: &str) -> anyhow::Result<()> {
        if path == self.root {
            return Ok(());
        }
        let mut ph = open_placeholder(path)?;
        let mut info = ph.info()?;
        // One folder at a time, from the request to the placeholder. The user can give it another name meanwhile ("New
        // folder", and its name a moment later), of which Windows says nothing: it is no placeholder yet. Under its new name
        // it waits here, and then it is known.
        //
        // Before, the server got both, and the PC showed one.
        //
        // (Also one that is a placeholder already and not in sync: for a moment it is that, and its new name is not noted yet.
        // Before, the server then got a second folder, and the first one got its old name back here.)
        let new = info.is_none();
        let one = (!info.as_ref().is_some_and(|i| i.is_in_sync())).then(|| locked(&self.converting));
        if one.is_some() {
            // (Opened anew: through what was opened before it became a placeholder, Windows goes on saying that it is none.)
            if fs::symlink_metadata(path).is_err() {
                return Ok(());
            }
            ph = open_placeholder(path)?;
            info = ph.info()?;
            let its_own = |id: &[u8]| {
                let renames = locked(&self.renames);
                let steps = renames.targets.get(&path_key(path)).into_iter().flatten();
                steps.filter_map(|(_, n)| renames.all.get(n)).any(|s| s.id.as_bytes() == id)
            };
            let waits = info.as_ref().is_some_and(|i| if new { self.rename_pending(path) } else { its_own(i.blob()) });
            if waits {
                return Ok(());
            }
        }
        let untold = info.as_ref().is_some_and(|i| !i.is_in_sync()) && self.name_not_told(path, rel)?;
        if untold || (info.is_none() && self.item_is_elsewhere(path, rel, true)?) {
            self.enqueue(Work::Sync(path.to_owned()));
            return Ok(());
        }
        if !info.as_ref().is_some_and(|i| i.is_in_sync()) {
            self.ensure_remote_dir(rel)?;
            match &info {
                None => {
                    let row = self.st().get(rel)?.with_context(|| format!("{rel} is not in the store"))?;
                    ph.convert_to_placeholder(ConvertOptions::default().blob(row.e.id.as_bytes().to_vec()), None).inspect_err(|_| self.left_while_made(path, rel))?;
                    moment("a placeholder now", rel);
                    let local_id = ph.info()?.map(|i| i.file_id());
                    self.is_another_folder(rel, &row, local_id)?;
                    let now = local_id.map(|id| path_of_id(&self.root, id)).transpose()?.flatten();
                    if let Some(now) = now.filter(|_| fs::symlink_metadata(path).is_err()).and_then(|n| canonical_path(&n).ok()).filter(|n| n.starts_with(&self.root)) {
                        logf!("{rel}: it got another name while it was made on the server: {}", now.display());
                        ph.mark_in_sync(true, None)?;
                        self.enqueue_found(path, &now, &row.e.id, local_id);
                        return Ok(());
                    }
                }
                // Made again on the server: it is that folder from now on.
                Some(i) => {
                    let row = self.st().get(rel)?; // (the store is not held while the placeholder is updated)
                    if let Some(row) = row.filter(|r| r.e.id.as_bytes() != i.blob()) {
                        ph.update(UpdateOptions::default().blob(row.e.id.as_bytes()), None)?;
                    }
                }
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
            if !self.st().get(rel)?.is_some_and(|i| i.listed) && folder_state(path) != FolderState::Partial {
                // The server had this folder already and this PC has never listed it: take it over now. When
                // something in it is left to do, the folders above are listed again at the next check, down to it.
                if !self.adopt_folder(rel, 0)? {
                    self.st().relist(parent_of(rel))?;
                }
            }
            self.note_local_id(rel, &ph);
            logf!("folder synced: {rel}");
        } else if let Some(row) = self.st().get(rel)?.map(|r| r.e).filter(|e| e.is_dir) {
            self.stands_for(path, &row.id); // (nothing to do, nearly always)
        }
        drop(one);
        // "Always keep on this device" on a folder: fill in its contents and keep them downloaded.
        if info.as_ref().is_some_and(|i| i.pin_state() == PinState::Pinned) {
            if !self.st().get(rel)?.is_some_and(|i| i.listed) {
                self.populate(rel)?;
            }
            for c in fs::read_dir(path)? {
                let c = c?.path();
                if let Ok(mut p) = open_placeholder(&c) {
                    if p.info().ok().flatten().is_some_and(|i| i.pin_state() != PinState::Pinned) {
                        let _ = p.mark_pin(PinState::Pinned, PinOptions::default());
                    }
                }
                self.look_at(c);
            }
        }
        Ok(())
    }

    /// A new folder left Cloud Sync, or was deleted, in the moment in which the server made it. The server has an empty folder
    /// of that name now: it comes here at the next check, like any that another device makes.
    ///
    /// Before, it counted as here, and nobody saw it on this PC until the app was started again.
    fn left_while_made(&self, path: &Path, rel: &str) {
        let forget = || -> rusqlite::Result<()> {
            let st = self.st();
            if fs::symlink_metadata(path).is_err() && st.children(rel)?.is_empty() {
                logf!("{rel}: it went away while it was made on the server");
                st.delete_tree(rel)?;
                st.relist(parent_of(rel))?;
                self.check_soon.store(true, Ordering::Relaxed);
            }
            Ok(())
        };
        if let Err(e) = forget() {
            logf!("{rel}: that it went away was not written down: {e}");
        }
    }

    /// The item at `path` is one that the server has under another name, and that is not at its old place any more: it was
    /// renamed, and Windows is about to tell. (It tells first that something changed at the new name. On a PC with much to do
    /// seconds can lie between the two.) After half a minute it counts as told.
    ///
    /// Before, the server got a second folder with the new name in that time, and the folder here became that one. The rename
    /// was refused then, because its name was taken, and what was in the folder came back under the old name. A file went up as a
    /// new one beside the old one; and for good when it was renamed in the moment before Windows begins to tell, at the start.
    fn name_not_told(&self, path: &Path, rel: &str) -> anyhow::Result<bool> {
        let Some(info) = open_placeholder(path)?.info()? else { return Ok(false) };
        let id = String::from_utf8_lossy(info.blob()).into_owned();
        let rows = if id.is_empty() { vec![] } else { self.st().all_by_id(&id)? };
        // (A file that is written anew: the old version is somewhere for a moment, or for good as a backup, and the new one has
        // its name.)
        let there = |r: &crate::store::Item| {
            let old = self.local_of(&r.e.path);
            r.e.path == rel || has_id(&old, &id) || (!r.e.is_dir && fs::symlink_metadata(&old).is_ok())
        };
        if rows.is_empty() || rows.iter().any(there) {
            locked(&self.untold).remove(&id);
            return Ok(false);
        }
        if self.rename_pending(path) {
            return Ok(true);
        }
        let since = *locked(&self.untold).entry(id.clone()).or_insert_with(Instant::now);
        if since.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_secs(1));
            return Ok(true);
        }
        locked(&self.untold).remove(&id);
        logf!("{}: it is {rel} now, and nobody told", rows[0].e.path);
        self.enqueue_found(&self.local_of(&rows[0].e.path), path, &id, Some(info.file_id()));
        Ok(true)
    }

    /// Ok(false): not now, too many big files are on their way.
    fn upload(&self, path: &Path, rel: &str) -> anyhow::Result<bool> {
        // Appends can leave InSync set with modified data: either one means "upload".
        let mut ph = open_placeholder(path)?;
        let info = ph.info()?;
        if info.as_ref().is_some_and(|i| i.is_in_sync() && i.modified_data_size() == 0) {
            return Ok(true);
        }
        let md = fs::metadata(path)?;
        // Renamed or moved while it was only in the cloud: nothing of it is on this disk, so nothing can go up. Not
        // even opened: some versions of Windows download a file as soon as it is opened for reading.
        if let (Some(i), Some(k)) = (info.as_ref(), self.st().get(rel)?) {
            let same_file = i.blob() == k.e.id.as_bytes() && !k.e.etag.is_empty();
            if same_file && i.on_disk_data_size() == 0 && i.modified_data_size() == 0 && md.len() > 0 && is_version(path, &k.e) {
                ph.mark_in_sync(true, None)?;
                return Ok(true);
            }
        }
        drop(ph);
        if info.is_some() && self.name_not_told(path, rel)? {
            return Ok(false);
        }
        let _large = if md.len() >= dav::CHUNK_THRESHOLD {
            match LargePlace::take(&self.large) {
                Some(place) => Some(place),
                None => return Ok(false),
            }
        } else {
            None
        };
        // Refuse an active writer. For the moment of this look nobody can write to it, rename or delete it.
        let source = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(path)?;
        if self.rename_pending(path) {
            return Ok(true);
        }
        let Some(_sent) = OnTheWay::begin(self, file_id(&source)?, path) else { return Ok(false) };
        let mut ph = open_placeholder(path)?;
        let info = ph.info()?;
        if info.as_ref().is_some_and(|i| i.is_in_sync() && i.modified_data_size() == 0) {
            return Ok(true);
        }
        let known = self.st().get(rel)?;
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
                return Ok(true);
            }
        }
        if info.is_none() && known.as_ref().is_some_and(|k| !k.e.is_dir) && self.item_is_elsewhere(path, rel, false)? {
            return Ok(false);
        }
        // From here on programs can do with the file what they like. Small files are read now; of a larger one the sending
        // makes sure that it is one version of it (see `dav::Source`).
        //
        // Before, no program could save, replace, rename or delete the file until all of it was on the server.
        let mut out = Outbound::new(&self.root, path, &source)?;
        let info_id = info.as_ref().map(|i| String::from_utf8_lossy(i.blob()).into_owned());
        drop(source);
        drop(ph);
        let _busy = Counter::new(&self.status.uploading);
        let running = self.transfers.begin(rel, Way::Up, size);
        // (The folders that it is in become placeholders first: from then on Windows tells their next names. Before, "New folder"
        // that got its real name in this moment stayed on the server under both.)
        if !path.parent().is_some_and(Path::is_dir) {
            return Ok(false);
        }
        // (Its folder got another name a moment ago.)
        if let Some(dir) = path.parent().filter(|d| **d != *self.root && is_placeholder(d)) {
            if !self.has_remote_dir(parent_of(rel))? && self.name_not_told(dir, parent_of(rel))? {
                return Ok(false);
            }
        }
        let last = locked(&self.renames).last;
        if let Folders::Renamed = self.know_folders(path, last)? {
            return Ok(false);
        }
        self.ensure_remote_dir(parent_of(rel))?;
        if self.folder_moved_there(parent_of(rel))? {
            return Ok(false);
        }
        if info.is_none() && known.is_none() {
            if let Some(twin) = self.twin_there(rel)? {
                let same = !twin.is_dir && twin.size == size && self.dav.has_content(&twin.path, &twin, &mut out, size)?;
                drop(out);
                drop(_sent);
                return self.make_way_for_twin(path, rel, &twin, same).map(|()| true);
            }
        }
        // A program deleted the file, another device's version came back in its place, and the program writes its own now: it
        // never saw that version. So this one goes up beside it, as a conflict copy. Before, it went over it.
        let unseen = locked(&self.restored).get(&path_key(path)).is_some_and(|(t, _)| t.elapsed() < RESTORED_WAIT);
        // It is the server's item of another path: its rename waits, or is being found out. (Before, it could go up as a new file.)
        if let Some(i) = info.as_ref().filter(|i| !i.blob().is_empty() && known.as_ref().is_none_or(|k| k.e.id.as_bytes() != i.blob())) {
            if !locked(&self.renames).all.is_empty() && !self.st().all_by_id(&String::from_utf8_lossy(i.blob()))?.is_empty() {
                return Ok(false);
            }
        }
        let based_on = self.may_replace(path, info.as_ref().map(|i| i.blob()), known.as_ref())?.filter(|_| !unseen);
        let usn = out.usn;
        let big = size >= dav::CHUNK_THRESHOLD;
        let parts = if big { self.st().parts(rel)? } else { None };
        let save = |p: &dav::Parts| {
            if let Err(e) = self.st().set_parts(rel, Some(p)) {
                logf!("{rel}: how far its upload is was not written down: {e}");
            }
        };
        let mut how = Sending { transfer: Some(&running.transfer), usn: if big { usn } else { 0 }, parts, save: Some(&save), etag: None };
        let sent = match self.send(rel, &mut out, size, mtime, based_on.as_ref(), &mut how) {
            // 409: the folder of the file is gone on the server (deleted by another device) while the store
            // still lists it. It is made again and the file is sent once more.
            //
            // Before, only the first request was looked at for this. An edit of a known file gets 412 first
            // (the file is gone too), and the request after it got the 409 with nobody to handle it: the edit
            // was tried again every 30 seconds and never reached the server. And the answer to a 409 was to
            // forget every row of the folder, which left its other placeholders here for good.
            Err(e) if e.downcast_ref::<DavError>().is_some_and(|d| matches!(d, DavError::Http(409))) && !parent_of(rel).is_empty() => {
                logf!("{rel}: the server has no folder {} any more; making it again", parent_of(rel));
                {
                    let _one = locked(&self.making_folders);
                    self.remake_remote_dir(parent_of(rel))?;
                }
                self.send(rel, &mut out, size, mtime, based_on.as_ref(), &mut how)
            }
            r => r,
        };
        if big {
            self.st().set_parts(rel, how.parts.as_ref().filter(|_| sent.is_err()))?;
        }
        let sent = sent?;
        locked(&self.restored).remove(&path_key(path));
        running.complete();
        self.note_ok();
        moment("sent", rel);
        let mut newer = false; // another device has saved its version since
        let (mut e, copy) = match sent {
            Sent::Elsewhere(new) => {
                drop(out);
                drop(_sent);
                return self.follow_file(path, rel, &new);
            }
            Sent::NotNow => return Ok(false),
            Sent::Same(e) => (e, None),
            Sent::New => {
                let e = self.dav.stat(rel)?;
                newer = !match dav::is_what_was_sent(&e, how.etag.as_deref(), size, mtime) {
                    Some(known) => known,
                    None => self.dav.has_content(rel, &e, &mut out, size)?,
                };
                (e, None)
            }
            Sent::Copy(name) => {
                // (Told at once: whatever fails after this, there are two versions now.)
                let problem = Problem::conflict(rel, &name);
                if !self.feed.all().iter().any(|p| p.key == problem.key) {
                    self.feed.did(Did::Conflict, rel);
                    self.feed.problem(problem);
                }
                (self.dav.stat(rel)?, Some(name))
            }
        };
        // Is the file still what was sent, and where is it now? Until the end of this nobody can change that.
        let held = out.hold();
        let expected = locked(&self.renames).now_of(path, info_id.as_deref(), 0);
        let in_place = path_key(&out.path) == path_key(&expected);
        // (A new file that got another name meanwhile: Windows does not tell that. It is the server's file under its new name.
        // Not so one that was saved in the place of the server's file: that one is deleted, and this one is new.)
        let renamed = held.is_some() && !in_place && info.is_none() && known.is_none() && copy.is_none() && !newer;
        let Some(held) = held.filter(|_| in_place || info.is_some() || renamed) else {
            // The next try sends it as an edit of what the server has from this one. Before, that was not written down:
            // a file whose time was set while it went up got a conflict copy of itself.
            if copy.is_none() && !newer {
                self.st().upsert(&e, None)?;
                // (From now on this file, which is no placeholder yet, stands for that one: also when it was new, or the server
                // gave it a new id.)
                if info.is_none() && fs::symlink_metadata(&expected).is_ok() {
                    self.stands_in(&expected, &e.id);
                } else if info.is_none() {
                    // Deleted here while it was sent, or it has another name and is sent under that one: the server's goes. (Not
                    // when a program writes it again a moment later.)
                    self.enqueue(Work::DeleteFile { path: expected, id: e.id.clone(), local_id: Some(out.id), since: Some(Instant::now()), guess: false });
                }
            }
            anyhow::bail!("file changed during upload");
        };
        let mut ph = open_placeholder(&out.path)?;
        if info.is_none() {
            ph.convert_to_placeholder(ConvertOptions::default().blob(e.id.as_bytes().to_vec()), None)?;
            locked(&self.stand_ins).remove(&path_key(path));
            locked(&self.stand_ins).remove(&path_key(&out.path));
            locked(&self.stand_in_files).remove(&e.id);
        } else if info.as_ref().is_some_and(|i| i.blob() != e.id.as_bytes()) {
            ph.update(UpdateOptions::default().blob(e.id.as_bytes()), None)?;
        }
        if copy.is_some() || newer {
            e.etag.clear(); // next check replaces the local copy with the server version
        }
        // The row first: when it can't be written, the file stays "not in sync" and this upload is tried again
        // (the server then has it already, which is seen by size and time). The other way round, the file
        // counted as done with the old version in the store, and the next check took the upload for a change
        // of the server.
        self.st().upsert(&e, None)?;
        ph.mark_in_sync(true, None)?;
        self.st().set_copy_note(rel, None)?; // the conflict, if it was one, is over
        self.note_local_id(rel, &ph);
        drop(held);
        logf!("uploaded {rel} ({size} bytes)");
        if renamed {
            logf!("{rel}: it got another name while it was sent: {}", out.path.display());
            self.enqueue_found(path, &out.path, &e.id, Some(out.id));
        }
        if copy.is_none() {
            self.feed.did(Did::Uploaded, rel);
        }
        if copy.is_some() || newer {
            self.check_soon.store(true, Ordering::Relaxed); // what the server has shows up now
        }
        Ok(true)
    }

    /// A file or folder made here is at `path`, and the server has an item at `rel`. When that one is still in the folder, under
    /// another name that nobody told, it was renamed: that is sent first, and this one is new. Whether it is so.
    ///
    /// Before, the new file went up as the next version of the renamed one. When that was only in the cloud, its content was
    /// gone.
    fn item_is_elsewhere(&self, path: &Path, rel: &str, is_dir: bool) -> anyhow::Result<bool> {
        let Some(row) = self.st().get(rel)?.filter(|r| r.e.is_dir == is_dir && !r.e.id.is_empty()) else { return Ok(false) };
        let Now::At(now) = self.whereabouts(&row.e.id, row.local_id, path) else { return Ok(false) };
        // (A helper with a name of the block list is the old version that a program keeps while it saves.)
        if path_key(&now) == path_key(path) || !has_id(&now, &row.e.id) || self.is_blocked_here(&now, is_dir) || self.rename_pending(&now) {
            return Ok(false);
        }
        // (A moment ago, perhaps: then Windows tells the rename right now.)
        thread::sleep(Duration::from_secs(1));
        if self.rename_pending(path) {
            return Ok(true);
        }
        logf!("{rel}: the item of the server that was here is {} now", now.display());
        self.enqueue_rename(path.to_owned(), now, row.e.id, None, row.local_id);
        Ok(true)
    }

    /// A folder that was made here became the placeholder of `row`, whose folder this PC may have had listed as another one:
    /// deleted while Cloud Sync was closed, say, and this one was made since. What the server has in it is not here then, and
    /// nothing says that it is to be deleted: the row is no longer listed, and `sync_directory` takes the content over, as in
    /// any folder that the server had already.
    ///
    /// Before, the new folder counted as listed. What the server had in it was missing here, without a word.
    fn is_another_folder(&self, rel: &str, row: &crate::store::Item, local_id: Option<i64>) -> rusqlite::Result<()> {
        if row.listed && row.local_id.is_some() && row.local_id != local_id {
            logf!("{rel}: a new folder with the name of one that is not here any more; what the server has in it comes back");
            self.st().upsert(&row.e, Some(false))?;
        }
        Ok(())
    }

    /// Writes down the NTFS id of an item's local copy (see `census`). Not vital: without it, an item removed
    /// while the app is closed comes back from the server instead of being deleted there.
    fn note_local_id(&self, rel: &str, ph: &Placeholder) {
        if let Ok(Some(info)) = ph.info() {
            locked(&self.removed_here).back(&String::from_utf8_lossy(info.blob()), info.file_id());
            if let Err(e) = self.st().set_local_id(rel, info.file_id()) {
                logf!("id of {rel} not written down: {e}");
            }
        }
    }

    /// Sends the file to the server. `based_on`: the version it may replace (None: only if the name is free).
    fn send(&self, rel: &str, source: &mut Outbound, size: u64, mtime: i64, based_on: Option<&dav::MayReplace>, how: &mut Sending) -> anyhow::Result<Sent> {
        let sent = match self.put_if_allowed(rel, rel, source, size, mtime, based_on, how) {
            Err(DavError::Precondition) => match self.dav.stat(rel) {
                // Deleted on the server meanwhile: the edit wins, as a new file.
                // Not so when another device has given it another name: the edit goes there (`follow_file`).
                Err(DavError::NotFound) => {
                    let id = self.st().get(rel)?.filter(|r| based_on.is_some() && !r.e.is_dir).map(|r| r.e.id).unwrap_or_default();
                    match self.find_file(rel, &id)? {
                        Whither::There(new) => return Ok(Sent::Elsewhere(new)),
                        Whither::Later => return Ok(Sent::NotNow),
                        Whither::Nowhere => self.put_if_allowed(rel, rel, source, size, mtime, None, how),
                    }
                }
                Ok(cur) if cur.is_dir => return Err(self.other_kind_there(rel, "folder")),
                // An earlier try of this very upload landed (a later step failed, so the version this
                // retry is based on is stale): nothing to send, the server's ETag is adopted by the caller.
                //
                // Before, the same size and time were enough. A file whose program keeps both (an encrypted
                // container), edited here and on another device, then counted as sent, and this edit was lost.
                Ok(cur) if dav::may_be_same_upload(&cur, size, mtime) && self.dav.has_content(rel, &cur, source, size)? => {
                    logf!("{rel}: already on the server from an earlier try (same content); not a conflict");
                    return Ok(Sent::Same(cur));
                }
                // Changed on both sides (or a new file whose name the server has): keep the server
                // version, save this one next to it.
                Ok(cur) => {
                    let c = self.put_conflict_copy(rel, source, size, mtime, &cur, how)?;
                    logf!("conflict: {rel} changed on the server too; this PC's version saved as {c}");
                    return Ok(Sent::Copy(c));
                }
                Err(e) => Err(e),
            },
            r => r,
        };
        match sent {
            Ok(()) => Ok(Sent::New),
            Err(e) => {
                self.net_error(&e);
                Err(e.into())
            }
        }
    }

    /// The file `id` is not at `rel` on the server any more. Has another device given it another name or place? It is looked for
    /// where another row has it, in its own folder, and in the folders that have changed since this PC saw them: `FILE_SEARCH`
    /// at most, one search at a time, and what one comes across counts for the others for a while.
    fn find_file(&self, rel: &str, id: &str) -> anyhow::Result<Whither> {
        if id.is_empty() {
            return Ok(Whither::Nowhere);
        }
        let failed = |e: DavError| {
            self.net_error(&e);
            anyhow::Error::from(e)
        };
        // (Only an answer of right now counts.)
        let is_it = |path: &str| match self.dav.stat(path) {
            Ok(e) => Ok(!e.is_dir && e.id == id),
            Err(DavError::NotFound) => Ok(false),
            Err(e) => Err(failed(e)),
        };
        // (Its own statement: the store is not held while the server is asked.)
        let rows = self.st().all_by_id(id)?;
        for row in rows {
            if row.e.path != rel && is_it(&row.e.path)? {
                return Ok(Whither::There(row.e.path));
            }
        }
        let mut last = match self.files_there.try_lock() {
            Ok(l) => l,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(Whither::Later),
        };
        if let Some((_, files)) = last.as_ref().filter(|(at, _)| at.elapsed() < FOUND_FOR) {
            match files.get(id) {
                Some(p) if p != rel && is_it(p)? => return Ok(Whither::There(p.clone())),
                None => return Ok(Whither::Nowhere),
                _ => {}
            }
        }
        let (mut files, mut lists, mut seen) = (HashMap::new(), 0, HashSet::new());
        let mut todo = VecDeque::from([parent_of(rel).to_string(), String::new()]);
        let changed = locked(&self.changed_unopened).clone();
        while let Some(dir) = todo.pop_front() {
            self.go_on()?;
            if !seen.insert(dir.clone()) {
                continue;
            }
            if lists == FILE_SEARCH {
                logf!("{rel}: looked for in {lists} folders of the server, and not found; it goes up as a new file");
                break;
            }
            lists += 1;
            let list = match self.dav.list(&dir, 1) {
                Ok(l) => l.entries,
                Err(e) if ends_a_check(&e) => return Err(failed(e)),
                Err(_) => continue, // moved meanwhile, or one that can't be read
            };
            let st = self.st();
            for e in list.into_iter().filter(|e| e.path != dir) {
                if !e.is_dir {
                    files.insert(e.id, e.path);
                } else if changed.contains(&e.path) || st.get(&e.path)?.is_none_or(|r| r.e.id != e.id || r.e.etag != e.etag) {
                    todo.push_back(e.path);
                }
            }
            if files.contains_key(id) {
                break;
            }
        }
        let found = files.get(id).filter(|p| *p != rel).cloned();
        // (A search that ended early says nothing about the others.)
        *last = (found.is_none()).then(|| (Instant::now(), files));
        Ok(found.map_or(Whither::Nowhere, Whither::There))
    }

    /// Another device has given the file `rel` the name or place `new`, and it was changed here (at `path`): it gets that name here
    /// too, and is sent there. The row keeps the version that this PC knows: when the server has a newer one, the one from here goes
    /// up beside it, as a conflict copy with the new name.
    ///
    /// Before, the file was made again under its old name, and both devices had two.
    fn follow_file(&self, path: &Path, rel: &str, new: &str) -> anyhow::Result<bool> {
        let name = new.rsplit('/').next().unwrap_or(new);
        let Some(row) = self.st().get(rel)? else { return Ok(false) };
        if !windows_name_ok(name) && parent_of(new) == parent_of(rel) {
            logf!("{rel}: another device has renamed it to {new}, a name that Windows can't show; it is sent there, and keeps its name here");
            let st = self.st();
            self.dav.names.set(&st, rel, &row.e.id, name)?;
            drop(st);
            self.tell_hidden();
            self.enqueue(Work::Sync(path.to_owned()));
            return Ok(true);
        }
        // (Nothing of that kind can be shown here.) As before: a new file under the old name.
        if new.split('/').any(|n| !windows_name_ok(n)) || self.blocks().is_blocked(new, false) {
            logf!("{rel}: another device has renamed it to {new}, which is not shown on this PC; what was changed here goes up as a new file");
            self.st().delete_tree(rel)?;
            self.enqueue(Work::Sync(path.to_owned()));
            return Ok(true);
        }
        let to = self.local_of(new);
        if self.rename_pending(path) || self.rename_pending(&to) {
            return Ok(false);
        }
        self.show_folder(parent_of(new))?;
        if fs::symlink_metadata(&to).is_ok() && !crate::names::case_only_rename(rel, new) {
            // The server's file is there already (a check was faster), or another item has the name here.
            logf!("{rel}: it is {new} on the server, and something has that name here; both are kept");
            self.st().delete_tree(rel)?;
            for n in 1..=20 {
                let copy = conflict_name(new, n);
                match move_no_replace(path, &self.local_of(&copy)) {
                    Ok(()) => {
                        if let Err(e) = self.make_new(&self.local_of(&copy), &copy) {
                            logf!("{copy}: {e:#}");
                        }
                        self.feed.did(Did::Conflict, new);
                        self.feed.problem(Problem::conflict(new, &copy));
                        self.enqueue(Work::Sync(self.local_of(&copy)));
                        self.st().relist(parent_of(new))?;
                        self.check_soon.store(true, Ordering::Relaxed);
                        return Ok(true);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        self.st().upsert(&row.e, Some(false))?; // (tried again from the beginning)
                        return Err(e.into());
                    }
                }
            }
            anyhow::bail!("no free name for {rel}");
        }
        {
            let sent = locked(&self.on_the_way);
            if is_among(&sent, path) {
                return Ok(false);
            }
            move_no_replace(path, &to).with_context(|| format!("{rel}: it is {new} on the server"))?;
            moment("follows", new);
            // (Under the same lock: a check of the server that finds the file at its new place finds its row there too.)
            self.st().rename_tree(rel, new, &[])?;
        }
        // (Its own statement: `stands_in` takes the same lock.)
        let id = locked(&self.stand_ins).remove(&path_key(path));
        if let Some(id) = id {
            self.stands_in(&to, &id);
        }
        logf!("{rel}: another device has given it the name {new}; it has it here too, and what was changed here is sent there");
        self.feed.gone(rel);
        self.feed.did(Did::Renamed, new);
        self.enqueue(Work::Sync(to));
        Ok(true)
    }

    /// The folder `dir` of the server is to be here: every one above it that was never opened gets its content.
    fn show_folder(&self, dir: &str) -> anyhow::Result<()> {
        let mut cur = String::new();
        for part in dir.split('/').filter(|p| !p.is_empty()) {
            let below = join(&cur, part);
            let up = std::mem::replace(&mut cur, below);
            if fs::symlink_metadata(self.local_of(&cur)).is_err() {
                self.populate(&up)?;
            }
            ensure!(self.local_of(&cur).is_dir(), "the folder {cur} can't be made here");
        }
        Ok(())
    }

    /// Another device has moved the folder `rel` (here at `path`) to `new`, and something in it is not sent yet: it is moved here
    /// too, with everything in it. Ok(false): that can't be shown here.
    fn follow_folder(&self, path: &Path, rel: &str, new: &str) -> anyhow::Result<bool> {
        let to = self.local_of(new);
        if new.split('/').any(|n| !windows_name_ok(n)) || self.blocks().is_blocked(new, true) || new.starts_with(&format!("{rel}/")) {
            return Ok(false);
        }
        self.show_folder(parent_of(new))?;
        if fs::symlink_metadata(&to).is_ok() {
            return Ok(false);
        }
        {
            let sent = locked(&self.on_the_way);
            ensure!(!is_among(&sent, path) && !self.rename_pending(path) && !self.rename_pending(&to), "something in it is under way");
            move_no_replace(path, &to)?;
        }
        let st = self.st();
        st.rename_tree(rel, new, &[])?;
        st.relist(new)?;
        drop(st);
        logf!("moved locally (server): {rel} -> {new}");
        self.feed.gone(rel);
        self.feed.did(Did::Renamed, new);
        self.check_soon.store(true, Ordering::Relaxed);
        self.look_for_changes(&to);
        Ok(true)
    }

    /// Something in the file at `path` was not sent yet: it was changed here, or a new one has its place.
    fn has_unsent(&self, path: &Path, known: &Entry) -> bool {
        let Ok(md) = fs::symlink_metadata(path) else { return false };
        if known.is_dir || !md.is_file() {
            return false;
        }
        match open_placeholder(path).ok().and_then(|p| p.info().ok()) {
            Some(Some(i)) => i.modified_data_size() != 0 || !i.is_in_sync() && !is_version(path, known),
            Some(None) => true,
            None => false,
        }
    }

    fn unsent_below(&self, rel: &str) -> rusqlite::Result<bool> {
        let rows = self.st().tree(rel)?;
        Ok(rows.iter().any(|r| !r.e.is_dir && r.local_id.is_some() && self.has_unsent(&self.local_of(&r.e.path), &r.e)))
    }

    /// The names that the server has in the folder of `rel` were asked for a moment ago at most: does it have the same name in other
    /// capitals there? Windows takes the two for one name, and could show only one of them.
    fn twin_there(&self, rel: &str) -> anyhow::Result<Option<Entry>> {
        let dir = parent_of(rel).to_string();
        let find = |all: &[Entry]| -> Option<Entry> {
            if all.iter().any(|e| e.path == rel) {
                return None;
            }
            all.iter().find(|e| crate::names::case_only_rename(&e.path, rel)).cloned()
        };
        let known = locked(&self.names_there).get(&dir).filter(|(at, took, _)| at.elapsed() < NAMES_FOR.max(*took * 20)).map(|(_, _, all)| find(all));
        let twin = match known {
            Some(None) => None,
            // (It can have another name by now.)
            Some(Some(t)) => match self.dav.stat(&t.path) {
                Ok(e) => Some(e),
                Err(DavError::NotFound) => None,
                Err(e) => return Err(e.into()),
            },
            None => {
                let began = Instant::now();
                let list = match self.dav.list(&dir, 1) {
                    Ok(l) => l.entries,
                    Err(DavError::NotFound) => return Ok(None),
                    Err(e) => return Err(e.into()),
                };
                let twin = find(&list);
                let mut all = locked(&self.names_there);
                all.retain(|_, (at, took, _)| at.elapsed() < NAMES_FOR.max(*took * 20));
                all.insert(dir, (Instant::now(), began.elapsed(), list));
                twin
            }
        };
        Ok(twin.filter(|t| !self.blocks().is_blocked(&t.path, t.is_dir)))
    }

    /// The names in a folder of the server, when they are remembered for `twin_there`.
    fn note_there(&self, dir: &str, entries: &[Entry]) {
        if let Some(known) = locked(&self.names_there).get_mut(dir) {
            (known.0, known.2) = (Instant::now(), entries.to_vec());
        }
    }

    /// The folder `old` has the name `new` now, in other capitals: the renames that wait go into that one.
    ///
    /// Before, a file that was moved into it was moved to the old name on the server, which nothing here has: tried again for ever.
    fn twin_taken(&self, old: &Path, new: &Path) {
        let mut renames = locked(&self.renames);
        let steps: Vec<u64> = renames.all.iter().filter(|(_, s)| [&s.source, &s.target].iter().any(|p| put_in_place(p, old, new).is_some_and(|q| q != **p))).map(|(n, _)| *n).collect();
        for n in &steps {
            renames.change(*n, |s| {
                s.source = put_in_place(&s.source, old, new).unwrap_or_else(|| s.source.clone());
                s.target = put_in_place(&s.target, old, new).unwrap_or_else(|| s.target.clone());
            });
        }
        drop(renames);
        if !steps.is_empty() {
            self.rewritten.store(true, Ordering::Relaxed);
        }
    }

    /// The server has the folder `rel`, which was made here, in other capitals: `twin`. The one here gets that name, and becomes that
    /// folder. (Always an error: what is under way has the old name, and is tried again with the new one.)
    ///
    /// Before, the server got a second folder. Windows can show one of the two: what was in the other one was hidden.
    fn take_twin(&self, rel: &str, twin: &Entry) -> anyhow::Result<()> {
        let local = self.local_of(rel);
        let to = self.local_of(&twin.path);
        // It has that name already, and something under way still has the old one.
        if twin.is_dir && fs::canonicalize(&local).is_ok_and(|p| p.file_name() == to.file_name()) {
            self.twin_taken(&local, &to);
            anyhow::bail!("{rel} has another name now: {}", twin.path);
        }
        if !local.is_dir() || is_placeholder(&local) || !self.is_in_place(&local, rel) {
            return Ok(());
        }
        let taken = if twin.is_dir { move_no_replace(&local, &to).map_err(anyhow::Error::from) } else { self.make_way(&local, rel) };
        match taken {
            Ok(()) => {
                logf!("{rel}: the server has {} already; what is here takes that name, or makes way for it", twin.path);
                if twin.is_dir {
                    self.twin_taken(&local, &to);
                    self.enqueue(Work::Sync(to));
                    self.look_soon.store(true, Ordering::Relaxed);
                }
                self.st().relist(parent_of(rel))?;
                self.check_soon.store(true, Ordering::Relaxed);
                anyhow::bail!("{rel} has another name now: {}", twin.path)
            }
            // (Something in it is open, this upload perhaps: the folder itself tries it again.)
            Err(e) => {
                self.enqueue(Work::Sync(local));
                Err(e).with_context(|| format!("{rel}: the server has {} already", twin.path))
            }
        }
    }

    /// The same for a new file at `path`. `same`: it has the content of the server's.
    fn make_way_for_twin(&self, path: &Path, rel: &str, twin: &Entry, same: bool) -> anyhow::Result<()> {
        if same {
            let to = self.local_of(&twin.path);
            // (With the server's time: so the upload sees that it is the same file. Before that it looks at the content once more.)
            let time = std::time::UNIX_EPOCH + Duration::from_secs(twin.mtime.max(0) as u64);
            fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES.0).open(path)?.set_modified(time)?;
            move_no_replace(path, &to).with_context(|| format!("{rel}: the server has {} already", twin.path))?;
            logf!("{rel}: the server has it as {}, with the same content; it has that name here too", twin.path);
            self.enqueue(Work::Sync(to));
            return Ok(());
        }
        self.make_way(path, rel)?;
        let st = self.st();
        st.delete_tree(&twin.path)?;
        st.relist(parent_of(rel))?;
        self.check_soon.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Sends the file `rel` to `to`. A large one only when the account may write there.
    ///
    /// Before, the server got all of it first, and refused it then: again at each try, for a file of any size.
    #[allow(clippy::too_many_arguments)]
    fn put_if_allowed(&self, rel: &str, to: &str, source: &mut Outbound, size: u64, mtime: i64, over: Option<&dav::MayReplace>, how: &mut Sending) -> dav::DResult<()> {
        if size >= ASK_FIRST {
            if let Some(missing) = self.dav.refuses_upload(to, over.map_or(Pre::Create, |o| Pre::Match(o.etag())))? {
                logf!("{rel}: not sent, this account may not write to {:?} (no right {:?})", missing.0, missing.1);
                locked(&self.read_only).entry(missing).or_default().insert(rel.to_string());
                return Err(DavError::Forbidden);
            }
        }
        self.dav.put_allowed(to, source, size, mtime, over, how)
    }

    /// Uploads this PC's version under a free conflict name (create only: never over another file). `against`: what the
    /// server has at `rel`.
    ///
    /// An earlier try can have done that already, and something after it failed (or its answer was lost). Then that copy
    /// counts, if it has this very content. When the file was saved again since, the copy gets the new content, if it still
    /// is as this PC stored it, for the same file here and against the same version of the server.
    ///
    /// Before, each try made one more copy.
    fn put_conflict_copy(&self, rel: &str, source: &mut Outbound, size: u64, mtime: i64, against: &Entry, how: &mut Sending) -> anyhow::Result<String> {
        let failed = |e: DavError| {
            self.net_error(&e);
            anyhow::Error::from(e)
        };
        let (file, usn) = (source.id, source.usn);
        let write_down = |copy: &str, etag: Option<String>| self.st().set_copy_note(rel, Some(&CopyNote { copy: copy.into(), etag, against: against.etag.clone(), file, usn }));
        let mut first = None;
        let before = self.st().copy_note(rel)?;
        if let Some(b) = before {
            match self.dav.stat(&b.copy) {
                Err(DavError::NotFound) => first = Some(b.copy), // (it never arrived; the parts of a big one are for this name)
                Err(e) => return Err(failed(e)),
                Ok(there) => {
                    let ours = b.file == file && !there.etag.is_empty() && b.etag.as_ref() == Some(&there.etag);
                    if ours && b.usn == usn || self.dav.has_content(&b.copy, &there, source, size)? {
                        logf!("{rel}: its conflict copy is on the server from an earlier try");
                        return Ok(b.copy);
                    }
                    if let Some(over) = self.may_replace_copy(&b, file, &there, against) {
                        match self.put_if_allowed(rel, &b.copy, source, size, mtime, Some(&over), how) {
                            Ok(()) => {
                                write_down(&b.copy, how.etag.clone())?;
                                return Ok(b.copy);
                            }
                            Err(DavError::Precondition) => {} // another device has changed it: that one stays
                            Err(e) => return Err(failed(e)),
                        }
                    }
                }
            }
        }
        for c in first.into_iter().chain((1..=20).map(|n| conflict_name(rel, n))) {
            write_down(&c, None)?;
            match self.put_if_allowed(rel, &c, source, size, mtime, None, how) {
                Ok(()) => {
                    write_down(&c, how.etag.clone())?;
                    return Ok(c);
                }
                Err(DavError::Precondition) => continue,
                Err(e) => return Err(failed(e)),
            }
        }
        anyhow::bail!("no free name for a conflict copy of {rel}")
    }

    /// "Always keep on this device": Some(so many bytes), it is to be downloaded, in the lane for that
    /// (`keep_on_device`). "Free up space": drops the local copy.
    fn apply_pin_state(&self, path: &Path, rel: &str) -> anyhow::Result<Option<u64>> {
        let len = match fs::metadata(path) {
            Ok(m) if m.is_file() => m.len(),
            _ => return Ok(None),
        };
        let ph = open_placeholder(path)?;
        let Some(info) = ph.info()? else { return Ok(None) };
        match info.pin_state() {
            PinState::Pinned if info.on_disk_data_size() < len as i64 => {
                return Ok(Some((len as i64 - info.on_disk_data_size().max(0)) as u64));
            }
            PinState::Unpinned if info.on_disk_data_size() > 0 && info.is_in_sync() && info.modified_data_size() == 0 => {
                let server_size = self.st().get(rel)?.map(|i| i.e.size);
                ensure!(server_size == Some(len), "server size differs; not freeing space");
                drop(ph);
                let f = fs::OpenOptions::new().access_mode(0).share_mode(0).open(path)?;
                f.dehydrate(..).context("free up space")?;
                logf!("freed up space: {rel}");
            }
            _ => {}
        }
        Ok(None)
    }

    /// Downloads a file that is kept on this device, if it still is to be.
    fn keep_on_device(&self, path: &Path) -> anyhow::Result<Outcome> {
        if self.rename_pending(path) {
            return Ok(Outcome::Later(Duration::ZERO));
        }
        let Ok(md) = fs::metadata(path) else { return Ok(Outcome::Done) };
        let mut ph = open_placeholder(path)?;
        let wanted = |i: &cloud_filter::placeholder::PlaceholderInfo| i.pin_state() == PinState::Pinned && i.on_disk_data_size() < md.len() as i64;
        if md.is_file() && ph.info()?.as_ref().is_some_and(wanted) {
            ph.hydrate(..).context("download pinned file")?;
            logf!("downloaded (always keep): {}", path.strip_prefix(&self.root).unwrap_or(path).display());
        }
        Ok(Outcome::Done)
    }

    fn apply_change(&self, w: &Work) -> anyhow::Result<bool> {
        let rel_of = |path: &Path| self.rel_of(path).map_err(|e| anyhow::anyhow!("{e:?}"));
        match w {
            Work::DeleteFile { path, id, local_id, since, guess } => {
                // Never the item whose own placeholder is at its place right now (put back).
                if has_id(path, id) {
                    logf!("{}: it is here; not deleted on the server", path.display());
                    return Ok(true);
                }
                // (A new file at its place is the new version of it: `delete_remote` sees that, by where the item is now.)
                if since.is_some_and(|t| t.elapsed() < SAVE_WAIT) && !is_new_file(path) {
                    return Ok(false);
                }
                if let Some(at) = self.stand_in_stays_here(id).filter(|_| since.is_some() && !is_new_file(path)) {
                    let (from, to) = (rel_of(path)?, rel_of(&at)?);
                    let row = self.st().all_by_id(id)?.pop().map_or(from, |r| r.e.path);
                    self.now_only_here(&row, &to, &HashSet::new())?;
                    return Ok(true);
                }
                self.delete_remote(&rel_of(path)?, id, *local_id, *guess)?;
            }
            Work::DeleteDirectory { path, id, local_id } => {
                // Directories have no close callback: wait for deleting handles, then check the original ID.
                match open_by_id(&self.root, *local_id, false) {
                    // Still in the folder (undeleted): the server keeps it. In the Recycle Bin or elsewhere it has left, and the guard
                    // says whether the server's may go.
                    //
                    // Before, the first also held for the Recycle Bin: when only this change was written down before the app was
                    // closed, the server kept the folder, and this PC did not show it.
                    Ok(file) => {
                        drop(file);
                        if matches!(self.place_of(*local_id, path)?, Some(Place::Same | Place::InRoot)) {
                            logf!("{}: the folder is still here; not deleted on the server", path.display());
                            return Ok(true);
                        }
                    }
                    Err(e) if e.raw_os_error() == Some(32) => return Ok(false),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(87) => {}
                    Err(e) => return Err(e.into()),
                }
                self.delete_remote(&rel_of(path)?, id, Some(*local_id), false)?;
            }
            Work::Rename { step, source, target, id, replaced } => {
                // (The paths as they are by now: an earlier rename that was put back changes them.)
                self.put_right(*step);
                let (source, target) = locked(&self.renames).get(*step).unwrap_or((source.clone(), target.clone()));
                return self.apply_rename(*step, &source, &target, id, replaced.as_ref());
            }
            Work::MovedOut { path, id, local_id, since } => {
                if self.place_of(*local_id, path)? == Some(Place::Same) {
                    // Not gone yet (Windows downloads a cloud-only file before it lets it leave), or not gone
                    // after all (the move failed, or the item was put back).
                    let idle = chrono::Utc::now().timestamp() - self.status.last_fetch.load(Ordering::Relaxed);
                    let busy = self.status.downloading.load(Ordering::Relaxed) > 0 || idle < MOVE_OUT_WAIT.as_secs() as i64;
                    if since.elapsed() < MOVE_OUT_WAIT || busy {
                        return Ok(false);
                    }
                    logf!("{}: it did not leave the folder; nothing is deleted on the server", path.display());
                    return Ok(true);
                }
                // Somewhere else in the folder as the server's item that it was: it did not leave.
                if let Some(now) = path_of_id(&self.root, *local_id)? {
                    let inside = crate::names::place(&self.root.to_string_lossy(), &path.to_string_lossy(), &now.to_string_lossy()) == Place::InRoot;
                    if inside && has_id(&now, id) {
                        logf!("{}: it is at {} now; nothing is deleted on the server", path.display(), now.display());
                        return Ok(true);
                    }
                }
                // What has its place now? The item itself: it is back. A file made here: it goes up as the new version.
                // Another item of the server, or another folder: that one is not this one, which has left.
                //
                // Before, anything at the place counted as "it is back". A file that went to the Recycle Bin while
                // another one got its name stayed on the server, and the new name of the other one was refused.
                if has_id(path, id) {
                    return Ok(true);
                }
                let rel = rel_of(path)?;
                logf!("moved out of Cloud Sync: {rel}");
                self.delete_remote(&rel, id, Some(*local_id), false)?;
            }
            Work::Sync(_) | Work::Send(..) | Work::Retry(_) | Work::Folder(_) | Work::Refresh(_) => unreachable!(),
        }
        Ok(true)
    }

    fn apply_rename(&self, step: u64, source: &Path, target: &Path, id: &str, replaced: Option<&Replaced>) -> anyhow::Result<bool> {
        let rel_of = |path: &Path| self.rel_of(path).map_err(|e| anyhow::anyhow!("{e:?}"));
        let (from, to) = (rel_of(source)?, rel_of(target)?);
        let row = self.st().get(&from)?.filter(|r| r.e.id == id);
        // Its folder had a name that Windows did not tell, so the rename says a place that the server never had. It is the first one
        // that waits: the item is where the store has it.
        //
        // Before, the server was asked to move something from that place, and had nothing there: the item was at two places then.
        if row.is_none() && !id.is_empty() {
            let known = self.st().all_by_id(id)?;
            let mut renames = locked(&self.renames);
            let place = |i: &crate::store::Item| Some(self.local_of(&i.e.path)).filter(|p| self.rel_of(p).is_ok_and(|r| r == i.e.path && r != from));
            if let ([Some(place)], true) = (&known.iter().map(place).collect::<Vec<_>>()[..], renames.all.keys().next() == Some(&step)) {
                logf!("{from}: the server has it at {}", place.display());
                let place = place.clone();
                renames.change(step, |s| s.source = place);
                return Ok(false);
            }
        }
        if from == to {
            locked(&self.renames).done(step); // there and back, after a name in between was refused
            return Ok(true);
        }
        if replaced.is_none() && row.as_ref().is_some_and(|r| !r.e.is_dir) {
            match self.was_a_save(step, source, target, &from, &to, id)? {
                Save::No => {}
                Save::Wait => return Ok(false),
                Save::Yes(place) => {
                    logf!("{from}: saved anew (the old version was {to} for a moment)");
                    // (When it is deleted before it is sent, the server's goes.)
                    self.stands_in(&place, id);
                    locked(&self.renames).done(step);
                    self.enqueue(Work::Sync(place));
                    return Ok(true);
                }
                Save::Deleted => {
                    logf!("{from}: it was {to} for a moment, and is deleted");
                    let local_id = locked(&self.renames).all.get(&step).and_then(|s| s.local_id);
                    self.delete_remote(&from, id, local_id, false)?;
                    locked(&self.renames).done(step);
                    return Ok(true);
                }
            }
        }
        // It is not in the folder any more, and Windows did not tell: it was in a folder that is no placeholder yet, and that one went
        // to the Recycle Bin or to another place. Before, the server got the rename, and kept the item for good.
        {
            let (expected, own, (inner, later)) = {
                let r = locked(&self.renames);
                (r.now_of(target, Some(id), step), r.all.get(&step).cloned(), r.after(step))
            };
            // (That Windows asked for a delete says nothing: the Recycle Bin asks for each item first, and moves the folder then.)
            if let Some(local_id) = own.and_then(|s| s.local_id).filter(|_| row.is_some() && !later) {
                if self.whereabouts(id, Some(local_id), &expected) == Now::Gone && self.place_of(local_id, &expected)?.is_some() {
                    logf!("{from}: it left Cloud Sync with a folder that the server never had ({to})");
                    // (By their names, and by what the store has: that folder can have had a name that Windows did not tell.)
                    let others: Vec<String> = locked(&self.renames).all.range(step + 1..).map(|(_, s)| s.id.clone()).filter(|o| !o.is_empty() && o != id).collect();
                    let below = format!("{from}/");
                    let mut inside = !inner.is_empty();
                    for other in others {
                        inside = inside || self.st().all_by_id(&other)?.iter().any(|r| r.e.path.starts_with(&below));
                    }
                    if inside {
                        // Something was moved in it since, or out of it. That goes first, from where the server has it, and then
                        // this one is deleted.
                        //
                        // Before, the delete was refused for what was moved out, and the rename of that was still sent with the
                        // name of a folder that the server never got: it had the item at its old place, and this PC showed it at
                        // both.
                        locked(&self.renames).undone(step, source);
                        self.rewritten.store(true, Ordering::Relaxed);
                        self.enqueue(Work::MovedOut { path: source.to_owned(), id: id.to_string(), local_id, since: Instant::now() });
                        return Ok(true);
                    }
                    self.delete_remote(&from, id, Some(local_id), false)?;
                    locked(&self.renames).done(step);
                    return Ok(true);
                }
            }
        }
        if !id.is_empty() && self.gets_unsynced(target, &to, row.as_ref()) {
            return self.stays_here(step, source, target, &from, &to, id);
        }
        // (A folder on the way that is no placeholder yet becomes one first: from then on Windows tells its next name.)
        match self.know_folders(target, step)? {
            Folders::Known => {}
            Folders::Renamed => return Ok(false),
            // Deleted here with a folder that the server never had, or on its way to another place by now. It stays where the server
            // has it, and its delete or its next rename goes on from there.
            //
            // Before, the server got that folder for it, and kept it, empty: this PC did not show it.
            Folders::Gone => {
                logf!("{from}: its new folder is gone, and the server never had it ({to})");
                locked(&self.renames).undone(step, source);
                self.rewritten.store(true, Ordering::Relaxed);
                return Ok(true);
            }
        }
        // (It was put right in the meantime, see `put_right`: once more, with the new target.)
        if locked(&self.renames).get(step).is_some_and(|(s, t)| s != source || t != target) {
            return Ok(false);
        }
        let moved = match self.move_remote(&from, &to, id, replaced)? {
            Moved::Refused(why) => return self.undo_rename(step, source, target, id, &why),
            moved => moved,
        };
        // Items that were blocked under their old name and are not under the new one: the rows say nothing certain about
        // them any more (see `settle_unblocked`).
        let mut free = Vec::new();
        if let Some(row) = &row {
            let bl = self.blocks();
            let tree = if row.e.is_dir { self.st().tree(&from)? } else { vec![row.clone()] };
            for i in tree {
                let now = format!("{to}{}", &i.e.path[from.len()..]);
                if bl.is_blocked(&i.e.path, i.e.is_dir) && !bl.is_listed(&now, i.e.is_dir) {
                    free.push(now);
                }
            }
            free = topmost(free);
        }
        {
            // The rows first: when they can't be moved, this change is tried again (the server then answers "not found",
            // which is taken as done), and reads still go to the old name until then. Nobody asks in between, when the
            // rows have the new name and the rename still waits.
            let mut renames = locked(&self.renames);
            let st = self.st();
            if row.is_some() {
                st.rename_tree(&from, &to, &free)?;
                // The store has the item and the server has it no more: another device deleted it. The folder
                // it is in now is listed again at the next check, which removes here what the server no
                // longer has.
                //
                // Before, only a check of the folder it came from saw that, and the item was not there any
                // more. Moved to another folder, it stayed for good: shown as in sync, not on the server,
                // and not to be opened when it was only in the cloud.
                if moved == Moved::NotThere {
                    st.relist(parent_of(&to))?;
                    st.relist(parent_of(&from))?;
                }
            } else {
                st.set_parts(&from, None)?; // (a big file whose first upload was broken off: it begins anew)
            }
            renames.done(step);
        }
        let waits = {
            let unsure = self.st().unsure()?;
            let waits = !unsure.is_empty();
            self.block.set_unsure(unsure);
            waits
        };
        if waits {
            self.check_soon.store(true, Ordering::Relaxed);
        }
        if row.is_none() && moved == Moved::NotThere {
            self.bring_back(&from)?;
        }
        self.feed.gone(&from);
        if moved == Moved::Done {
            if self.blocks().is_listed(&to, false) && !self.blocks().is_listed(&from, false) {
                locked(&self.helpers).insert(id.to_string());
            } else {
                locked(&self.helpers).remove(id);
            }
            self.feed.did(Did::Renamed, &to);
        }
        let now = locked(&self.renames).now_of(target, Some(id), step);
        self.enqueue(Work::Sync(now));
        Ok(true)
    }

    /// The new name of an item is one that is not synced: on the block list, or one that the server does not take.
    fn gets_unsynced(&self, target: &Path, to: &str, row: Option<&crate::store::Item>) -> bool {
        let is_dir = row.map_or_else(|| target.is_dir(), |r| r.e.is_dir);
        self.blocks().is_listed(to, is_dir)
    }

    /// An item of the server got a name here that is not synced. Nothing is sent: on the server it keeps its old name, and with
    /// that it stays on every other device and comes back here. What has the new name is an ordinary item of this PC from now
    /// on, with all of its content: that is downloaded first. When that can't be done, it gets its old name back.
    ///
    /// Before, the server got the new name. The other apps with the same list took the item away from their devices then, and
    /// what was saved here from then on was on this PC only.
    fn stays_here(&self, step: u64, source: &Path, target: &Path, from: &str, to: &str, id: &str) -> anyhow::Result<bool> {
        let (expected, local_id, (inner, later)) = {
            let r = locked(&self.renames);
            (r.now_of(target, Some(id), step), r.all.get(&step).and_then(|s| s.local_id), r.after(step))
        };
        if later {
            // It has yet another name by now: that one counts, from the old one.
            locked(&self.renames).undone(step, source);
            self.rewritten.store(true, Ordering::Relaxed);
            return Ok(true);
        }
        let now = match self.whereabouts(id, local_id, &expected) {
            Now::At(p) => Some(p),
            // (No placeholder any more, or not yet: from an earlier try, or a file that was saved in the place of the server's.)
            _ => Some(expected).filter(|p| fs::symlink_metadata(p).is_ok() && !is_placeholder(p)),
        };
        // What was renamed in it or out of it since goes on from where the server has it.
        let moved: Vec<(u64, PathBuf, String)> = {
            let r = locked(&self.renames);
            inner.iter().filter_map(|n| r.all.get(n).map(|s| (*n, s.source.clone(), s.id.clone()))).collect()
        };
        let mut first = HashSet::new();
        let mut keep = HashSet::new();
        for (n, old, item) in moved {
            let Some(was) = put_in_place(&old, target, source) else { continue };
            let rel = self.rel_of(&was).unwrap_or_default();
            if !item.is_empty() && first.insert(item.clone()) && self.st().get(&rel)?.is_some_and(|r| r.e.id == item) {
                locked(&self.renames).change(n, |s| s.source = was);
                self.rewritten.store(true, Ordering::Relaxed);
                keep.insert(rel);
            }
        }
        if let Some(now) = &now {
            // (Of these their own renames see to it.)
            let apart: HashSet<String> = locked(&self.renames).all.iter().filter(|(n, _)| **n > step).map(|(_, s)| path_key(&s.target)).collect();
            let state = locked(&self.fetching).remove(&step);
            let tried = matches!(state, Some(Fetching::Ended(Ok(()))));
            match state {
                Some(Fetching::Runs) => {
                    locked(&self.fetching).insert(step, Fetching::Runs);
                    return Ok(false);
                }
                Some(Fetching::Ended(Err(e))) if is_server_down(&e) || is_paused(&e) || self.dav.is_stopped() => return Err(e),
                Some(Fetching::Ended(Err(e))) => {
                    logf!("{to}: not all of it could be downloaded: {e:#}");
                    return self.undo_rename(step, source, target, id, &Refused::NotHere);
                }
                Some(Fetching::Ended(Ok(()))) | None => {}
            }
            if !self.not_here_yet(now, &apart)?.is_empty() {
                if tried {
                    return self.undo_rename(step, source, target, id, &Refused::NotHere);
                }
                self.fetch_beside(step, now.clone(), from.to_string(), apart);
                return Ok(false);
            }
            moment("stays here", to);
            // The rows first: were it the other way round, a start in between would find the item missing.
            self.now_only_here(from, &self.rel_of(now).map_err(|e| anyhow::anyhow!("{e:?}"))?, &keep)?;
            self.make_ordinary(now, &apart);
            // (The later ones in it keep the names that they have here.)
            locked(&self.renames).take(step);
        } else {
            logf!("{from}: it got a name that is not synced ({to}), and is not here any more; it comes back from the server");
            self.comes_back(from, &keep)?;
            locked(&self.renames).undone(step, source);
        }
        self.rewritten.store(true, Ordering::Relaxed);
        Ok(true)
    }

    /// The server's item `from` is no more what is at `to` here: that one is only on this PC, and the server's comes back.
    fn now_only_here(&self, from: &str, to: &str, keep: &HashSet<String>) -> anyhow::Result<()> {
        logf!("{from}: it is {to} on this PC now, a name that is not synced; the server keeps {from}, and it comes back here");
        self.comes_back(from, keep)?;
        let mut only = locked(&self.only_here);
        only.insert(to.to_string());
        self.feed.names(feed::ONLY_HERE, &only);
        Ok(())
    }

    /// `keep`: items in it that have a rename of their own.
    fn comes_back(&self, from: &str, keep: &HashSet<String>) -> rusqlite::Result<()> {
        let st = self.st();
        st.delete_tree_but(from, &keep.iter().map(String::as_str).collect())?;
        st.relist(parent_of(from))?;
        drop(st);
        self.check_soon.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// What of the item at `top` is not on this disk: files, and folders that were never opened. `apart`: not these.
    fn not_here_yet(&self, top: &Path, apart: &HashSet<String>) -> anyhow::Result<Vec<PathBuf>> {
        if !fs::symlink_metadata(top)?.is_dir() {
            return Ok(if guard::is_whole(top)? == Some(false) { vec![top.to_owned()] } else { vec![] });
        }
        if folder_state(top) == FolderState::Partial {
            return Ok(vec![top.to_owned()]);
        }
        let (mut out, mut todo) = (vec![], vec![top.to_owned()]);
        while let Some(dir) = todo.pop() {
            ensure!(!self.dav.is_stopped(), "Cloud Sync is stopping");
            for f in crate::listing::read(&dir)? {
                let path = dir.join(&f.name);
                if f.is_link || apart.contains(&path_key(&path)) {
                    continue;
                }
                if f.placeholder.is_some_and(|p| p.partial) {
                    out.push(path);
                } else if f.is_filled_dir() {
                    todo.push(path);
                }
            }
        }
        Ok(out)
    }

    /// Downloads what is missing of the item at `top` (`from` on the server), on a thread of its own: other changes go on.
    fn fetch_beside(&self, step: u64, top: PathBuf, from: String, apart: HashSet<String>) {
        let Some(core) = self.me.upgrade() else { return };
        locked(&self.fetching).insert(step, Fetching::Runs);
        let alive = Alive::new(&core);
        let run = move || {
            let core = &alive.0;
            let _busy = Counter::new(&core.status.working);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| core.fetch_all(&top, &from, &apart)));
            let r = r.unwrap_or_else(|_| Err(anyhow::anyhow!("internal error (see the log)")));
            locked(&core.fetching).insert(step, Fetching::Ended(r));
        };
        if let Err(e) = thread::Builder::new().name("fetch".into()).spawn(run) {
            logf!("nothing can be downloaded now: {e}");
            locked(&self.fetching).remove(&step);
        }
    }

    fn fetch_all(&self, top: &Path, from: &str, apart: &HashSet<String>) -> anyhow::Result<()> {
        self.dav.stat("")?; // (so that "no connection" is known as such: Windows does not say why a download fails)
        loop {
            let missing = self.not_here_yet(top, apart)?;
            if missing.is_empty() {
                return Ok(());
            }
            for path in missing {
                self.go_on()?;
                let mut ph = open_placeholder(&path)?;
                if !fs::symlink_metadata(&path)?.is_dir() {
                    if let Err(e) = ph.hydrate(..) {
                        self.go_on()?;
                        self.dav.stat("")?;
                        return Err(e).with_context(|| format!("download {}", path.display()));
                    }
                    ensure!(guard::is_whole(&path)? != Some(false), "{}: not all of it was downloaded", path.display());
                    continue;
                }
                // Never opened: what the server has in it. (By its id: the store has it where the server has it.)
                let id = ph.info()?.map(|i| String::from_utf8_lossy(i.blob()).into_owned()).unwrap_or_default();
                let rows = self.st().all_by_id(&id)?;
                let rel = match rows.as_slice() {
                    [one] => one.e.path.clone(),
                    _ if path == top => from.to_string(),
                    _ => self.source_rel(&path).map_err(|e| anyhow::anyhow!("{e:?}"))?,
                };
                let dav::Listing { entries, unclear } = self.dav.list(&rel, 1)?;
                ensure!(unclear.is_empty(), "{rel}: the server gives no details of an item in it");
                for (k, name) in &self.visible(&rel, &entries)? {
                    if fs::symlink_metadata(path.join(name)).is_err() {
                        create_info(k, name).create(&path)?;
                        self.st().upsert(k, Some(false))?;
                    }
                }
                ph.update(UpdateOptions::default().has_no_children(), None)?;
                ensure!(folder_state(&path) != FolderState::Partial, "{rel}: it can't be filled here");
            }
        }
    }

    /// What is at `top`, all of it on this disk, is no item of the server any more.
    fn make_ordinary(&self, top: &Path, apart: &HashSet<String>) {
        use windows::Win32::Storage::CloudFilters::{CfRevertPlaceholder, CF_REVERT_FLAG_NONE};
        let mut todo = vec![top.to_owned()];
        while let Some(path) = todo.pop() {
            if apart.contains(&path_key(&path)) || fs::symlink_metadata(&path).map_or(true, |m| m.file_type().is_symlink()) {
                continue;
            }
            if path.is_dir() {
                todo.extend(fs::read_dir(&path).into_iter().flatten().flatten().map(|e| e.path()));
            }
            if !is_placeholder(&path) {
                continue;
            }
            let revert = || -> anyhow::Result<()> {
                let mut options = fs::OpenOptions::new();
                options.access_mode(WRITE_DAC.0 | FILE_READ_ATTRIBUTES.0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0);
                let file = options.open(&path)?;
                unsafe { CfRevertPlaceholder(HANDLE(file.as_raw_handle()), CF_REVERT_FLAG_NONE, None) }?;
                Ok(())
            };
            // (It is on the block list and all of it is here: it opens in any case.)
            if let Err(e) = revert() {
                logf!("{}: it can't be made an ordinary item: {e:#}", path.display());
            }
        }
    }

    /// The folders above `target` that were made here become placeholders.
    fn know_folders(&self, target: &Path, step: u64) -> anyhow::Result<Folders> {
        let mut above: Vec<&Path> = target.ancestors().skip(1).take_while(|d| *d != self.root && d.starts_with(&self.root)).collect();
        above.reverse();
        for dir in above {
            let now = locked(&self.renames).place_now(dir, step);
            let Ok(md) = fs::symlink_metadata(&now) else {
                // (Deleted, or renamed through a rename that is known: the server is told as it was done.)
                let silent = self.rel_of(dir).ok().and_then(|r| self.st().get(&r).ok().flatten()).is_none();
                let own = locked(&self.renames).all.get(&step).cloned();
                let item = own.as_ref().map(|s| self.whereabouts(&s.id, s.local_id, &now));
                let soon = own.is_some_and(|s| s.since.elapsed() < Duration::from_secs(60));
                let later = locked(&self.renames).after(step).1;
                return Ok(match item {
                    Some(_) if silent && later => Folders::Gone,
                    Some(Now::At(_)) if silent && soon => Folders::Renamed,
                    Some(Now::Gone) if silent => Folders::Gone,
                    _ => Folders::Known,
                });
            };
            if !md.is_dir() || md.file_type().is_symlink() || is_placeholder(&now) {
                continue;
            }
            let rel = self.rel_of(dir).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            if self.blocks().is_blocked(&rel, true) {
                continue;
            }
            let _one = locked(&self.converting);
            if is_placeholder(&now) {
                continue; // (it became one while this waited, maybe under another name)
            }
            // (Open before the server makes it: when it gets another name meanwhile, it is found under that one. Before, it was
            // opened after that, and was not there any more: the server kept an empty folder with the old name.)
            let Ok(mut ph) = open_placeholder(&now) else { return Ok(Folders::Renamed) };
            self.ensure_remote_dir(&rel)?;
            let row = self.st().get(&rel)?.with_context(|| format!("{rel} is not in the store"))?;
            if ph.info()?.is_some() {
                continue;
            }
            moment("before the placeholder", &rel);
            ph.convert_to_placeholder(ConvertOptions::default().blob(row.e.id.as_bytes().to_vec()), None).inspect_err(|_| self.left_while_made(&now, &rel))?;
            let local_id = ph.info()?.map(|i| i.file_id());
            drop(ph);
            self.is_another_folder(&rel, &row, local_id)?;
            // It got another name in the moment before.
            if fs::symlink_metadata(&now).is_err() {
                if let Some(Now::At(new)) = local_id.map(|l| self.whereabouts(&row.e.id, Some(l), &now)) {
                    logf!("{rel}: it got another name while it was made on the server: {}", new.display());
                    self.enqueue_found(&now, &new, &row.e.id, local_id);
                }
            } else {
                self.enqueue(Work::Sync(now));
            }
        }
        Ok(Folders::Known)
    }

    /// The rename of a file was a part of saving it, as Word, Excel and everything that uses ReplaceFile do it: the old
    /// version gets a helper name, the new one its name, and the helper is deleted. So a new file has the old name, and the
    /// old version is gone, or has a name of the block list. For the server that is a new version of the file, not another
    /// file.
    ///
    /// Before, the server's file got the name of the helper, and kept it: a helper file was left there by each save. The
    /// document was a new file, without its shares and its earlier versions.
    ///
    /// Before, too: the rename could be sent before the program had written the new version, or before it had deleted the helper.
    /// The server's file then kept the helper's name for good (nothing with a name of the block list is deleted there). So a
    /// file that gets such a name waits for `SAVE_WAIT` first.
    fn was_a_save(&self, step: u64, source: &Path, target: &Path, from: &str, to: &str, id: &str) -> anyhow::Result<Save> {
        let (place, expected, own, later) = {
            let r = locked(&self.renames);
            (r.place_now(source, step), r.now_of(target, Some(id), step), r.all.get(&step).cloned(), r.after(step).1)
        };
        let Some(own) = own else { return Ok(Save::No) };
        let helper = self.blocks().is_listed(to, false) && !self.blocks().is_listed(from, false);
        let wait = helper && own.since.elapsed() < SAVE_WAIT;
        if later || self.st().get(to)?.is_some() {
            return Ok(Save::No);
        }
        let now = self.whereabouts(id, own.local_id, &expected);
        if !is_new_file(&place) {
            return Ok(match now {
                _ if wait => Save::Wait,
                Now::Gone if helper => Save::Deleted,
                _ => Save::No,
            });
        }
        let at = match now {
            Now::Gone => return Ok(Save::Yes(place)),
            Now::At(at) if helper => at,
            _ => return Ok(Save::No),
        };
        // (All of the old version has to be here: with no row it can't be downloaded any more.)
        let whole = || -> anyhow::Result<bool> {
            let len = fs::metadata(&at)?.len() as i64;
            Ok(open_placeholder(&at)?.info()?.is_some_and(|i| i.on_disk_data_size() >= len))
        };
        if whole()? {
            return Ok(Save::Yes(place));
        }
        if wait {
            return Ok(Save::Wait);
        }
        open_placeholder(&at)?.hydrate(..).with_context(|| format!("download the old version of {from}"))?;
        Ok(if whole()? { Save::Yes(place) } else { Save::Wait })
    }

    /// What the journal says of a delete or rename. None: the item was never on the server, so there is nothing to tell it
    /// after a restart.
    fn noted(&self, w: &Work) -> Option<Noted> {
        let rel = |p: &Path| self.rel_of(p).ok();
        Some(match w {
            Work::Rename { id, .. } | Work::DeleteFile { id, .. } | Work::DeleteDirectory { id, .. } | Work::MovedOut { id, .. } if id.is_empty() => return None,
            Work::Rename { step, source, target, id, replaced } => {
                let (source, target) = locked(&self.renames).get(*step).unwrap_or((source.clone(), target.clone()));
                let local_id = locked(&self.renames).all.get(step).and_then(|s| s.local_id);
                Noted::Rename { from: rel(&source)?, to: rel(&target)?, id: id.clone(), local_id, replaced: replaced.as_ref().map(|r| (r.server_id.clone(), r.local_id)) }
            }
            Work::DeleteFile { path, id, local_id, guess, .. } => Noted::DeleteFile { path: rel(path)?, id: id.clone(), local_id: *local_id, guess: *guess },
            Work::DeleteDirectory { path, id, local_id } => Noted::DeleteDirectory { path: rel(path)?, id: id.clone(), local_id: *local_id },
            Work::MovedOut { path, id, local_id, .. } => Noted::MovedOut { path: rel(path)?, id: id.clone(), local_id: *local_id },
            _ => return None,
        })
    }

    /// Windows is about to rename an item (NTFS id `moving`) to `target`. When a file of the server is at that
    /// place, the rename puts the item in its place ("Replace"): Some(that file), for `delete_replaced`. Windows
    /// tells nothing more about it. A blocked file is none: the server keeps it.
    fn replaced_by(&self, target: &Path, moving: i64) -> Option<Replaced> {
        if !fs::symlink_metadata(target).is_ok_and(|m| m.is_file()) {
            return None; // nothing there (an ordinary rename), or a folder
        }
        let info = open_placeholder(target).ok()?.info().ok()??;
        if info.file_id() == moving || self.is_blocked_here(target, false) {
            return None; // (the first: a rename in letter case only, the item at the new name is the item itself)
        }
        Some(Replaced { server_id: String::from_utf8_lossy(info.blob()).into_owned(), local_id: info.file_id() })
    }

    /// The item is on the block list, by its name here or by the one the server has. Asked when something is done to it:
    /// what that means for the server is decided then, and not when the change is sent.
    fn is_blocked_here(&self, path: &Path, is_dir: bool) -> bool {
        let bl = self.blocks();
        let blocked = |rel: CResult<String>| rel.is_ok_and(|r| bl.is_blocked(&r, is_dir));
        blocked(self.rel_of(path)) || blocked(self.source_rel(path))
    }

    /// Tells the server about a rename or move made on this PC. `Moved::Refused`: the server refuses it and will
    /// each time (`undo_rename`). Err: to be tried again.
    fn move_remote(&self, from: &str, known_to: &str, id: &str, replaced: Option<&Replaced>) -> anyhow::Result<Moved> {
        let to = known_to;
        let fail = |e: DavError| -> anyhow::Result<Moved> {
            self.net_error(&e);
            Err(e.into())
        };
        // Is it this item that the server has there? Before, nobody asked: another device's item that had got the name
        // meanwhile was moved instead.
        if id.is_empty() {
            return Ok(Moved::NotThere); // never on the server: it goes up under its new name
        }
        // The folder it is in, or the one it goes to, can have another name on the server by now (another device renamed it). The
        // server's paths are used here, and the rows keep the names that this PC knows: the next check gives the folder its new
        // name, with everything in it.
        //
        // Before, the server answered 409 each time, and this change held back what had to do with the folder, for ever: also
        // the check that would have found out the new name. Or, when the old name had a new folder by then, it got the item.
        let (mut from, mut to) = (from.to_string(), to.to_string());
        let (old_folder, new_folder) = (parent_of(&from).to_string(), parent_of(&to).to_string());
        let mut there = self.dav.stat(&from);
        if !matches!(&there, Ok(e) if e.id == id) && !matches!(&there, Err(e) if !matches!(e, DavError::NotFound)) {
            if let Some(dir) = self.folder_there(&old_folder)?.filter(|d| *d != old_folder) {
                from = join(&dir, from.rsplit('/').next().unwrap_or(&from));
                there = self.dav.stat(&from);
            }
        }
        // The version that is moved. (A folder has none that the server would compare.)
        let version = match there {
            Ok(e) if e.id == id => (!e.is_dir).then_some(e.etag),
            Ok(_) => {
                logf!("{from}: the server has another item there by now; it is not moved to {to}");
                return Ok(Moved::NotThere);
            }
            // Gone on the server (deleted by another device): nothing to move.
            Err(DavError::NotFound) => return Ok(Moved::NotThere),
            Err(e) => return fail(e),
        };
        let version = version.as_deref();
        let made = |r: anyhow::Result<()>| match r {
            Err(e) if matches!(e.downcast_ref::<DavError>(), Some(DavError::Forbidden)) => Ok(false),
            r => r.map(|()| true),
        };
        if !made(self.ensure_remote_dir(&new_folder))? {
            return Ok(Moved::Refused(Refused::RenameNotAllowed));
        }
        if new_folder != old_folder || parent_of(&from) != old_folder {
            match self.folder_there(&new_folder)? {
                Some(dir) => to = join(&dir, to.rsplit('/').next().unwrap_or(&to)),
                // Another device has deleted it: it is made again, for this item.
                None => {
                    let _one = locked(&self.making_folders);
                    if !made(self.remake_remote_dir(&new_folder))? {
                        return Ok(Moved::Refused(Refused::RenameNotAllowed));
                    }
                }
            }
        }
        if to.starts_with(&format!("{from}/")) {
            return Ok(Moved::Refused(Refused::RenameNotAllowed)); // another device has moved that folder into this very item
        }
        if parent_of(&from) != old_folder || parent_of(&to) != new_folder {
            self.check_soon.store(true, Ordering::Relaxed);
        }
        if from == to {
            return Ok(Moved::Done);
        }
        let (from, to) = (from.as_str(), to.as_str());
        moment("move", from);
        // (With the version: before, a file that got this name between the question and the move was moved in its place.)
        match self.dav.mv(from, to, version) {
            Ok(()) => logf!("moved on server: {from} -> {to}"),
            Err(DavError::NotFound) => return Ok(Moved::NotThere),
            Err(DavError::Forbidden) => return Ok(Moved::Refused(Refused::RenameNotAllowed)),
            Err(DavError::Precondition) => {
                match self.dav.stat(from) {
                    Ok(e) if e.id != id || version.is_some_and(|v| v != e.etag) => {
                        anyhow::bail!("{from} was changed or replaced on the server in this moment; asked again") // (from the beginning)
                    }
                    Ok(_) => {}
                    Err(DavError::NotFound) => return Ok(Moved::NotThere),
                    Err(e) => return fail(e),
                }
                // The server has an item under the new name.
                if !self.delete_replaced(known_to, to, replaced)? {
                    return Ok(Moved::Refused(Refused::NameTaken));
                }
                match self.dav.mv(from, to, version) {
                    Ok(()) => logf!("moved on server: {from} -> {to}"),
                    Err(DavError::NotFound) => return Ok(Moved::NotThere),
                    Err(DavError::Forbidden) => return Ok(Moved::Refused(Refused::RenameNotAllowed)),
                    Err(DavError::Precondition) => return Ok(Moved::Refused(Refused::NameTaken)),
                    Err(e) => return fail(e),
                }
            }
            Err(e) => return fail(e),
        }
        Ok(Moved::Done)
    }

    /// The server has an item under the name `to`, the new name of an item that was renamed or moved on this PC.
    /// When the rename took the place of a file that was here (a file moved over a file: "Replace"), the server
    /// still has that file under the name. It is deleted there, if all of this holds: Windows said before this very
    /// rename that the file was at the place (`replaced_by`), the store has it there, that local file is no
    /// more (not renamed away, not in the Recycle Bin), and the server has the version this PC knew (If-Match).
    /// Ok(true): deleted, the move can be asked for again. Ok(false): the rename is refused.
    ///
    /// Before, a file moved over another file was never moved on the server: the request was refused each time
    /// ("the name is taken") and tried again without end.
    /// `there`: the path that the server has for `to` (see `move_remote`).
    fn delete_replaced(&self, to: &str, there: &str, replaced: Option<&Replaced>) -> anyhow::Result<bool> {
        let Some(old) = replaced else { return Ok(false) };
        let Some(row) = self.st().get(to)? else { return Ok(false) };
        if row.e.is_dir || row.e.id != old.server_id || row.e.etag.is_empty() {
            return Ok(false);
        }
        if path_of_id(&self.root, old.local_id)?.is_some() {
            return Ok(false); // that file still is somewhere: nothing took its place
        }
        let guard::Verdict::May(permit) = self.may_delete(&row, Some(old.local_id), &[])? else { return Ok(false) };
        match self.dav.delete_allowed(there, &permit) {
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
    /// When the item has yet another name by now, only that later rename counts: it goes on from the old name, which is
    /// the one the server has.
    ///
    /// Before, the rename was asked for again without end. While it waited the item could not be renamed or
    /// deleted here ("in use"), its edits were not uploaded, and no later delete or rename made on this PC
    /// reached the server.
    fn undo_rename(&self, step: u64, source: &Path, target: &Path, id: &str, why: &Refused) -> anyhow::Result<bool> {
        let rel_of = |path: &Path| self.rel_of(path).map_err(|e| anyhow::anyhow!("{e:?}"));
        let (from, to) = (rel_of(source)?, rel_of(target)?);
        let goes_on = locked(&self.renames).after(step).1;
        // Where the item is now, and its old place. (A folder above them can have another name since. Before, the item was looked
        // for under the old one: it counted as gone, its row went, and it could not be opened any more.)
        let (expected, old_place, local_id) = {
            let r = locked(&self.renames);
            (r.now_of(target, Some(id), step), r.place_now(source, step), r.all.get(&step).and_then(|s| s.local_id))
        };
        let now = match self.whereabouts(id, local_id, &expected) {
            Now::At(p) => Some(p),
            // (After a pause another item can have the new name by now.)
            _ => None,
        };
        let here = !goes_on && now.is_some();
        let now = now.unwrap_or(expected);
        let mut at = source.to_owned(); // where the item is on the server, by the names of before the later renames
        if goes_on {
            logf!("rename refused ({why}): {from} -> {to}; it has another name by now, and gets that one");
        } else if here && crate::names::is_in_between(&from) {
            // Two items changed names, and the server does not give this one its new name. Its old one is that of the other item
            // by now. Before, it got the name in between on both sides, and kept it.
            at = self.free_name(&from, &to, id, Some(&now), step).with_context(|| format!("rename refused ({why}): {from}"))?;
        } else if here {
            // Never over an item that has the old name by now.
            match move_no_replace(&now, &old_place) {
                Ok(()) => logf!("rename refused ({why}): {to} is {from} again"),
                // A new item has the old name: both sides give this one a name that is free. Before, it waited for the
                // old name to become free, for ever.
                // The same when the folder it came from is gone. Before, that was tried again for ever.
                Err(_) if fs::symlink_metadata(&old_place).is_ok() || !old_place.parent().is_some_and(Path::is_dir) => at = self.free_name(&from, &to, id, Some(&now), step).with_context(|| format!("rename refused ({why}), and another item has the old name {from}"))?,
                Err(e) => return Err(e).with_context(|| format!("rename refused ({why}); putting {to} back as {from}")),
            }
        } else {
            // Not at the new place any more. The server has the item where it was: it comes back from there.
            logf!("rename refused ({why}): {to} is not here any more; {from} comes back from the server");
            if crate::names::is_in_between(&from) {
                self.free_name(&from, &to, id, None, step)?; // (not under the name in between)
            }
            if self.st().get(&from)?.is_some_and(|r| r.e.id == id) {
                self.st().delete_tree(&from)?;
            }
        }
        {
            let mut renames = locked(&self.renames);
            // Nothing of the server is at the new name on this PC now: no row says so, and the folders are
            // listed again at the next check.
            let st = self.st();
            if at != source {
                st.rename_tree(&from, &rel_of(&at)?, &[])?;
            }
            st.delete_tree(&to)?;
            st.relist(parent_of(&to))?;
            st.relist(parent_of(&from))?;
            renames.undone(step, &at);
        }
        self.rewritten.store(true, Ordering::Relaxed);
        if here {
            // (When it is not here any more, what was done to it later counts.)
            let at = locked(&self.renames).place_now(&at, step);
            self.feed.not_renamed(&rel_of(&at)?, parent_of(&from) != parent_of(&to), &why.plain());
            self.enqueue(Work::Sync(at));
        }
        Ok(true)
    }

    /// The item `from` of the server, which is at `target` here (server path `to`), gets a name on both sides that nobody
    /// has: that of a conflict copy. Returns its new place here. No `target`: it is not here, and only the server names it.
    ///
    /// Where the server lets nothing into the folder of `to`, it stays in the folder where the server has it.
    ///
    /// `step`: the rename. The place that is returned is one of the names of that moment.
    fn free_name(&self, from: &str, to: &str, id: &str, target: Option<&Path>, step: u64) -> anyhow::Result<PathBuf> {
        // (The folders as the server has them now: see `move_remote`.)
        let on_server = |rel: &str| -> anyhow::Result<String> {
            let dir = self.folder_there(parent_of(rel))?.unwrap_or_else(|| parent_of(rel).to_string());
            Ok(join(&dir, rel.rsplit('/').next().unwrap_or(rel)))
        };
        let there = on_server(from)?;
        // Is it this item, and which version of it? (For the second time: `move_remote` has asked, and was refused.) Another answer: the
        // rename is looked at again from the beginning. Before, another item that had got the name meanwhile was renamed.
        let version = |at: &str| -> anyhow::Result<Option<String>> {
            let e = self.dav.stat(at)?;
            ensure!(e.id == id, "{at}: the server has another item there by now");
            Ok((!e.is_dir).then_some(e.etag))
        };
        let asked = version(&there)?;
        moment("free name", from);
        for like in [to.to_string(), join(parent_of(from), to.rsplit('/').next().unwrap_or(to))] {
            for n in 1..=20 {
                let name = conflict_name(&like, n);
                let named = self.local_of(&name);
                let place = locked(&self.renames).place_now(&named, step);
                if fs::symlink_metadata(&place).is_ok() {
                    continue;
                }
                let new = on_server(&name)?;
                match self.dav.mv(&there, &new, asked.as_deref()) {
                    Ok(()) => {}
                    // The name is taken, or the item is another one or another version by now.
                    Err(DavError::Precondition) => {
                        ensure!(version(&there)? == asked, "{there}: changed on the server a moment ago");
                        continue;
                    }
                    Err(DavError::Forbidden) => break,
                    Err(e) => return Err(e.into()),
                }
                if let Some(Err(e)) = target.map(|t| move_no_replace(t, &place)) {
                    // (The server back as it was; this is tried again.)
                    self.dav.mv(&new, &there, version(&new)?.as_deref())?;
                    return Err(e.into());
                }
                logf!("{from} and {to} are both taken: the item is {name} now");
                return Ok(named);
            }
        }
        anyhow::bail!("no free name for {to}")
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
    ///
    /// `rel`: where it was. It is the item `id` that is deleted, also when the server has it at another place by now (the
    /// new name of its folder was refused), and never another one that has its name.
    ///
    /// `told`: the NTFS id that Windows named with it. Whether it may go is for the guard to say (engine_guard.rs).
    ///
    /// `guess`: no program was seen to delete it (see `Work::DeleteFile`). Then it goes only from the place where this PC had it: when
    /// the server has it at another one by now, another device has moved it, and that is why it is not here.
    fn delete_remote(&self, rel: &str, id: &str, told: Option<i64>, guess: bool) -> anyhow::Result<()> {
        ensure!(!rel.is_empty(), "never delete the account root");
        let known = {
            let st = self.st();
            match st.get(rel)? {
                Some(row) if row.e.id == id => Some(row),
                _ if id.is_empty() => None,
                _ => {
                    let mut rows = st.all_by_id(id)?;
                    if rows.len() == 1 { rows.pop() } else { None }
                }
            }
        };
        let Some(known) = known else {
            logf!("{rel}: deleted here; the server does not have it, as far as this PC knows");
            return Ok(self.bring_back(rel)?);
        };
        let rel = known.e.path.as_str();
        ensure!(!rel.is_empty(), "never delete the account root");
        if self.refused_before(&known, told)? {
            logf!("{rel}: this delete was refused already; not deleted on the server");
            return Ok(self.bring_back(rel)?);
        }
        // (Now, and not later: a check of the server can give the folder its new name here at any moment.)
        let (dir, name) = (parent_of(rel), rel.rsplit('/').next().unwrap_or(rel));
        let dir_id = self.st().get(dir)?.map(|r| r.e.id).unwrap_or_default();
        let place = locked(&self.renames).place_now(&self.local_of(rel), 0);
        let blocked = self.blocks().is_blocked(rel, known.e.is_dir) && !locked(&self.helpers).contains(&known.e.id);
        if !blocked && !known.e.is_dir && is_new_file(&place) {
            logf!("{rel}: a new version of it is here; not deleted on the server");
            // (When that one is deleted before it is sent, the server's goes. Before, nobody knew of it then: the server kept the
            // old version, and this PC did not show it.)
            self.stands_in(&place, &known.e.id);
            ensure!(is_new_file(&place), "{rel}: the new version is gone again");
            return Ok(());
        }
        if blocked {
            logf!("{rel}: blocked; not deleted on the server");
            return Ok(());
        }
        if guess && !known.e.is_dir {
            let there = match self.dav.stat(rel) {
                Ok(e) => e.id == known.e.id,
                Err(DavError::NotFound) => false,
                Err(e) => {
                    self.net_error(&e);
                    return Err(e.into());
                }
            };
            if !there {
                logf!("{rel}: it is not here, and the server does not have it there any more; nothing is deleted on the server");
                self.st().relist(dir)?;
                self.check_soon.store(true, Ordering::Relaxed);
                return Ok(());
            }
        }
        let tree = if known.e.is_dir {
            // (Not looked through when it is here: that can take minutes.)
            match self.whereabouts(&known.e.id, known.local_id.or(told), &self.now_here(&known)) {
                Now::At(_) => Ok(vec![]),
                _ => self.folder_delete_refusal(rel, &known.e.id)?,
            }
        } else {
            Ok(vec![])
        };
        let verdict = match tree {
            Ok(tree) => self.may_delete(&known, told, &tree)?,
            Err(why) => guard::Verdict::Refused(why),
        };
        let refused = match verdict {
            guard::Verdict::Here(at) => {
                logf!("{rel}: it is here ({}); not deleted on the server", at.display());
                return Ok(());
            }
            guard::Verdict::Refused(why) => Some(why),
            guard::Verdict::May(permit) => {
                // Another device can have given its folder another name, which this PC does not know yet: the file is deleted
                // there. Before, the server had nothing under the old name, and that counted as deleted: it kept the file, and
                // this PC did not show it.
                //
                // Not so when the folder itself was deleted here, and this file with it: a folder that got another name or
                // place there is in use. It comes back here, with everything in it.
                let with_folder = !dir.is_empty() && !locked(&self.renames).place_now(&self.local_of(dir), 0).is_dir();
                let elsewhere = || -> anyhow::Result<Option<String>> {
                    let look = !guess && !known.e.is_dir && !with_folder && !dir_id.is_empty();
                    Ok(if look { self.find_folder(dir, &dir_id)?.filter(|d| d != dir).map(|d| join(&d, name)) } else { None })
                };
                let first = if !known.e.is_dir && self.folder_moved_there(dir)? { elsewhere()? } else { None };
                moment("delete", rel);
                let mut r = self.dav.delete_allowed(first.as_deref().unwrap_or(rel), &permit);
                if let (Err(DavError::NotFound), None) = (&r, &first) {
                    if let Some(there) = elsewhere()? {
                        self.check_soon.store(true, Ordering::Relaxed);
                        r = self.dav.delete_allowed(&there, &permit);
                    }
                }
                if matches!(r, Err(DavError::NotFound)) {
                    // (Deleted by another device, or moved: the folder is listed again, and shows it.)
                    self.st().relist(dir)?;
                }
                match r {
                    Ok(()) | Err(DavError::NotFound) => None,
                    Err(DavError::Precondition) => Some(Refused::Changed),
                    // No right to delete it (an item shared without that right). Before, the delete was asked for
                    // again without end, and the item stayed away from this PC though the server kept it.
                    Err(DavError::Forbidden) => Some(Refused::NotAllowed),
                    Err(e) => {
                        self.net_error(&e);
                        return Err(e.into());
                    }
                }
            }
        };
        if known.e.is_dir {
            self.st().drop_meta(&format!("{DELETING}{id}"))?;
        }
        // The check of the server gave its folder another name meanwhile: the answer was about the old path. Asked again with the
        // new one. (Before, the server's file stayed, and this PC did not show it.)
        let now = self.st().all_by_id(&known.e.id)?;
        if !now.is_empty() && !now.iter().any(|r| r.e.path == rel) {
            anyhow::bail!("{rel} is {} by now", now[0].e.path);
        }
        if let Some(why) = refused {
            return self.restore_from_server(rel, &why, told.or(known.local_id));
        }
        logf!("deleted on server: {rel}");
        self.st().drop_meta(&format!("{REFUSED}{id}"))?;
        self.st().delete_tree(rel)?;
        self.feed.gone(rel);
        self.feed.did(Did::Deleted, rel);
        Ok(())
    }

    /// The delete of what was here as this item, the very same one (its NTFS id is `told`), was refused. Windows tells of one delete
    /// in several ways, and each comes here. The item that came back from the server has another NTFS id: that one can be deleted.
    ///
    /// Before, the second one met new rows, with nothing in them of why the first was refused, and the folder was deleted on the
    /// server with a file that was nowhere else.
    fn refused_before(&self, known: &crate::store::Item, told: Option<i64>) -> anyhow::Result<bool> {
        let Some(told) = told.filter(|t| known.local_id != Some(*t)) else { return Ok(false) };
        let noted = self.st().meta(&format!("{REFUSED}{}", known.e.id))?;
        Ok(noted.is_some_and(|n| n.split(' ').any(|n| n == told.to_string())))
    }

    /// Everything that the server has in the folder `rel` (file id `id`), when this PC knows all of it as it is; or why the folder
    /// must not be deleted on the server.
    ///
    /// Err(`StillLooking`): not known yet. A folder with thousands of folders in it takes minutes, and nothing in it may
    /// change on the server from the beginning to the end of that: its ETag is another one then.
    fn folder_delete_refusal(&self, rel: &str, id: &str) -> anyhow::Result<Result<Vec<Entry>, Refused>> {
        let failed = |e: DavError| {
            self.net_error(&e);
            anyhow::Error::from(e)
        };
        let deleting = format!("{DELETING}{id}");
        loop {
            let tree = match self.look_through(rel, id)? {
                Ok(Some(t)) => t,
                Ok(None) => return Ok(Err(Refused::Moving)),
                Err(DavError::NotFound) => return Ok(Ok(vec![])), // already gone: the DELETE answers 404
                // Something is in it of which nobody here knows anything.
                Err(DavError::Unclear(what)) => {
                    locked(&self.walks).remove(id);
                    return Ok(Err(Refused::Unclear(what)));
                }
                Err(e) => return Err(failed(e)),
            };
            // What was in it was written down for this delete (see below): it must still be the same.
            let written_down = self.st().meta(&deleting)?;
            if written_down.as_ref().is_some_and(|etag| *etag != tree[0].etag) {
                return Ok(Err(Refused::Moving));
            }
            // (What Windows and macOS put into folders by themselves goes with the folder, whether this PC knew of it or not.)
            let counted: Vec<Entry> = tree.iter().filter(|e| guard::counts(e)).cloned().collect();
            // (An error of the store is not "unknown": the delete is tried again then, not refused.)
            // An item of the block list goes its own way on this PC: that it is gone here with its folder does not say that the
            // server's is to go.
            {
                let there: HashSet<&str> = tree.iter().map(|e| e.path.as_str()).collect();
                let rows = self.st().tree(rel)?;
                let bl = self.blocks();
                if let Some(b) = rows.iter().find(|i| there.contains(i.e.path.as_str()) && guard::counts(&i.e) && bl.is_blocked(&i.e.path, i.e.is_dir)) {
                    return Ok(Err(Refused::Blocked(b.e.path.clone())));
                }
            }
            let failure = std::cell::RefCell::new(None);
            let row = |st: &Store, p: &str| st.get(p).unwrap_or_else(|e| failure.replace(Some(e)).and(None));
            let check = || failure.take().map_or(Ok(()), Err);
            let unknown = dav::unknown_below(&counted, rel, |p| row(&self.st(), p).map(|i| i.e));
            check()?;
            let Some(unknown) = unknown else {
                // The list of each folder is as old as the look itself by now. One question shows whether anything in the
                // folder, however deep, was changed since.
                //
                // Before, nobody asked: what another device saved in a folder that was listed already went with it.
                return match self.dav.stat(rel) {
                    Ok(now) if now.id == id && now.etag == tree[0].etag => Ok(Ok(tree)),
                    Ok(_) => Ok(Err(Refused::Moving)),
                    Err(DavError::NotFound) => Ok(Ok(vec![])),
                    Err(e) => Err(failed(e)),
                };
            };
            // A folder this PC never opened has no rows for what the server has in it. Record those items
            // (only in folders never opened here), then check once more against a fresh listing: anything
            // that is still unknown or changed since is another device's and refuses the deletion.
            let unseen = dav::unseen_below(&counted, rel, |p| row(&self.st(), p).map(|i| i.listed));
            check()?;
            if unseen.is_empty() || written_down.is_some() {
                logf!("{rel}: not safe to delete: {unknown}");
                // (Of the block list, and never on this PC: that is why.)
                let bl = self.blocks();
                let blocked = counted.iter().find(|e| bl.is_blocked(&e.path, e.is_dir)).map(|e| e.path.clone());
                return Ok(Err(blocked.map_or(Refused::NotKnown(unknown), Refused::Blocked)));
            }
            // Whoever deletes a folder that was never opened here means what was in it then. When it is another state than the
            // last one this PC heard of before the delete, something in it is another device's, and nobody here can know of it.
            //
            // Before, that went with the folder: only a change between the two looks was noticed.
            if row(&self.st(), rel).is_none_or(|i| i.e.etag != tree[0].etag) {
                check()?;
                logf!("{rel}: never opened on this PC, and changed on the server since it was last seen here; not safe to delete: {unknown}");
                return Ok(Err(Refused::NotKnown(unknown)));
            }
            logf!("{rel}: never opened on this PC; recording its {} server items before the deletion check", unseen.len());
            self.record_unseen(&unseen)?;
            self.st().set_meta(&deleting, &tree[0].etag)?;
        }
    }

    /// The items get rows, as what is in a folder that was never opened here. With their NTFS ids, when they had rows before: then
    /// the folder was open here once, and its delete was refused.
    fn record_unseen(&self, unseen: &[Entry]) -> anyhow::Result<()> {
        let ids: Vec<(String, i64)> = {
            let left = locked(&self.left_ids);
            unseen.iter().filter_map(|e| Some((e.path.clone(), *left.get(&e.id)?))).collect()
        };
        let st = self.st();
        st.upsert_all(unseen, Some(false))?;
        st.set_local_ids(&ids)?;
        Ok(())
    }

    /// The rows of the folder `rel` go, because its delete was refused.
    fn remember_ids(&self, rel: &str) -> rusqlite::Result<()> {
        let rows = self.st().tree(rel)?;
        let mut left = locked(&self.left_ids);
        if left.len() > 100_000 {
            left.clear();
        }
        left.extend(rows.into_iter().filter(|r| r.e.path != rel).filter_map(|r| Some((r.e.id, r.local_id?))));
        Ok(())
    }

    /// Everything that the server has in the folder `rel` (file id `id`), folder by folder; None: it is not to be trusted
    /// (see `dav::list_by_levels`). Err(`StillLooking`): the next round asks again.
    fn look_through(&self, rel: &str, id: &str) -> Result<dav::DResult<Option<Vec<Entry>>>, StillLooking> {
        let mut walk = {
            let mut walks = locked(&self.walks);
            match walks.remove(id) {
                Some(Looking::Runs) => {
                    walks.insert(id.into(), Looking::Runs);
                    return Err(StillLooking);
                }
                Some(Looking::Ended(w, r)) if w.top == rel => {
                    if r.is_err() {
                        walks.insert(id.into(), Looking::Waits(w)); // it goes on where it was
                    }
                    return Ok(r);
                }
                Some(Looking::Waits(w)) if w.top == rel => {
                    drop(walks);
                    self.look_beside(id, w);
                    return Err(StillLooking);
                }
                _ => Walk::new(rel, id, dav::MAX_DELETE_FOLDERS), // (or the folder has another name on the server by now)
            }
        };
        let began = Instant::now();
        match walk.go(&self.dav, || began.elapsed() >= WALK_HERE) {
            Ok(Some(tree)) => Ok(Ok(tree)),
            Ok(None) => {
                logf!("{rel}: there is much in it; it is looked through before it is deleted on the server");
                self.look_beside(id, walk);
                Err(StillLooking)
            }
            Err(e) => {
                locked(&self.walks).insert(id.into(), Looking::Waits(walk));
                Ok(Err(e))
            }
        }
    }

    /// Goes on with it on a thread of its own, when there is a free place.
    fn look_beside(&self, id: &str, mut walk: Walk) {
        let mut walks = locked(&self.walks);
        if walks.values().filter(|w| matches!(w, Looking::Runs)).count() >= WALKS_AT_ONCE {
            walks.insert(id.into(), Looking::Waits(walk));
            return;
        }
        walks.insert(id.into(), Looking::Runs);
        let (dav, all, id) = (self.dav.clone(), self.walks.clone(), id.to_string());
        let run = {
            let id = id.clone();
            move || {
                // (It only reads, and ends with the engine: a stopped client answers each question with an error.)
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| walk.go(&dav, || false)));
                let r = r.unwrap_or_else(|_| Ok(Some(None))).map(Option::flatten);
                locked(&all).insert(id, Looking::Ended(walk, r));
            }
        };
        if let Err(e) = thread::Builder::new().name("look through".into()).spawn(run) {
            logf!("a folder that is to be deleted can't be looked through now: {e}");
            walks.remove(&id);
        }
    }

    /// A refused deletion: the server's item comes back here as a placeholder (a folder unlisted, so its
    /// current contents are fetched when it is opened). `old`: the NTFS id of what was here.
    fn restore_from_server(&self, rel: &str, why: &Refused, old: Option<i64>) -> anyhow::Result<()> {
        logf!("deletion refused, kept on the server ({why}): {rel}");
        let e = match self.dav.stat(rel) {
            Ok(e) => e,
            Err(DavError::NotFound) => {
                // (It can be in a folder that has another name there: that one is listed again.)
                let st = self.st();
                if let (Some(row), Some(old)) = (st.get(rel)?, old) {
                    note_refused(&st, &row.e.id, old)?;
                }
                st.delete_tree(rel)?;
                st.relist(parent_of(rel))?;
                return Ok(());
            }
            Err(e) => {
                self.net_error(&e);
                return Err(e.into());
            }
        };
        self.feed.kept(rel, e.is_dir, &why.plain());
        {
            let rows = self.st().tree(rel)?;
            let mut unseen = locked(&self.unseen);
            unseen.retain(|id, _| !rows.iter().any(|r| r.e.id == *id)); // (from now on it is there to be seen)
        }
        let local = locked(&self.renames).place_now(&self.local_of(rel), 0);
        // Another file has its place on this PC by now (saved after the delete). The row must not say that this
        // PC has the server's version: the new file would then be uploaded over it. Without an ETag it goes up
        // only if the name is free, else beside the server's version as a conflict copy.
        //
        // Before, a program that saves by "delete, then write anew" overwrote the version another device had
        // saved meanwhile: the delete was refused (rightly), and the new file then replaced that version.
        let mut row = e.clone();
        // (One of the other kind: they can't both have the name.)
        if self.is_other_kind(&local, &e) {
            self.make_way(&local, rel)?;
        }
        if !e.is_dir && fs::symlink_metadata(&local).is_ok() {
            row.etag.clear();
        }
        if e.is_dir {
            self.remember_ids(rel)?;
        }
        if let Some(old) = old {
            // (Its folder can be deleted next: see `record_unseen`.)
            locked(&self.left_ids).insert(e.id.clone(), old);
        }
        {
            let st = self.st();
            // (Before its rows go: they were what the delete was refused for.)
            if let Some(old) = old {
                note_refused(&st, &e.id, old)?;
            }
            st.delete_tree(rel)?;
            st.upsert(&row, Some(false))?;
        }
        if fs::symlink_metadata(&local).is_ok() {
            return Ok(());
        }
        // Its folder can be gone, or have another name by now. Then no row stays, and the folder is listed again: the item
        // counts as one that this PC does not know.
        //
        // Before, the row said that this PC has the server's version. When the folder was deleted here too, its delete came
        // next: everything in it was "known", and the version of another device was deleted with it. In a folder that had
        // got another name, the file did not come back here.
        let name = rel.rsplit('/').next().unwrap_or(rel);
        if !e.is_dir {
            // (Before it is there: a program can delete it in the same moment, see `came_back_just_now`.)
            let mut restored = locked(&self.restored);
            restored.retain(|_, (t, _)| t.elapsed() < RESTORED_WAIT);
            restored.insert(path_key(&local), (Instant::now(), e.id.clone()));
        }
        let made = match local.parent().filter(|d| d.is_dir()) {
            Some(dir) => create_info(&e, name).create(dir).map(|_| logf!("restored from the server: {rel}")).map_err(|err| logf!("restore {rel}: {err}")).is_ok(),
            None => false,
        };
        if made {
            self.note_made_one(&local, rel);
        } else {
            let st = self.st();
            st.delete_tree(rel)?;
            st.relist(parent_of(rel))?;
        }
        Ok(())
    }
}

/// See `Core::refused_before`.
fn note_refused(st: &Store, id: &str, old: i64) -> rusqlite::Result<()> {
    let (key, old) = (format!("{REFUSED}{id}"), old.to_string());
    let noted = st.meta(&key)?.unwrap_or_default();
    let mut all: Vec<&str> = noted.split(' ').filter(|n| !n.is_empty() && *n != old).collect();
    all.push(&old);
    st.set_meta(&key, &all[all.len().saturating_sub(5)..].join(" "))
}

fn conflict_name(rel: &str, n: u32) -> String {
    let stamp = chrono::Local::now().format("%Y-%m-%d %H%M");
    let pc = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into());
    let tag = if n > 1 { format!("conflict {pc} {stamp} {n}") } else { format!("conflict {pc} {stamp}") };
    let (parent, name) = (parent_of(rel), rel.rsplit('/').next().unwrap_or(rel));
    join(parent, &crate::names::conflict_file_name(name, &tag))
}

/// What `Core::make_new_but` did.
#[derive(Default)]
struct Made {
    /// So many items were in sync, and are not any more.
    new: usize,
    /// Something could not be read or removed.
    failed: bool,
}

/// The files that this app removed on this PC itself. The watcher tells of them as of any other: this keeps a delete on the server
/// from ever coming of it. Written down before the file goes. An NTFS id is never given again to another file, so nothing has
/// to be taken out for a delete by the user to count: the file that comes back has another id. (After a restart the census
/// brings back what has a row and is in no Recycle Bin.)
#[derive(Default)]
struct RemovedHere {
    local_ids: HashSet<i64>,
    /// Their ids on the server, until the file is here again: the row can have the NTFS id of an earlier placeholder.
    server_ids: HashSet<String>,
}

impl RemovedHere {
    fn has(&self, server_id: &str, local_id: i64) -> bool {
        self.local_ids.contains(&local_id) || self.server_ids.contains(server_id)
    }

    /// The server's item is here, as the file `local_id`.
    fn back(&mut self, server_id: &str, local_id: i64) {
        if !self.server_ids.is_empty() && !self.local_ids.contains(&local_id) {
            self.server_ids.remove(server_id);
        }
    }
}

/// The folder on this disk, as `names::remove_gone` sees it.
struct Disk<'a> {
    /// Only a placeholder that holds no data on this disk counts as "the server's copy" (see `adopt_folder`).
    only_cloud: bool,
    notes: &'a Mutex<RemovedHere>,
}

impl crate::names::LocalTree for Disk<'_> {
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

    /// Only the server's copy, which `kind` found: looked at once more while no program can open the file, so that
    /// nothing goes that was saved a moment ago.
    fn remove_file(&mut self, path: &Path) -> std::io::Result<()> {
        moment("before the disk removal", &path.file_name().unwrap_or_default().to_string_lossy());
        let file = fs::OpenOptions::new()
            .access_mode(DELETE.0 | FILE_READ_ATTRIBUTES.0)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)?;
        if self.kind(path)? != Some(LocalKind::ServerCopy) {
            return Err(std::io::Error::other("changed a moment ago"));
        }
        let local_id = file_id(&file)?;
        let server_id = open_placeholder(path).ok().and_then(|p| p.info().ok().flatten()).map(|i| String::from_utf8_lossy(i.blob()).into_owned());
        {
            let mut notes = locked(self.notes);
            notes.local_ids.insert(local_id);
            notes.server_ids.extend(server_id.clone());
        }
        // Also a read-only one, as `fs::remove_file` does: the mark is for this PC's programs, and the server's
        // deletion was carried out for such a file at all times.
        let flags = [FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE];
        let gone = FILE_DISPOSITION_INFO_EX { Flags: FILE_DISPOSITION_INFO_EX_FLAGS(flags.iter().fold(0, |all, f| all | f.0)) };
        let size = std::mem::size_of_val(&gone) as u32;
        let gone = unsafe { SetFileInformationByHandle(HANDLE(file.as_raw_handle()), FileDispositionInfoEx, (&raw const gone).cast(), size) };
        if gone.is_err() {
            // It is still here, and the user can delete it.
            let mut notes = locked(self.notes);
            notes.local_ids.remove(&local_id);
            notes.server_ids.retain(|id| server_id.as_ref() != Some(id));
        }
        gone.map_err(std::io::Error::from)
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

/// The local file is the version `e` of the server's file, as far as size and time tell.
fn is_version(path: &Path, e: &Entry) -> bool {
    fs::metadata(path).is_ok_and(|m| {
        let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        crate::names::same_version(m.len(), t.map_or(-1, |d| d.as_secs() as i64), e)
    })
}

/// The placeholder of the server's item `id` is at `path` right now.
fn has_id(path: &Path, id: &str) -> bool {
    !id.is_empty() && open_placeholder(path).ok().and_then(|p| p.info().ok().flatten()).is_some_and(|i| i.blob() == id.as_bytes())
}

/// A file made on this PC is at `path`: no placeholder.
fn is_new_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) && !is_placeholder(path)
}

/// Of these paths, those that are not below another one of them.
fn topmost(paths: Vec<String>) -> Vec<String> {
    let all: HashSet<&str> = paths.iter().map(String::as_str).collect();
    let below = |p: &str| p.match_indices('/').any(|(i, _)| all.contains(&p[..i]));
    paths.iter().filter(|p| !below(p)).cloned().collect()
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

/// The NTFS id of an open file.
fn file_id(file: &File) -> std::io::Result<i64> {
    use windows::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
    Ok(((info.nFileIndexHigh as i64) << 32) | info.nFileIndexLow as i64)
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

/// Counts a thread of the engine as running until it ends (see `Core::wait_stopped`).
struct Alive(Arc<Core>);
impl Alive {
    fn new(core: &Arc<Core>) -> Alive {
        core.alive.fetch_add(1, Ordering::SeqCst);
        Alive(core.clone())
    }
}
impl Drop for Alive {
    fn drop(&mut self) {
        self.0.alive.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Starts the worker, which decides what is done next, and the threads of the two lanes, which do it (lanes.rs).
pub fn start_worker(core: Arc<Core>) {
    let (tx, rx) = mpsc::channel();
    *locked(&core.tx) = Some(tx.clone());
    let lane = |name: &str, threads: usize| -> Sender<Job> {
        let (jobs, line) = mpsc::channel::<Job>();
        let line = Arc::new(Mutex::new(line));
        for _ in 0..threads {
            let (alive, line, tx) = (Alive::new(&core), line.clone(), tx.clone());
            let run = move || loop {
                let job = line.lock().unwrap_or_else(|e| e.into_inner()).recv();
                let Ok(job) = job else { return }; // the worker has ended
                let outcome = run_job(&alive.0, &job);
                if tx.send(Event::Over(job, outcome)).is_err() {
                    return;
                }
            };
            thread::Builder::new().name(name.into()).spawn(run).unwrap();
        }
        jobs
    };
    let (uploads, downloads) = (lane("upload", UPLOADS_AT_ONCE), lane("download", DOWNLOADS_AT_ONCE));
    let alive = Alive::new(&core);
    thread::Builder::new().name("worker".into()).spawn(move || run_worker(&alive.0, rx, uploads, downloads)).unwrap();
}

/// The server as a whole fails (no connection, sign-in refused): every other request would fail too.
fn is_server_down(e: &anyhow::Error) -> bool {
    e.downcast_ref::<DavError>().is_some_and(|d| matches!(d, DavError::Unreachable(_) | DavError::Unauthorized))
}

/// With this answer, or none, the check of the server is over: every other request would fail too.
fn ends_a_check(e: &DavError) -> bool {
    matches!(e, DavError::Unauthorized | DavError::Unreachable(_) | DavError::Paused)
}

/// The user paused Cloud Sync in the middle of it.
fn is_paused(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<DavError>(), Some(DavError::Paused))
}

/// Tells the user about a job that failed, if there is something to tell. Returns whether trying again soon is of no
/// use.
fn tell_failure(core: &Core, job: &Job, e: &anyhow::Error) -> bool {
    let Ok(rel) = core.rel_of(&job.path) else { return false };
    if !job.todo.sync {
        if job.todo.download {
            core.feed.may_pass(Problem::download(&rel, &plain(e)));
        }
        return false;
    }
    let size = fs::metadata(&job.path).ok().filter(|m| m.is_file()).map(|m| m.len());
    let Some(why) = feed::reason(e, size) else { return false };
    let problem = Problem::upload(&rel, why.text);
    if why.may_pass { core.feed.may_pass(problem) } else { core.feed.problem(problem) }
    why.slow
}

fn run_job(core: &Core, job: &Job) -> Outcome {
    if core.dav.is_stopped() {
        return Outcome::Later(Duration::ZERO);
    }
    let _busy = Counter::new(&core.status.working);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| core.work_on(&job.path, job.todo)))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error (see the log)")));
    if matches!(r, Ok(Outcome::Done | Outcome::Download(_))) {
        if let Ok(rel) = core.rel_of(&job.path) {
            if job.todo.sync {
                core.feed.solved(&feed::up_key(&rel));
            }
            if job.todo.download || matches!(r, Ok(Outcome::Done)) {
                core.feed.solved(&feed::down_key(&rel));
            }
        }
    }
    r.unwrap_or_else(|e| {
        // (Windows says only that a download failed, and not that the pause broke it off.)
        if is_paused(&e) || core.is_paused() && job.todo.download && !job.todo.sync {
            return Outcome::Later(Duration::ZERO);
        }
        let server_down = is_server_down(&e);
        if let (true, Some(d)) = (server_down, e.downcast_ref::<DavError>()) {
            core.net_error(d); // for the tray, and for `Lanes::server_ok`
        }
        let slow = !server_down && tell_failure(core, job, &e);
        Outcome::Failed { why: format!("{e:#}"), server_down, slow }
    })
}

/// Runs until `Core::stop_worker`. It sends the deletes and renames itself, twice a second, also while uploads run:
/// they wait only for the uploads they have to do with.
fn run_worker(core: &Core, rx: Receiver<Event>, uploads: Sender<Job>, downloads: Sender<Job>) {
    // What failed when the app ended: still so?
    for p in core.feed.all().into_iter().filter(|p| p.kind == feed::Kind::UploadFailed) {
        core.enqueue(Work::Sync(core.local_of(p.rel.as_deref().unwrap_or(""))));
    }
    let end = core.st().journal_end().unwrap_or(0);
    let mut journal = Journal { last: end, new: Vec::new(), done: Vec::new(), taken: None };
    work(core, rx, uploads, downloads, &mut journal);
    journal.save(core);
    core.save_feed();
    core.saved.store(true, Ordering::SeqCst);
}

/// A delete or rename in the line, with its number in the journal.
struct Numbered(i64, Work);
impl std::fmt::Debug for Numbered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.1.fmt(f)
    }
}

/// The deletes and renames that wait, in the database: a restart does not lose them (`Core::census`).
struct Journal {
    last: i64,
    /// Not in the database yet.
    new: Vec<(i64, Noted)>,
    done: Vec<i64>,
    taken: Option<i64>,
}

impl Journal {
    fn add(&mut self, core: &Core, w: Work) -> Numbered {
        self.last += 1;
        if let Some(n) = core.noted(&w) {
            self.new.push((self.last, n));
        }
        Numbered(self.last, w)
    }

    fn save(&mut self, core: &Core) {
        if self.new.is_empty() && self.done.is_empty() && self.taken.is_none() {
            return;
        }
        let (new, done, taken) = (std::mem::take(&mut self.new), std::mem::take(&mut self.done), self.taken.take());
        let st = core.st();
        // (The old numbers go only when the new ones are there.)
        if let Err(e) = st.note_changes(&new, &done).and_then(|()| taken.map_or(Ok(()), |n| st.forget_changes(n))) {
            logf!("the changes that wait were not written down: {e}");
        }
    }
}

/// Writes down what waits, for the window.
fn show(core: &Core, lanes: &mut Lanes, changes: &Changes<Numbered>) {
    let (now, unix) = (Instant::now(), chrono::Utc::now().timestamp());
    let since = |at: Instant| unix - now.saturating_duration_since(at).as_secs() as i64;
    // A file that was deleted again before it was sent. (Windows does not say so for a file that is only here.)
    for f in lanes.shown(MOST_SHOWN).1 {
        if fs::symlink_metadata(&f.path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            lanes.not_there(&f.path);
        }
    }
    let (count, files) = lanes.shown(MOST_SHOWN);
    let mut first: Vec<Waits> = files.into_iter().filter_map(|f| Some(Waits { rel: core.rel_of(&f.path).ok()?, what: WaitsFor::Upload, since: since(f.since) })).collect();
    first.extend(changes.waiting().take(MOST_SHOWN).filter_map(|(w, at)| {
        let (path, what) = match &w.1 {
            Work::Rename { target, .. } => (target, WaitsFor::Rename),
            Work::DeleteFile { path: p, .. } | Work::DeleteDirectory { path: p, .. } | Work::MovedOut { path: p, .. } => (p, WaitsFor::Delete),
            _ => return None,
        };
        Some(Waits { rel: core.rel_of(path).ok()?, what, since: since(at) })
    }));
    first.sort_by_key(|w| w.since);
    first.truncate(MOST_SHOWN);
    let (files, bytes) = lanes.files();
    *locked(&core.board) = Board { files, bytes, changes: changes.len(), count: count + changes.len(), unfinished: lanes.unfinished() || !changes.is_empty(), first };
}

fn work(core: &Core, rx: Receiver<Event>, uploads: Sender<Job>, downloads: Sender<Job>, journal: &mut Journal) {
    let interval = Duration::from_millis(500);
    let mut lanes = Lanes::new();
    // Deletes, renames and items moved out. A failed one is tried again after 2 s, 4 s, 8 s, 16 s, then every
    // 30 s, and holds back only the changes that have to do with the same item (queue.rs).
    let mut changes: Changes<Numbered> = Changes::new();
    let mut shown: Option<Instant> = None;
    let mut next = Instant::now() + interval;
    // Nothing is sent before the folder was looked through (see `connect`): until then nobody knows what a change means.
    while !core.gate.pass(Duration::from_millis(200)) {
        if core.dav.is_stopped() {
            return;
        }
    }
    loop {
        let first = match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(e) => Some(e),
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => None,
        };
        for event in first.into_iter().chain(rx.try_iter().take(4096)) {
            let now = Instant::now();
            match event {
                Event::Stop => {
                    follow_renames(core, &mut changes, journal);
                    return;
                }
                Event::Work(Work::Sync(p)) => lanes.add(p, Todo::SYNC, now),
                Event::Work(Work::Send(p, n, stamp)) => lanes.add_changed(p, n, stamp, now),
                Event::Work(Work::Retry(p)) => lanes.retry(p, now),
                Event::Taken(n) => journal.taken = Some(n),
                Event::Work(Work::Folder(p)) => lanes.add(p, Todo::KNOWN_FOLDER, now),
                Event::Work(Work::Refresh(p)) => lanes.add(p, Todo::REFRESH, now),
                Event::Work(c) => {
                    let paths = c.paths();
                    changes.push(journal.add(core, c), &paths, now);
                }
                Event::Over(job, outcome) => {
                    let path = job.path.display().to_string();
                    if let Some(why) = lanes.done(job, outcome, now) {
                        logf!("sync {path}: {why}; will retry");
                        *locked(&core.status.last_error) = Some(why);
                    }
                }
            }
        }
        follow_renames(core, &mut changes, journal);
        if core.dav.is_stopped() {
            return;
        }
        if !core.status.offline.load(Ordering::Relaxed) && !core.status.auth_failed.load(Ordering::Relaxed) {
            lanes.server_ok();
        }
        journal.save(core);
        let paused = core.is_paused();
        if Instant::now() >= next {
            if !paused {
                send_changes(core, &mut changes, &lanes, journal);
                journal.save(core);
            }
            lanes.tick(Instant::now());
            core.send_nowhere();
            core.find_vanished();
            core.send_unclosed();
            core.save_feed();
            shown = None;
            // (Changes left over for lack of time: uploads get their turn below, then it goes on at once.)
            next = Instant::now() + if changes.was_cut() && !paused { Duration::ZERO } else { interval };
        }
        // During a pause changes wait here. Only a file that a program tries to open still gets its new version.
        while let Some(job) = paused.then(|| lanes.take_refresh(Instant::now())).flatten() {
            let _ = uploads.send(job);
        }
        // A free place is taken at once, not at the next round.
        for (lane, jobs) in [(Lane::Upload, &uploads), (Lane::Download, &downloads)] {
            while let Some(job) = (!paused).then(|| lanes.take(lane, Instant::now(), |p| changes.works().any(|c| c.1.touches(p)))).flatten() {
                let _ = jobs.send(job);
            }
        }
        core.status.checking.store(lanes.unseen(), Ordering::Relaxed);
        core.status.queued.store(lanes.len() - lanes.unseen() + changes.len(), Ordering::Relaxed);
        if lanes.is_empty() && changes.is_empty() {
            *locked(&core.status.last_error) = None;
        }
        if lanes.files().0 == 0 {
            core.transfers.round_over();
        }
        // (Many small files end one after the other: not after each of them.)
        if shown.is_none_or(|t| t.elapsed() >= Duration::from_millis(200)) {
            show(core, &mut lanes, &changes);
            shown = Some(Instant::now());
        }
    }
}

/// Renames that were put right or put back: the waiting changes and the journal get the paths that they have now.
///
/// Before, the journal only got them when something was sent. After a start in a pause, the server got the old ones.
fn follow_renames(core: &Core, changes: &mut Changes<Numbered>, journal: &mut Journal) {
    if core.rewritten.swap(false, Ordering::Relaxed) {
        // A rename was put back, and later ones of the same item go another way now: so in the journal, and in the order.
        changes.new_paths(|Numbered(_, c)| {
            let Work::Rename { step, .. } = c else { return None };
            let (source, target) = locked(&core.renames).get(*step)?;
            Some(vec![source.to_string_lossy().into_owned(), target.to_string_lossy().into_owned()])
        });
        for Numbered(number, c) in changes.works() {
            if let (Work::Rename { .. }, Some(n)) = (c, core.noted(c)) {
                journal.new.push((*number, n));
            }
        }
    }
}

/// One round of the deletes and renames, each in its order with the changes it has to do with.
fn send_changes(core: &Core, changes: &mut Changes<Numbered>, lanes: &Lanes, journal: &mut Journal) {
    let _busy = (!changes.is_empty()).then(|| Counter::new(&core.status.working));
    let news = changes.round(&Instant::now, |Numbered(number, c)| {
        // An upload or download of the same item, or of one above or below it, runs: after that.
        if core.dav.is_stopped() || core.is_paused() || lanes.busy(&c.paths().iter().map(|p| crate::queue::key(p)).collect::<Vec<_>>()) {
            return Tried::NotYet;
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| core.apply_change(c)))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error (see the log)")));
        match r {
            Ok(true) => {
                journal.done.push(*number);
                Tried::Done
            }
            Ok(false) => Tried::NotYet,
            Err(e) if e.is::<StillLooking>() || is_paused(&e) => Tried::NotYet,
            Err(e) => Tried::Failed { why: format!("{e:#}"), told: plain(&e), server_down: is_server_down(&e) },
        }
    });
    follow_renames(core, changes, journal);
    if core.dav.is_stopped() {
        return;
    }
    match changes.failing() {
        Some(why) => core.feed.may_pass(Problem::change(why)),
        None => core.feed.solved(feed::CHANGES),
    }
    for (change, why) in news {
        logf!("{change}: {why}; will retry");
        *locked(&core.status.last_error) = Some(why);
    }
}

// MARK: - Poller (server changes every 60 s, or right away for "Sync now")

pub fn start_poller(core: Arc<Core>) -> Sender<()> {
    let (tx, rx) = mpsc::channel::<()>();
    let alive = Alive::new(&core);
    let mut asked = false;
    thread::Builder::new()
        .name("poller".into())
        .spawn(move || loop {
            let core = &alive.0;
            prefs::follow(&core.dav.control);
            // During a pause the server is not checked. It ends by itself at its time, or `rx` says so.
            if let Some(until) = core.dav.control.paused_until() {
                let left = until.map_or(60, |u| (u - chrono::Utc::now().timestamp()).clamp(1, 60));
                match rx.recv_timeout(Duration::from_secs(left as u64)) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) if !core.dav.is_stopped() => continue,
                    _ => return,
                }
            }
            // A panic in one check must not end the poller for good (no server change would show up again).
            core.check_soon.store(false, Ordering::Relaxed);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| core.poll()))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error while checking the server (see the log)")));
            if core.dav.is_stopped() {
                return;
            }
            if core.look_soon.swap(false, Ordering::Relaxed) {
                core.look_everywhere();
            }
            match r {
                Ok(()) => {
                    *locked(&core.status.poll_error) = None;
                    core.feed.solved(feed::CHECK);
                    if !std::mem::replace(&mut asked, true) {
                        core.ask_owner();
                    }
                }
                Err(e) if is_paused(&e) => continue,
                Err(e) => {
                    logf!("check failed: {e:#}");
                    if !is_server_down(&e) {
                        core.feed.may_pass(Problem::check(&plain(&e)));
                    }
                    *locked(&core.status.poll_error) = Some(format!("{e:#}"));
                }
            }
            let next = Instant::now() + Duration::from_secs(60);
            while Instant::now() < next {
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Err(RecvTimeoutError::Timeout) if !core.check_soon.load(Ordering::Relaxed) => {}
                    Ok(()) | Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        })
        .unwrap();
    tx
}

// MARK: - Cloud Files callbacks

pub struct Filter {
    pub core: Arc<Core>,
    /// NTFS id of an item that is about to be deleted -> (its path, whether it is a folder).
    deleting: Mutex<HashMap<i64, (PathBuf, bool)>>,
    /// NTFS id of an item that is about to be renamed -> (to this path, the file whose place it takes).
    replacing: Mutex<HashMap<i64, (PathBuf, Replaced)>>,
}

/// The server's id of the item, as its placeholder says; empty: it has none.
fn id_of(request: &Request) -> String {
    String::from_utf8_lossy(request.file_blob()).into_owned()
}

impl Filter {
    /// The folder is being looked through (see `connect`): after that. An error, and nothing is done, when that takes too long.
    fn after_the_look(&self) -> CResult<()> {
        if self.core.gate.pass(LOOK_WAIT) {
            return Ok(());
        }
        logf!("a delete, a rename or the list of a folder was refused: the folder is still being looked through");
        Err(CloudErrorKind::InUse)
    }

    pub fn new(core: Arc<Core>) -> Filter {
        Filter { core, deleting: Mutex::default(), replacing: Mutex::default() }
    }

    /// The item was removed here while it is on the block list: the server's copy is none of this PC's business. That is
    /// decided now, and nothing waits: before, the list was only looked at when the delete was sent, and by then the
    /// item could be off the list again.
    ///
    /// Not so for a file that was synced until a program gave it such a name, and then deletes it: see `Core::helpers`.
    /// Before, the server kept the helper of every save that took long.
    fn stays_on_server(&self, path: &Path, is_dir: bool, id: &str) -> bool {
        let blocked = self.core.is_blocked_here(path, is_dir) && !locked(&self.core.helpers).contains(id);
        if blocked {
            logf!("{}: removed here; it is on the block list, so nothing is deleted on the server", self.core.rel_of(path).unwrap_or_default());
        }
        blocked
    }

    /// Where the item was that is deleted now.
    ///
    /// While another program still has it open (a preview, a virus scanner, its own download), Windows puts a deleted file in
    /// `C:\$Extend\$Deleted` under a number, and names that place when the last program closes it. Before, that path was taken
    /// for the file's: the delete failed each time, never reached the server, and the file came back.
    fn deleted_from(&self, request: &Request) -> Option<PathBuf> {
        let before = locked(&self.deleting).remove(&request.file_id()).map(|d| d.0);
        let path = request.path();
        if self.check_path(&path).is_ok() {
            return Some(path);
        }
        let found = before.or_else(|| self.core.place_of_server_id(&id_of(request)));
        if found.is_none() {
            logf!("{} was deleted here, and nothing says what it was; the next start looks for what is missing", path.display());
        }
        found
    }

    fn check_path(&self, path: &Path) -> CResult<()> {
        match self.core.rel_of(path) {
            Ok(r) if !r.is_empty() => Ok(()),
            _ => Err(CloudErrorKind::InvalidRequest),
        }
    }

    /// Downloads `range` of the version of the file that its placeholder stands for, and never of another one: a
    /// file on this disk is always one version from the first byte to the last.
    ///
    /// `kept`: nobody opened it, it is to be kept on this device.
    ///
    /// Before, nothing but the size was compared. A file that was saved on the server with the same size while a
    /// part of it was on this disk (or on its way) became a mix of the two versions, and counted as in sync.
    fn download(&self, request: &Request, ticket: &ticket::FetchData, range: std::ops::Range<u64>, rel: &str, fetch: &Fetch, kept: bool) -> CResult<()> {
        let core = &self.core;
        let (mine, row) = {
            let now = fetch.read().unwrap_or_else(|e| e.into_inner());
            (*now, core.st().get(rel).map_err(cloud_error)?)
        };
        // Empty: this PC does not know which version the placeholder is.
        let version = row.filter(|r| r.e.id.as_bytes() == request.file_blob()).map(|r| r.e.etag).unwrap_or_default();
        if version.is_empty() {
            return self.start_over(request, ticket, rel, fetch, mine);
        }
        let size = request.file_size();
        let total_len = range.end - range.start;
        let running = core.transfers.begin(rel, Way::Down, total_len);
        let write = |data: &[u8], at: u64| -> anyhow::Result<()> {
            let now = fetch.read().unwrap_or_else(|e| e.into_inner());
            ensure!(*now == mine, Void);
            Ok(ticket.write_at(data, at)?)
        };
        // Hands Windows all but the last piece, and returns that one (at most `TRANSFER_CHUNK`) and its place.
        let get = |version: &str| -> anyhow::Result<(Vec<u8>, u64)> {
            let mut buf: Vec<u8> = Vec::with_capacity(TRANSFER_CHUNK);
            let mut buf_start = range.start;
            let mut said = Instant::now();
            running.transfer.at(0);
            core.dav.get_range(rel, range.start, range.end, size, version, |data, _off| {
                // A file that somebody opens still arrives during a pause; one that is only to be kept here waits.
                ensure!(!(kept && core.dav.control.is_cut()), DavError::Paused);
                running.transfer.add(data.len() as u64);
                buf.extend_from_slice(data);
                while buf.len() > TRANSFER_CHUNK {
                    write(&buf[..TRANSFER_CHUNK], buf_start)?;
                    buf.drain(..TRANSFER_CHUNK);
                    buf_start += TRANSFER_CHUNK as u64;
                }
                // Windows gives up after a minute with no sign of life. On a slow line one piece takes longer.
                if said.elapsed() >= Duration::from_secs(1) {
                    let _ = ticket.report_progress(total_len, buf_start - range.start + buf.len() as u64);
                    said = Instant::now();
                }
                Ok(())
            })?;
            Ok((buf, buf_start))
        };
        let refused = |r: &anyhow::Result<(Vec<u8>, u64)>| matches!(r, Err(e) if matches!(e.downcast_ref::<DavError>(), Some(DavError::Precondition)));
        let mut result = get(&version);
        if refused(&result) {
            // Another version by now? Asked in the other way too: a server that has this very version and refuses the
            // request all the same (a proxy that changes ETags) must not make every file impossible to open.
            let same = || core.dav.stat(rel).is_ok_and(|now| now.etag == version && now.size == size);
            if !same() {
                return self.start_over(request, ticket, rel, fetch, mine);
            }
            logf!("download {rel}: the server refuses to compare the version; it is compared before and after instead");
            result = get("");
            if result.is_ok() && !same() {
                return self.start_over(request, ticket, rel, fetch, mine);
            }
        }
        let e = match result.and_then(|(buf, at)| write(&buf, at)) {
            Ok(()) => {
                core.note_ok();
                // The file is on this disk now, so the Delete key sends it to the Recycle Bin: its NTFS id is
                // written down for `census`.
                let _ = core.st().set_local_id(rel, request.file_id());
                locked(&core.restarted).remove(&request.file_id());
                logf!("downloaded {rel} [{}..{}]", range.start, range.end);
                running.complete();
                core.feed.did(Did::Downloaded, rel);
                return Ok(());
            }
            Err(e) => e,
        };
        if e.downcast_ref::<Void>().is_some() {
            return Ok(()); // Windows asks again, for the new version
        }
        if e.downcast_ref::<crate::dav::SizeMismatch>().is_some() {
            return self.start_over(request, ticket, rel, fetch, mine);
        }
        logf!("download {rel}: {e:#}");
        Err(match e.downcast_ref::<DavError>() {
            Some(d) => core.net_error(d),
            None => CloudErrorKind::Unsuccessful,
        })
    }

    /// The server has another version of the file than its placeholder stands for (or this PC can't tell). Has
    /// Windows drop what it has of the file and ask for all of it again, of the version the server has now: the
    /// program that opened the file only waits a little longer.
    ///
    /// Windows can do that only for a version of the same size. For another size the program gets an error, the new
    /// version is put in place as soon as the program has let go of the file, and opening it again works.
    ///
    /// Before, the error came in every case, and again each time until the next check of the server, up to a minute.
    fn start_over(&self, request: &Request, ticket: &ticket::FetchData, rel: &str, fetch: &Fetch, mine: u64) -> CResult<()> {
        let core = &self.core;
        let now = core.dav.stat(rel).map_err(|e| {
            logf!("download {rel}: {e}");
            core.net_error(&e)
        })?;
        // Once for each version of a file. When the download of the new version fails in the same way, the server
        // contradicts itself (one size in its lists, another in its answers; no ETag). Before, Windows was then told to
        // start over again, for ever: some 300 requests a second.
        let id = request.file_id();
        if now.etag.is_empty() || locked(&core.restarted).get(&id) == Some(&now.etag) {
            logf!("download {rel}: the server does not hand over the version that it has in its list");
            return Err(CloudErrorKind::NotInSync);
        }
        // Renamed here, and another item has the old name on the server by now: that one's content is not this file's.
        if now.id.as_bytes() != request.file_blob() && core.rel_of(&request.path())? != rel {
            logf!("download {rel}: the server has another file under that name");
            return Err(CloudErrorKind::NotInSync);
        }
        let mut version = fetch.write().unwrap_or_else(|e| e.into_inner());
        if *version != mine {
            return Ok(()); // another download of the file has done it meanwhile
        }
        let path = request.path();
        let info = open_placeholder(&path).map_err(cloud_error)?.info().map_err(cloud_error)?;
        let Some(info) = info.filter(|i| i.modified_data_size() == 0 && !now.is_dir) else {
            return Err(CloudErrorKind::NotInSync); // edited here: its upload keeps both versions
        };
        if now.size != request.file_size() {
            logf!("download {rel}: the server has a new version with another size; it is put in place now");
            core.st().relist(parent_of(rel)).map_err(cloud_error)?;
            core.enqueue(Work::Refresh(path));
            return Err(CloudErrorKind::NotInSync);
        }
        // First "version not known", then the new version: whatever ends this in between, the store never says that
        // the bytes here are of a version they are not of.
        let mut unknown = now.clone();
        unknown.etag.clear();
        core.st().upsert(&unknown, None).map_err(cloud_error)?;
        let t = FileTime::from_unix_time(now.mtime.max(0), 0).unwrap_or_default();
        let mut options = ticket::RestartHydrationOptions::default()
            .metadata(Metadata::file().size(now.size).written(t).changed(t))
            .blob(now.id.as_bytes());
        if info.is_in_sync() {
            options = options.mark_in_sync();
        }
        // Written down first: Windows may ask for the bytes again before the call returns. And taken back when it did
        // not start over: the version was not tried then, and the file must open the next time.
        locked(&core.restarted).insert(id, now.etag.clone());
        let not_tried = |e: String| {
            locked(&core.restarted).remove(&id);
            cloud_error(e)
        };
        if restart_is_refused() {
            return Err(not_tried("the download could not start over".into()));
        }
        ticket.restart_hydration(options).map_err(|e| not_tried(e.to_string()))?;
        *version += 1;
        core.st().upsert(&now, None).map_err(|e| not_tried(e.to_string()))?;
        logf!("download {rel}: starting over with the version the server has now");
        Ok(())
    }
}

impl SyncFilter for Filter {
    /// A file was opened: download the requested bytes.
    fn fetch_data(&self, request: Request, ticket: ticket::FetchData, info: info::FetchData) -> CResult<()> {
        let core = &self.core;
        let rel = core.source_by_id(&request.path(), request.file_blob())?;
        let _busy = Counter::new(&core.status.downloading);
        let _asked = Asked::new(&core.status);
        core.status.last_fetch.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        let id = request.file_id();
        let fetch = locked(&core.fetches).entry(id).or_default().clone();
        let r = self.download(&request, &ticket, info.required_file_range(), &rel, &fetch, info.explicit_hydration());
        core.status.last_fetch.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        let mut fetches = locked(&core.fetches);
        if Arc::strong_count(&fetch) == 2 {
            fetches.remove(&id); // no other download of the file runs (the two: this one and the list)
        }
        r
    }

    /// A folder was opened for the first time: list it on the server and create its placeholders.
    fn fetch_placeholders(
        &self,
        request: Request,
        ticket: ticket::FetchPlaceholders,
        _info: info::FetchPlaceholders,
    ) -> CResult<()> {
        let core = &self.core;
        let _busy = Counter::new(&core.status.working);
        let _asked = Asked::new(&core.status);
        self.after_the_look()?;
        let client = request.path();
        let rel = core.rel_of(&client)?;
        let src = core.source_by_id(&client, request.file_blob())?;
        let dav::Listing { entries, unclear } = core.dav.list(&src, 1).map_err(|e| {
            logf!("list {src}: {e}");
            core.net_error(&e)
        })?;
        core.note_ok();
        let kids = core.visible(&src, &entries).map_err(cloud_error)?;
        // `src` differs from `rel` while a rename waits. The rows are those of the server's path, and get the new name with
        // the folder that was renamed. (Before, they were not written down at all then: the folder never followed the
        // server again, nor the server it.) No rename is sent, and none is added, while this writes: it would move the
        // rows of before. When one was meanwhile, or the server has another folder there, the next check takes the folder
        // over.
        let renames = locked(&core.renames);
        let there = entries.iter().find(|e| e.path == src).map(|e| e.id.as_bytes());
        let known = core.rel_of(&renames.source_of(&client))? == src && (src == rel || there == Some(request.file_blob()));
        let mut complete = unclear.is_empty();
        let (mut placeholders, mut new) = (Vec::new(), Vec::new());
        for (k, name) in &kids {
            let local = client.join(name);
            if local.try_exists().map_err(cloud_error)? {
                // (An item that was renamed to this name, and the server does not know: not this one.)
                let in_place = core.rel_of(&renames.source_of(&local))? == k.path;
                complete &= !known || in_place && core.note_present(k, &local).map_err(cloud_error)?;
                continue;
            }
            if known {
                core.st().upsert(k, None).map_err(cloud_error)?;
            }
            placeholders.push(create_info(k, name));
            new.push((k, local));
        }
        drop(renames);
        if let Err(e) = ticket.pass_with_placeholders(&mut placeholders) {
            // One item that can't be made must not keep the others from showing up. It is not written down, so the
            // next check of the server tries again. None could be made: the listing failed.
            let missing: Vec<&str> = new.iter().filter(|(_, l)| !l.try_exists().unwrap_or(false)).map(|(k, _)| k.path.as_str()).collect();
            if !known || missing.len() == new.len() {
                return Err(cloud_error(e));
            }
            for path in missing {
                logf!("create placeholder {path}: {e}; the next check tries again");
                core.st().delete_tree(path).map_err(cloud_error)?;
            }
            complete = false;
        }
        // A row that can't be written fails the listing: Windows asks again when the folder is opened again.
        // Before, the folder was filled here but not known as listed, and no later change of the server
        // inside it ever showed up.
        let renames = locked(&core.renames);
        let now = core.rel_of(&renames.source_of(&client))?;
        match entries.iter().find(|e| e.path == src).filter(|_| known) {
            Some(me) => {
                // (By now the rename can be done: then its rows have the new name.)
                core.note_listed(&Entry { path: now.clone(), ..me.clone() }, complete).map_err(cloud_error)?;
                core.st().set_local_id(&now, request.file_id()).map_err(cloud_error)?;
            }
            None => core.st().relist(parent_of(&now)).map_err(cloud_error)?,
        }
        drop(renames);
        if known && now == rel {
            core.note_made(&client, &rel);
        }
        logf!("listed {} ({} items)", if rel.is_empty() { "/" } else { &rel }, placeholders.len());
        Ok(())
    }

    fn delete(&self, request: Request, ticket: ticket::Delete, info: info::Delete) -> CResult<()> {
        // What has left the folder without its content (in a new folder, see `Refused::NotWhole`) is nothing of this app any more.
        // Before, Windows sometimes asked for it, and the user could not delete it.
        let place = crate::names::place(&self.core.root.to_string_lossy(), "", &request.path().to_string_lossy());
        if !matches!(place, Place::InRoot | Place::Same) {
            // (Windows says "closed, deleted" next, with a path that does not tell where it was. It counts as dealt with: the item
            // that the server has is another one here.)
            let done = Unclosed { path: request.path(), id: id_of(&request), since: Instant::now(), sent: true };
            locked(&self.core.unclosed).insert(request.file_id(), done);
            return ticket.pass().map_err(cloud_error);
        }
        self.after_the_look()?;
        if !info.is_undelete() {
            let path = request.path();
            self.check_path(&path)?;
            // (Also while a rename of the item waits: the changes go to the server in their order. Before, Windows answered
            // "in use" then: for half a second after each rename, and as long as the server could not be reached.)
        }
        if info.is_undelete() {
            locked(&self.deleting).remove(&request.file_id());
            locked(&self.core.told_gone).remove(&request.file_id());
            locked(&self.core.unclosed).remove(&request.file_id());
        } else {
            self.core.note_told_gone(request.file_id());
            self.core.came_back_just_now(&request.path());
            // (Of a file with this id nothing is known any more: it was put back, and is deleted again.)
            locked(&self.core.unclosed).remove(&request.file_id());
            locked(&self.deleting).insert(request.file_id(), (request.path(), info.is_directory()));
        }
        let r = ticket.pass().map_err(cloud_error);
        if r.is_err() {
            locked(&self.deleting).remove(&request.file_id());
        }
        r
    }

    fn deleted(&self, request: Request, _info: info::Deleted) {
        // Only folders: files are handled when their deleting handle closes, or a while later when nothing tells that.
        let before = locked(&self.deleting).get(&request.file_id()).cloned();
        if !before.as_ref().is_some_and(|d| d.1) {
            let id = id_of(&request);
            if let Some((path, _)) = before.filter(|(p, _)| !id.is_empty() && !self.stays_on_server(p, false, &id)) {
                // (Windows can tell the two at once, or "closed" first: then it is done.)
                locked(&self.core.unclosed).entry(request.file_id()).or_insert_with(|| Unclosed { path, id, since: Instant::now(), sent: false });
            }
            return;
        }
        let Some(path) = self.deleted_from(&request) else { return };
        if !self.stays_on_server(&path, true, &id_of(&request)) {
            self.core.enqueue(Work::DeleteDirectory { path, id: id_of(&request), local_id: request.file_id() });
        }
    }

    fn rename(&self, request: Request, ticket: ticket::Rename, info: info::Rename) -> CResult<()> {
        self.after_the_look()?;
        let source = request.path();
        let target = info.target_path();
        self.check_path(&source)?;
        match (info.source_in_scope(), info.target_in_scope()) {
            (true, true) => {
                self.check_path(&target)?;
                // Kept for this very rename, until Windows says that it is done.
                let replaced = self.core.replaced_by(&target, request.file_id());
                let mut replacing = locked(&self.replacing);
                match replaced {
                    Some(r) => replacing.insert(request.file_id(), (target, r)),
                    None => replacing.remove(&request.file_id()),
                };
            }
            // Out of Cloud Sync: to the Recycle Bin (what the Delete key does to a file that is on this disk), or
            // to another folder of the drive. Windows sends no "renamed" after it, so it is taken up here, and
            // the worker removes the server's copy once the item has really left (`Work::MovedOut`).
            //
            // Before, nothing was done: the server kept the item, the store kept its row, and this PC never
            // showed it again. A file the user deleted stayed on the server and on every other device.
            (true, false) => {
                let since = Instant::now();
                self.core.note_told_gone(request.file_id());
                self.core.came_back_just_now(&source);
                ticket.pass().map_err(cloud_error)?;
                if !self.stays_on_server(&source, info.is_directory(), &id_of(&request)) {
                    self.core.enqueue(Work::MovedOut { path: source, id: id_of(&request), local_id: request.file_id(), since });
                }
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
        #[cfg(test)]
        moment("renamed", &target.strip_prefix(&self.core.root).unwrap_or(&target).to_string_lossy().replace('\\', "/"));
        let replaced = locked(&self.replacing).remove(&request.file_id()).filter(|(t, _)| *t == target).map(|(_, r)| r);
        let mut id = id_of(&request);
        if id.is_empty() {
            // No placeholder yet (a folder that is being uploaded, a file saved in the place of another): the server has the
            // item under the old name, and it goes along. (Nothing is lost by a move. A delete asks for the id itself.)
            let is_dir = fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir());
            // (Not an item that has another name here by now, though the server still has it under this one.)
            let row = self.core.source_rel(&source).ok().and_then(|rel| self.core.st().get(&rel).ok().flatten());
            id = row.filter(|r| r.e.is_dir == is_dir && self.core.now_here(r) == source).map(|r| r.e.id).unwrap_or_default();
        }
        self.core.enqueue_rename(source, target, id, replaced, Some(request.file_id()));
    }

    /// Windows wants to free up space: allow it when the server still has this exact file.
    fn dehydrate(&self, request: Request, ticket: ticket::Dehydrate, _info: info::Dehydrate) -> CResult<()> {
        let rel = self.core.source_by_id(&request.path(), request.file_blob())?;
        let row = self.core.st().get(&rel).map_err(cloud_error)?.filter(|i| i.e.id.as_bytes() == request.file_blob());
        let size = row.map(|i| i.e.size);
        // The file itself is asked too. Before, only the size that Windows gives with the question was looked at, and that can be
        // the one from before an edit: the edit was thrown away though the server did not have it.
        let clean = || -> std::io::Result<bool> {
            let info = open_placeholder(&request.path())?.info()?;
            Ok(info.is_some_and(|i| i.modified_data_size() == 0) && Some(fs::symlink_metadata(request.path())?.len()) == size)
        };
        if size != Some(request.file_size()) || !clean().unwrap_or(false) {
            logf!("{rel}: it has changes that the server doesn't have, or can't be looked at; its space is not freed");
            return Err(CloudErrorKind::NotInSync);
        }
        ticket.pass().map_err(cloud_error)
    }

    fn closed(&self, request: Request, info: info::Closed) {
        if !info.deleted() {
            // (One that is deleted already, and that this program had open: there is nothing to send.)
            if self.check_path(&request.path()).is_ok() {
                self.core.enqueue(Work::Sync(request.path()));
            }
            return;
        }
        let done = Unclosed { path: request.path(), id: id_of(&request), since: Instant::now(), sent: true };
        let sent = locked(&self.core.unclosed).insert(request.file_id(), done).is_some_and(|u| u.sent);
        let Some(path) = self.deleted_from(&request).filter(|_| !sent) else { return };
        if !self.stays_on_server(&path, false, &id_of(&request)) {
            self.core.enqueue(Work::DeleteFile { path, id: id_of(&request), local_id: Some(request.file_id()), since: None, guess: false });
        }
    }

    /// Local changes (writes, new files, pin/unpin): queue them; scan folders that are fully here.
    fn state_changed(&self, event: StateWatchEvent) {
        match event {
            StateWatchEvent::Changed(paths) => self.core.changed_here(paths),
            // (The library's watcher ends for good when it lost track, reads the whole folder anew, and one folder in it can't
            // be read.)
            StateWatchEvent::Stopped(e) => {
                logf!("the folder is not watched any more: {e}; it is watched anew");
                self.core.watch_anew();
            }
        }
    }
}

#[path = "engine_guard.rs"]
pub mod guard;

#[cfg(test)]
#[path = "engine_tests.rs"]
mod on_this_pc;

#[cfg(test)]
mod tests {
    use super::*;

    fn moves(all: &[(&str, &str, &str)]) -> Renames {
        let mut r = Renames::default();
        for (source, target, id) in all {
            r.add(vec![(PathBuf::from(target), PathBuf::from(source), id.to_string())]);
        }
        r
    }

    fn left(r: &Renames) -> Vec<(String, String)> {
        r.all.values().map(|s| (s.source.display().to_string(), s.target.display().to_string())).collect()
    }

    fn pairs(all: &[(&str, &str)]) -> Vec<(String, String)> {
        all.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn what_a_renamed_item_is_on_the_server() {
        let mut r = moves(&[(r"C:\r\a", r"C:\r\b", "1"), (r"C:\r\b\x", r"C:\r\b\y", "2"), (r"C:\r\b", r"C:\r\c", "1"), (r"C:\r\new", r"C:\r\b", "3")]);
        let of = |r: &Renames, p: &str| r.source_of(Path::new(p)).display().to_string();
        assert_eq!(of(&r, r"C:\r\c\y\z.txt"), r"C:\r\a\x\z.txt");
        assert_eq!(of(&r, r"C:\r\C\q"), r"C:\r\a\q", "in any letter case");
        assert_eq!((of(&r, r"C:\r\b\y").as_str(), of(&r, r"C:\r\bb").as_str()), (r"C:\r\new\y", r"C:\r\bb"));
        for (path, touched) in [(r"C:\r", true), (r"C:\r\c\y\deep", true), (r"C:\r\a", true), (r"C:\r\bb", false), (r"C:\r\d", false)] {
            assert_eq!(r.touches(Path::new(path)), touched, "{path}");
        }
        (1..=4).for_each(|n| r.done(n));
        assert!(r.targets.is_empty() && r.ends.is_empty() && !r.touches(Path::new(r"C:\r")));
        // Found together at the start: each says where the item was before all of them.
        let together = [(r"C:\r\d2", r"C:\r\d1", "1"), (r"C:\r\d2\z", r"C:\r\d1\a", "2")];
        r.add(together.iter().map(|(t, s, i)| (t.into(), s.into(), i.to_string())).collect());
        assert_eq!((of(&r, r"C:\r\d2\z").as_str(), of(&r, r"C:\r\d2\k").as_str()), (r"C:\r\d1\a", r"C:\r\d1\k"));
        r.done(5); // now the server has the file in the folder of the new name
        assert_eq!(of(&r, r"C:\r\d2\z"), r"C:\r\d2\a");
    }

    #[test]
    fn a_rename_that_is_refused_changes_the_later_ones() {
        // "a to b" is refused: the server has the item at "a".
        let all = [(r"C:\r\a", r"C:\r\b", "1"), (r"C:\r\b\x", r"C:\r\b\y", "2"), (r"C:\r\b", r"C:\r\c", "1"), (r"C:\r\c\y", r"C:\r\c\z", "2")];
        let mut r = moves(&all);
        assert!(r.after(1).1, "it has another name by now");
        r.undone(1, Path::new(r"C:\r\a"));
        assert_eq!(left(&r), pairs(&[(r"C:\r\a\x", r"C:\r\a\y"), (r"C:\r\a", r"C:\r\c"), (r"C:\r\c\y", r"C:\r\c\z")]));
        assert_eq!(r.source_of(Path::new(r"C:\r\c\z")), Path::new(r"C:\r\a\x"));
        // It is still there, and is put back here (or gets a third name): what was renamed in it stays renamed.
        let mut r = moves(&all[..2]);
        assert!(!r.after(1).1);
        r.undone(1, Path::new(r"C:\r\q"));
        assert_eq!(left(&r), pairs(&[(r"C:\r\q\x", r"C:\r\q\y")]));
        // Another item got the name, and yet another name: that is not this one.
        let mut r = moves(&[(r"C:\r\a", r"C:\r\b", "1"), (r"C:\r\d", r"C:\r\b", "9"), (r"C:\r\b", r"C:\r\c", "9")]);
        assert!(!r.after(1).1);
        r.undone(1, Path::new(r"C:\r\a"));
        assert_eq!(left(&r), pairs(&[(r"C:\r\d", r"C:\r\b"), (r"C:\r\b", r"C:\r\c")]));
    }

    #[test]
    fn a_rename_that_went_elsewhere_changes_the_later_ones() {
        // "p" went into a new folder, which has its old name by now: it gets a name in between first.
        let mut r = moves(&[(r"C:\r\p", r"C:\r\new\p", "1"), (r"C:\r\new\p\x", r"C:\r\new\p\y", "2"), (r"C:\r\q", r"C:\r\new2", "3")]);
        r.redirect(1, Path::new(r"C:\r\p1"));
        assert_eq!(left(&r), pairs(&[(r"C:\r\p", r"C:\r\p1"), (r"C:\r\p1\x", r"C:\r\p1\y"), (r"C:\r\q", r"C:\r\new2")]));
        r.add(vec![(PathBuf::from(r"C:\r\p\p"), PathBuf::from(r"C:\r\p1"), "1".into())]);
        assert_eq!(r.source_of(Path::new(r"C:\r\p\p\y")), Path::new(r"C:\r\p\x"));
        assert_eq!(r.source_of(Path::new(r"C:\r\p\other")), Path::new(r"C:\r\p\other"));
    }

    #[test]
    fn where_something_can_be_that_was_at_a_path() {
        let mut r = moves(&[(r"C:\r\a", r"C:\r\b", "1"), (r"C:\r\b\x", r"C:\r\b\y", "2"), (r"C:\r\b", r"C:\r\c", "1")]);
        (1..=3).for_each(|n| r.done(n)); // (also when the server has them)
        let places = |r: &Renames, p: &str| r.later_places(Path::new(p)).iter().map(|p| p.display().to_string()).collect::<Vec<_>>();
        assert_eq!(places(&r, r"C:\r\a\f"), [r"C:\r\a\f", r"C:\r\c\f"]);
        assert_eq!(places(&r, r"C:\r\b\x\f"), [r"C:\r\b\x\f", r"C:\r\c\y\f", r"C:\r\c\x\f"]);
        assert_eq!(places(&r, r"C:\r\d\f"), [r"C:\r\d\f"]);
    }

    #[test]
    fn where_a_renamed_item_is_now() {
        let now = |r: &Renames, p: &str, id: &str, after: u64| r.now_of(Path::new(p), Some(id), after).display().to_string();
        // Moved into a folder; a new file with the old name; the folder, and the one above it, get other names.
        let r = moves(&[(r"C:\r\doc", r"C:\r\Sub\doc", "1"), (r"C:\r\Sub", r"C:\r\Sub2", "9"), (r"C:\r\doc", r"C:\r\doc2", ""), (r"C:\R\sub2", r"C:\r\T\S", "9")]);
        assert_eq!(now(&r, r"C:\r\doc", "1", 0), r"C:\r\T\S\doc");
        assert_eq!(now(&r, r"C:\r\Sub\doc", "1", 1), r"C:\r\T\S\doc");
        assert_eq!(now(&r, r"C:\r\Sub\doc", "1", 2), r"C:\r\Sub\doc", "only the steps after that one");
        assert_eq!(now(&r, r"C:\r\doc", "", 1), r"C:\r\doc2", "the new file is another item");
        assert_eq!(now(&r, r"C:\r\doc", "5", 0), r"C:\r\doc", "nothing is known of that one");
        assert_eq!(now(&r, r"C:\r\Sub\x\y", "7", 0), r"C:\r\T\S\x\y");
        // The place, whoever is there.
        assert_eq!(r.place_now(Path::new(r"C:\r\doc"), 0), Path::new(r"C:\r\doc"));
        assert_eq!(r.place_now(Path::new(r"C:\r\Sub\doc"), 0), Path::new(r"C:\r\T\S\doc"));
        // There and back, twice.
        let r = moves(&[(r"C:\r\a", r"C:\r\b", "1"), (r"C:\r\b", r"C:\r\a", "1"), (r"C:\r\a", r"C:\r\c", "1")]);
        assert_eq!((now(&r, r"C:\r\a", "1", 0).as_str(), now(&r, r"C:\r\b", "1", 1).as_str(), now(&r, r"C:\r\a", "1", 3).as_str()), (r"C:\r\c", r"C:\r\c", r"C:\r\a"));
        // Back again, between two steps.
        let r = moves(&[(r"C:\r\D", r"C:\r\New\D", "1"), (r"C:\r\Real", r"C:\r\Real2", "2"), (r"C:\r\Real2\D", r"C:\r\Real2\E", "1")]);
        assert_eq!(r.source_between(Path::new(r"C:\r\Real2\D"), 1, 3), Path::new(r"C:\r\Real\D"), "where it was when it was moved");
        let mut r = r;
        (1..=3).for_each(|n| r.done(n));
        assert!(r.sources.is_empty() && r.targets.is_empty() && r.ends.is_empty());
    }

    #[test]
    fn many_renames_are_looked_up_quickly() {
        let name = |what: &str, i: usize| format!(r"C:\Users\u\Cloud Sync\photos\2026\{what}{i:05}.jpg");
        let mut r = Renames::default();
        for i in 0..4000 {
            r.add(vec![(name("new", i).into(), name("old", i).into(), i.to_string())]);
        }
        let began = Instant::now();
        for i in 0..1000 {
            assert_eq!(r.source_of(Path::new(&name("new", i))), Path::new(&name("old", i)));
            assert!(r.touches(Path::new(&name("old", i))) && !r.touches(Path::new(&name("other", i))));
        }
        // (Before: 156 ms for one.)
        assert!(began.elapsed() < Duration::from_secs(2), "3,000 questions took {:?}", began.elapsed());
    }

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
