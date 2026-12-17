//! What changed in the Cloud Sync folder while the app was not running.
//!
//! Windows tells a sync app about a delete or a rename only while the app is connected. What the user did
//! while it was closed is found at the next start, by comparing what the store knows (`Row`) with what is on
//! the disk (`Seen`). This file holds the comparison alone: no Windows call, so it is tested on every OS.
//! engine.rs walks the disk before, and acts on the findings after (`Core::census`).
//!
//! The rules are made so that a wrong guess can never delete on the server:
//!
//! - Only items in a folder that is provably the folder the store means are looked at: a placeholder of that
//!   server folder (its id), filled on this disk, with the same NTFS id as when it was last seen, and so on up to
//!   the top. A folder that is new, empty, not filled yet, replaced or unreadable gives no finding at all.
//! - `Moved` needs the item's own placeholder (it carries the server id) at one other place, and nothing at the
//!   old one. The server is then asked to move, which destroys nothing.
//! - `Missing` says only "it is not here". engine.rs deletes on the server for it in one case: the file that was
//!   the local copy (its NTFS id, written down while the app ran) is an entry of the Recycle Bin now. In every
//!   other case the item comes back from the server.

use std::collections::HashMap;

use crate::store::parent_of;

/// One item on the disk, below the Cloud Sync folder.
#[derive(Debug, Clone)]
pub struct Seen {
    /// Its path as the server would name it ("a/b.txt").
    pub rel: String,
    pub is_dir: bool,
    /// The server id it carries when it is a placeholder; None for a file or folder made here.
    pub server_id: Option<String>,
    /// Its NTFS id, when it is a placeholder.
    pub local_id: Option<i64>,
    /// A folder whose content is on this disk (not a placeholder that Windows still has to fill).
    pub filled: bool,
}

/// One row of the store.
#[derive(Debug, Clone)]
pub struct Row {
    pub rel: String,
    pub id: String,
    pub is_dir: bool,
    /// The folder's items were made on this PC (see store.rs).
    pub listed: bool,
    /// The NTFS id of its local copy when the app last saw it.
    pub local_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// At its place, with another NTFS id than the store has: to write down.
    Here { rel: String, local_id: i64 },
    /// Its placeholder is at `to` now, and nothing is at `from`.
    Moved { from: String, to: String },
    /// Not at its place and not elsewhere in the folder.
    Missing { rel: String, local_id: Option<i64> },
}

/// Compares the store with the disk. `blocked(path, is_folder)`: the block list; its items are never looked at.
pub fn compare(rows: &[Row], seen: &[Seen], blocked: &dyn Fn(&str, bool) -> bool) -> Vec<Finding> {
    let row_at: HashMap<&str, &Row> = rows.iter().map(|r| (r.rel.as_str(), r)).collect();
    let seen_at: HashMap<&str, &Seen> = seen.iter().map(|s| (s.rel.as_str(), s)).collect();
    // Windows names: one name in any letter case.
    let seen_lower: HashMap<String, &Seen> = seen.iter().map(|s| (s.rel.to_lowercase(), s)).collect();
    let mut with_id: HashMap<&str, Vec<&Seen>> = HashMap::new();
    for s in seen {
        if let Some(id) = &s.server_id {
            with_id.entry(id.as_str()).or_default().push(s);
        }
    }

    // The folder `rel` on the disk is the folder the store means, filled, and so is every folder above it.
    let mut open: HashMap<String, bool> = HashMap::new();
    fn is_open<'a>(rel: &'a str, row_at: &HashMap<&str, &'a Row>, seen_at: &HashMap<&str, &Seen>, open: &mut HashMap<String, bool>) -> bool {
        if let Some(known) = open.get(rel) {
            return *known;
        }
        let answer = (|| {
            let row = row_at.get(rel)?;
            if !row.is_dir || !row.listed {
                return None;
            }
            if rel.is_empty() {
                return Some(true);
            }
            let s = seen_at.get(rel)?;
            let same_folder = s.is_dir && s.filled && s.server_id.as_deref() == Some(row.id.as_str());
            let same_object = row.local_id.is_none() || row.local_id == s.local_id;
            Some(same_folder && same_object && is_open(parent_of(rel), row_at, seen_at, open))
        })()
        .unwrap_or(false);
        open.insert(rel.to_string(), answer);
        answer
    }

    let mut out = Vec::new();
    for row in rows.iter().filter(|r| !r.rel.is_empty()) {
        if blocked(&row.rel, row.is_dir) {
            continue;
        }
        if let Some(s) = seen_at.get(row.rel.as_str()) {
            // At its place. Its NTFS id is written down when this is the server's item, in a folder of any kind.
            if s.is_dir == row.is_dir && s.server_id.as_deref() == Some(row.id.as_str()) {
                if let Some(id) = s.local_id.filter(|id| row.local_id != Some(*id)) {
                    out.push(Finding::Here { rel: row.rel.clone(), local_id: id });
                }
            }
            continue;
        }
        if !is_open(parent_of(&row.rel), &row_at, &seen_at, &mut open) {
            continue; // nothing can be said about what is in this folder
        }
        // Its own placeholder at another place?
        let same: &[&Seen] = with_id.get(row.id.as_str()).map_or(&[], |v| v.as_slice());
        if !same.is_empty() {
            let fits = |s: &Seen| {
                s.is_dir == row.is_dir && !row_at.contains_key(s.rel.as_str()) && (row.local_id.is_none() || row.local_id == s.local_id)
            };
            // Exactly one, and it is free to take: anything else is unclear and left alone.
            if same.len() == 1 && fits(same[0]) {
                out.push(Finding::Moved { from: row.rel.clone(), to: same[0].rel.clone() });
            }
            continue;
        }
        // Another item has its name (in another letter case): not missing, replaced.
        if seen_lower.contains_key(&row.rel.to_lowercase()) {
            continue;
        }
        out.push(Finding::Missing { rel: row.rel.clone(), local_id: row.local_id });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(rel: &str, id: &str, dir: bool, local: Option<i64>) -> Row {
        Row { rel: rel.into(), id: id.into(), is_dir: dir, listed: dir, local_id: local }
    }

    /// A placeholder on the disk.
    fn ph(rel: &str, id: &str, dir: bool, local: i64) -> Seen {
        Seen { rel: rel.into(), is_dir: dir, server_id: Some(id.into()), local_id: Some(local), filled: dir }
    }

    /// A file or folder made here.
    fn plain(rel: &str, dir: bool) -> Seen {
        Seen { rel: rel.into(), is_dir: dir, server_id: None, local_id: None, filled: dir }
    }

    fn none(_: &str, _: bool) -> bool {
        false
    }

    /// The store of a small account: the top, "docs" (opened here) with two files and a sub-folder, a file at the top.
    fn rows() -> Vec<Row> {
        vec![
            row("", "0", true, None),
            row("docs", "1", true, Some(101)),
            row("docs/a.txt", "2", false, Some(102)),
            row("docs/b.txt", "3", false, Some(103)),
            row("docs/sub", "4", true, Some(104)),
            row("docs/sub/deep.txt", "5", false, Some(105)),
            row("top.txt", "6", false, Some(106)),
        ]
    }

    fn disk() -> Vec<Seen> {
        vec![
            ph("docs", "1", true, 101),
            ph("docs/a.txt", "2", false, 102),
            ph("docs/b.txt", "3", false, 103),
            ph("docs/sub", "4", true, 104),
            ph("docs/sub/deep.txt", "5", false, 105),
            ph("top.txt", "6", false, 106),
        ]
    }

    fn without(mut d: Vec<Seen>, rels: &[&str]) -> Vec<Seen> {
        d.retain(|s| !rels.contains(&s.rel.as_str()));
        d
    }

    fn missing(rel: &str, local: i64) -> Finding {
        Finding::Missing { rel: rel.into(), local_id: Some(local) }
    }

    fn moved(from: &str, to: &str) -> Finding {
        Finding::Moved { from: from.into(), to: to.into() }
    }

    #[test]
    fn nothing_changed_gives_nothing() {
        assert_eq!(compare(&rows(), &disk(), &none), vec![]);
        // A file made here while the app was closed is not a finding either: it uploads on its own.
        let mut d = disk();
        d.push(plain("docs/new.txt", false));
        d.push(plain("made here", true));
        d.push(plain("made here/x.txt", false));
        assert_eq!(compare(&rows(), &d, &none), vec![]);
    }

    #[test]
    fn an_item_that_is_not_there_is_missing_and_what_was_in_it_is_not_asked_about() {
        assert_eq!(compare(&rows(), &without(disk(), &["docs/a.txt"]), &none), vec![missing("docs/a.txt", 102)]);
        assert_eq!(compare(&rows(), &without(disk(), &["top.txt", "docs/b.txt"]), &none), vec![missing("docs/b.txt", 103), missing("top.txt", 106)]);
        // A folder: one finding for the folder, none for what was in it.
        assert_eq!(compare(&rows(), &without(disk(), &["docs/sub", "docs/sub/deep.txt"]), &none), vec![missing("docs/sub", 104)]);
        assert_eq!(compare(&rows(), &without(disk(), &["docs", "docs/a.txt", "docs/b.txt", "docs/sub", "docs/sub/deep.txt"]), &none), vec![missing("docs", 101)]);
        // An item whose NTFS id was never written down is missing too; engine.rs can prove nothing for it.
        let mut r = rows();
        r[2].local_id = None;
        assert_eq!(compare(&r, &without(disk(), &["docs/a.txt"]), &none), vec![Finding::Missing { rel: "docs/a.txt".into(), local_id: None }]);
    }

    #[test]
    fn a_placeholder_at_another_place_is_a_move() {
        // Renamed in its folder.
        let mut d = without(disk(), &["docs/a.txt"]);
        d.push(ph("docs/renamed.txt", "2", false, 102));
        assert_eq!(compare(&rows(), &d, &none), vec![moved("docs/a.txt", "docs/renamed.txt")]);
        // Only the letter case changed.
        let mut d = without(disk(), &["docs/a.txt"]);
        d.push(ph("docs/A.TXT", "2", false, 102));
        assert_eq!(compare(&rows(), &d, &none), vec![moved("docs/a.txt", "docs/A.TXT")]);
        // Moved to another folder, also one made here while the app was closed.
        let mut d = without(disk(), &["docs/a.txt", "top.txt"]);
        d.push(ph("docs/sub/a.txt", "2", false, 102));
        d.push(plain("new folder", true));
        d.push(ph("new folder/top.txt", "6", false, 106));
        assert_eq!(compare(&rows(), &d, &none), vec![moved("docs/a.txt", "docs/sub/a.txt"), moved("top.txt", "new folder/top.txt")]);
        // A folder with what is in it: one move, of the folder.
        let mut d = without(disk(), &["docs/sub", "docs/sub/deep.txt"]);
        d.push(ph("docs/sub2", "4", true, 104));
        d.push(ph("docs/sub2/deep.txt", "5", false, 105));
        assert_eq!(compare(&rows(), &d, &none), vec![moved("docs/sub", "docs/sub2")]);
        // An item whose NTFS id was never written down: the server id on the placeholder is enough for a move.
        let mut r = rows();
        r[2].local_id = None;
        let mut d = without(disk(), &["docs/a.txt"]);
        d.push(ph("docs/renamed.txt", "2", false, 777));
        assert_eq!(compare(&r, &d, &none), vec![moved("docs/a.txt", "docs/renamed.txt")]);
    }

    #[test]
    fn what_is_unclear_is_left_alone() {
        // Two placeholders of the same server file.
        let mut d = without(disk(), &["docs/a.txt"]);
        d.push(ph("docs/one.txt", "2", false, 102));
        d.push(ph("docs/two.txt", "2", false, 900));
        assert_eq!(compare(&rows(), &d, &none), vec![]);
        // A placeholder of that server file, but another file than the one the store saw (another NTFS id).
        let mut d = without(disk(), &["docs/a.txt"]);
        d.push(ph("docs/other.txt", "2", false, 900));
        assert_eq!(compare(&rows(), &d, &none), vec![]);
        // Its placeholder sits where the store has another item.
        let mut d = without(disk(), &["docs/a.txt", "docs/b.txt"]);
        d.push(ph("docs/b.txt", "2", false, 102));
        assert_eq!(compare(&rows(), &d, &none), vec![]);
        // A file made here has its name now (the same, or in another letter case): replaced, not missing.
        let mut d = without(disk(), &["docs/a.txt", "top.txt"]);
        d.push(plain("docs/a.txt", false));
        d.push(plain("TOP.TXT", false));
        assert_eq!(compare(&rows(), &d, &none), vec![]);
        // An item of the block list.
        assert_eq!(compare(&rows(), &without(disk(), &["docs/a.txt"]), &|p, _| p.ends_with("a.txt")), vec![]);
    }

    #[test]
    fn a_folder_that_is_not_provably_the_same_gives_no_finding() {
        let gone = ["docs/a.txt", "docs/b.txt", "docs/sub", "docs/sub/deep.txt"];
        // The folder is a placeholder Windows has not filled (the Cloud Sync folder was made anew): its
        // items are not "missing".
        let mut d = without(disk(), &gone);
        d[0].filled = false;
        assert_eq!(compare(&rows(), &d, &none), vec![]);
        // A folder made here under the same name (not the server's folder).
        let mut d = without(disk(), &gone);
        d[0] = plain("docs", true);
        assert_eq!(compare(&rows(), &d, &none), vec![]);
        // The placeholder of another server folder.
        let mut d = without(disk(), &gone);
        d[0] = ph("docs", "99", true, 101);
        assert_eq!(compare(&rows(), &d, &none), vec![]);
        // The same server folder, but another folder on the disk than the store saw (another NTFS id): only its
        // new id is written down. At the next start it is known.
        let mut d = without(disk(), &gone);
        d[0] = ph("docs", "1", true, 555);
        assert_eq!(compare(&rows(), &d, &none), vec![Finding::Here { rel: "docs".into(), local_id: 555 }]);
        // A folder the store does not have as listed.
        let mut r = rows();
        r[1].listed = false;
        assert_eq!(compare(&r, &without(disk(), &gone), &none), vec![]);
        // One level up is not the same folder: nothing below it counts, however deep.
        let mut d = without(disk(), &["docs/sub/deep.txt"]);
        d[0] = ph("docs", "1", true, 555);
        assert_eq!(compare(&rows(), &d, &none), vec![Finding::Here { rel: "docs".into(), local_id: 555 }]);
        // The top is not listed in the store (database new or lost): nothing at all, with an empty disk too.
        let mut r = rows();
        r[0].listed = false;
        assert_eq!(compare(&r, &[], &none), vec![]);
        assert_eq!(compare(&rows()[1..], &[], &none), vec![]);
    }

    #[test]
    fn an_empty_folder_with_a_full_store_is_all_missing_and_proves_nothing() {
        // The Cloud Sync folder is there and empty. The comparison can only say "missing" for the top items:
        // whether anything is deleted is decided in engine.rs, by where the files are. Here: never "moved", and
        // nothing about what was inside the folders.
        assert_eq!(compare(&rows(), &[], &none), vec![missing("docs", 101), missing("top.txt", 106)]);
    }

    #[test]
    fn an_id_that_was_not_known_is_written_down() {
        let mut r = rows();
        r[2].local_id = None;
        r[6].local_id = Some(1);
        assert_eq!(
            compare(&r, &disk(), &none),
            vec![Finding::Here { rel: "docs/a.txt".into(), local_id: 102 }, Finding::Here { rel: "top.txt".into(), local_id: 106 }]
        );
        // Also in a folder that is not the same as before: it is the item at its place.
        let mut d = disk();
        d[0] = ph("docs", "1", true, 555);
        let found = compare(&r, &d, &none);
        assert!(found.contains(&Finding::Here { rel: "docs/a.txt".into(), local_id: 102 }), "{found:?}");
    }
}
