//! gitignore-style block list, same rules as the Mac app. Paths are relative to the sync root, "/"-separated.
//!  - `node_modules`, `*.log`, `.Trash*`  match a file or folder name at any depth
//!  - `Projects/**/dist`, `/build`       match a path from the root (`**` = any number of folders)
//!  - a trailing `/` matches folders only; `#` starts a comment
//! Anything inside a blocked folder is blocked too. Edit %LOCALAPPDATA%\CloudSync\blocklist.txt.

use std::{fs, path::PathBuf, sync::Mutex, time::SystemTime};

use unicode_normalization::UnicodeNormalization;

/// Same as the Mac app's current list (.git is synced), plus Windows' own folder files.
pub const DEFAULTS: &[&str] = &[
    "node_modules", ".DS_Store", ".venv", "__pycache__", "dist", "build", ".next", "*.tmp", ".Trash*", "~$*",
    "*.log", "chrome-profile", "desktop.ini", "Thumbs.db",
];

struct Rule {
    segments: Vec<String>,
    anchored: bool,
    dir_only: bool,
}

pub struct Blocklist {
    rules: Vec<Rule>,
}

impl Blocklist {
    pub fn new(patterns: &[String]) -> Blocklist {
        Blocklist { rules: patterns.iter().filter_map(|p| rule(p)).collect() }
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

fn file() -> PathBuf {
    crate::config::data_dir().join("blocklist.txt")
}

/// The list from blocklist.txt, re-read when the file changes.
pub struct BlocklistStore {
    cached: Mutex<(Option<SystemTime>, std::sync::Arc<Blocklist>)>,
}

impl BlocklistStore {
    pub fn new() -> BlocklistStore {
        if !file().exists() {
            let _ = fs::write(file(), DEFAULTS.join("\r\n") + "\r\n");
        }
        BlocklistStore { cached: Mutex::new((None, std::sync::Arc::new(Blocklist::new(&[])))) }
    }

    pub fn current(&self) -> std::sync::Arc<Blocklist> {
        let mut c = self.cached.lock().unwrap();
        let m = fs::metadata(file()).and_then(|m| m.modified()).ok();
        if c.0.is_none() || c.0 != m {
            match read_patterns(&file()) {
                Ok(pats) => *c = (m.or(Some(SystemTime::UNIX_EPOCH)), std::sync::Arc::new(Blocklist::new(&pats))),
                // There but not readable right now (an editor holds it while saving, a permission): the list as it
                // was stays, and the file is read again at the next call. Before, the defaults took its place, and
                // what the user's own lines kept on this PC only was uploaded.
                Err(_) if c.0.is_some() => {}
                // Nothing was read yet in this run: the defaults for now, and the file is read again at the next call.
                Err(_) => return std::sync::Arc::new(Blocklist::new(&defaults())),
            }
        }
        c.1.clone()
    }
}

fn defaults() -> Vec<String> {
    DEFAULTS.iter().map(|s| s.to_string()).collect()
}

/// The patterns in the file. The defaults only when the file is missing; an error when it is there but can't be read.
fn read_patterns(file: &std::path::Path) -> std::io::Result<Vec<String>> {
    match fs::read(file) {
        Ok(bytes) => Ok(decode(&bytes).lines().map(String::from).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(defaults()),
        Err(e) => Err(e),
    }
}

/// The text of blocklist.txt however Notepad saved it: UTF-8 with or without a byte order mark, or UTF-16 ("Unicode"
/// in older Notepads). Bytes that are neither (an ANSI save with umlauts) are read as they are: the lines they are
/// in match nothing, the other lines count. Before, such a file was dropped as a whole for the defaults.
fn decode(bytes: &[u8]) -> String {
    let utf16 = |b: &[u8], le: bool| {
        let units: Vec<u16> = b.chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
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
    fn the_file_is_read_however_notepad_saved_it() {
        let lines = |b: &[u8]| decode(b).lines().map(String::from).collect::<Vec<_>>();
        assert_eq!(lines(b"private\r\n*.raw\r\n"), ["private", "*.raw"]);
        assert_eq!(lines(b"\xEF\xBB\xBFprivate\r\n*.raw\r\n"), ["private", "*.raw"], "UTF-8 with a byte order mark");
        let utf16le: Vec<u8> = [0xFF, 0xFE].into_iter().chain("privé\r\n*.raw".encode_utf16().flat_map(|u| u.to_le_bytes())).collect();
        assert_eq!(lines(&utf16le), ["privé", "*.raw"], "UTF-16 LE");
        let utf16be: Vec<u8> = [0xFE, 0xFF].into_iter().chain("a\nb".encode_utf16().flat_map(|u| u.to_be_bytes())).collect();
        assert_eq!(lines(&utf16be), ["a", "b"], "UTF-16 BE");
        // An ANSI save: the line with the umlaut matches nothing, the others still count (not the defaults).
        let b = Blocklist::new(&lines(b"Gr\xFC\xDFe\r\n*.raw\r\n"));
        assert!(b.is_blocked("x/photo.RAW", false) && !b.is_blocked("x/node_modules", true));
    }

    #[test]
    fn only_a_missing_file_gives_the_defaults() {
        let dir = std::env::temp_dir().join(format!("cs-win-bl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_patterns(&dir.join("none.txt")).unwrap(), defaults());
        fs::write(dir.join("mine.txt"), "private\n").unwrap();
        assert_eq!(read_patterns(&dir.join("mine.txt")).unwrap(), ["private"]);
        assert!(read_patterns(&dir).is_err(), "there but not readable: an error, not the defaults");
        let _ = fs::remove_dir_all(&dir);
    }
}
