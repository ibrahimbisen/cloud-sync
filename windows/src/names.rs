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
    fn same_version_needs_size_and_time() {
        assert!(same_version(5, 100, &e(5, 100, false)));
        assert!(!same_version(5, 101, &e(5, 100, false)));
        assert!(!same_version(6, 100, &e(5, 100, false)));
        assert!(!same_version(5, 100, &e(5, 100, true)));
    }
}
