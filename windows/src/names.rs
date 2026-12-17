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
