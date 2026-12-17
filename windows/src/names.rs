//! Pure rules about names and local copies (no Windows API, so they are tested on every OS).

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
    fn conflict_copies_keep_the_extension() {
        let tag = "conflict PC 2026-12-04 1030";
        assert_eq!(conflict_file_name("b.txt", tag), "b (conflict PC 2026-12-04 1030).txt");
        assert_eq!(conflict_file_name("Makefile", tag), "Makefile (conflict PC 2026-12-04 1030)");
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

    #[test]
    fn same_version_needs_size_and_time() {
        assert!(same_version(5, 100, &e(5, 100, false)));
        assert!(!same_version(5, 101, &e(5, 100, false)));
        assert!(!same_version(6, 100, &e(5, 100, false)));
        assert!(!same_version(5, 100, &e(5, 100, true)));
    }
}
