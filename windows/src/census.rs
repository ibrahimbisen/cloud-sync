//! What changed in the Cloud Sync folder while the app was not running.
//!
//! Windows tells a sync app about a delete or a rename only while the app is connected. What the user did
//! while it was closed is found at the next start, by comparing what the store knows (`Row`) with what is on
//! the disk (`Seen`). This file holds the comparison alone: no Windows call, so it is tested on every OS.
//! engine.rs walks the disk before, and acts on the findings after (`Core::census`).
//!
//! The rules are made so that a wrong guess can never delete on the server:
//!
//! - `Moved` needs the item's own placeholder (it carries the server id) at exactly one other place. The server is then
//!   asked to move, which destroys nothing. It counts wherever the item came from, also from a folder that is gone.
//! - `Missing` is only said of an item in a folder that is provably the folder the store means: a placeholder of that
//!   server folder (its id), filled on this disk, with the same NTFS id as when it was last seen, and so on up to the top
//!   (or up to a folder that was moved). A folder that is new, empty, not filled yet, replaced or unreadable gives none.
//! - `Missing` says only "it is not here". engine.rs deletes on the server for it in one case: the file that was
//!   the local copy (its NTFS id, written down while the app ran) is an entry of the Recycle Bin now. In every
//!   other case the item comes back from the server.
//! - The server is told in an order in which each change finds what it needs (`in_order`): what was moved out of a
//!   folder leaves it before the folder is deleted.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::store::{join, parent_of, Noted};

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
    /// Its placeholder is at `to` now, and not at its place.
    Moved { from: String, to: String },
    /// Not at its place and not elsewhere in the folder.
    Missing { rel: String, local_id: Option<i64> },
}

/// The rows as they will be when the server knows the changes that waited when the app ended.
pub struct Replayed {
    /// `rel` is the path on this PC.
    pub rows: Vec<Row>,
    /// Path on this PC -> path in the store, where the two differ.
    pub stored: HashMap<String, String>,
    /// The changes that still count, the oldest first.
    pub waiting: Vec<Noted>,
}

/// Goes through the changes that waited for the server when the app ended (`Noted`, written down as they were made).
/// What the user did after that is found by comparing the outcome with the disk.
///
/// A deletion counts only when the store still has that very item (its server id) at the path, and `here(path, id)`,
/// the item is back on this PC, says no. A rename needs the item to be in the store. So changes that an older version
/// of the app sent or took back meanwhile are dropped.
///
/// Before, they were in memory only. After a restart a rename or an item in the Recycle Bin was found again; an item
/// that was deleted for good, moved out of the folder, or changed in a renamed folder was not, and came back.
pub fn replay(rows: Vec<Row>, noted: Vec<Noted>, here: &dyn Fn(&str, &str) -> bool) -> Replayed {
    if noted.is_empty() {
        return Replayed { rows, stored: HashMap::new(), waiting: vec![] };
    }
    let mut at: BTreeMap<String, (String, Row)> = rows.into_iter().map(|r| (r.rel.clone(), (r.rel.clone(), r))).collect();
    fn take(at: &mut BTreeMap<String, (String, Row)>, top: &str) -> Vec<(String, (String, Row))> {
        let below: Vec<String> = at.range(format!("{top}/")..format!("{top}0")).map(|(k, _)| k.clone()).collect();
        std::iter::once(top.to_string()).chain(below).filter_map(|k| at.remove_entry(&k)).collect()
    }
    let mut waiting = Vec::new();
    for mut n in noted {
        // The item has another place by now than the change says (an earlier rename was put back): its id counts.
        if let Noted::Rename { from, id, .. } = &mut n {
            if at.get(from.as_str()).is_none_or(|(_, r)| r.id != *id) {
                let mut same = at.iter().filter(|(_, (_, r))| r.id == *id && !id.is_empty()).map(|(k, _)| k);
                if let (Some(one), None) = (same.next(), same.next()) {
                    *from = one.clone();
                }
            }
        }
        let is = |path: &str, id: &str| !path.is_empty() && at.get(path).is_some_and(|(_, r)| r.id == id);
        let counts = match &n {
            Noted::Rename { from, to, id, .. } => !to.is_empty() && is(from, id),
            Noted::DeleteFile { path, id, .. } | Noted::DeleteDirectory { path, id, .. } | Noted::MovedOut { path, id, .. } => is(path, id) && !here(path, id),
        };
        if !counts {
            continue;
        }
        match &n {
            Noted::Rename { from, to, .. } => {
                let moved = take(&mut at, from);
                take(&mut at, to);
                for (k, row) in moved {
                    at.insert(format!("{to}{}", &k[from.len()..]), row);
                }
            }
            Noted::DeleteFile { path, .. } | Noted::DeleteDirectory { path, .. } | Noted::MovedOut { path, .. } => {
                take(&mut at, path);
            }
        }
        waiting.push(n);
    }
    let mut stored = HashMap::new();
    let rows = at
        .into_iter()
        .map(|(rel, (was, row))| {
            if rel != was {
                stored.insert(rel.clone(), was);
            }
            Row { rel, ..row }
        })
        .collect();
    Replayed { rows, stored, waiting }
}

/// Compares the store with the disk. `blocked(path, is_folder)`: the block list; none of its items is ever missing.
///
/// The paths of the findings are those of the store, as if nothing had happened yet (see `in_order`).
///
/// Before, an item was only looked for when the folder it came from was still at its place, and when the store had no
/// other item where it is now. So nothing was said about the files that were moved out of a folder that was deleted then:
/// the folder was deleted on the server with these files in it, and one that was only in the cloud was nowhere any more.
/// Two files that had changed names, a file with a new name in a folder with a new name, and a file with the name of one
/// that was recycled could not be opened, or came up as conflict copies.
pub fn compare(rows: &[Row], seen: &[Seen], blocked: &dyn Fn(&str, bool) -> bool) -> Vec<Finding> {
    let ids: HashSet<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    let known: HashSet<&str> = rows.iter().map(|r| r.rel.as_str()).collect();
    let seen_at: HashMap<&str, &Seen> = seen.iter().map(|s| (s.rel.as_str(), s)).collect();
    // Windows names: one name in any letter case.
    let seen_lower: HashMap<String, &Seen> = seen.iter().map(|s| (s.rel.to_lowercase(), s)).collect();
    let mut with_id: HashMap<&str, Vec<&Seen>> = HashMap::new();
    for s in seen {
        if let Some(id) = &s.server_id {
            with_id.entry(id.as_str()).or_default().push(s);
        }
    }
    let mut sorted: Vec<&Row> = rows.iter().collect();
    sorted.sort_by(|a, b| a.rel.cmp(&b.rel)); // (a folder before what is in it)

    // The folders of the store that are on this disk for certain and filled -> where they are.
    let mut open: HashMap<&str, String> = HashMap::new();
    let mut out = Vec::new();
    for row in sorted {
        if row.rel.is_empty() {
            if row.is_dir && row.listed {
                open.insert("", String::new());
            }
            continue;
        }
        let parent = open.get(parent_of(&row.rel));
        // Where it is when nobody touched it: its folder can have another name by now.
        let expected = parent.map_or_else(|| row.rel.clone(), |p| join(p, row.rel.rsplit('/').next().unwrap_or("")));
        let is_it = |s: &&Seen| s.is_dir == row.is_dir && s.server_id.as_deref() == Some(row.id.as_str());
        let same_object = |s: &Seen| row.local_id.is_none() || row.local_id == s.local_id;
        let fills = |s: &Seen| row.is_dir && row.listed && s.filled && same_object(s);
        if let Some(s) = seen_at.get(expected.as_str()).copied().filter(is_it) {
            // At its place. Its NTFS id is written down when this is the server's item, in a folder of any kind.
            if let Some(id) = s.local_id.filter(|id| row.local_id != Some(*id)) {
                out.push(Finding::Here { rel: row.rel.clone(), local_id: id });
            }
            // (In a folder that was made here, and that the store does not have: by its NTFS id it is that very folder. Before,
            // nothing was said about what was in it: a file that was deleted there stayed on the server, and was not shown here.)
            let in_a_new_one = row.local_id.is_some() && !known.contains(parent_of(&row.rel));
            if (parent.is_some() || in_a_new_one) && fills(s) {
                open.insert(&row.rel, expected);
            }
            continue;
        }
        // Its own placeholder at another place? Exactly one: anything else is unclear and left alone.
        let same: &[&Seen] = with_id.get(row.id.as_str()).map_or(&[], |v| v.as_slice());
        if !same.is_empty() {
            if let [s] = same {
                if s.is_dir == row.is_dir && same_object(s) {
                    out.push(Finding::Moved { from: row.rel.clone(), to: s.rel.clone() });
                    if fills(s) {
                        open.insert(&row.rel, s.rel.clone());
                    }
                }
            }
            continue;
        }
        // An item of the block list: only a new name counts (the server is asked to move it, which destroys nothing). That it
        // is not here says nothing, and stays so when it is taken off the list.
        if parent.is_none() || blocked(&row.rel, row.is_dir) {
            continue; // nothing can be said about what is in this folder
        }
        // Something made here has its name (in any letter case): not missing, replaced. Another item of the server that got
        // its name says nothing about where this one is.
        if seen_lower.get(&expected.to_lowercase()).is_some_and(|s| !s.server_id.as_deref().is_some_and(|id| ids.contains(id))) {
            continue;
        }
        out.push(Finding::Missing { rel: row.rel.clone(), local_id: row.local_id });
    }
    out
}

/// What the server is to be told of one item: its path before all of it, and its new one (None: it is deleted).
pub type Told = (String, Option<String>);

/// Puts changes that were found together in an order in which they can be sent one after the other. Returns (which of
/// `all`, its path by then, its new path):
///
/// - What is moved out of a folder goes before the folder is deleted.
/// - An item that has a name goes before another one gets it, and a folder before what is moved into it.
/// - Where that is a circle (two files changed names), one of them gets a name in between: `between(path)`, one that nobody
///   has, in the folder of that path. It is the item's own folder where that one stays, else the top: moved out of a shared
///   folder and back, a file could become another one for the server, or not be let in again.
pub fn in_order(all: &[Told], between: &mut dyn FnMut(&str) -> String) -> Vec<(usize, String, Option<String>)> {
    // Path on the server by now -> which.
    let mut at: BTreeMap<String, usize> = all.iter().enumerate().map(|(i, (from, _))| (from.clone(), i)).collect();
    let mut targets: HashSet<&str> = all.iter().filter_map(|(_, to)| to.as_deref()).collect();
    let mut from: Vec<String> = all.iter().map(|(f, _)| f.clone()).collect();
    let below = |at: &BTreeMap<String, usize>, top: &str| -> Vec<usize> { at.range(format!("{top}/")..format!("{top}0")).map(|(_, i)| *i).collect() };
    fn above(path: &str) -> impl Iterator<Item = &str> {
        path.match_indices('/').map(|(i, _)| &path[..i])
    }
    let mut left: Vec<usize> = (0..all.len()).collect();
    left.sort_by_key(|i| all[*i].1.as_deref().map_or(usize::MAX, |to| to.matches('/').count()));
    let mut parked = HashSet::new();
    let mut out = Vec::new();
    while !left.is_empty() {
        let before = left.len();
        left.retain(|&i| {
            let ready = match &all[i].1 {
                Some(to) => {
                    let taken = |p: &str| at.get(p).is_some_and(|o| *o != i);
                    !taken(to) && !above(to).any(|p| taken(p) || at.get(p) == Some(&i) || targets.contains(p))
                }
                None => !below(&at, &from[i]).iter().any(|o| all[*o].1.is_some()),
            };
            if !ready {
                return true;
            }
            let was = from[i].clone();
            at.remove(&was);
            if let Some(to) = &all[i].1 {
                targets.remove(to.as_str());
                for o in below(&at, &was) {
                    at.remove(&from[o]);
                    from[o] = format!("{to}{}", &from[o][was.len()..]);
                    at.insert(from[o].clone(), o);
                }
            }
            out.push((i, was, all[i].1.clone()));
            false
        });
        if left.len() < before {
            continue;
        }
        // Each waits for another one. (Best is one whose place is the new one of another.)
        let free = |i: &&usize| all[**i].1.is_some() && !parked.contains(*i);
        let Some(&i) = left.iter().filter(free).find(|i| targets.contains(from[**i].as_str())).or_else(|| left.iter().find(free)) else { break };
        parked.insert(i);
        let was = from[i].clone();
        let name = match above(&was).any(|p| at.contains_key(p)) {
            true => between(was.rsplit('/').next().unwrap_or(&was)),
            false => between(&was),
        };
        at.remove(&was);
        for o in below(&at, &was) {
            at.remove(&from[o]);
            from[o] = format!("{name}{}", &from[o][was.len()..]);
            at.insert(from[o].clone(), o);
        }
        at.insert(name.clone(), i);
        from[i] = name.clone();
        out.push((i, was, Some(name)));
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
    fn changes_that_waited_when_the_app_ended_go_on() {
        let rename = |from: &str, to: &str, id: &str| Noted::Rename { from: from.into(), to: to.into(), id: id.into(), replaced: None, local_id: None };
        let delete = |path: &str, id: &str| Noted::DeleteFile { path: path.into(), id: id.into(), local_id: None, guess: false };
        let nowhere = |_: &str, _: &str| false;
        // A folder renamed, a file in it renamed and another one deleted for good, the folder renamed once more.
        let noted = vec![rename("docs", "d2", "1"), rename("d2/a.txt", "d2/z.txt", "2"), delete("d2/b.txt", "3"), rename("d2", "d3", "1")];
        let r = replay(rows(), noted.clone(), &nowhere);
        assert_eq!(r.waiting, noted);
        let rels: Vec<&str> = r.rows.iter().map(|r| r.rel.as_str()).collect();
        assert_eq!(rels, ["", "d3", "d3/sub", "d3/sub/deep.txt", "d3/z.txt", "top.txt"]);
        assert_eq!((r.stored["d3/z.txt"].as_str(), r.stored["d3/sub/deep.txt"].as_str(), r.stored.contains_key("top.txt")), ("docs/a.txt", "docs/sub/deep.txt", false));
        // The disk is like that: nothing more is found. What was done while the app was closed is.
        let mut d = vec![ph("d3", "1", true, 101), ph("d3/z.txt", "2", false, 102), ph("d3/sub", "4", true, 104), ph("d3/sub/deep.txt", "5", false, 105), ph("top.txt", "6", false, 106)];
        assert_eq!(compare(&r.rows, &d, &none), vec![]);
        d[1].rel = "d3/y.txt".into();
        d.remove(3);
        assert_eq!(compare(&r.rows, &d, &none), vec![missing("d3/sub/deep.txt", 105), moved("d3/z.txt", "d3/y.txt")]);

        // A folder's new name was put back before the app ended: the file in it that has a new name is found by its id. A
        // deletion that says another place than the store does not count.
        let r = replay(rows(), vec![rename("d9/a.txt", "docs/z.txt", "2"), delete("d9/b.txt", "3")], &nowhere);
        assert_eq!(r.waiting, vec![rename("docs/a.txt", "docs/z.txt", "2")]);

        // Dropped: another item is in the store there (the change arrived, or an older version undid it), the item is
        // back on this PC, or the store does not know it.
        assert!(replay(rows(), vec![delete("top.txt", "other"), rename("top.txt", "t2", "other"), rename("top.txt", "t2", ""), delete("none", "6"), delete("", "0")], &nowhere).waiting.is_empty());
        let back = replay(rows(), vec![delete("top.txt", "6")], &|p, id| (p, id) == ("top.txt", "6"));
        assert!(back.waiting.is_empty() && back.rows.len() == rows().len());
        // Sent twice (the app ended before it could write down that it was sent): once.
        assert_eq!(replay(rows(), vec![delete("top.txt", "6"), delete("top.txt", "6")], &nowhere).waiting.len(), 1);
        // A file takes the place of another, and there and back again.
        let r = replay(rows(), vec![rename("docs/a.txt", "top.txt", "2"), rename("top.txt", "x", "2"), rename("x", "docs/a.txt", "2")], &nowhere);
        assert!(r.waiting.len() == 3 && r.stored.is_empty() && !r.rows.iter().any(|r| r.id == "6"));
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
    fn what_is_found_does_not_depend_on_what_became_of_the_folder() {
        // Moved out of a folder that is gone then, two folders deep. (The cloud-only file would go with it on the server.)
        let mut d = without(disk(), &["docs", "docs/a.txt", "docs/b.txt", "docs/sub", "docs/sub/deep.txt"]);
        d.extend([plain("new", true), ph("new/a.txt", "2", false, 102), ph("new/deep.txt", "5", false, 105)]);
        assert_eq!(compare(&rows(), &d, &none), vec![missing("docs", 101), moved("docs/a.txt", "new/a.txt"), moved("docs/sub/deep.txt", "new/deep.txt")]);
        // The folder has a new name, and so has a file in it; another one in it is gone. A new folder has the old name.
        let d = vec![ph("d2", "1", true, 101), ph("d2/z.txt", "2", false, 102), ph("d2/sub", "4", true, 104), ph("d2/sub/deep.txt", "5", false, 105), plain("docs", true), plain("docs/b.txt", false), ph("top.txt", "6", false, 106)];
        assert_eq!(compare(&rows(), &d, &none), vec![moved("docs", "d2"), moved("docs/a.txt", "d2/z.txt"), missing("docs/b.txt", 103)]);
        // Two files changed names; one has the name of another that is gone.
        let mut d = without(disk(), &["docs/a.txt", "docs/b.txt"]);
        d.extend([ph("docs/b.txt", "2", false, 102), ph("docs/a.txt", "3", false, 103)]);
        assert_eq!(compare(&rows(), &d, &none), vec![moved("docs/a.txt", "docs/b.txt"), moved("docs/b.txt", "docs/a.txt")]);
        let mut d = without(disk(), &["docs/a.txt", "docs/b.txt"]);
        d.push(ph("docs/b.txt", "2", false, 102));
        assert_eq!(compare(&rows(), &d, &none), vec![moved("docs/a.txt", "docs/b.txt"), missing("docs/b.txt", 103)]);
    }

    #[test]
    fn changes_found_together_are_told_in_an_order_that_works() {
        let run = |all: &[(&str, Option<&str>)]| -> Vec<String> {
            let all: Vec<Told> = all.iter().map(|(f, t)| (f.to_string(), t.map(String::from))).collect();
            let mut n = 0;
            let out = in_order(&all, &mut |_| {
                n += 1;
                format!("t{n}")
            });
            // Carried out as a server does it: a move needs its item, the folder it goes to, and a free name.
            let mut tree: std::collections::BTreeSet<String> = all.iter().map(|(f, _)| f.clone()).collect();
            for (_, from, to) in &out {
                assert!(tree.contains(from), "{from} is not there: {out:?}");
                let parts: Vec<String> = tree.iter().filter(|p| *p == from || p.starts_with(&format!("{from}/"))).cloned().collect();
                tree.retain(|p| !parts.contains(p));
                if let Some(to) = to {
                    assert!(!tree.contains(to), "{to} is taken: {out:?}");
                    tree.extend(parts.iter().map(|p| format!("{to}{}", &p[from.len()..])));
                }
            }
            let want: std::collections::BTreeSet<String> = all.iter().filter_map(|(_, t)| t.clone()).collect();
            assert_eq!(tree, want, "{out:?}");
            out.iter().map(|(_, f, t)| format!("{f}>{}", t.as_deref().unwrap_or("-"))).collect()
        };
        assert_eq!(run(&[("mv", None), ("mv/a", Some("new/a"))]), ["mv/a>new/a", "mv>-"]);
        assert_eq!(run(&[("a", Some("b")), ("b", Some("c"))]), ["b>c", "a>b"]);
        assert_eq!(run(&[("a", Some("b")), ("b", Some("a"))]), ["a>t1", "b>a", "t1>b"]);
        assert_eq!(run(&[("new", Some("old")), ("old", None)]), ["old>-", "new>old"]);
        // A folder and what is in it; a folder that goes into the one that was in it.
        assert_eq!(run(&[("d", Some("e")), ("d/a", Some("e/z"))]), ["d>e", "e/a>e/z"]);
        assert_eq!(run(&[("inv", Some("in/inv")), ("inv/in", Some("in"))]), ["inv/in>in", "inv>in/inv"]);
        // A folder makes room for a new one of its name; a file takes the name of its folder, which is deleted.
        assert_eq!(run(&[("d", Some("d-old")), ("x", Some("d/x"))]), ["d>d-old", "x>d/x"]);
        assert_eq!(run(&[("p", None), ("p/x", Some("p"))]), ["p/x>t1", "p>-", "t1>p"]);
        assert_eq!(run(&[("a", Some("a/k")), ("c", Some("a"))]), ["a>t1", "c>a", "t1>a/k"]);
        // Two circles at once, one of them of folders with something in them.
        assert_eq!(run(&[("a", Some("b")), ("b", Some("a")), ("x", Some("y")), ("y", Some("z")), ("z", Some("x")), ("x/f", Some("y/g"))]).len(), 8);
        // The name in between is in the item's folder, but not in one that goes or gets another name itself.
        let asked = |all: &[(&str, Option<&str>)]| {
            let all: Vec<Told> = all.iter().map(|(f, t)| (f.to_string(), t.map(String::from))).collect();
            let mut asked = Vec::new();
            in_order(&all, &mut |p| {
                asked.push(p.to_string());
                format!("{p}~")
            });
            asked
        };
        assert_eq!(asked(&[("s/d/a", Some("s/d/b")), ("s/d/b", Some("s/d/a"))]), ["s/d/a"]);
        assert_eq!(asked(&[("p", None), ("p/x", Some("p"))]), ["x"]);
        // Many of them take no time.
        let names: Vec<(String, String)> = (0..20_000).map(|i| (format!("a/{i}"), format!("b/{i}"))).collect();
        let began = std::time::Instant::now();
        let all: Vec<(&str, Option<&str>)> = names.iter().map(|(a, b)| (a.as_str(), Some(b.as_str()))).collect();
        let told: Vec<Told> = all.iter().map(|(f, t)| (f.to_string(), t.map(String::from))).collect();
        assert!(in_order(&told, &mut |_| unreachable!()).len() == 20_000 && began.elapsed().as_secs() < 5, "{:?}", began.elapsed());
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
        // A file made here has its name now (the same, or in another letter case): replaced, not missing.
        let mut d = without(disk(), &["docs/a.txt", "top.txt"]);
        d.push(plain("docs/a.txt", false));
        d.push(plain("TOP.TXT", false));
        assert_eq!(compare(&rows(), &d, &none), vec![]);
        // An item of the block list.
        let block = |p: &str, _: bool| p.ends_with("a.txt");
        assert_eq!(compare(&rows(), &without(disk(), &["docs/a.txt"]), &block), vec![]);
        // With another name it is still this item, and the server is asked to move it.
        let mut d = without(disk(), &["docs/a.txt"]);
        d.push(ph("docs/a.md", "2", false, 102));
        assert_eq!(compare(&rows(), &d, &block), vec![moved("docs/a.txt", "docs/a.md")]);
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
    fn a_folder_that_waits_to_go_into_a_new_one_still_says_what_is_gone_from_it() {
        // "docs" is in "new", which the server does not have yet (its rename is in the journal), and a.txt was deleted there.
        let within = |rel: &str| if rel.starts_with("docs") { format!("new/{rel}") } else { rel.to_string() };
        let r: Vec<Row> = rows().into_iter().map(|r| Row { rel: within(&r.rel), ..r }).collect();
        let mut d: Vec<Seen> = without(disk(), &["docs/a.txt"]).into_iter().map(|s| Seen { rel: within(&s.rel), ..s }).collect();
        d.push(plain("new", true));
        assert_eq!(compare(&r, &d, &none), vec![missing("new/docs/a.txt", 102)]);
        // Another folder on the disk than the one the store saw, or none that it knew: nothing is said.
        let at = d.iter().position(|s| s.rel == "new/docs").unwrap();
        d[at].local_id = Some(555);
        assert!(!compare(&r, &d, &none).iter().any(|f| matches!(f, Finding::Missing { .. })));
        let r: Vec<Row> = r.into_iter().map(|r| Row { local_id: None, ..r }).collect();
        assert!(!compare(&r, &d, &none).iter().any(|f| matches!(f, Finding::Missing { .. })));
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
