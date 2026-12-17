//! The sync decisions, without any I/O: a three-way compare of the local folder, the server and the
//! state of the last sync ("synced"), one path at a time.
//!
//! The safety rules:
//!  - Something missing on one side is only deleted on the other side when the state proves it was
//!    synced before and it is unchanged since. Without a state row (a first sync, a new file) a
//!    missing item is copied, never deleted.
//!  - An edit beats a delete: a file changed on one side and deleted on the other is copied back.
//!  - Changed on both sides: keep both (the local copy becomes "name (conflict DATE).ext").
//!  - Folders are deleted as a whole only when nothing below them is new or changed on the other side.

use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub struct Local {
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Remote {
    pub is_dir: bool,
    pub etag: String,
    pub size: u64,
    /// Seconds since 1970.
    pub mtime: i64,
}

/// Both sides as of the last time they agreed.
#[derive(Debug, Clone, PartialEq)]
pub struct Synced {
    pub is_dir: bool,
    /// The server's ETag.
    pub etag: String,
    /// The local file's size and modification time.
    pub size: u64,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Server file -> local (new, or changed on the server only).
    Download(String),
    /// Local file -> server (new, or changed here only).
    Upload(String),
    MkdirLocal(String),
    MkcolRemote(String),
    /// Deleted on the server and unchanged here: move the local copy to the trash.
    DeleteLocal(String),
    /// Deleted here and unchanged on the server: DELETE (Nextcloud keeps it in its trash bin).
    DeleteRemote(String),
    /// Files on both sides that may differ: compare, and keep both if they do.
    Conflict(String),
    /// Both sides have it and agree (folders): save the state row.
    Record(String),
    /// Gone from both sides (or now skipped): drop the state row.
    Forget(String),
    /// Not synced, with the reason.
    Skip(String, &'static str),
}

impl Action {
    pub fn path(&self) -> &str {
        match self {
            Action::Download(p)
            | Action::Upload(p)
            | Action::MkdirLocal(p)
            | Action::MkcolRemote(p)
            | Action::DeleteLocal(p)
            | Action::DeleteRemote(p)
            | Action::Conflict(p)
            | Action::Record(p)
            | Action::Forget(p)
            | Action::Skip(p, _) => p,
        }
    }
}

pub fn local_changed(l: &Local, s: &Synced) -> bool {
    l.is_dir != s.is_dir || (!l.is_dir && (l.size != s.size || l.mtime_ns != s.mtime_ns))
}

/// Folder ETags change whenever anything inside changes, so only a file's ETag counts as a change.
pub fn remote_changed(r: &Remote, s: &Synced) -> bool {
    r.is_dir != s.is_dir || (!r.is_dir && r.etag != s.etag)
}

fn below<'a, V>(map: &'a BTreeMap<String, V>, dir: &str) -> impl Iterator<Item = (&'a String, &'a V)> {
    let prefix = format!("{dir}/");
    map.range(prefix.clone()..).take_while(move |(k, _)| k.starts_with(&prefix))
}

/// Anything below `dir` on this machine that is new or changed since the last sync.
fn local_news(dir: &str, local: &BTreeMap<String, Local>, synced: &BTreeMap<String, Synced>) -> bool {
    below(local, dir).any(|(p, l)| synced.get(p).is_none_or(|s| local_changed(l, s)))
}

fn remote_news(dir: &str, remote: &BTreeMap<String, Remote>, synced: &BTreeMap<String, Synced>) -> bool {
    below(remote, dir).any(|(p, r)| synced.get(p).is_none_or(|s| remote_changed(r, s)))
}

fn under_any(path: &str, dirs: &HashSet<String>) -> bool {
    let mut p = path;
    while let Some((parent, _)) = p.rsplit_once('/') {
        if dirs.contains(parent) {
            return true;
        }
        p = parent;
    }
    false
}

/// The actions for one pass, parents before children. Skipped items must already be left out of
/// `local` and `remote` (see `retain_unblocked`).
pub fn plan(
    local: &BTreeMap<String, Local>,
    remote: &BTreeMap<String, Remote>,
    synced: &BTreeMap<String, Synced>,
) -> Vec<Action> {
    let paths: BTreeSet<&String> = local.keys().chain(remote.keys()).chain(synced.keys()).collect();
    let mut handled: HashSet<String> = HashSet::new(); // folders whose whole subtree has its action
    let mut out = Vec::new();
    for path in paths {
        if path.is_empty() || under_any(path, &handled) {
            continue;
        }
        let p = path.clone();
        let (l, r, s) = (local.get(path), remote.get(path), synced.get(path));
        let action = match (l, r, s) {
            (None, None, None) => continue,
            (None, None, Some(_)) => Action::Forget(p),

            // New on one side.
            (Some(l), None, None) => if l.is_dir { Action::MkcolRemote(p) } else { Action::Upload(p) },
            (None, Some(r), None) => if r.is_dir { Action::MkdirLocal(p) } else { Action::Download(p) },

            // On both sides.
            (Some(l), Some(r), s) if l.is_dir != r.is_dir => {
                let _ = s;
                handled.insert(p.clone());
                Action::Skip(p, "a file on one side and a folder on the other")
            }
            (Some(l), Some(_), None) => if l.is_dir { Action::Record(p) } else { Action::Conflict(p) },
            (Some(l), Some(r), Some(s)) => {
                if l.is_dir {
                    if s.is_dir { continue } else { Action::Record(p) }
                } else {
                    match (local_changed(l, s), remote_changed(r, s)) {
                        (false, false) => continue,
                        (false, true) => Action::Download(p),
                        (true, false) => Action::Upload(p),
                        (true, true) => Action::Conflict(p),
                    }
                }
            }

            // Deleted on the server, still here.
            (Some(l), None, Some(s)) => {
                if l.is_dir {
                    // `!s.is_dir`: the item that was synced (and that the server deleted) was a file. The folder
                    // here is new, also when it is empty (before, an empty one went to the trash).
                    if !s.is_dir || local_news(path, local, synced) {
                        Action::MkcolRemote(p) // keep the folder for what is new in it
                    } else {
                        handled.insert(p.clone());
                        Action::DeleteLocal(p)
                    }
                } else if local_changed(l, s) {
                    Action::Upload(p) // edited here: the edit wins
                } else {
                    Action::DeleteLocal(p)
                }
            }

            // Deleted here, still on the server.
            (None, Some(r), Some(s)) => {
                if r.is_dir {
                    // `!s.is_dir`: as above, a new folder on the server where a synced file was (before, an
                    // empty one was deleted on the server).
                    if !s.is_dir || remote_news(path, remote, synced) {
                        Action::MkdirLocal(p)
                    } else {
                        handled.insert(p.clone());
                        Action::DeleteRemote(p)
                    }
                } else if remote_changed(r, s) {
                    Action::Download(p) // edited on the server: the edit wins
                } else {
                    Action::DeleteRemote(p)
                }
            }
        };
        out.push(action);
    }
    out
}

/// Leaves out skipped items (and everything inside skipped folders).
pub fn retain_unblocked<V>(map: &mut BTreeMap<String, V>, is_dir: impl Fn(&V) -> bool, bl: &crate::blocklist::Blocklist) {
    map.retain(|p, v| !bl.is_blocked(p, is_dir(v)));
}

/// How many synced items the deletions in `actions` remove on each side (folders count their contents).
pub fn deletion_counts(actions: &[Action], synced: &BTreeMap<String, Synced>) -> (usize, usize) {
    let count = |p: &str| 1 + below(synced, p).count();
    let mut local = 0;
    let mut remote = 0;
    for a in actions {
        match a {
            Action::DeleteLocal(p) => local += count(p),
            Action::DeleteRemote(p) => remote += count(p),
            _ => {}
        }
    }
    (local, remote)
}

/// A reason to stop before deleting, when a pass would delete much more than people usually do:
/// e.g. the folder is on a drive that is not mounted, or the server answers with an empty account.
pub fn mass_delete_reason(
    actions: &[Action],
    synced: &BTreeMap<String, Synced>,
    local_empty: bool,
    remote_empty: bool,
) -> Option<String> {
    let (dl, dr) = deletion_counts(actions, synced);
    let n = synced.len();
    if dr > 0 && local_empty {
        return Some(format!("the local folder is empty but {n} items were synced: it would delete {dr} items on the server"));
    }
    if dl > 0 && remote_empty {
        return Some(format!("the server folder is empty but {n} items were synced: it would delete {dl} local items"));
    }
    let limit = (n / 2).max(500);
    if dl > limit || dr > limit {
        return Some(format!("it would delete {dl} local and {dr} server items of {n}"));
    }
    None
}

/// Before a folder is deleted on the server: the first item of `tree` (a fresh listing of the folder `dir`
/// at every level, see `dav::list_by_levels`) that this machine does not have as it is, with the reason;
/// None when every item below is known in `synced` (files at the same ETag). Anything else (an item another
/// device added or changed, an item the skip list keeps from this machine) would go with the folder.
pub fn unknown_below(tree: &[crate::dav::Entry], dir: &str, synced: &BTreeMap<String, Synced>) -> Option<String> {
    let prefix = format!("{dir}/");
    for e in tree.iter().filter(|e| e.path.starts_with(&prefix)) {
        match synced.get(&e.path) {
            None => return Some(format!("{} (not synced here)", e.path)),
            Some(s) if s.is_dir != e.is_dir => return Some(format!("{} (a file on one side and a folder on the other)", e.path)),
            Some(s) if !e.is_dir && s.etag != e.etag => return Some(format!("{} (changed on the server)", e.path)),
            Some(_) => {}
        }
    }
    None
}

/// A name as (stem, extension with its dot): "report.pdf" is ("report", ".pdf"); a name without an extension, or
/// with nothing before the dot (".bashrc"), is (name, ""). "a.tar.gz" (any ".tar.x") is ("a", ".tar.gz"): a copy
/// named "a.tar (conflict …).gz" is no tar archive to the programs that go by the name. The same rule is in the
/// Mac app (Shared/Config.swift, conflictName) and in windows/src/names.rs.
pub fn split_ext(name: &str) -> (&str, &str) {
    let Some((stem, ext)) = name.rsplit_once('.') else { return (name, "") };
    if stem.is_empty() || ext.is_empty() {
        return (name, "");
    }
    if let Some((first, tar)) = stem.rsplit_once('.') {
        if !first.is_empty() && tar.eq_ignore_ascii_case("tar") {
            return (first, &name[first.len()..]);
        }
    }
    (stem, &name[stem.len()..])
}

/// Mac app naming: "report (conflict 2026-12-04).pdf", then "report (conflict 2026-12-04 2).pdf".
/// File systems allow 255 bytes in a name: a long name is cut (before the tag) so the copy can be created.
pub fn conflict_name(name: &str, n: u32, date: &str) -> String {
    const MAX_NAME: usize = 250;
    let tag = if n > 1 { format!("conflict {date} {n}") } else { format!("conflict {date}") };
    let (stem, ext) = split_ext(name);
    let tail = format!(" ({tag}){ext}");
    let mut keep = MAX_NAME.saturating_sub(tail.len()).min(stem.len());
    while !stem.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{tail}", &stem[..keep])
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;

    fn lf(size: u64, mtime_ns: i64) -> Local {
        Local { is_dir: false, size, mtime_ns }
    }
    fn ld() -> Local {
        Local { is_dir: true, size: 0, mtime_ns: 0 }
    }
    fn rf(etag: &str) -> Remote {
        Remote { is_dir: false, etag: etag.into(), size: 1, mtime: 0 }
    }
    fn rd(etag: &str) -> Remote {
        Remote { is_dir: true, etag: etag.into(), size: 0, mtime: 0 }
    }
    fn sf(etag: &str, size: u64, mtime_ns: i64) -> Synced {
        Synced { is_dir: false, etag: etag.into(), size, mtime_ns }
    }
    fn sd() -> Synced {
        Synced { is_dir: true, etag: String::new(), size: 0, mtime_ns: 0 }
    }
    fn m<V: Clone>(items: &[(&str, V)]) -> BTreeMap<String, V> {
        items.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }
    fn s(p: &str) -> String {
        p.to_string()
    }

    #[test]
    fn first_sync_never_deletes() {
        // Nothing synced yet: whatever is on one side only is copied to the other.
        let local = m(&[("a.txt", lf(1, 1)), ("dir", ld()), ("dir/b.txt", lf(2, 2))]);
        let remote = m(&[("c.txt", rf("e1")), ("rdir", rd("d")), ("rdir/d.txt", rf("e2"))]);
        let a = plan(&local, &remote, &BTreeMap::new());
        assert_eq!(
            a,
            vec![Upload(s("a.txt")), Download(s("c.txt")), MkcolRemote(s("dir")), Upload(s("dir/b.txt")), MkdirLocal(s("rdir")), Download(s("rdir/d.txt"))]
        );
        assert!(!a.iter().any(|x| matches!(x, DeleteLocal(_) | DeleteRemote(_))));
    }

    #[test]
    fn first_sync_with_files_on_both_sides_compares_instead_of_overwriting() {
        let a = plan(&m(&[("x", lf(1, 1)), ("d", ld())]), &m(&[("x", rf("e")), ("d", rd("e"))]), &BTreeMap::new());
        assert_eq!(a, vec![Record(s("d")), Conflict(s("x"))]);
    }

    #[test]
    fn empty_side_on_first_sync_is_filled_not_mirrored() {
        // Empty local folder, full server: download, and the reverse: upload. No deletes.
        let remote = m(&[("a", rf("1")), ("b", rf("2"))]);
        assert_eq!(plan(&BTreeMap::new(), &remote, &BTreeMap::new()), vec![Download(s("a")), Download(s("b"))]);
        let local = m(&[("a", lf(1, 1))]);
        assert_eq!(plan(&local, &BTreeMap::new(), &BTreeMap::new()), vec![Upload(s("a"))]);
    }

    #[test]
    fn three_way_file_changes() {
        let synced = m(&[("f", sf("e1", 10, 100))]);
        let same_l = m(&[("f", lf(10, 100))]);
        let new_l = m(&[("f", lf(11, 200))]);
        let same_r = m(&[("f", rf("e1"))]);
        let new_r = m(&[("f", rf("e2"))]);
        assert_eq!(plan(&same_l, &same_r, &synced), vec![]);
        assert_eq!(plan(&same_l, &new_r, &synced), vec![Download(s("f"))]);
        assert_eq!(plan(&new_l, &same_r, &synced), vec![Upload(s("f"))]);
        assert_eq!(plan(&new_l, &new_r, &synced), vec![Conflict(s("f"))]);
        // Only the modification time changed: still a local change.
        assert_eq!(plan(&m(&[("f", lf(10, 101))]), &same_r, &synced), vec![Upload(s("f"))]);
    }

    #[test]
    fn deletes_need_proof_from_the_state() {
        let synced = m(&[("f", sf("e1", 10, 100))]);
        // Deleted on the server, unchanged here -> delete here.
        assert_eq!(plan(&m(&[("f", lf(10, 100))]), &BTreeMap::new(), &synced), vec![DeleteLocal(s("f"))]);
        // Deleted here, unchanged on the server -> delete on the server.
        assert_eq!(plan(&BTreeMap::new(), &m(&[("f", rf("e1"))]), &synced), vec![DeleteRemote(s("f"))]);
        // Gone from both -> forget.
        assert_eq!(plan(&BTreeMap::new(), &BTreeMap::new(), &synced), vec![Forget(s("f"))]);
        // No state row -> never a delete.
        assert_eq!(plan(&m(&[("f", lf(10, 100))]), &BTreeMap::new(), &BTreeMap::new()), vec![Upload(s("f"))]);
    }

    #[test]
    fn an_edit_beats_a_delete() {
        let synced = m(&[("f", sf("e1", 10, 100))]);
        assert_eq!(plan(&m(&[("f", lf(12, 300))]), &BTreeMap::new(), &synced), vec![Upload(s("f"))]);
        assert_eq!(plan(&BTreeMap::new(), &m(&[("f", rf("e2"))]), &synced), vec![Download(s("f"))]);
    }

    #[test]
    fn folder_deletes() {
        let synced = m(&[("d", sd()), ("d/a", sf("e1", 1, 1)), ("d/sub", sd()), ("d/sub/b", sf("e2", 2, 2))]);
        let local = m(&[("d", ld()), ("d/a", lf(1, 1)), ("d/sub", ld()), ("d/sub/b", lf(2, 2))]);
        let remote = m(&[("d", rd("x")), ("d/a", rf("e1")), ("d/sub", rd("y")), ("d/sub/b", rf("e2"))]);
        // Deleted on the server, nothing new here -> one delete for the whole folder.
        assert_eq!(plan(&local, &BTreeMap::new(), &synced), vec![DeleteLocal(s("d"))]);
        // Deleted here -> one DELETE on the server.
        assert_eq!(plan(&BTreeMap::new(), &remote, &synced), vec![DeleteRemote(s("d"))]);
        // Deleted on the server, but a file inside was edited here: keep the folder and that file only.
        let mut edited = local.clone();
        edited.insert(s("d/sub/b"), lf(3, 3));
        assert_eq!(
            plan(&edited, &BTreeMap::new(), &synced),
            vec![MkcolRemote(s("d")), DeleteLocal(s("d/a")), MkcolRemote(s("d/sub")), Upload(s("d/sub/b"))]
        );
        // Deleted here, but a new file appeared inside on the server: keep it.
        let mut grown = remote.clone();
        grown.insert(s("d/new"), rf("e9"));
        assert_eq!(
            plan(&BTreeMap::new(), &grown, &synced),
            vec![MkdirLocal(s("d")), DeleteRemote(s("d/a")), Download(s("d/new")), DeleteRemote(s("d/sub"))]
        );
        // The deletion counts include the folder contents.
        assert_eq!(deletion_counts(&[DeleteRemote(s("d"))], &synced), (0, 4));
    }

    #[test]
    fn a_new_folder_where_a_synced_file_was_is_not_deleted() {
        let synced = m(&[("x", sf("e1", 10, 100))]);
        // The server deleted the file; a folder of that name was made here. It is new: created on the server
        // (before: DeleteLocal, the new folder went to the trash when it was empty).
        assert_eq!(plan(&m(&[("x", ld())]), &BTreeMap::new(), &synced), vec![MkcolRemote(s("x"))]);
        // The other way round: the file was deleted here, another device made a folder of that name.
        assert_eq!(plan(&BTreeMap::new(), &m(&[("x", rd("d"))]), &synced), vec![MkdirLocal(s("x"))]);
        // A folder that was synced as a folder is deleted as before.
        let synced = m(&[("x", sd())]);
        assert_eq!(plan(&m(&[("x", ld())]), &BTreeMap::new(), &synced), vec![DeleteLocal(s("x"))]);
        assert_eq!(plan(&BTreeMap::new(), &m(&[("x", rd("d"))]), &synced), vec![DeleteRemote(s("x"))]);
    }

    #[test]
    fn type_clash_is_skipped_with_its_contents() {
        let a = plan(&m(&[("x", ld()), ("x/in", lf(1, 1))]), &m(&[("x", rf("e"))]), &BTreeMap::new());
        assert_eq!(a, vec![Skip(s("x"), "a file on one side and a folder on the other")]);
    }

    #[test]
    fn skip_list_items_are_neither_synced_nor_deleted() {
        let bl = crate::blocklist::Blocklist::defaults();
        // node_modules was synced before the list existed; now it is skipped on both sides.
        let synced = m(&[("p", sd()), ("p/node_modules", sd()), ("p/node_modules/x.js", sf("e", 1, 1)), ("p/a.log", sf("e", 1, 1))]);
        let mut local = m(&[("p", ld()), ("p/node_modules", ld()), ("p/node_modules/x.js", lf(1, 1)), ("p/new.tmp", lf(1, 1))]);
        let mut remote = m(&[("p", rd("e")), ("p/a.log", rf("e")), ("p/.git", rd("g")), ("p/.git/HEAD", rf("h"))]);
        retain_unblocked(&mut local, |l| l.is_dir, &bl);
        retain_unblocked(&mut remote, |r| r.is_dir, &bl);
        let a = plan(&local, &remote, &synced);
        // Only state rows are dropped; nothing is uploaded, downloaded or deleted.
        assert_eq!(a, vec![Forget(s("p/a.log")), Forget(s("p/node_modules")), Forget(s("p/node_modules/x.js"))]);
    }

    #[test]
    fn mass_delete_guard() {
        let synced: BTreeMap<String, Synced> = (0..10).map(|i| (format!("f{i}"), sf("e", 1, 1))).collect();
        let remote: BTreeMap<String, Remote> = (0..10).map(|i| (format!("f{i}"), rf("e"))).collect();
        // The local folder is suddenly empty (e.g. a drive that is not mounted): refuse.
        let a = plan(&BTreeMap::new(), &remote, &synced);
        assert_eq!(a.len(), 10);
        assert!(mass_delete_reason(&a, &synced, true, false).is_some());
        // One file deleted: fine.
        let mut local: BTreeMap<String, Local> = (0..10).map(|i| (format!("f{i}"), lf(1, 1))).collect();
        local.remove("f3");
        let a = plan(&local, &remote, &synced);
        assert_eq!(a, vec![DeleteRemote(s("f3"))]);
        assert!(mass_delete_reason(&a, &synced, false, false).is_none());
    }

    #[test]
    fn folder_delete_needs_every_item_known_as_it_is() {
        use crate::dav::Entry;
        let e = |p: &str, dir: bool, etag: &str| Entry { path: s(p), etag: s(etag), is_dir: dir, size: 0, mtime: 0, fileid: None };
        let synced = m(&[("d/a", sf("e1", 1, 1)), ("d/sub", sd()), ("d/sub/b", sf("e2", 2, 2))]);
        // The folder's own entry and folder ETags don't count (they change with anything inside).
        let tree = vec![e("d", true, "x"), e("d/a", false, "e1"), e("d/sub", true, "y"), e("d/sub/b", false, "e2")];
        assert_eq!(unknown_below(&tree, "d", &synced), None);
        assert_eq!(unknown_below(&tree[..1], "d", &synced), None, "an empty folder");
        // Added on the server (by another device, or kept from this one by the skip list).
        let mut added = tree.clone();
        added.push(e("d/sub/new", false, "e9"));
        assert_eq!(unknown_below(&added, "d", &synced).as_deref(), Some("d/sub/new (not synced here)"));
        // Changed on the server.
        let mut changed = tree.clone();
        changed[3].etag = s("e3");
        assert_eq!(unknown_below(&changed, "d", &synced).as_deref(), Some("d/sub/b (changed on the server)"));
        // A file replaced by a folder.
        let mut clash = tree.clone();
        clash[1].is_dir = true;
        assert!(unknown_below(&clash, "d", &synced).unwrap().starts_with("d/a "));
    }

    #[test]
    fn a_long_name_still_gets_a_copy_name_a_file_system_accepts() {
        let long = format!("{}.txt", "a".repeat(250));
        let c = conflict_name(&long, 2, "2026-12-04");
        assert!(c.len() <= 255 && c.ends_with(" (conflict 2026-12-04 2).txt"), "{c}");
        // Never cut inside a character (2-byte "é" x 125 = 250 bytes).
        let c = conflict_name(&format!("{}.md", "é".repeat(125)), 1, "2026-12-04");
        assert!(c.len() <= 255 && c.ends_with(" (conflict 2026-12-04).md") && c.is_char_boundary(c.len() - 1), "{c}");
    }

    #[test]
    fn conflict_names_match_the_mac_app() {
        assert_eq!(conflict_name("report.pdf", 1, "2026-12-04"), "report (conflict 2026-12-04).pdf");
        assert_eq!(conflict_name("report.pdf", 2, "2026-12-04"), "report (conflict 2026-12-04 2).pdf");
        assert_eq!(conflict_name("Makefile", 1, "2026-12-04"), "Makefile (conflict 2026-12-04)");
        assert_eq!(conflict_name(".bashrc", 1, "2026-12-04"), ".bashrc (conflict 2026-12-04)");
    }

    #[test]
    fn a_tar_gz_stays_a_tar_gz() {
        // Before: "a.tar (conflict 2026-12-04).gz".
        assert_eq!(conflict_name("a.tar.gz", 1, "2026-12-04"), "a (conflict 2026-12-04).tar.gz");
        assert_eq!(conflict_name("Backup.2026.TAR.zst", 2, "2026-12-04"), "Backup.2026 (conflict 2026-12-04 2).TAR.zst");
        // A plain .tar, other names with two dots and ".tar.gz" alone (its name is ".tar") are as before.
        assert_eq!(conflict_name("notes.tar", 1, "2026-12-04"), "notes (conflict 2026-12-04).tar");
        assert_eq!(conflict_name("v1.2.pdf", 1, "2026-12-04"), "v1.2 (conflict 2026-12-04).pdf");
        assert_eq!(conflict_name(".tar.gz", 1, "2026-12-04"), ".tar (conflict 2026-12-04).gz");
        assert_eq!(split_ext("a.tar.gz"), ("a", ".tar.gz"));
        assert_eq!(split_ext("a."), ("a.", ""));
        assert_eq!(split_ext("é.tar.gz"), ("é", ".tar.gz"));
        // A long .tar.gz is cut before the tag, never inside a character.
        let c = conflict_name(&format!("{}.tar.gz", "é".repeat(125)), 1, "2026-12-04");
        assert!(c.len() <= 255 && c.ends_with(" (conflict 2026-12-04).tar.gz"), "{c}");
    }
}
