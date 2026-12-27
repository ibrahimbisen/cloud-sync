//! Pure rules about names and local copies (no Windows API, so they are tested on every OS).

use std::{
    ffi::OsString,
    io,
    path::Path,
    time::Duration,
};

use crate::dav::Entry;

/// Windows can't show these names (the Mac and the server can): skip them and count them.
/// Illegal characters, a trailing space or dot, more than 255 UTF-16 units, and the device names
/// (CON, PRN, AUX, NUL, COM0-9, LPT0-9, the superscript forms, CONIN$, CONOUT$), also with an extension or
/// with spaces before the dot ("CON .txt").
pub fn windows_name_ok(name: &str) -> bool {
    if name.is_empty() || name.ends_with(' ') || name.ends_with('.') || name.encode_utf16().count() > 255 {
        return false;
    }
    if name.chars().any(|c| (c as u32) < 32 || "<>:\"/\\|?*".contains(c)) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_uppercase();
    const RESERVED: [&str; 7] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$"];
    if RESERVED.contains(&stem.as_str()) {
        return false;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(n) = stem.strip_prefix(prefix) {
            if matches!(n, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "\u{b9}" | "\u{b2}" | "\u{b3}") {
                return false;
            }
        }
    }
    true
}

/// A name as (stem, extension with its dot): "report.pdf" is ("report", ".pdf"); a name without an extension, or
/// with nothing before the dot (".bashrc"), is (name, ""). "a.tar.gz" (any ".tar.x") is ("a", ".tar.gz"): a copy
/// named "a.tar (conflict …).gz" is no tar archive to the programs that go by the name. The same rule is in the
/// Mac app (Shared/Config.swift, conflictName) and in linux/src/plan.rs.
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

/// The name of a conflict copy: the tag goes before the extension ("b (conflict PC 2026-12-04 1030).txt").
/// The server takes names up to 250 bytes: a long name is cut before the tag (never inside a character), as the
/// Mac and Linux apps do. Before, the copy of a long name was refused by the server every time, and the edit it
/// should have saved was never uploaded.
pub fn conflict_file_name(name: &str, tag: &str) -> String {
    const MAX_NAME: usize = 250;
    let (stem, ext) = split_ext(name);
    let tail = format!(" ({tag}){ext}");
    let mut keep = MAX_NAME.saturating_sub(tail.len()).min(stem.len());
    while !stem.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{tail}", &stem[..keep])
}

/// The name that one of two items has for a moment while they change names (`census::in_order`).
pub fn name_in_between(name: &str, n: usize) -> String {
    conflict_file_name(name, &format!("renaming {n}"))
}

/// The item at this path has such a name. No item may keep it.
pub fn is_in_between(path: &str) -> bool {
    let (stem, _) = split_ext(path.rsplit('/').next().unwrap_or(path));
    let number = stem.strip_suffix(')').and_then(|s| s.rsplit_once(" (renaming ")).map(|(_, n)| n);
    number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The server renamed an item and only the letter case changed ("a.txt" -> "A.txt"). On Windows both names are
/// the same local file, so it is renamed in place, never seen as "new item + gone item".
pub fn case_only_rename(old: &str, new: &str) -> bool {
    old != new && old.to_lowercase() == new.to_lowercase()
}

/// Of the names in one folder that differ only in letter case, Windows can show one: the one this PC already has
/// (`known`: the paths in its store), else the first one listed. Returns the paths that are not shown.
///
/// Before, it was always the first one listed. A new "Report.txt" next to the "report.txt" this PC has comes first
/// in the server's answer, so it took the place of "report.txt": that file's local copy was removed as "deleted on
/// the server", and the PC showed neither of the two.
pub fn case_twins_hidden<'a>(paths: impl Iterator<Item = &'a str>, known: &std::collections::HashSet<String>) -> std::collections::HashSet<String> {
    let mut shown: std::collections::HashMap<String, &str> = std::collections::HashMap::new();
    let mut hidden = std::collections::HashSet::new();
    for p in paths {
        let name = p.rsplit('/').next().unwrap_or("").to_lowercase();
        match shown.get(&name).copied() {
            None => {
                shown.insert(name, p);
            }
            Some(first) if known.contains(p) && !known.contains(first) => {
                hidden.insert(first.to_string());
                shown.insert(name, p);
            }
            Some(_) => {
                hidden.insert(p.to_string());
            }
        }
    }
    hidden
}

/// How long to wait before a failed change (delete, rename) is tried again, after a wait of `last`:
/// 2 s, 4 s, 8 s, 16 s, then 30 s each time.
pub fn next_wait(last: Duration) -> Duration {
    (last * 2).clamp(Duration::from_secs(2), Duration::from_secs(30))
}

// MARK: - Where an item went

/// Where an item is now that was at one place in the Cloud Sync folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Where it was.
    Same,
    /// At another place in the Cloud Sync folder.
    InRoot,
    /// In the Recycle Bin of the drive, as an entry of its own: `X:\$Recycle.Bin\<user>\$R…`.
    RecycleBin,
    /// Anywhere else: outside the folder, or inside a folder that is in the Recycle Bin.
    Outside,
}

/// A Windows path in one form: no `\\?\` in front, `\` between the parts, none at the end, lower case.
pub(crate) fn plain_path(p: &str) -> String {
    let p = p.replace('/', "\\");
    let p = match p.strip_prefix("\\\\?\\UNC\\") {
        Some(rest) => format!("\\\\{rest}"),
        None => p.strip_prefix("\\\\?\\").unwrap_or(&p).to_string(),
    };
    p.trim_end_matches('\\').to_lowercase()
}

/// Where the item that was at `was` is, given the path its file has now (`now`) and the Cloud Sync folder
/// (`root`). All three are full Windows paths, with or without `\\?\` in front, in any letter case.
pub fn place(root: &str, was: &str, now: &str) -> Place {
    let (root, was, now) = (plain_path(root), plain_path(was), plain_path(now));
    if now == was {
        return Place::Same;
    }
    if now.starts_with(&format!("{root}\\")) || now == root {
        return Place::InRoot;
    }
    // The entry itself, not something inside a folder that was sent to the bin: that folder is the entry then.
    let parts: Vec<&str> = now.split('\\').collect();
    if parts.len() == 4 && parts[0].ends_with(':') && parts[1] == "$recycle.bin" && parts[3].starts_with("$r") {
        return Place::RecycleBin;
    }
    Place::Outside
}

// MARK: - What the server deleted

/// What a local item is to the removal of something the server deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalKind {
    /// A folder: it is looked into.
    Folder,
    /// The server's file as this PC got it: a placeholder with nothing unsaved in it.
    ServerCopy,
    /// Anything else: a file made here, a file with edits that are not uploaded, a link. Never removed.
    Own,
}

/// What Windows says about a placeholder (an item that came from the server, or went to it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub in_sync: bool,
    /// Bytes written to it here that the server does not have.
    pub modified: i64,
    /// Bytes of it that are on this disk.
    pub on_disk: i64,
    /// Its size.
    pub len: u64,
}

/// What a local item is to `remove_gone`. `held`: None for an item that is no placeholder, which is one made on
/// this PC that the server never had. `only_cloud`: a file that is on this disk as a whole counts as this PC's own
/// too (used when the store has no row that says the file was ever in sync, see `adopt_folder` in engine.rs).
///
/// A folder that is no placeholder is this PC's own, also when it is empty. Before, every folder was looked
/// into and removed when nothing was left in it: an empty folder the user had just made (not uploaded yet) was
/// deleted here when the folder around it was taken over from the server.
pub fn local_kind(is_link: bool, is_dir: bool, held: Option<Held>, only_cloud: bool) -> LocalKind {
    let Some(h) = held.filter(|_| !is_link) else { return LocalKind::Own };
    if is_dir {
        return LocalKind::Folder;
    }
    // The server's file as this PC got it: nothing was written to it, and it is in sync or only in the cloud.
    // Windows takes a file out of "in sync" when it is renamed or moved. One that has a size and no byte on this
    // disk holds nothing of this PC's.
    //
    // Before, a file that was only in the cloud and not in sync (just moved here) counted as this PC's own. When
    // the server had deleted it, it was kept and sent up as a new file: that needs its content, which no one
    // has. It stayed here as a file that can't be opened, and its upload failed again every 30 seconds.
    //
    // The same for one of which a part is here (it was opened, and not read to its end): nobody has the rest.
    let incomplete = h.on_disk < h.len as i64;
    let clean = h.modified == 0 && if only_cloud { incomplete || h.on_disk == 0 && h.in_sync } else { incomplete || h.in_sync };
    if clean { LocalKind::ServerCopy } else { LocalKind::Own }
}

/// The local folder, as `remove_gone` needs it (the real one is in engine.rs; the tests have one in memory).
pub trait LocalTree {
    /// What is at `path`; `None`: nothing.
    fn kind(&self, path: &Path) -> io::Result<Option<LocalKind>>;
    /// The names in the folder `path`.
    fn children(&self, path: &Path) -> io::Result<Vec<OsString>>;
    fn remove_file(&mut self, path: &Path) -> io::Result<()>;
    /// Removes the folder `path`, which must be empty.
    fn remove_folder(&mut self, path: &Path) -> io::Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gone {
    /// Nothing of it is left here.
    Removed,
    /// Something in it is this PC's own (or on the block list): that, and the folders above it, stay.
    Kept,
    /// Something could not be read or removed (open in a program): tried again at the next check.
    Failed,
}

/// The server deleted the item at `path` (server path `rel`). Removes what was the server's: its files as this
/// PC got them, and each folder that is empty after that. What is this PC's own stays, and so does every item
/// of the block list (`blocked(rel, is_folder)`), with the folders above it. `removed` gets the server path of
/// each item that was removed.
///
/// Before, one file of the block list in the folder (a "Thumbs.db" that Windows made) kept the whole folder:
/// every placeholder in it stayed, and opened with "the file is not in sync with the cloud" for ever.
pub fn remove_gone(
    tree: &mut impl LocalTree,
    path: &Path,
    rel: &str,
    blocked: &dyn Fn(&str, bool) -> bool,
    removed: &mut Vec<String>,
) -> Gone {
    let kind = match tree.kind(path) {
        Ok(Some(k)) => k,
        Ok(None) => return Gone::Removed,
        Err(_) => return Gone::Failed,
    };
    if blocked(rel, kind == LocalKind::Folder) {
        return Gone::Kept;
    }
    let mut out = Gone::Removed;
    match kind {
        LocalKind::Own => return Gone::Kept,
        LocalKind::ServerCopy => {
            if tree.remove_file(path).is_err() {
                return Gone::Failed;
            }
        }
        LocalKind::Folder => {
            let Ok(names) = tree.children(path) else { return Gone::Failed };
            for name in names {
                let child = crate::store::join(rel, &name.to_string_lossy());
                match remove_gone(tree, &path.join(&name), &child, blocked, removed) {
                    Gone::Removed => {}
                    Gone::Kept if out == Gone::Removed => out = Gone::Kept,
                    Gone::Kept => {}
                    Gone::Failed => out = Gone::Failed, // the others are still looked at
                }
            }
            if out != Gone::Removed {
                return out;
            }
            if tree.remove_folder(path).is_err() {
                return Gone::Failed;
            }
        }
    }
    removed.push(rel.to_string());
    out
}

/// For how long (seconds) removals count together.
pub const REMOVALS_DAY: i64 = 24 * 60 * 60;
/// A folder with more items than this never goes, and is never emptied, without a question.
const LARGE_FOLDER: usize = 500;

/// How many items may go here in 24 hours because the server no longer has them, of `known` that this PC knows: a
/// tenth of them, but at least 500 and at most 5,000.
pub fn mass_delete_limit(known: usize) -> usize {
    (known / 10).clamp(500, 5000)
}

/// What the server no longer has, as far as it counts: not what was moved, and not what the user agreed to.
#[derive(Debug, Default)]
pub struct Removals {
    /// Items that would be removed here now.
    pub now: usize,
    /// Items that were removed here in the last 24 hours.
    pub before: usize,
    /// Items that this PC knows.
    pub known: usize,
    pub server_empty: bool,
    /// The folder, gone or with nothing in it any more, that had the most items; and how many.
    pub emptied: Option<(String, usize)>,
}

/// A reason to ask first before the server's deletions are carried out here: they are much more than people usually
/// delete, or the server answers with an empty account.
///
/// Before, every check was looked at for itself: a server that lost its files bit by bit (a check runs each minute)
/// was followed to the last file. And half of all items were allowed at once.
pub fn mass_delete_reason(r: &Removals) -> Option<String> {
    let Removals { now, before, known, .. } = *r;
    if now == 0 {
        return None;
    }
    if r.server_empty {
        return Some(format!("the server folder is empty but {known} items were synced: it would remove {now} items here"));
    }
    if let Some((folder, n)) = r.emptied.as_ref().filter(|(_, n)| *n > LARGE_FOLDER) {
        return Some(format!("the folder {folder} had {n} items and has none now"));
    }
    (before + now > mass_delete_limit(known)).then(|| format!("it would remove {now} of {known} items here, after {before} in the last 24 hours"))
}

/// The local file (size, modification time in seconds) is the server's version `e`: used when the store lost its
/// rows and the ETag of a file that is already here is unknown.
pub fn same_version(local_len: u64, local_mtime: i64, e: &Entry) -> bool {
    !e.is_dir && local_len == e.size && local_mtime == e.mtime
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(size: u64, mtime: i64, dir: bool) -> Entry {
        Entry { path: "a".into(), id: "1".into(), etag: "x".into(), is_dir: dir, size, mtime }
    }

    #[test]
    fn names() {
        assert!(windows_name_ok("a.txt"));
        assert!(windows_name_ok("Übung (1).txt"));
        assert!(windows_name_ok("COMPANY.txt"));
        assert!(windows_name_ok("COM10"));
        assert!(windows_name_ok("console"));
        assert!(!windows_name_ok(""));
        assert!(!windows_name_ok("Reach Earn Platform Website "));
        assert!(!windows_name_ok("dots."));
        assert!(!windows_name_ok("a:b"));
        assert!(!windows_name_ok("a<b>"));
        assert!(!windows_name_ok("q?"));
        assert!(!windows_name_ok("tab\there"));
        for n in ["CON", "con.txt", "Nul", "AUX.tar.gz", "prn", "COM1", "com9.txt", "LPT3", "COM0", "LPT0.x", "COM\u{b9}", "CON .txt", "CONOUT$"] {
            assert!(!windows_name_ok(n), "{n}");
        }
        assert!(windows_name_ok(&"a".repeat(255)));
        assert!(!windows_name_ok(&"a".repeat(256)));
        // 255 UTF-16 units, not bytes: 200 two-byte letters are fine, 128 emoji (2 units each) are not.
        assert!(windows_name_ok(&"é".repeat(200)));
        assert!(!windows_name_ok(&"😀".repeat(128)));
    }

    #[test]
    fn a_mass_delete_is_asked_about_first() {
        let asks = |now, before, known| mass_delete_reason(&Removals { now, before, known, ..Removals::default() }).is_some();
        // A tenth of what this PC knows, at least 500 and at most 5,000.
        assert!(!asks(500, 0, 600) && asks(501, 0, 600));
        assert!(!asks(2000, 0, 20_000) && asks(2001, 0, 20_000));
        assert!(!asks(5000, 0, 443_000) && asks(5001, 0, 443_000));
        // What went in the last 24 hours counts too.
        assert!(!asks(100, 400, 600) && asks(101, 400, 600) && asks(1, 500, 600));
        assert!(!asks(0, 9000, 600), "nothing to ask about");
        // An empty server, whatever the number.
        let empty = |now| mass_delete_reason(&Removals { now, known: 1, server_empty: true, ..Removals::default() }).is_some();
        assert!(empty(1) && !empty(0));
        // One large folder, however large the account is.
        let folder = |n| mass_delete_reason(&Removals { now: n, known: 443_000, emptied: Some(("a".into(), n)), ..Removals::default() }).is_some();
        assert!(!folder(500) && folder(501));
    }

    #[test]
    fn conflict_copies_keep_the_extension() {
        let tag = "conflict PC 2026-12-04 1030";
        assert_eq!(conflict_file_name("b.txt", tag), "b (conflict PC 2026-12-04 1030).txt");
        assert_eq!(conflict_file_name("Makefile", tag), "Makefile (conflict PC 2026-12-04 1030)");
        for name in ["b.txt", "Makefile", "a.tar.gz", ".bashrc"] {
            assert!(is_in_between(&format!("d/{}", name_in_between(name, 12))) && !is_in_between(name));
        }
        assert!(!is_in_between("a (renaming ).txt") && !is_in_between("a (renaming 1)/b.txt") && !is_in_between("a (renaming x).txt"));
        assert_eq!(conflict_file_name(".bashrc", tag), ".bashrc (conflict PC 2026-12-04 1030)");
        // Before: "a.tar (conflict …).gz".
        assert_eq!(conflict_file_name("a.tar.gz", tag), "a (conflict PC 2026-12-04 1030).tar.gz");
        assert_eq!(conflict_file_name("Backup.2026.TAR.zst", tag), "Backup.2026 (conflict PC 2026-12-04 1030).TAR.zst");
        assert_eq!(conflict_file_name("notes.tar", tag), "notes (conflict PC 2026-12-04 1030).tar");
        assert_eq!(conflict_file_name("v1.2.pdf", tag), "v1.2 (conflict PC 2026-12-04 1030).pdf");
        assert_eq!(split_ext(".tar.gz"), (".tar", ".gz"));
        assert_eq!(split_ext("a."), ("a.", ""));
        // A long name is cut before the tag so the server takes the copy (250 bytes), never inside a character.
        let long = conflict_file_name(&format!("{}.tar.gz", "é".repeat(124)), tag);
        assert!(long.len() <= 250 && long.ends_with(" (conflict PC 2026-12-04 1030).tar.gz") && long.starts_with("ééé"), "{long}");
        assert!(windows_name_ok(&long));
    }

    #[test]
    fn case_only() {
        assert!(case_only_rename("a/foo.txt", "a/Foo.txt"));
        assert!(case_only_rename("Ünder", "ünder"));
        assert!(!case_only_rename("a", "a"));
        assert!(!case_only_rename("a/foo", "b/foo"));
    }

    #[test]
    fn of_case_twins_the_known_one_is_shown() {
        use std::collections::HashSet;
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<HashSet<String>>();
        let listed = ["d/Report.txt", "d/other.txt", "d/report.txt", "d/REPORT.TXT"];
        // Nothing known: the first one listed.
        assert_eq!(case_twins_hidden(listed.into_iter(), &set(&[])), set(&["d/report.txt", "d/REPORT.TXT"]));
        // This PC has "report.txt": it stays, whatever the order of the answer.
        assert_eq!(case_twins_hidden(listed.into_iter(), &set(&["d/report.txt"])), set(&["d/Report.txt", "d/REPORT.TXT"]));
        assert_eq!(case_twins_hidden(listed.into_iter().rev(), &set(&["d/report.txt"])), set(&["d/Report.txt", "d/REPORT.TXT"]));
        // No twins: nothing hidden.
        assert!(case_twins_hidden(["a", "b", "ab"].into_iter(), &set(&["a"])).is_empty());
    }

    /// A folder in memory: path -> what is there. `stuck`: files that can't be removed (open in a program);
    /// `unreadable`: folders that can't be listed.
    #[derive(Default)]
    struct Mem {
        items: std::collections::BTreeMap<std::path::PathBuf, LocalKind>,
        stuck: Vec<std::path::PathBuf>,
        unreadable: Vec<std::path::PathBuf>,
    }

    impl Mem {
        fn of(items: &[(&str, LocalKind)]) -> Mem {
            Mem { items: items.iter().map(|(p, k)| (std::path::PathBuf::from(p), *k)).collect(), ..Default::default() }
        }

        fn left(&self) -> Vec<String> {
            self.items.keys().map(|p| p.to_string_lossy().replace('\\', "/")).collect()
        }
    }

    impl LocalTree for Mem {
        fn kind(&self, path: &Path) -> io::Result<Option<LocalKind>> {
            Ok(self.items.get(path).copied())
        }

        fn children(&self, path: &Path) -> io::Result<Vec<OsString>> {
            if self.unreadable.iter().any(|p| p == path) {
                return Err(io::Error::other("access denied"));
            }
            Ok(self.items.keys().filter(|p| p.parent() == Some(path)).filter_map(|p| p.file_name().map(OsString::from)).collect())
        }

        fn remove_file(&mut self, path: &Path) -> io::Result<()> {
            if self.stuck.iter().any(|p| p == path) {
                return Err(io::Error::other("in use"));
            }
            self.items.remove(path).map(|_| ()).ok_or_else(|| io::Error::other("no such file"))
        }

        fn remove_folder(&mut self, path: &Path) -> io::Result<()> {
            if self.items.keys().any(|p| p.parent() == Some(path)) {
                return Err(io::Error::other("the folder is not empty"));
            }
            self.items.remove(path).map(|_| ()).ok_or_else(|| io::Error::other("no such folder"))
        }
    }

    fn blocked(rel: &str, _dir: bool) -> bool {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        name == "Thumbs.db" || name.ends_with(".log")
    }

    fn gone(m: &mut Mem, path: &str) -> (Gone, Vec<String>) {
        let mut removed = Vec::new();
        let g = remove_gone(m, Path::new(path), path, &blocked, &mut removed);
        removed.sort();
        (g, removed)
    }

    use LocalKind::{Folder, Own, ServerCopy};

    #[test]
    fn what_the_server_deleted_goes_and_what_is_this_pcs_own_stays() {
        // Only the server's files in it: all of it goes.
        let mut m = Mem::of(&[("keep.txt", ServerCopy), ("gone", Folder), ("gone/x.txt", ServerCopy), ("gone/inner", Folder), ("gone/inner/z.txt", ServerCopy), ("gone/empty", Folder)]);
        assert_eq!(gone(&mut m, "gone"), (Gone::Removed, vec!["gone".into(), "gone/empty".into(), "gone/inner".into(), "gone/inner/z.txt".into(), "gone/x.txt".into()]));
        assert_eq!(m.left(), ["keep.txt"]);

        // A file of the block list in it (made here, never uploaded): it stays with the folders above it, and
        // the server's files beside it go. Before, all of them stayed as placeholders that could not be opened.
        let mut m = Mem::of(&[
            ("gone", Folder),
            ("gone/x.txt", ServerCopy),
            ("gone/y.txt", ServerCopy),
            ("gone/Thumbs.db", Own),
            ("gone/inner", Folder),
            ("gone/inner/z.txt", ServerCopy),
            ("gone/inner/debug.log", Own),
            ("gone/clean", Folder),
            ("gone/clean/c.txt", ServerCopy),
        ]);
        assert_eq!(gone(&mut m, "gone"), (Gone::Kept, vec!["gone/clean".into(), "gone/clean/c.txt".into(), "gone/inner/z.txt".into(), "gone/x.txt".into(), "gone/y.txt".into()]));
        assert_eq!(m.left(), ["gone", "gone/Thumbs.db", "gone/inner", "gone/inner/debug.log"]);
        // A second look changes nothing.
        assert_eq!(gone(&mut m, "gone"), (Gone::Kept, vec![]));

        // A file with edits that are not uploaded, and a file made here: both stay.
        let mut m = Mem::of(&[("d", Folder), ("d/edited.txt", Own), ("d/new.txt", Own), ("d/old.txt", ServerCopy)]);
        assert_eq!(gone(&mut m, "d"), (Gone::Kept, vec!["d/old.txt".into()]));
        assert_eq!(m.left(), ["d", "d/edited.txt", "d/new.txt"]);

        // An item of the block list is not touched, whatever it is (a folder named so, or the server's file).
        let mut m = Mem::of(&[("d", Folder), ("d/build.log", ServerCopy), ("d/a.txt", ServerCopy)]);
        assert_eq!(gone(&mut m, "d"), (Gone::Kept, vec!["d/a.txt".into()]));
        assert_eq!(m.left(), ["d", "d/build.log"]);

        // One file alone.
        let mut m = Mem::of(&[("a.txt", ServerCopy), ("b.txt", Own)]);
        assert_eq!(gone(&mut m, "a.txt"), (Gone::Removed, vec!["a.txt".into()]));
        assert_eq!(gone(&mut m, "b.txt"), (Gone::Kept, vec![]));
        assert_eq!(gone(&mut m, "not-here.txt"), (Gone::Removed, vec![]));
        assert_eq!(m.left(), ["b.txt"]);
    }

    #[test]
    fn only_what_came_from_the_server_can_be_removed() {
        let held = |in_sync, modified, on_disk| Some(Held { in_sync, modified, on_disk, len: 10 });
        for only_cloud in [false, true] {
            // Made here, never synced: a file, and a folder (before the fix a folder was looked into and, when
            // empty, removed).
            assert_eq!(local_kind(false, false, None, only_cloud), Own);
            assert_eq!(local_kind(false, true, None, only_cloud), Own, "a folder made here is never removed");
            // A link is never followed and never removed, whatever Windows says about it.
            assert_eq!(local_kind(true, true, held(true, 0, 0), only_cloud), Own);
            assert_eq!(local_kind(true, false, held(true, 0, 0), only_cloud), Own);
            // A folder that came from the server is looked into.
            assert_eq!(local_kind(false, true, held(true, 0, 0), only_cloud), Folder);
            assert_eq!(local_kind(false, true, held(false, 0, 0), only_cloud), Folder);
            // A file with edits that are not uploaded.
            assert_eq!(local_kind(false, false, held(false, 0, 10), only_cloud), Own);
            assert_eq!(local_kind(false, false, held(true, 4, 10), only_cloud), Own);
            // The server's file, only in the cloud.
            assert_eq!(local_kind(false, false, held(true, 0, 0), only_cloud), ServerCopy);
            // The same, taken out of "in sync" by a rename or a move: no byte of it is here, so nothing of this
            // PC's is in it (before the fix it was kept, as a file that can't be opened).
            assert_eq!(local_kind(false, false, held(false, 0, 0), only_cloud), ServerCopy, "only in the cloud, not in sync");
            // A part of it is here: the rest is nowhere, so it can't be sent as a new file.
            assert_eq!(local_kind(false, false, held(true, 0, 4), only_cloud), ServerCopy);
            assert_eq!(local_kind(false, false, held(false, 0, 4), only_cloud), ServerCopy);
            assert_eq!(local_kind(false, false, held(false, 4, 4), only_cloud), Own, "something in it was written here");
            // An empty file that is not in sync may be this PC's (a file that was emptied here): it stays.
            let emptied = Some(Held { in_sync: false, modified: 0, on_disk: 0, len: 0 });
            assert_eq!(local_kind(false, false, emptied, only_cloud), Own, "an empty file that is not in sync");
            assert_eq!(local_kind(false, false, held(false, 3, 0), only_cloud), Own, "written to, not in sync");
        }
        // The server's file with its data on this disk: removed when the store says it was in sync, kept when
        // the store knows nothing about it.
        assert_eq!(local_kind(false, false, held(true, 0, 10), false), ServerCopy);
        assert_eq!(local_kind(false, false, held(true, 0, 10), true), Own);

        // A folder made here inside a folder the server deleted: it stays, with the folder above it.
        let mut m = Mem::of(&[("d", Folder), ("d/old.txt", ServerCopy), ("d/made-here", local_kind(false, true, None, false))]);
        assert_eq!(gone(&mut m, "d"), (Gone::Kept, vec!["d/old.txt".into()]));
        assert_eq!(m.left(), ["d", "d/made-here"]);
    }

    #[test]
    fn what_cannot_be_removed_is_tried_again() {
        // A file that is open in a program: the rest goes, the folder stays, and the caller is told to come back.
        let mut m = Mem::of(&[("d", Folder), ("d/open.txt", ServerCopy), ("d/a.txt", ServerCopy), ("d/sub", Folder), ("d/sub/b.txt", ServerCopy)]);
        m.stuck.push("d/open.txt".into());
        assert_eq!(gone(&mut m, "d"), (Gone::Failed, vec!["d/a.txt".into(), "d/sub".into(), "d/sub/b.txt".into()]));
        assert_eq!(m.left(), ["d", "d/open.txt"]);
        m.stuck.clear();
        assert_eq!(gone(&mut m, "d"), (Gone::Removed, vec!["d".into(), "d/open.txt".into()]));
        assert!(m.left().is_empty());

        // A folder that can't be read: nothing in it is touched, and it does not count as "kept for good".
        let mut m = Mem::of(&[("d", Folder), ("d/locked", Folder), ("d/locked/a.txt", ServerCopy), ("d/b.txt", ServerCopy)]);
        m.unreadable.push("d/locked".into());
        assert_eq!(gone(&mut m, "d"), (Gone::Failed, vec!["d/b.txt".into()]));
        assert_eq!(m.left(), ["d", "d/locked", "d/locked/a.txt"]);
    }

    #[test]
    fn where_an_item_went() {
        let root = r"C:\Users\me\Cloud Sync";
        let was = r"C:\Users\me\Cloud Sync\docs\a.txt";
        // Windows gives the path of an open file with \\?\ in front.
        assert_eq!(place(root, was, r"\\?\C:\Users\me\Cloud Sync\docs\a.txt"), Place::Same);
        assert_eq!(place(root, was, r"\\?\c:\users\ME\cloud sync\DOCS\A.TXT"), Place::Same);
        assert_eq!(place(root, was, r"\\?\C:\Users\me\Cloud Sync\docs\b.txt"), Place::InRoot);
        assert_eq!(place(root, was, r"\\?\C:\Users\me\Cloud Sync\a.txt"), Place::InRoot);
        assert_eq!(place(root, was, r"\\?\C:\$Recycle.Bin\S-1-5-21-1-2-3-1001\$RABC123.txt"), Place::RecycleBin);
        assert_eq!(place(root, was, r"\\?\C:\$RECYCLE.BIN\S-1-5-21-1-2-3-1001\$RXYZ"), Place::RecycleBin);
        // Inside a folder that is in the bin (the whole Cloud Sync folder was sent there, say): not "this item
        // was sent to the bin". No delete may follow from it.
        assert_eq!(place(root, was, r"\\?\C:\$Recycle.Bin\S-1-5-21-1-2-3-1001\$RABC123\docs\a.txt"), Place::Outside);
        // The bin's own record of an entry ("$I…") and its folders are not entries.
        assert_eq!(place(root, was, r"\\?\C:\$Recycle.Bin\S-1-5-21-1-2-3-1001\$IABC123.txt"), Place::Outside);
        assert_eq!(place(root, was, r"\\?\C:\$Recycle.Bin\S-1-5-21-1-2-3-1001"), Place::Outside);
        // Elsewhere on the drive; a folder whose name only starts like the Cloud Sync folder's is outside it.
        assert_eq!(place(root, was, r"\\?\C:\Users\me\Desktop\a.txt"), Place::Outside);
        assert_eq!(place(root, was, r"\\?\C:\Users\me\Cloud Sync (old 2026-12-04 1030)\docs\a.txt"), Place::Outside);
        assert_eq!(place(root, was, r"\\?\C:\Users\me\Cloud Sync2\a.txt"), Place::Outside);
        // A network share has no Recycle Bin of this kind.
        assert_eq!(place(r"\\srv\share\Cloud Sync", r"\\srv\share\Cloud Sync\a.txt", r"\\?\UNC\srv\share\Cloud Sync\a.txt"), Place::Same);
        assert_eq!(place(r"\\srv\share\Cloud Sync", r"\\srv\share\Cloud Sync\a.txt", r"\\?\UNC\srv\share\$Recycle.Bin\S-1\$Ra.txt"), Place::Outside);
    }

    #[test]
    fn a_failed_change_waits_longer_each_time_up_to_half_a_minute() {
        let mut wait = Duration::ZERO;
        let mut waits = Vec::new();
        for _ in 0..7 {
            wait = next_wait(wait);
            waits.push(wait.as_secs());
        }
        assert_eq!(waits, [2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn same_version_needs_size_and_time() {
        assert!(same_version(5, 100, &e(5, 100, false)));
        assert!(!same_version(5, 101, &e(5, 100, false)));
        assert!(!same_version(6, 100, &e(5, 100, false)));
        assert!(!same_version(5, 100, &e(5, 100, true)));
    }
}
