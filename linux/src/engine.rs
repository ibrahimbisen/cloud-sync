//! One sync pass: list the server, scan the folder, plan (plan.rs), carry out the actions.
//! Every action re-checks the file it touches right before it changes anything, so an edit made
//! while a pass runs is picked up by the next pass instead of being overwritten.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context};

use crate::{
    blocklist::Blocklist,
    dav::{Dav, DavError, Entry},
    plan::{self, Action, Local, Remote, Synced},
    state::State,
};

/// Our partial downloads, next to their target. Never synced; left-overs are removed.
const TEMP_PREFIX: &str = ".cloudsync-";
const TEMP_SUFFIX: &str = ".part";
/// List every server folder at least this often, even when Nextcloud says nothing changed.
const FULL_LIST_EVERY: Duration = Duration::from_secs(30 * 60);

pub fn is_temp_name(name: &str) -> bool {
    name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX)
}

/// Does a file-system event call for a new pass? Not when everything it names is our own partial download, a
/// name the skip list keeps out of the sync (`.git`, `node_modules`… can change all the time), or not UTF-8
/// (the scan does not see those). Otherwise a build running in a skipped folder would start a pass every 2 s.
pub fn event_matters(folder: &Path, bl: &Blocklist, paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return true;
    }
    paths.iter().any(|p| {
        let Ok(rel) = p.strip_prefix(folder) else { return true };
        let Some(rel) = rel.to_str() else { return false };
        let name_is_ours = p.file_name().and_then(|n| n.to_str()).is_some_and(is_temp_name);
        !(name_is_ours || bl.is_blocked(rel, p.is_dir()))
    })
}

#[derive(Default, Debug, Clone)]
pub struct Report {
    pub uploaded: usize,
    pub downloaded: usize,
    pub deleted_local: usize,
    pub deleted_remote: usize,
    pub conflicts: usize,
    pub folders: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

impl Report {
    pub fn changes(&self) -> usize {
        self.uploaded + self.downloaded + self.deleted_local + self.deleted_remote + self.conflicts + self.folders
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} uploaded, {} downloaded, {} deleted here, {} deleted on the server, {} conflicts, {} folders created",
            self.uploaded, self.downloaded, self.deleted_local, self.deleted_remote, self.conflicts, self.folders
        )?;
        if self.skipped > 0 {
            write!(f, ", {} skipped", self.skipped)?;
        }
        if !self.errors.is_empty() {
            write!(f, ", {} errors", self.errors.len())?;
        }
        Ok(())
    }
}

#[derive(Default, Clone, Copy)]
pub struct Options {
    /// Carry out deletions even when there are suspiciously many.
    pub allow_mass_delete: bool,
}

pub struct Engine {
    pub root: PathBuf,
    dav: Dav,
    db: State,
    bl: Blocklist,
    temp_counter: u64,
}

fn mtime_ns(md: &fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn local_of(md: &fs::Metadata) -> Local {
    Local { is_dir: md.is_dir(), size: if md.is_dir() { 0 } else { md.len() }, mtime_ns: mtime_ns(md) }
}

fn remote_of(e: &Entry) -> Remote {
    Remote { is_dir: e.is_dir, etag: e.etag.clone(), size: e.size, mtime: e.mtime }
}

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn parent_of(rel: &str) -> &str {
    rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("")
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

/// Is the path `k` out of this pass because the content of the folder `dir` is not known (or, with `itself`, `dir`
/// too)? Everything is below the top folder (""): its prefix is not "/", which no path starts with.
pub fn hides(dir: &str, itself: bool, k: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    (itself && k == dir) || k.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

/// What a scan of the local folder found.
pub struct Scan {
    pub items: BTreeMap<String, Local>,
    /// Paths whose contents are unknown (unreadable folders) or that are not synced (symbolic links,
    /// sockets…): nothing at or below them is touched in this pass.
    pub opaque: Vec<(String, bool)>,
}

impl Engine {
    /// `pairing` identifies the server account and folder; state saved for another pairing is dropped
    /// (it says nothing about this folder, and using it could delete files).
    pub fn new(root: PathBuf, dav: Dav, mut db: State, bl: Blocklist, pairing: &str) -> anyhow::Result<Engine> {
        if db.meta("pairing").as_deref() != Some(pairing) {
            db.clear()?;
            db.set_meta("pairing", pairing);
        }
        if db.meta("blocklist").as_deref() != Some(bl.signature().as_str()) {
            db.save_remote_cache(&BTreeMap::new())?; // list everything again under the new rules
            db.set_meta("blocklist", &bl.signature());
        }
        Ok(Engine { root, dav, db, bl, temp_counter: 0 })
    }

    /// Another skip list for the passes from now on (the file was edited while `cloudsync run` runs). As at start:
    /// with new rules everything is listed again.
    pub fn set_blocklist(&mut self, bl: Blocklist) -> anyhow::Result<()> {
        if self.db.meta("blocklist").as_deref() != Some(bl.signature().as_str()) {
            self.db.save_remote_cache(&BTreeMap::new())?;
            self.db.set_meta("blocklist", &bl.signature());
        }
        self.bl = bl;
        Ok(())
    }

    pub fn state(&self) -> &State {
        &self.db
    }

    fn abs(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(part);
        }
        p
    }

    // MARK: Scanning

    pub fn scan_local(&self) -> anyhow::Result<Scan> {
        let mut scan = Scan { items: BTreeMap::new(), opaque: Vec::new() };
        // The root must be readable: an error here must not look like "everything was deleted".
        let entries = fs::read_dir(&self.root).with_context(|| format!("reading {}", self.root.display()))?;
        let mut stack: Vec<(String, fs::ReadDir)> = vec![(String::new(), entries)];
        while let Some((dir, mut it)) = stack.pop() {
            let mut subdirs = Vec::new();
            for ent in it.by_ref() {
                let ent = match ent {
                    Ok(ent) => ent,
                    // The rest of the top folder is not known: as for a top folder that cannot be opened, the pass
                    // ends. (It was noted as "unknown below ''", which covered nothing: what was not read yet
                    // looked deleted here and was deleted on the server.)
                    Err(e) if dir.is_empty() => return Err(e).with_context(|| format!("reading {}", self.root.display())),
                    Err(_) => {
                        scan.opaque.push((dir.clone(), false));
                        break;
                    }
                };
                let Some(name) = ent.file_name().to_str().map(str::to_string) else {
                    eprintln!("skipping a name that is not UTF-8 in {:?}", self.abs(&dir));
                    continue;
                };
                let rel = join(&dir, &name);
                let Ok(md) = fs::symlink_metadata(ent.path()) else {
                    scan.opaque.push((rel, true));
                    continue;
                };
                if md.is_file() && is_temp_name(&name) {
                    let _ = fs::remove_file(ent.path()); // a download that was interrupted
                    continue;
                }
                if !(md.is_file() || md.is_dir()) {
                    scan.opaque.push((rel, true)); // symbolic link, socket…: left alone
                    continue;
                }
                if self.bl.is_blocked(&rel, md.is_dir()) {
                    continue;
                }
                scan.items.insert(rel.clone(), local_of(&md));
                if md.is_dir() {
                    subdirs.push(rel);
                }
            }
            for sd in subdirs {
                match fs::read_dir(self.abs(&sd)) {
                    Ok(it) => stack.push((sd, it)),
                    Err(_) => scan.opaque.push((sd, false)),
                }
            }
        }
        Ok(scan)
    }

    /// The whole server tree (skipped items left out). Nextcloud folders whose ETag is unchanged
    /// since the last listing are taken from the cache instead of being listed again.
    ///
    /// A folder that cannot be listed (locked, forbidden, a server error of its own) does not end the pass: it is
    /// returned in the second list and the caller leaves everything below it alone (no download, no deletion).
    /// Before, one such folder made every pass fail, so nothing new from the server ever arrived.
    pub fn list_remote(&mut self) -> Result<(BTreeMap<String, (Remote, bool)>, Vec<(String, DavError)>), DavError> {
        let last_full = self.db.meta("last_full_list").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        // A clock that went back (age < 0) must not keep the cache for ever: then the full walk is due.
        let use_cache = (0..FULL_LIST_EVERY.as_secs() as i64).contains(&(now_secs() - last_full));
        let cache = if use_cache { self.db.remote_cache().unwrap_or_default() } else { BTreeMap::new() };
        let mut out: BTreeMap<String, (Remote, bool)> = BTreeMap::new();
        let mut failed: Vec<(String, DavError)> = Vec::new();
        let mut queue = vec![String::new()];
        while let Some(dir) = queue.pop() {
            // A Depth 1 answer always holds the folder itself. One with no entry of this folder (a proxy's empty
            // answer, hrefs that are not below this account's path, the listing of another folder) is not an empty
            // folder: taken as one, everything in the local folder looked deleted on the server and went to the trash.
            let answer = self.dav.propfind(&dir, 1).and_then(|l| {
                let prefix = format!("{dir}/");
                if l.iter().any(|e| dir.is_empty() || e.path == dir || e.path.starts_with(&prefix)) {
                    Ok(l)
                } else {
                    Err(DavError::Bad("the listing has no entry of this folder, not even the folder itself".into()))
                }
            });
            let listing = match answer {
                Ok(l) => l,
                Err(e) if !dir.is_empty() && !self.server_down(&e) => {
                    failed.push((dir, e));
                    continue;
                }
                Err(e) => return Err(e),
            };
            for e in listing {
                let nc = e.fileid.is_some();
                if e.path == dir {
                    if dir.is_empty() {
                        out.insert(String::new(), (remote_of(&e), nc));
                    }
                    continue;
                }
                // Only items strictly inside `dir` (a server that spells the folder itself differently
                // must not make it list that folder forever).
                let inside = if dir.is_empty() { !e.path.is_empty() } else { e.path.starts_with(&format!("{dir}/")) };
                // A server file named like our partial downloads is never synced: the scan removes such names here,
                // which would have looked like a local deletion and deleted it on the server.
                let ours = !e.is_dir && is_temp_name(name_of(&e.path));
                if !inside || ours || out.contains_key(&e.path) || self.bl.is_blocked(&e.path, e.is_dir) {
                    continue;
                }
                if e.is_dir {
                    let cached = cache.get(&e.path);
                    let unchanged = nc && !e.etag.is_empty() && cached.is_some_and(|(c, cnc)| *cnc && c.is_dir && c.etag == e.etag);
                    if unchanged {
                        let prefix = format!("{}/", e.path);
                        for (k, v) in cache.range(prefix.clone()..).take_while(|(k, _)| k.starts_with(&prefix)) {
                            out.insert(k.clone(), v.clone());
                        }
                    } else {
                        queue.push(e.path.clone());
                    }
                }
                out.insert(e.path.clone(), (remote_of(&e), nc));
            }
        }
        if !use_cache {
            self.db.set_meta("last_full_list", &now_secs().to_string());
        }
        Ok((out, failed))
    }

    /// Does this error mean no request will work (so the pass should end)? A wrong password does. "Unreachable" also
    /// covers a 502-504 or a timeout on ONE file or folder, so the server is asked a cheap question (the root,
    /// Depth 0) to see whether it still answers.
    fn server_down(&self, e: &DavError) -> bool {
        match e {
            DavError::Unauthorized => true,
            DavError::Unreachable(_) => self.dav.stat("").is_err(),
            _ => false,
        }
    }

    // MARK: The pass

    pub fn sync_once(&mut self, opts: Options) -> anyhow::Result<Report> {
        let started = now_secs();
        let result = self.sync_inner(opts);
        let summary = match &result {
            Ok(r) if r.errors.is_empty() => format!("ok: {r}"),
            Ok(r) => format!("finished with errors: {r}; first: {}", r.errors[0]),
            Err(e) => format!("failed: {e:#}"),
        };
        self.db.set_meta("last_sync", &started.to_string());
        self.db.set_meta("last_result", &summary);
        if result.as_ref().is_ok_and(|r| r.errors.is_empty()) {
            self.db.set_meta("last_ok", &started.to_string());
        }
        result
    }

    fn sync_inner(&mut self, opts: Options) -> anyhow::Result<Report> {
        let synced = self.db.synced()?;
        if !self.root.is_dir() {
            if !synced.is_empty() {
                bail!(
                    "the folder {} is missing; not syncing (it would look like everything was deleted). \
                     Create or mount it, or run `cloudsync login` again to pick another folder",
                    self.root.display()
                );
            }
            fs::create_dir_all(&self.root)?;
        }

        let (remote_all, failed_listing) = self.list_remote()?;
        let scan = self.scan_local()?;

        let mut remote: BTreeMap<String, Remote> =
            remote_all.iter().filter(|(k, _)| !k.is_empty()).map(|(k, (r, _))| (k.clone(), r.clone())).collect();
        let mut local = scan.items;
        let mut synced_view = synced.clone();
        for (p, include_self) in &scan.opaque {
            local.retain(|k, _| !hides(p, *include_self, k));
            remote.retain(|k, _| !hides(p, *include_self, k));
            synced_view.retain(|k, _| !hides(p, *include_self, k));
        }
        // Folders the server would not list: what is below them is neither downloaded nor deleted this time.
        let mut listing_errors = Vec::new();
        for (d, e) in &failed_listing {
            local.retain(|k, _| !hides(d, false, k));
            remote.retain(|k, _| !hides(d, false, k));
            synced_view.retain(|k, _| !hides(d, false, k));
            listing_errors.push(format!("{d}: could not be listed, left alone this time: {e}"));
        }
        // Rows of items that are skipped now are dropped (plan: Forget); nothing is deleted for them.

        let mut actions = plan::plan(&local, &remote, &synced_view);
        // A folder the server deleted that stays here only for what is never synced (see DeleteLocal in `apply`):
        // nothing is left to do for it, in this pass or the next.
        actions.retain(|a| match a {
            Action::DeleteLocal(p) if local.get(p).is_some_and(|l| l.is_dir) => !matches!(self.survey(p), Ok((0, kept)) if kept > 0),
            _ => true,
        });
        let mut report = Report::default();
        report.errors.extend(listing_errors);
        let mut deletes_allowed = true;
        if let Some(why) = plan::mass_delete_reason(&actions, &synced_view, local.is_empty(), remote.is_empty()) {
            if !opts.allow_mass_delete {
                deletes_allowed = false;
                report.errors.push(format!(
                    "deletions held back: {why}. If that is what you want, run `cloudsync sync --allow-mass-delete`"
                ));
            }
        }

        let mut failed_dirs: HashSet<String> = HashSet::new();
        let mut unreachable_in_a_row = 0;
        for a in &actions {
            let p = a.path();
            if failed_dirs.iter().any(|d| p.starts_with(&format!("{d}/"))) {
                continue; // its folder could not be created
            }
            if !deletes_allowed && matches!(a, Action::DeleteLocal(_) | Action::DeleteRemote(_)) {
                continue;
            }
            let r = self.apply(a, local.get(p), remote.get(p), &remote, &mut report);
            if r.is_ok() {
                unreachable_in_a_row = 0;
            }
            if let Err(e) = r {
                if matches!(a, Action::MkdirLocal(_) | Action::MkcolRemote(_)) {
                    failed_dirs.insert(p.to_string());
                }
                // One file that always ends in a 502/504 or a timeout must not stop everything after it, on every
                // pass: only a server that does not answer at all (or 5 such failures in a row) ends the pass.
                let fatal = match e.downcast_ref::<DavError>() {
                    Some(d @ DavError::Unreachable(_)) => {
                        unreachable_in_a_row += 1;
                        unreachable_in_a_row >= 5 || self.server_down(d)
                    }
                    Some(d) => {
                        unreachable_in_a_row = 0;
                        d.is_fatal()
                    }
                    None => false,
                };
                // An item still in its trash backoff was reported when it failed: not again every pass.
                if e.downcast_ref::<crate::trash::InBackoff>().is_none() {
                    report.errors.push(format!("{p}: {e:#}"));
                }
                if fatal {
                    break;
                }
            }
        }
        // A folder that failed is not cached either: the next pass lists it again instead of trusting an old ETag.
        // Nor are the folders above it. A folder with the ETag of the saved list is not listed again: what is in
        // it comes from that list. Before, the folders above kept their ETag, and the saved list had them without
        // the folder that failed: at the next pass that folder looked deleted on the server, and its local copy went
        // to the trash. (What else is in the folders above stays in the list.)
        let mut cache = remote_all;
        for (d, _) in &failed_listing {
            let prefix = format!("{d}/");
            cache.retain(|k, _| k != d && !k.starts_with(&prefix));
            let mut above = parent_of(d);
            while !above.is_empty() {
                cache.remove(above);
                above = parent_of(above);
            }
        }
        self.db.save_remote_cache(&cache)?;
        Ok(report)
    }

    fn apply(
        &mut self,
        a: &Action,
        l: Option<&Local>,
        r: Option<&Remote>,
        remote: &BTreeMap<String, Remote>,
        rep: &mut Report,
    ) -> anyhow::Result<()> {
        match a {
            Action::Download(p) => {
                let r = r.ok_or_else(|| anyhow!("not on the server"))?;
                self.download(p, r, l)?;
                rep.downloaded += 1;
            }
            Action::Upload(p) => {
                let l = l.ok_or_else(|| anyhow!("not in the folder"))?;
                match self.upload(p, l, r.map(|r| r.etag.as_str())) {
                    Err(e) if matches!(e.downcast_ref::<DavError>(), Some(DavError::Precondition)) => {
                        // Changed on the server since it was listed: keep both.
                        let cur = remote_of(&self.dav.stat(p)?);
                        self.conflict(p, l, &cur, remote)?;
                        rep.conflicts += 1;
                    }
                    other => {
                        other?;
                        rep.uploaded += 1;
                    }
                }
            }
            Action::MkdirLocal(p) => {
                let r = r.ok_or_else(|| anyhow!("not on the server"))?;
                let path = self.abs(p);
                match fs::symlink_metadata(&path) {
                    Ok(md) if md.is_dir() => {}
                    Ok(_) => bail!("a file is in the way"),
                    Err(_) => fs::create_dir_all(&path)?,
                }
                self.db.set_synced(p, &Synced { is_dir: true, etag: r.etag.clone(), size: 0, mtime_ns: 0 })?;
                rep.folders += 1;
            }
            Action::MkcolRemote(p) => {
                match self.dav.mkcol(p) {
                    Ok(()) => {}
                    Err(DavError::Exists) if self.dav.stat(p).is_ok_and(|e| e.is_dir) => {}
                    Err(e) => return Err(e.into()),
                }
                self.db.set_synced(p, &Synced { is_dir: true, etag: String::new(), size: 0, mtime_ns: 0 })?;
                rep.folders += 1;
            }
            Action::DeleteLocal(p) => {
                let l = l.ok_or_else(|| anyhow!("not in the folder"))?;
                let path = self.abs(p);
                if !l.is_dir {
                    let now = fs::symlink_metadata(&path).map(|m| local_of(&m)).ok();
                    if now.as_ref() != Some(l) {
                        bail!("changed while syncing; will look again");
                    }
                }
                if l.is_dir {
                    // The pass may have run for minutes since the scan: a file saved into the folder meanwhile
                    // must not go to the trash with it.
                    if let Some(what) = self.unsynced_below(p)? {
                        bail!("{what} is new or changed in the folder since the scan; kept, will look again");
                    }
                    // What is never synced (skip list: .git, node_modules, build…; links; names that are not UTF-8)
                    // was never on the server, so the server's deletion says nothing about it. Before, it went to
                    // the trash with the folder (also when another device only renamed the folder). Now only the
                    // synced items go; the folder stays for the rest, with its row, so it is not created on the
                    // server again.
                    let (_, kept) = self.survey(p)?;
                    if kept > 0 {
                        let n = self.trash_synced_below(p)?;
                        if n > 0 {
                            eprintln!("{p}: deleted on the server; {n} synced item(s) moved to the trash, {kept} never-synced item(s) kept in the folder");
                            rep.deleted_local += 1;
                        }
                        return Ok(());
                    }
                }
                crate::trash::trash(&path)?;
                self.db.forget_tree(p)?;
                rep.deleted_local += 1;
            }
            Action::DeleteRemote(p) => {
                let r = r.ok_or_else(|| anyhow!("not on the server"))?;
                if r.is_dir {
                    self.delete_remote_folder(p)?;
                } else {
                    match self.dav.delete(p, Some(&r.etag)) {
                        Ok(()) | Err(DavError::NotFound) => {}
                        Err(DavError::Precondition) => bail!("changed on the server meanwhile; will look again"),
                        Err(e) => return Err(e.into()),
                    }
                }
                self.db.forget_tree(p)?;
                rep.deleted_remote += 1;
            }
            Action::Conflict(p) => {
                let (l, r) = (l.ok_or_else(|| anyhow!("not in the folder"))?, r.ok_or_else(|| anyhow!("not on the server"))?);
                if self.conflict(p, l, r, remote)? {
                    rep.conflicts += 1;
                }
            }
            Action::Record(p) => {
                let r = r.ok_or_else(|| anyhow!("not on the server"))?;
                self.db.set_synced(p, &Synced { is_dir: true, etag: r.etag.clone(), size: 0, mtime_ns: 0 })?;
            }
            Action::Forget(p) => self.db.forget(p)?,
            Action::Skip(p, why) => {
                eprintln!("skipped {p}: {why}");
                rep.skipped += 1;
            }
        }
        Ok(())
    }

    /// The first item below the local folder `p` that is not as the last sync left it (new, or a file whose size or
    /// time differs), or None. Skipped names (skip list, partial downloads, links) are not looked at, as in the scan.
    pub fn unsynced_below(&self, p: &str) -> anyhow::Result<Option<String>> {
        let rows = self.db.synced_below(p)?;
        let mut stack = vec![p.to_string()];
        while let Some(dir) = stack.pop() {
            let rd = match fs::read_dir(self.abs(&dir)) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("reading {dir}")),
            };
            for ent in rd {
                let ent = ent?;
                let Some(name) = ent.file_name().to_str().map(str::to_string) else { continue };
                let rel = join(&dir, &name);
                let Ok(md) = fs::symlink_metadata(ent.path()) else { continue };
                if !(md.is_file() || md.is_dir()) || (md.is_file() && is_temp_name(&name)) || self.bl.is_blocked(&rel, md.is_dir()) {
                    continue;
                }
                match rows.get(&rel) {
                    None => return Ok(Some(rel)),
                    Some(s) if plan::local_changed(&local_of(&md), s) => return Ok(Some(rel)),
                    Some(_) => {}
                }
                if md.is_dir() {
                    stack.push(rel);
                }
            }
        }
        Ok(None)
    }

    /// What is directly in the local folder `dir`: the synced kind (files and folders the scan takes; partial
    /// downloads are left out) and how many of the never-synced kind (skip list, links, sockets, names that are not
    /// UTF-8, entries that cannot be read).
    fn entries(&self, dir: &str) -> std::io::Result<(Vec<(String, bool)>, usize)> {
        let (mut synced, mut kept) = (Vec::new(), 0);
        for ent in fs::read_dir(self.abs(dir))? {
            let Ok(ent) = ent else {
                kept += 1;
                continue;
            };
            let Some(name) = ent.file_name().to_str().map(str::to_string) else {
                kept += 1;
                continue;
            };
            let rel = join(dir, &name);
            match fs::symlink_metadata(ent.path()) {
                Ok(md) if md.is_file() && is_temp_name(&name) => {}
                Ok(md) if (md.is_file() || md.is_dir()) && !self.bl.is_blocked(&rel, md.is_dir()) => synced.push((rel, md.is_dir())),
                _ => kept += 1,
            }
        }
        Ok((synced, kept))
    }

    /// For a local folder the server deleted: (how many items `trash_synced_below` would move to the trash, how
    /// many never-synced items are below it). A sub-folder without never-synced items counts as one item to trash;
    /// one that cannot be read counts as never synced (what is in it is unknown).
    fn survey(&self, dir: &str) -> std::io::Result<(usize, usize)> {
        let (synced, mut kept) = self.entries(dir)?;
        let mut trash = 0;
        for (rel, is_dir) in synced {
            if !is_dir {
                trash += 1;
                continue;
            }
            match self.survey(&rel) {
                Ok((_, 0)) => trash += 1,
                Ok((t, k)) => {
                    trash += t;
                    kept += k;
                }
                Err(_) => kept += 1,
            }
        }
        Ok((trash, kept))
    }

    /// Moves the synced items below the local folder `dir` to the trash and leaves the never-synced ones (and the
    /// folders they are in) where they are. Rows of what went are forgotten; the rows of the folders that stay are
    /// kept. Returns how many items were moved.
    fn trash_synced_below(&self, dir: &str) -> anyhow::Result<usize> {
        let (synced, _) = self.entries(dir)?;
        let mut n = 0;
        for (rel, is_dir) in synced {
            match if is_dir { self.survey(&rel) } else { Ok((1, 0)) } {
                Ok((_, 0)) => {
                    crate::trash::trash(&self.abs(&rel))?;
                    self.db.forget_tree(&rel)?;
                    n += 1;
                }
                Ok(_) => n += self.trash_synced_below(&rel)?,
                Err(_) => {} // a folder that cannot be read stays as it is
            }
        }
        Ok(n)
    }

    /// A folder deleted here. No If-Match (Nextcloud answers 412 to any If-Match on a folder): instead the
    /// server's tree is listed level by level right before the DELETE, and the folder is deleted only if
    /// every item in it is known here as it is. Otherwise the deletion is refused: the folder stays on
    /// the server, its rows are dropped so the next pass downloads it again, and the reason is reported.
    fn delete_remote_folder(&mut self, p: &str) -> anyhow::Result<()> {
        let tree = match self.dav.list_tree(p) {
            Err(DavError::NotFound) => return Ok(()), // already gone
            Err(e) => return Err(e.into()),
            Ok(t) => t,
        };
        let why = match tree {
            None => Some("it changed on the server while it was listed, or is too big to check".to_string()),
            Some(tree) => plan::unknown_below(&tree, p, &self.db.synced_below(p)?)
                .map(|u| format!("the server has an item in it this machine doesn't have as it is: {u}")),
        };
        let why = match why {
            Some(w) => w,
            None => match self.dav.delete(p, None) {
                Ok(()) | Err(DavError::NotFound) => return Ok(()),
                Err(DavError::Precondition) => "the server answered 412".to_string(),
                Err(e) => return Err(e.into()),
            },
        };
        self.db.forget_tree(p)?;
        bail!("deletion refused, folder kept on the server ({why}); it comes back here on the next pass")
    }

    // MARK: Transfers

    fn temp_path(&mut self, rel: &str) -> PathBuf {
        self.temp_counter += 1;
        let dir = self.abs(parent_of(rel));
        dir.join(format!("{TEMP_PREFIX}{}-{}{TEMP_SUFFIX}", std::process::id(), self.temp_counter))
    }

    /// Downloads into a temporary file next to the target. Returns (temp path, ETag).
    fn fetch(&mut self, rel: &str, r: &Remote) -> anyhow::Result<(PathBuf, String)> {
        let parent = self.abs(parent_of(rel));
        fs::create_dir_all(&parent)?;
        let tmp = self.temp_path(rel);
        let res = (|| -> anyhow::Result<String> {
            let mut f = File::create(&tmp)?;
            let etag = self.dav.get(rel, &mut f)?;
            if r.mtime > 0 {
                let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(r.mtime as u64));
            }
            f.sync_all()?;
            Ok(if etag.is_empty() { r.etag.clone() } else { etag })
        })();
        match res {
            Ok(etag) => Ok((tmp, etag)),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// Puts a fetched file in place, if the local file is still as it was planned (`expect`).
    /// The new file keeps the permissions of the file it replaces (`perms`, or else the file at the target):
    /// without that, a script that is edited on another machine would lose its executable bit here.
    fn install(&mut self, rel: &str, tmp: &Path, etag: &str, expect: Option<&Local>, perms: Option<fs::Permissions>) -> anyhow::Result<()> {
        let path = self.abs(rel);
        let md = fs::symlink_metadata(&path).ok();
        let now = md.as_ref().map(local_of);
        if now.as_ref() != expect {
            let _ = fs::remove_file(tmp);
            bail!("changed in the folder while downloading; will look again");
        }
        let perms = perms.or_else(|| md.filter(|m| m.is_file()).map(|m| m.permissions()));
        if let Some(p) = perms {
            let _ = fs::set_permissions(tmp, p);
        }
        // Size and time of the file as it was downloaded, read before it gets its name. Read after, they could be
        // those of an edit made right then: the row then said "as synced", and that edit was never uploaded.
        let md = fs::metadata(tmp)?;
        fs::rename(tmp, &path)?;
        self.db.set_synced(rel, &Synced { is_dir: false, etag: etag.to_string(), size: md.len(), mtime_ns: mtime_ns(&md) })?;
        Ok(())
    }

    fn download(&mut self, rel: &str, r: &Remote, expect: Option<&Local>) -> anyhow::Result<()> {
        let (tmp, etag) = self.fetch(rel, r)?;
        self.install(rel, &tmp, &etag, expect, None)
    }

    /// `if_match` = the server ETag this upload replaces; None = the file must be new on the server.
    fn upload(&mut self, rel: &str, l: &Local, if_match: Option<&str>) -> anyhow::Result<()> {
        let path = self.abs(rel);
        let mut f = File::open(&path)?;
        let before = local_of(&f.metadata()?);
        if &before != l {
            bail!("changed while syncing; will look again");
        }
        let mtime = before.mtime_ns.div_euclid(1_000_000_000);
        let mut etag = self.dav.put(rel, &mut f, before.size, mtime, if_match)?;
        if etag.is_empty() {
            etag = self.dav.stat(rel)?.etag;
        }
        // If the file changed during the upload, the row keeps the old size/time: the next pass sends it again.
        self.db.set_synced(rel, &Synced { is_dir: false, etag, size: before.size, mtime_ns: before.mtime_ns })?;
        Ok(())
    }

    /// A file that may differ on both sides. Same content: just remember it. Different: the server's
    /// version takes the name, this machine's version is renamed "name (conflict DATE).ext" and uploaded.
    /// Returns true if a conflict copy was made.
    fn conflict(&mut self, rel: &str, l: &Local, r: &Remote, remote: &BTreeMap<String, Remote>) -> anyhow::Result<bool> {
        let path = self.abs(rel);
        if l.size == r.size && r.mtime > 0 && l.mtime_ns.div_euclid(1_000_000_000) == r.mtime {
            // Same size and time: the same file (e.g. both copies came from the same place).
            self.db.set_synced(rel, &Synced { is_dir: false, etag: r.etag.clone(), size: l.size, mtime_ns: l.mtime_ns })?;
            return Ok(false);
        }
        let (tmp, etag) = self.fetch(rel, r)?;
        if l.size == fs::metadata(&tmp)?.len() && same_content(&path, &tmp)? {
            let _ = fs::remove_file(&tmp);
            let now = fs::metadata(&path).map(|m| local_of(&m))?;
            if &now != l {
                bail!("changed while syncing; will look again");
            }
            self.db.set_synced(rel, &Synced { is_dir: false, etag, size: l.size, mtime_ns: l.mtime_ns })?;
            return Ok(false);
        }
        let copy = match self.free_conflict_name(rel, remote) {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let now = fs::symlink_metadata(&path).map(|m| local_of(&m)).ok();
        if now.as_ref() != Some(l) {
            let _ = fs::remove_file(&tmp);
            bail!("changed while syncing; will look again");
        }
        let perms = fs::metadata(&path).ok().map(|m| m.permissions());
        fs::rename(&path, self.abs(&copy))?;
        eprintln!("conflict: {rel} changed on both sides; this machine's version is now {copy}");
        self.install(rel, &tmp, &etag, None, perms)?;
        // Upload the copy now; if that fails, the next pass uploads it as a new file.
        let md = fs::metadata(self.abs(&copy))?;
        if let Err(e) = self.upload(&copy, &local_of(&md), None) {
            eprintln!("{copy}: will upload later: {e:#}");
        }
        Ok(true)
    }

    fn free_conflict_name(&self, rel: &str, remote: &BTreeMap<String, Remote>) -> anyhow::Result<String> {
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        for n in 1..=50 {
            let c = join(parent_of(rel), &plan::conflict_name(name_of(rel), n, &date));
            if fs::symlink_metadata(self.abs(&c)).is_err() && !remote.contains_key(&c) {
                match self.dav.stat(&c) {
                    Err(DavError::NotFound) => return Ok(c),
                    Err(e) => return Err(e.into()),
                    Ok(_) => {}
                }
            }
        }
        bail!("no free name for a conflict copy")
    }
}

fn same_content(a: &Path, b: &Path) -> anyhow::Result<bool> {
    use std::io::Read;
    let (mut fa, mut fb) = (File::open(a)?, File::open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 256 * 1024], vec![0u8; 256 * 1024]);
    loop {
        let na = read_full(&mut fa, &mut ba)?;
        let nb = read_full(&mut fb, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
    fn read_full(f: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            match f.read(&mut buf[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_of_unknown_content_hides_all_below_it_also_the_top_folder() {
        assert!(hides("a", false, "a/b.txt") && hides("a", false, "a/b/c"));
        assert!(!hides("a", false, "a") && hides("a", true, "a"));
        assert!(!hides("a", true, "ab") && !hides("a", false, "a.txt") && !hides("a/b", true, "a"));
        // The top folder: every path is below it.
        assert!(hides("", false, "a.txt") && hides("", false, "a/b") && hides("", true, "a"));
    }

    #[test]
    fn events_in_skipped_places_do_not_start_a_pass() {
        let f = Path::new("/home/u/CloudSync");
        let bl = Blocklist::defaults();
        let ev = |ps: &[&str]| event_matters(f, &bl, &ps.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert!(ev(&["/home/u/CloudSync/notes.txt"]));
        assert!(ev(&["/home/u/CloudSync/docs"]));
        assert!(ev(&[]));
        assert!(!ev(&["/home/u/CloudSync/proj/node_modules/x/index.js"]));
        assert!(!ev(&["/home/u/CloudSync/proj/.git/objects/ab/cd"]));
        assert!(!ev(&["/home/u/CloudSync/debug.log", "/home/u/CloudSync/a/.DS_Store"]));
        assert!(!ev(&["/home/u/CloudSync/a/.cloudsync-1-1.part"]));
        // A rename from our partial file to the real name is a change.
        assert!(ev(&["/home/u/CloudSync/a/.cloudsync-1-1.part", "/home/u/CloudSync/a/b.txt"]));
        // Outside the folder (should not happen): do not guess.
        assert!(ev(&["/elsewhere/x"]));
    }
}
