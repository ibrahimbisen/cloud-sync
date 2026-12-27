//! The guard in front of every request that deletes something on the server or replaces the content of a file there.
//!
//! `dav.rs` sends such a request only with a permit (`MayDelete`, `MayReplace`), and only this file can make one: whoever
//! writes a new way to delete or overwrite does not get around it. What it asks for:
//!
//! - Delete: the very item (by its id) was deleted here. It is not in the Cloud Sync folder under another name, no rename of
//!   it waits, and for a folder the same holds for everything that the server has in it.
//! - An item that left the Cloud Sync folder: its content is complete where it is now. One that is only in the cloud can't be
//!   opened there, and the server's is the only copy. The same for what left a folder before that one was deleted.
//! - A version that nobody has seen here is not deleted: it came back a moment before (`Core::unseen`).
//! - Overwrite: the file here was made from the version that it replaces, and no item that is only in the cloud needs that one.
//! - In doubt the server's stays: either it is looked at again later (an error), or the item comes back here (`Refused`).
//!
//! Before, each place that sent such a request had its own checks, and each new way in which programs rename and delete found
//! one with a hole in it.

use super::*;

/// The item may be deleted on the server. Only `Core::may_delete` makes one.
pub struct MayDelete {
    if_match: Option<String>,
}
impl MayDelete {
    /// The version of a file that is deleted. (A folder has none: see `Dav::delete_allowed`.)
    pub fn if_match(&self) -> Option<&str> {
        self.if_match.as_deref()
    }
}

/// This version of a file may be replaced on the server. Only `Core::may_replace` and `Core::may_replace_copy` make one.
pub struct MayReplace {
    etag: String,
}
impl MayReplace {
    pub fn etag(&self) -> &str {
        &self.etag
    }
}

/// What became of an item of the server on this PC.
#[derive(Debug, PartialEq)]
enum Left {
    /// It is in the Cloud Sync folder, here.
    Here(PathBuf),
    /// Nothing on this drive is it any more.
    Deleted,
    /// It is outside of the Cloud Sync folder now, here. `binned`: it went to the Recycle Bin itself, not in a folder that went.
    Outside { at: PathBuf, binned: bool },
}

pub(super) enum Verdict {
    May(MayDelete),
    /// It is here: there is nothing to delete.
    Here(PathBuf),
    Refused(Refused),
}

/// All of the file at `path` is on this disk. (Also outside of the Cloud Sync folder, where Windows does not open one that is
/// only in the cloud.) None: there is no file.
pub(super) fn is_whole(path: &Path) -> std::io::Result<Option<bool>> {
    Wholes::default().is_whole(path)
}

/// `is_whole` for many files: each folder is listed once. (Before, once for each file: of a folder with 10,000 files, 100 million
/// names were read.)
#[derive(Default)]
struct Wholes {
    /// Folder -> its files by name, in small letters.
    dirs: HashMap<PathBuf, HashMap<String, bool>>,
}

impl Wholes {
    fn is_whole(&mut self, path: &Path) -> std::io::Result<Option<bool>> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return Ok(None) };
        if !self.dirs.contains_key(dir) {
            let all = match crate::listing::read(dir) {
                Ok(all) => all,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
                Err(e) => return Err(e),
            };
            let files = all.iter().filter(|f| !f.is_dir && !f.is_link);
            let files = files.map(|f| (f.name.to_string_lossy().to_lowercase(), !f.placeholder.is_some_and(|p| p.partial))).collect();
            self.dirs.insert(dir.to_owned(), files);
        }
        Ok(self.dirs[dir].get(&name.to_string_lossy().to_lowercase()).copied())
    }
}

/// The item counts when its folder is deleted: not so what Windows and macOS put there by themselves.
pub(super) fn counts(e: &Entry) -> bool {
    e.is_dir || !crate::blocklist::is_harmless(e.path.rsplit('/').next().unwrap_or(""))
}

/// Where Windows keeps a deleted file that a program still has open.
fn is_deleted_place(at: &Path) -> bool {
    at.to_string_lossy().to_lowercase().contains(r"\$extend\$deleted\")
}

/// The item `inside` ("a/b.txt") of the folder `dir`.
fn below(dir: &Path, inside: &str) -> PathBuf {
    inside.split('/').fold(dir.to_owned(), |p, n| p.join(n))
}

/// `at` is in the folder `dir`. (Windows gives one path in two forms.)
fn is_below(at: &Path, dir: &Path) -> bool {
    let plain = |p: &Path| crate::names::plain_path(&p.to_string_lossy());
    plain(at).starts_with(&format!("{}\\", plain(dir)))
}

/// So long a version that came back and was deleted in the same moment counts as one that nobody has seen, when it does not come
/// back again before.
const UNSEEN_WAIT: Duration = Duration::from_secs(600);

impl Core {
    /// `told`: the NTFS id that Windows named with the change, when the store does not know it.
    fn what_became_of(&self, known: &crate::store::Item, told: Option<i64>) -> anyhow::Result<Left> {
        let (rel, id) = (&known.e.path, &known.e.id);
        let reach = || -> anyhow::Result<()> {
            // (Another folder at the same path, or a drive that was taken out, says nothing about the item.)
            let root = root_identity(&self.root).with_context(|| format!("{rel}: not deleted or replaced on the server while {} can't be reached", self.root.display()))?;
            ensure!(self.st().meta("root")?.is_none_or(|r| r == root), "{rel}: not deleted or replaced on the server: {} is another folder now", self.root.display());
            Ok(())
        };
        reach()?;
        let expected = self.now_here(known);
        if has_id(&expected, id) {
            return Ok(Left::Here(expected));
        }
        // No NTFS id is known, or its file is no more what it was.
        let mut look = known.local_id.is_none() && told.is_none();
        for local_id in known.local_id.into_iter().chain(told) {
            let Some(at) = path_of_id(&self.root, local_id).with_context(|| format!("{rel}: where it is now can't be read"))? else { continue };
            match crate::names::place(&self.root.to_string_lossy(), "", &at.to_string_lossy()) {
                Place::InRoot | Place::Same => {
                    if has_id(&at, id) {
                        return Ok(Left::Here(canonical_path(&at)?));
                    }
                    // (Deleted, and still open in a program; or by now it is another item of the server.)
                    look = true;
                }
                p => {
                    // (Where Windows keeps a deleted file that a program still has open.)
                    if is_deleted_place(&at) {
                        continue;
                    }
                    return Ok(Left::Outside { at: canonical_path(&at).unwrap_or(at), binned: p == Place::RecycleBin });
                }
            }
        }
        // Every placeholder here is asked.
        if look {
            if let Some(at) = self.find_on_disk(&HashSet::from([id.as_str()]))?.into_iter().next() {
                return Ok(Left::Here(at.1));
            }
        }
        reach()?;
        Ok(Left::Deleted)
    }

    /// The items with these ids that are anywhere in the Cloud Sync folder: (id, place). Err: not all of it could be read.
    fn find_on_disk(&self, ids: &HashSet<&str>) -> anyhow::Result<Vec<(String, PathBuf)>> {
        let last = || locked(&self.renames).last;
        let (before, mut out, mut todo) = (last(), Vec::new(), vec![self.root.clone()]);
        while let Some(dir) = todo.pop() {
            ensure!(!self.dav.is_stopped(), "Cloud Sync is stopping");
            let found = match crate::listing::read(&dir) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir != self.root => continue,
                Err(e) => return Err(e).with_context(|| format!("{}: its content can't be read", dir.display())),
            };
            let rel = self.source_rel(&dir).unwrap_or_default();
            let rows: HashMap<i64, String> = self.st().children(&rel)?.into_iter().filter_map(|i| Some((i.local_id?, i.e.id))).collect();
            for f in found.iter().filter(|f| !f.is_link) {
                let path = dir.join(&f.name);
                // (What the store knows by its NTFS id need not be opened, as long as it is none of these.)
                if f.placeholder.is_some() && rows.get(&f.local_id).is_none_or(|id| ids.contains(id.as_str())) {
                    let info = open_placeholder(&path).and_then(|p| p.info().map_err(std::io::Error::other));
                    match info {
                        Ok(info) => {
                            if let Some(id) = info.map(|i| String::from_utf8_lossy(i.blob()).into_owned()).filter(|id| ids.contains(id.as_str())) {
                                out.push((id, path.clone()));
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e).with_context(|| format!("{}: can't be looked at", path.display())),
                    }
                }
                if f.is_filled_dir() {
                    todo.push(path);
                }
            }
        }
        ensure!(before == last(), "something was renamed while the folder was looked through");
        Ok(out)
    }

    /// A file that the server has in the folder `rel` (`tree`: with everything in it) and that is not complete in the folder `at`,
    /// which is that folder, outside of Cloud Sync.
    pub(super) fn not_whole_in(&self, at: &Path, rel: &str, tree: &[Entry]) -> anyhow::Result<Option<String>> {
        let mut wholes = Wholes::default();
        for e in tree.iter().filter(|e| !e.is_dir) {
            let Some(inside) = e.path.strip_prefix(rel).and_then(|p| p.strip_prefix('/')).filter(|_| counts(e)) else { continue };
            if wholes.is_whole(&below(at, inside))? != Some(true) {
                logf!("{rel}: it is outside of Cloud Sync now ({}), and {inside} is not on this disk", at.display());
                return Ok(Some(e.path.clone()));
            }
        }
        Ok(None)
    }

    /// Nothing says where this file went (`Core::lost_track`).
    fn lost_track_of(&self, known: &crate::store::Item) -> bool {
        known.local_id.is_none() && locked(&self.lost_track).contains(&known.e.id)
    }

    /// May the item be deleted on the server? `told`: see `what_became_of`. `tree`: for a folder, everything that the server has
    /// in it (`folder_delete_refusal` has made sure that this PC knows all of it).
    ///
    /// Err: not known now; the change is looked at again.
    pub(super) fn may_delete(&self, known: &crate::store::Item, told: Option<i64>, tree: &[Entry]) -> anyhow::Result<Verdict> {
        let rel = known.e.path.as_str();
        ensure!(!rel.is_empty() && !known.e.id.is_empty(), "never delete the account root");
        let left = self.what_became_of(known, told)?;
        if let Left::Here(at) = &left {
            // A file with a name of the block list is a helper that a program left: it does not count, when it needs nothing from
            // the server.
            let helper = !known.e.is_dir && self.rel_of(at).is_ok_and(|r| self.blocks().is_listed(&r, false)) && is_whole(at)? == Some(true);
            if !helper {
                return Ok(Verdict::Here(at.clone()));
            }
        }
        let unseen = |id: &str| locked(&self.unseen).get(id).is_some_and(|t| t.elapsed() < UNSEEN_WAIT);
        if !known.e.is_dir {
            if known.e.etag.is_empty() || unseen(&known.e.id) {
                // E.g. right after a conflict: the server's version was never on this PC.
                return Ok(Verdict::Refused(Refused::Changed));
            }
            if left == Left::Deleted && told.is_none() && self.lost_track_of(known) {
                return Ok(Verdict::Refused(Refused::Untraced));
            }
            if let Left::Outside { at, .. } = &left {
                if is_whole(at)? == Some(false) {
                    logf!("{rel}: it is outside of Cloud Sync now ({}), and not all of it is on this disk", at.display());
                    return Ok(Verdict::Refused(Refused::NotWhole));
                }
            }
            return Ok(Verdict::May(MayDelete { if_match: Some(known.e.etag.clone()) }));
        }
        if let Some(e) = tree.iter().find(|e| !e.is_dir && unseen(&e.id)) {
            return Ok(Verdict::Refused(Refused::NotKnown(e.path.clone())));
        }
        // Is anything in it still wanted here? What waits behind this delete can't be done before it.
        let there: HashSet<&str> = tree.iter().map(|e| e.id.as_str()).filter(|id| *id != known.e.id).collect();
        if let Some(s) = locked(&self.renames).all.values().find(|s| there.contains(s.id.as_str())) {
            return Ok(Verdict::Refused(Refused::Needed(self.rel_of(&s.target).unwrap_or_default())));
        }
        let rows = self.st().tree(rel)?;
        // (Where the folder itself is, outside.)
        let own = match &left {
            Left::Outside { at, .. } => Some(at.as_path()),
            _ => None,
        };
        let mut look = HashSet::new();
        for r in rows.iter().filter(|r| r.e.path != rel && there.contains(r.e.id.as_str())) {
            match r.local_id {
                Some(l) => {
                    let Some(at) = path_of_id(&self.root, l)? else {
                        look.insert(r.e.id.as_str()); // (or it has come back since, as another file)
                        continue;
                    };
                    if matches!(crate::names::place(&self.root.to_string_lossy(), "", &at.to_string_lossy()), Place::InRoot | Place::Same) {
                        if has_id(&at, &r.e.id) {
                            return Ok(Verdict::Refused(Refused::Needed(self.rel_of(&canonical_path(&at)?).unwrap_or_default())));
                        }
                        look.insert(r.e.id.as_str());
                        continue;
                    }
                    // It left the folder before that was deleted, to a place outside. Nobody told, when Cloud Sync was closed.
                    //
                    // Before, only what is in the Cloud Sync folder was asked for here. A file that was only in the cloud, and had
                    // been moved out, was deleted with the folder that it came from: its only copy.
                    if is_deleted_place(&at) || own.is_some_and(|own| is_below(&at, own)) {
                        continue; // (went with the folder: see below)
                    }
                    let whole = if r.e.is_dir { self.not_whole_in(&at, &r.e.path, tree)?.is_none() } else { is_whole(&at)? != Some(false) };
                    if !whole {
                        logf!("{}: it left {rel} before that was deleted ({}), and not all of it is on this disk", r.e.path, at.display());
                        return Ok(Verdict::Refused(Refused::NotWhole));
                    }
                }
                // Also in a folder that counts as never opened. Its rows can be new ones: they go when a delete of it is refused.
                //
                // Before, nobody looked for these. When Windows told of the delete a second time, the folder went on the server
                // with what had been moved out of it here, and was only in the cloud.
                None => drop(look.insert(r.e.id.as_str())),
            }
        }
        if !look.is_empty() {
            if let Some((_, at)) = self.find_on_disk(&look)?.into_iter().next() {
                return Ok(Verdict::Refused(Refused::Needed(self.rel_of(&at).unwrap_or_default())));
            }
        }
        // One of which nothing says where it went has to be in the folder where that is now.
        let mut wholes = Wholes::default();
        for r in rows.iter().filter(|r| there.contains(r.e.id.as_str()) && self.lost_track_of(r)) {
            let inside = r.e.path.strip_prefix(rel).unwrap_or_default().trim_start_matches('/');
            let with_it = match own {
                Some(own) => wholes.is_whole(&below(own, inside))?.is_some(),
                None => false,
            };
            if !with_it {
                logf!("{}: nothing says where it went; {rel} is kept on the server", r.e.path);
                return Ok(Verdict::Refused(Refused::Untraced));
            }
        }
        // (One that the user put into the Recycle Bin is deleted, whatever it held. One that is in another place now is to be used
        // there.)
        if let Left::Outside { at, binned: false } = &left {
            if self.not_whole_in(at, rel, tree)?.is_some() {
                return Ok(Verdict::Refused(Refused::NotWhole));
            }
        }
        Ok(Verdict::May(MayDelete { if_match: None }))
    }

    /// Which version of the server the file at `path` may replace. `blob`: the id that its placeholder carries (None: it is no
    /// placeholder). None: no version, it goes up as a new file, or beside the server's. Err: not known now.
    pub(super) fn may_replace(&self, path: &Path, blob: Option<&[u8]>, known: Option<&crate::store::Item>) -> anyhow::Result<Option<MayReplace>> {
        let Some(k) = known.filter(|k| !k.e.is_dir) else { return Ok(None) };
        let Some(etag) = dav::based_on(blob, Some(&k.e)) else { return Ok(None) };
        let may = Some(MayReplace { etag });
        if blob.is_some() {
            return Ok(may); // it is that very file
        }
        // A new file with its name. Where is the one that the server has, and does it need the content there?
        let at = match self.what_became_of(k, None)? {
            Left::Deleted if self.lost_track_of(k) => {
                logf!("{}: nothing says where the old version went; the new one goes beside it", k.e.path);
                return Ok(None);
            }
            Left::Deleted => return Ok(may),
            Left::Here(at) if path_key(&at) == path_key(path) => return Ok(may), // (put in its place just now: looked at again)
            Left::Here(at) => {
                let helper = self.rel_of(&at).is_ok_and(|r| self.blocks().is_listed(&r, false));
                ensure!(helper, "{}: the item of the server that was here is {} now", k.e.path, at.display());
                at
            }
            Left::Outside { at, .. } => at,
        };
        if is_whole(&at)? == Some(false) {
            logf!("{}: the old version is only on the server, and {} needs it; the new one goes beside it", k.e.path, at.display());
            return Ok(None);
        }
        Ok(may)
    }

    /// The conflict copy that this PC made itself: it may be replaced as long as the server has it as this PC stored it, for the
    /// same file here, and against the same version of the server.
    pub(super) fn may_replace_copy(&self, note: &CopyNote, file: i64, there: &Entry, against: &Entry) -> Option<MayReplace> {
        let ours = note.file == file && !there.etag.is_empty() && note.etag.as_ref() == Some(&there.etag) && note.against == against.etag;
        ours.then(|| MayReplace { etag: there.etag.clone() })
    }
}
