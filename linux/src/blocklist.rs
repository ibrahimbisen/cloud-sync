//! gitignore-style skip list, same rules as the Mac app (Shared/Blocklist.swift) and the Windows app.
//! Paths are relative to the sync folder, "/"-separated.
//!  - `node_modules`, `*.log`, `.Trash*`  match a file or folder name at any depth
//!  - `Projects/**/dist`, `/build`       match a path from the root (`**` = any number of folders)
//!  - a trailing `/` matches folders only; `#` starts a comment
//! Anything inside a skipped folder is skipped too. Matching ignores case, like the Mac app.
//! Skipped items are never uploaded, downloaded or deleted: the list only stops syncing.

use std::{fs, path::Path};

use unicode_normalization::UnicodeNormalization;

/// Same as the Mac app's defaults.
pub const DEFAULTS: &[&str] = &[
    "node_modules", ".git", ".DS_Store", ".venv", "__pycache__", "dist", "build", ".next", "*.tmp", "*.log",
    ".Trash*", "~$*",
];

struct Rule {
    segments: Vec<String>,
    anchored: bool,
    dir_only: bool,
}

pub struct Blocklist {
    patterns: Vec<String>,
    rules: Vec<Rule>,
}

impl Blocklist {
    pub fn new(patterns: &[String]) -> Blocklist {
        Blocklist { patterns: patterns.to_vec(), rules: patterns.iter().filter_map(|p| rule(p)).collect() }
    }

    pub fn defaults() -> Blocklist {
        Blocklist::new(&DEFAULTS.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    /// The list in `file`; the defaults when the file is missing (and then the file is written).
    ///
    /// Only a missing file means "the defaults". A file that is there but cannot be read (permissions, an I/O
    /// error) is an error for the caller, and bytes that are not UTF-8 are read as they are (the lines they are in
    /// match nothing). Before, any read error wrote the defaults over the file: the user's own list was lost, and
    /// what it had kept on this machine only was uploaded at the next pass.
    pub fn load(file: &Path) -> std::io::Result<Blocklist> {
        match fs::read(file) {
            Ok(bytes) => Ok(Blocklist::parse(&String::from_utf8_lossy(&bytes))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(dir) = file.parent() {
                    let _ = fs::create_dir_all(dir);
                }
                let _ = fs::write(file, DEFAULTS.join("\n") + "\n");
                Ok(Blocklist::defaults())
            }
            Err(e) => Err(e),
        }
    }

    /// The list from the text of a file (one pattern a line; a byte order mark at the start is not part of it).
    pub fn parse(text: &str) -> Blocklist {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        Blocklist::new(&text.lines().map(String::from).collect::<Vec<_>>())
    }

    /// The patterns this list was made from (a copy of the list can be made with `Blocklist::new`).
    pub fn patterns(&self) -> Vec<String> {
        self.patterns.clone()
    }

    /// Changes when the list is edited.
    pub fn signature(&self) -> String {
        self.patterns.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n")
    }

    pub fn is_blocked(&self, path: &str, is_dir: bool) -> bool {
        let comps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if comps.is_empty() {
            return false;
        }
        for r in &self.rules {
            if r.anchored {
                for k in 1..=comps.len() {
                    if r.dir_only && k == comps.len() && !is_dir {
                        continue;
                    }
                    if match_segs(&r.segments, &comps[..k]) {
                        return true;
                    }
                }
            } else {
                for (i, c) in comps.iter().enumerate() {
                    if r.dir_only && i == comps.len() - 1 && !is_dir {
                        continue;
                    }
                    if glob(&r.segments[0], c) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn rule(raw: &str) -> Option<Rule> {
    let mut p = raw.trim().to_string();
    if p.is_empty() || p.starts_with('#') {
        return None;
    }
    let mut dir_only = false;
    while p.ends_with('/') {
        p.pop();
        dir_only = true;
    }
    let mut anchored = p.contains('/');
    while p.starts_with('/') {
        p.remove(0);
        anchored = true;
    }
    let segs: Vec<String> = p.split('/').filter(|s| !s.is_empty()).map(String::from).collect();
    if segs.is_empty() {
        return None;
    }
    if anchored && segs[0] == "**" && segs.len() == 2 {
        return Some(Rule { segments: vec![segs[1].clone()], anchored: false, dir_only });
    }
    Some(Rule { segments: segs, anchored, dir_only })
}

fn match_segs(p: &[String], c: &[&str]) -> bool {
    match (p.first(), c.first()) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some(s), _) if s == "**" => (0..=c.len()).any(|k| match_segs(&p[1..], &c[k..])),
        (Some(_), None) => false,
        (Some(s), Some(x)) => glob(s, x) && match_segs(&p[1..], &c[1..]),
    }
}

/// A name or a pattern as it is compared: in one Unicode form (NFC) and in lower case. An "é" typed into the list
/// is one character; the same name made on a Mac, taken out of a zip or sent by another device can be "e" plus an
/// accent. Before, the two did not match: an item the list should have kept on this machine only was uploaded.
/// The Mac app compares the same way (Shared/Blocklist.swift).
fn fold(s: &str) -> Vec<char> {
    if s.is_ascii() {
        return s.chars().map(|c| c.to_ascii_lowercase()).collect();
    }
    s.nfc().collect::<String>().to_lowercase().nfc().collect()
}

/// `*` and `?` wildcards, on folded names (`fold`): case and Unicode form do not matter.
fn glob(p: &str, s: &str) -> bool {
    let p = fold(p);
    let s = fold(s);
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_in_any_unicode_form() {
        let nfc = "Caf\u{e9}"; // "é" as one character
        let nfd = "Cafe\u{301}"; // "e" + combining accent
        assert_ne!(nfc, nfd);
        // The list has the one form, the name the other (both ways), in any letter case.
        for (pattern, name) in [(nfc, nfd), (nfd, nfc), (nfc, "CAFE\u{301}"), ("caf\u{c9}", nfd)] {
            let b = Blocklist::new(&[pattern.to_string()]);
            assert!(b.is_blocked(&format!("a/{name}/x.txt"), false), "{pattern:?} must match {name:?}");
        }
        // A "?" stands for one letter, also when the name has it in two parts; "*" as before.
        let b = Blocklist::new(&["caf?".into(), "*\u{fc}ber.txt".into(), "/Priv\u{e9}/**/x".into()]);
        assert!(b.is_blocked(nfd, true));
        assert!(b.is_blocked("notes/dru\u{308}ber.TXT", false));
        assert!(b.is_blocked("Prive\u{301}/a/b/x", false));
        assert!(!b.is_blocked("cafes", true));
        assert!(!Blocklist::new(&[nfc.to_string()]).is_blocked("a/Cafe", true), "an accent is still a difference");
    }

    #[test]
    fn rules() {
        let b = Blocklist::new(&["node_modules".into(), "*.log".into(), "/build".into(), "Projects/**/dist".into(), "out/".into()]);
        assert!(b.is_blocked("a/node_modules/x.js", false));
        assert!(b.is_blocked("a/b/run.LOG", false));
        assert!(b.is_blocked("build", true));
        assert!(!b.is_blocked("a/build", true));
        assert!(b.is_blocked("Projects/x/y/dist/a.js", false));
        assert!(b.is_blocked("a/out", true));
        assert!(!b.is_blocked("a/out", false));
        assert!(!b.is_blocked("a/.git/HEAD", false));
    }

    #[test]
    fn only_a_missing_file_gives_the_defaults() {
        let dir = std::env::temp_dir().join(format!("cs-bl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Missing: the defaults, and the file is written.
        let f = dir.join("blocklist.txt");
        assert_eq!(Blocklist::load(&f).unwrap().signature(), Blocklist::defaults().signature());
        assert!(f.exists());
        // The user's list with a byte that is not UTF-8 (a Latin-1 "ü" in a comment) and a byte order mark: the
        // list is read, the file is left as it is. It used to be replaced by the defaults.
        let mine = b"\xEF\xBB\xBFprivate\n# Gr\xFC\xDFe\n*.raw\n".to_vec();
        fs::write(&f, &mine).unwrap();
        let b = Blocklist::load(&f).unwrap();
        assert!(b.is_blocked("a/private/x", false), "the first line counts in spite of the byte order mark");
        assert!(b.is_blocked("photo.RAW", false));
        assert!(!b.is_blocked("x/node_modules", true), "not the defaults");
        assert_eq!(fs::read(&f).unwrap(), mine, "the file is not rewritten");
        // Not readable as a file (here: a folder of that name): an error, and nothing is written over it.
        let d = dir.join("as-a-folder");
        fs::create_dir_all(&d).unwrap();
        assert!(Blocklist::load(&d).is_err());
        assert!(d.is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn defaults_match_the_mac_app() {
        let b = Blocklist::defaults();
        for p in [
            "x/node_modules", "repo/.git/HEAD", ".DS_Store", "p/.venv/bin/python", "a/__pycache__/m.pyc", "web/dist/app.js",
            "build", "site/.next/cache", "a.tmp", "logs/server.log", ".Trash-1000/files/x", "~$report.docx",
        ] {
            assert!(b.is_blocked(p, false), "{p} should be skipped");
        }
        for p in ["notes.txt", "src/main.rs", "distance.txt", "builder/x", "my.git", "logbook.md", "a~$b"] {
            assert!(!b.is_blocked(p, false), "{p} should sync");
        }
    }
}
