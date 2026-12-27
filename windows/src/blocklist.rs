//! gitignore-style block list, same rules as the Mac app. Paths are relative to the sync root, "/"-separated.
//!  - `node_modules`, `*.log`, `.Trash*`  match a file or folder name at any depth
//!  - `Projects/**/dist`, `/build`       match a path from the root (`**` = any number of folders)
//!  - `[a-f]`, `[!0-9]`   one character of a set, or not of it; `\[` stands for `[` itself (see `glob`)
//!  - a trailing `/` matches folders only; `#` starts a comment
//! Anything inside a blocked folder is blocked too. Edit %LOCALAPPDATA%\CloudSync\blocklist.txt.

use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use unicode_normalization::UnicodeNormalization;

/// What a new installation begins with: what either app had, and `._*`, the helpers that a Mac leaves on other drives. The Mac app
/// has the same, and `.git` besides, which is synced here. (An installation that has a list keeps it.)
pub const DEFAULTS: &[&str] = &[
    "node_modules", ".DS_Store", ".venv", "__pycache__", "dist", "build", ".next", "*.tmp", ".Trash*", "~$*",
    "*.log", "chrome-profile", "desktop.ini", "Thumbs.db",
    MAC_HELPERS,
];

/// The line that lists made before 4.6 do not have.
const MAC_HELPERS: &str = "._*";

/// The server refuses files with such a name, or takes them and never lists them. They stay on this PC, whatever the list
/// says, until they get another name (the Mac app does the same).
pub fn server_refuses(path: &str) -> bool {
    path.split('/').any(|name| {
        let name = name.to_lowercase();
        name.ends_with(".part") || name.ends_with(".filepart")
    })
}

/// Files that Windows and macOS put into folders by themselves. They go with their folder: nobody misses them.
pub fn is_harmless(name: &str) -> bool {
    let low = name.to_lowercase();
    ["desktop.ini", "thumbs.db", ".ds_store", "icon\r"].contains(&low.as_str()) || low.starts_with("._")
}

struct Rule {
    /// As they are compared (`fold`).
    segments: Vec<Vec<char>>,
    anchored: bool,
    dir_only: bool,
}

#[derive(Default)]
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
        let comps: Vec<Vec<char>> = comps.into_iter().map(fold).collect();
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
    let segs: Vec<Vec<char>> = p.split('/').filter(|s| !s.is_empty()).map(fold).collect();
    if segs.is_empty() {
        return None;
    }
    if anchored && segs[0] == ANY_FOLDERS && segs.len() == 2 {
        return Some(Rule { segments: vec![segs[1].clone()], anchored: false, dir_only });
    }
    Some(Rule { segments: segs, anchored, dir_only })
}

const ANY_FOLDERS: [char; 2] = ['*', '*'];

fn match_segs(p: &[Vec<char>], c: &[Vec<char>]) -> bool {
    match (p.first(), c.first()) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some(s), _) if *s == ANY_FOLDERS => (0..=c.len()).any(|k| match_segs(&p[1..], &c[k..])),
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

/// As `fnmatch` of macOS with FNM_CASEFOLD, which the Mac app uses, on folded names (`fold`): `*`, `?`, `[a-f]`, `[!0-9]` and `\`
/// before a character that is meant as it is. A `[` that begins no set (it has no end) stands for itself. Both apps test the same
/// cases: tools/block-patterns.tsv.
fn glob(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si, mut star) = (0, 0, None);
    loop {
        if p.get(pi) == Some(&'*') {
            pi += 1;
            star = Some((pi, si));
            continue;
        }
        let next = match s.get(si) {
            None if pi == p.len() => return true,
            None => return false, // (more characters for a `*` do not help)
            Some(&c) => one(&p[pi..], c),
        };
        match (next, star) {
            (Some(len), _) => (pi, si) = (pi + len, si + 1),
            (None, Some((after, from))) => {
                (pi, si) = (after, from + 1);
                star = Some((after, si));
            }
            (None, None) => return false,
        }
    }
}

/// `c` is what the pattern begins with: how long that part of the pattern is.
fn one(p: &[char], c: char) -> Option<usize> {
    match *p.first()? {
        '?' => Some(1),
        '\\' => (p.get(1) == Some(&c)).then_some(2),
        '[' => match set(p, c) {
            Some((hit, len)) => hit.then_some(len),
            None => (c == '[').then_some(1),
        },
        x => (x == c).then_some(1),
    }
}

/// The set `[...]` that `p` begins with: whether `c` is in it, and how long it is. None: there is an error in it.
fn set(p: &[char], c: char) -> Option<(bool, usize)> {
    let mut i = 1;
    let not = matches!(p.get(i), Some('!' | '^'));
    i += usize::from(not);
    let (first, mut hit) = (i, false);
    loop {
        let x = *p.get(i)?;
        if x == ']' && i > first {
            return Some((hit != not, i + 1));
        }
        // `[:digit:]`, `[=a=]` and `[.a.]`.
        if let ('[', Some(kind @ (':' | '=' | '.'))) = (x, p.get(i + 1)) {
            let end = i + 2 + p[i + 2..].windows(2).position(|w| w[0] == *kind && w[1] == ']')?;
            let name: String = p[i + 2..end].iter().collect();
            if *kind == ':' {
                hit |= is_in_class(&name, c)?;
                i = end + 2;
                continue;
            }
            let mut one = name.chars();
            let (Some(x), None) = (one.next(), one.next()) else { return None };
            i = end + 2;
            if *kind == '=' {
                hit |= x == c;
                continue;
            }
            (hit, i) = to_end(p, i, x, c, hit)?;
            continue;
        }
        let (x, next) = if x == '\\' { (*p.get(i + 1)?, i + 2) } else { (x, i + 1) };
        (hit, i) = to_end(p, next, x, c, hit)?;
    }
}

/// After the character `x` of a set, at `i`: with a `-` it is the begin of a range.
fn to_end(p: &[char], i: usize, x: char, c: char, hit: bool) -> Option<(bool, usize)> {
    if p.get(i) != Some(&'-') || *p.get(i + 1)? == ']' {
        return Some((hit || x == c, i));
    }
    let (y, next) = match (p[i + 1], p.get(i + 2)) {
        ('\\', y) => (*y?, i + 3),
        ('[', Some('.')) if p.get(i + 4..i + 6) == Some(&['.', ']']) => (p[i + 3], i + 6),
        ('[', Some(':' | '=' | '.')) => return None,
        (y, _) => (y, i + 2),
    };
    Some((hit || (x..=y).contains(&c), next))
}

/// None: there is no such class. (The names are compared in lower case: no letter is `upper`.)
fn is_in_class(name: &str, c: char) -> Option<bool> {
    Some(match name {
        "alnum" => c.is_alphanumeric(),
        "alpha" => c.is_alphabetic(),
        "blank" => c == ' ' || c == '\t',
        "cntrl" => c.is_control(),
        "digit" => c.is_ascii_digit(),
        "graph" => !c.is_control() && !c.is_whitespace(),
        "lower" => c.is_lowercase(),
        "print" => !c.is_control(),
        "punct" => c.is_ascii_punctuation(),
        "space" => c.is_whitespace(),
        "upper" => c.is_uppercase(),
        "xdigit" => c.is_ascii_hexdigit(),
        _ => return None,
    })
}

/// The lines that counted, for the first start since `[` and `\` mean something: before, they stood for themselves. What a line
/// like `file[1].txt` kept on this PC only until now is compared before it is sent, as when a line is taken out of the list.
pub fn as_they_were(ever: Option<Vec<String>>) -> Vec<String> {
    let mut ever = ever.unwrap_or_else(before);
    let lines = read_patterns(&file()).unwrap_or_default();
    let old: Vec<String> = ever.iter().map(String::as_str).chain(lines.iter().map(|l| l.trim())).filter(|l| l.contains(['[', '\\']) && rule(l).is_some()).map(|l| l.replace('\\', "\\\\").replace('[', "\\[")).collect();
    for line in old {
        if !ever.contains(&line) {
            ever.push(line);
        }
    }
    ever
}

fn file() -> PathBuf {
    crate::config::data_dir().join("blocklist.txt")
}

/// What counts as blocked right now: the list, and what was on it until a moment ago. An item that is taken off the
/// list, by the button or in the file, stays blocked until the engine has compared it with this PC and the server
/// (`Core::settle_unblocked`): while it was blocked, both sides went their own ways, and the row in the store is old.
#[derive(Clone)]
pub struct Blocks {
    list: Arc<Blocklist>,
    /// The lines that are not in the list any more and that the engine has not dealt with yet.
    before: Option<Arc<Blocklist>>,
    gone: Arc<Vec<String>>,
    /// Items (server paths) that are still to be compared.
    unsure: Arc<HashSet<String>>,
    /// Every line that counted since the engine last dealt with them, this list's included.
    pub ever: Arc<Vec<String>>,
}

impl Blocks {
    pub fn is_blocked(&self, path: &str, is_dir: bool) -> bool {
        self.is_listed(path, is_dir) || self.was_listed(path, is_dir) || self.is_unsure(path)
    }

    /// By the list as it is now, or because the server takes no such name.
    pub fn is_listed(&self, path: &str, is_dir: bool) -> bool {
        self.list.is_blocked(path, is_dir) || server_refuses(path)
    }

    /// By a line that was taken out.
    pub fn was_listed(&self, path: &str, is_dir: bool) -> bool {
        self.before.as_ref().is_some_and(|b| b.is_blocked(path, is_dir))
    }

    fn is_unsure(&self, path: &str) -> bool {
        !self.unsure.is_empty() && (self.unsure.contains(path) || path.match_indices('/').any(|(i, _)| self.unsure.contains(&path[..i])))
    }

    /// Lines were taken out, and what they blocked is not known yet.
    pub fn lines_went(&self) -> bool {
        self.before.is_some()
    }
}

struct Current {
    time: Option<SystemTime>,
    /// The file could be read at least once.
    read: bool,
    lines: Vec<String>,
    now: Blocks,
}

/// The list from blocklist.txt, re-read when the file changes.
pub struct BlocklistStore(Mutex<Current>);

impl BlocklistStore {
    /// `ever`: the lines that counted when the app ended (None: not known, then those that every list begins with).
    /// `unsure`: see `Blocks`.
    pub fn new(ever: Option<Vec<String>>, unsure: HashSet<String>) -> BlocklistStore {
        if !file().exists() {
            let _ = fs::write(file(), DEFAULTS.join("\r\n") + "\r\n");
        }
        let now = Blocks { list: Arc::default(), before: None, gone: Arc::default(), unsure: Arc::new(unsure), ever: Arc::new(ever.unwrap_or_else(before)) };
        BlocklistStore(Mutex::new(Current { time: None, read: false, lines: vec![], now }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Current> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// true: `ever` has grown (to be written down before anything is done with the answer).
    pub fn current(&self) -> (Blocks, bool) {
        let mut c = self.lock();
        let m = fs::metadata(file()).and_then(|m| m.modified()).ok();
        let mut grown = false;
        if !c.read || c.time != m {
            match read_patterns(&file()) {
                Ok(lines) => {
                    (c.time, c.read) = (m, true);
                    c.lines = lines.iter().map(|l| l.trim()).filter(|l| rule(l).is_some()).map(String::from).collect();
                    grown = c.changed();
                }
                // There but not readable right now (an editor holds it while saving, a permission): the list as it
                // was stays, and the file is read again at the next call. Before, the defaults took its place, and
                // what the user's own lines kept on this PC only was uploaded.
                Err(_) if c.read => {}
                // Nothing was read yet in this run: the lines that counted last and the defaults for now, and the file is
                // read again at the next call.
                Err(_) => {
                    let lines: Vec<String> = c.now.ever.iter().cloned().chain(defaults()).collect();
                    return (Blocks { list: Arc::new(Blocklist::new(&lines)), ..c.now.clone() }, false);
                }
            }
        }
        (c.now.clone(), grown)
    }

    /// The engine has dealt with the lines that were taken out when `then` was the answer. (Not with one that was taken
    /// out since.) Returns `ever`, to be written down.
    pub fn dealt_with(&self, then: &Blocks) -> Arc<Vec<String>> {
        let mut c = self.lock();
        let left = c.now.ever.iter().filter(|l| !then.gone.contains(l)).cloned().collect();
        c.now.ever = Arc::new(left);
        c.changed();
        c.now.ever.clone()
    }

    pub fn set_unsure(&self, unsure: HashSet<String>) {
        self.lock().now.unsure = Arc::new(unsure);
    }
}

impl Current {
    /// Returns whether `ever` has grown.
    fn changed(&mut self) -> bool {
        self.now.list = Arc::new(Blocklist::new(&self.lines));
        let gone: Vec<String> = self.now.ever.iter().filter(|l| !self.lines.contains(l)).cloned().collect();
        self.now.before = (!gone.is_empty()).then(|| Arc::new(Blocklist::new(&gone)));
        self.now.gone = Arc::new(gone);
        let new: Vec<String> = self.lines.iter().filter(|l| !self.now.ever.contains(l)).cloned().collect();
        let grown = !new.is_empty();
        if grown {
            self.now.ever = Arc::new(self.now.ever.iter().cloned().chain(new).collect());
        }
        grown
    }
}

/// The patterns in the list, in their order, and whether each came with the app. Read anew only when the file changed.
pub fn listed() -> Vec<(String, bool)> {
    type Read = (PathBuf, Option<SystemTime>, Vec<(String, bool)>);
    static LAST: Mutex<Option<Read>> = Mutex::new(None);
    let file = file();
    let time = fs::metadata(&file).and_then(|m| m.modified()).ok();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((f, t, list)) = last.as_ref() {
        if *f == file && *t == time {
            return list.clone();
        }
    }
    let Ok(lines) = read_patterns(&file) else { return last.as_ref().map(|l| l.2.clone()).unwrap_or_default() };
    let mut list: Vec<(String, bool)> = Vec::new();
    for p in lines.iter().map(|l| l.trim()).filter(|l| rule(l).is_some()) {
        if !list.iter().any(|(o, _)| o == p) {
            list.push((p.to_string(), DEFAULTS.contains(&p)));
        }
    }
    *last = Some((file, time, list.clone()));
    list
}

static CHANGING: Mutex<()> = Mutex::new(());

/// Adds a line to the list. Everything else in the file stays as it is. Err: a sentence for the user.
pub fn add(pattern: &str) -> Result<(), String> {
    let p = pattern.trim();
    if p.is_empty() {
        return Err("Type a file or folder name first.".into());
    }
    if p.contains(['\r', '\n']) || p.chars().any(char::is_control) || p.len() > 1000 {
        return Err("A name can\u{2019}t have more than one line.".into());
    }
    // (Before one of these it says that the character is meant as it is.)
    if p.split('\\').skip(1).any(|after| !after.starts_with(['[', ']', '*', '?'])) {
        return Err("Use / between folders, not \\.".into());
    }
    if p.starts_with('#') {
        return Err("A name that begins with # counts as a note in the list. Use ? for the first character instead.".into());
    }
    if rule(p).is_none() {
        return Err("That is not a name.".into());
    }
    // Two names that have nothing in common: what matches both matches everything.
    let b = Blocklist::new(&[p.to_string()]);
    if b.is_blocked("q7x", true) && b.is_blocked("Zw.k9", true) || b.is_blocked("q7x.v3", false) && b.is_blocked("Zw.k9", false) {
        return Err("That would block every file.".into());
    }
    change(|lines| {
        if lines.iter().any(|l| l.trim() == p) {
            return Err("That is in the list already.".into());
        }
        lines.push(p.to_string());
        Ok(())
    })
}

/// Takes the lines with this pattern out of the list. Err: a sentence for the user.
pub fn remove(pattern: &str) -> Result<(), String> {
    let p = pattern.trim();
    change(|lines| {
        let before = lines.len();
        lines.retain(|l| p.is_empty() || l.trim() != p);
        if lines.len() == before { Err("That is not in the list any more.".into()) } else { Ok(()) }
    })
}

fn change(what: impl FnOnce(&mut Vec<String>) -> Result<(), String>) -> Result<(), String> {
    let _one = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    let failed = |e: std::io::Error| {
        crate::config::log(format!("the list of blocked files could not be changed: {e}"));
        format!("The list of blocked files could not be changed. {}", crate::plain::file(&e))
    };
    let file = file();
    let bytes = match fs::read(&file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (DEFAULTS.join("\r\n") + "\r\n").into_bytes(),
        Err(e) => return Err(failed(e)),
    };
    let new = edit(&bytes, what)?;
    // Beside it, then in its place: never half a list.
    let tmp = file.with_extension("txt.tmp");
    fs::write(&tmp, new).and_then(|()| fs::rename(&tmp, &file)).map_err(failed)
}

/// The file with its lines changed, in the encoding it had. A line that is not touched keeps every byte, also in a file
/// that is no UTF-8.
fn edit(bytes: &[u8], what: impl FnOnce(&mut Vec<String>) -> Result<(), String>) -> Result<Vec<u8>, String> {
    // One character for each unit of the file, so that it can be put back as it was.
    enum As {
        Utf16 { le: bool },
        Bytes { mark: bool },
    }
    let (kind, body) = match bytes {
        [0xFF, 0xFE, rest @ ..] => (As::Utf16 { le: true }, rest),
        [0xFE, 0xFF, rest @ ..] => (As::Utf16 { le: false }, rest),
        [0xEF, 0xBB, 0xBF, rest @ ..] => (As::Bytes { mark: true }, rest),
        _ => (As::Bytes { mark: false }, bytes),
    };
    // Each line with its end, as it is in the file.
    let unit = if matches!(kind, As::Utf16 { .. }) { 2 } else { 1 };
    let is_end = |u: &[u8]| match kind {
        As::Utf16 { le: true } => u == [10, 0],
        As::Utf16 { le: false } => u == [0, 10],
        As::Bytes { .. } => u == [10],
    };
    let mut raw: Vec<&[u8]> = Vec::new();
    let mut from = 0;
    for at in (0..body.len()).step_by(unit) {
        let end = (at + unit).min(body.len());
        if is_end(&body[at..end]) || end == body.len() {
            raw.push(&body[from..end]);
            from = end;
        }
    }
    let to_text = |b: &[u8]| match kind {
        As::Utf16 { le } => decode(&[if le { &[0xFF, 0xFE][..] } else { &[0xFE, 0xFF] }, b].concat()),
        As::Bytes { .. } => String::from_utf8_lossy(b).into_owned(),
    };
    let to_bytes = |s: &str| -> Vec<u8> {
        match kind {
            As::Utf16 { le: true } => s.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            As::Utf16 { le: false } => s.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            As::Bytes { .. } => s.as_bytes().to_vec(),
        }
    };
    let before: Vec<String> = raw.iter().map(|l| to_text(l)).collect();
    let mut after = before.clone();
    what(&mut after)?;
    let mut out = match kind {
        As::Utf16 { le: true } => vec![0xFF, 0xFE],
        As::Utf16 { le: false } => vec![0xFE, 0xFF],
        As::Bytes { mark: true } => vec![0xEF, 0xBB, 0xBF],
        As::Bytes { mark: false } => vec![],
    };
    let break_ = if before.iter().any(|l| l.ends_with('\n') && !l.ends_with("\r\n")) { "\n" } else { "\r\n" };
    // (`what` only takes lines out and adds new ones at the end: the old ones are found again in their order.)
    let mut old = raw.iter().zip(&before);
    let mut open = false; // the last line has no end yet
    for line in &after {
        if open {
            out.extend(to_bytes(break_));
        }
        match old.by_ref().find(|(_, text)| *text == line) {
            Some((bytes, text)) => {
                out.extend_from_slice(bytes);
                open = !text.ends_with('\n');
            }
            None => {
                out.extend(to_bytes(&format!("{line}{break_}")));
                open = false;
            }
        }
    }
    Ok(out)
}

fn defaults() -> Vec<String> {
    DEFAULTS.iter().map(|s| s.to_string()).collect()
}

/// What every list began with before its lines were written down (`Blocks::ever`).
fn before() -> Vec<String> {
    defaults().into_iter().filter(|l| l != MAC_HELPERS).collect()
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
    fn patterns_match_as_on_the_mac() {
        let mut wrong = vec![];
        let mut test = |pattern: &str, path: &str, is_dir: bool, want: bool| {
            if Blocklist::new(&[pattern.to_string()]).is_blocked(path, is_dir) != want {
                wrong.push(format!("{pattern} on {path}: not {want}"));
            }
        };
        // The table of both apps.
        let mut n = 0;
        for case in include_str!("../../tools/block-patterns.tsv").lines().filter(|l| !l.is_empty() && !l.starts_with("# ")) {
            let part: Vec<&str> = case.split('\t').collect();
            let [pattern, path, kind @ ("file" | "dir"), want @ ("yes" | "no")] = part[..] else { panic!("{case:?}") };
            test(pattern, path, kind == "dir", want == "yes");
            n += 1;
        }
        assert!(n > 40, "{n}");
        // More of the matcher here. (Not tried on a Mac.)
        for (pattern, path, want) in [
            ("*.log", "a/run.LOG", true),
            ("*.log", "a.logs", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("a*b*c", "aXbXbYc", true),
            ("[Bb]ackup*", "BACKUP", true),
            ("[Bb]ackup*", "ackup", false),
            ("private[0-9].txt", "private[0-9].txt", false),
            ("file\\[1].txt", "file[1].txt", true),
            ("file\\[1].txt", "file1.txt", false),
            ("file[[]1].txt", "file[1].txt", true),
            ("x[!0-9]", "xa", true),
            ("x[!0-9]", "x5", false),
            ("x[^0-9]", "xa", true),
            ("x[^0-9]", "x5", false),
            ("x[!0-9]", "x", false),
            ("x[]]", "x]", true),
            ("x[]a]", "xa", true),
            ("x[!]]", "x]", false),
            ("x[a-]", "x-", true),
            ("x[-a]", "x-", true),
            ("x[A-C]", "xb", true),
            ("x[a-c]", "xB", true),
            ("x[c-a]", "xb", false),
            ("x[a-c0-2_]", "x1", true),
            ("x[a-c0-2_]", "x_", true),
            ("x[a-c0-2_]", "x3", false),
            ("x[*]", "x*", true),
            ("x[*]", "xy", false),
            ("x\\*", "x*", true),
            ("x\\*", "xy", false),
            ("x[\\]]", "x]", true),
            ("x[[:digit:]]", "x4", true),
            ("x[[:digit:]]", "xd", false),
            ("x[[:alpha:]_]", "xQ", true),
            ("x[![:space:]]", "x y", false),
            ("x[ab", "xa", false),
            ("x[ab", "x[ab", true),
            ("*[0-9].bak", "v10.bak", true),
            ("*[0-9].bak", "v.bak", false),
            ("/logs/[a-f]*", "logs/data", true),
            ("/logs/[a-f]*", "logs/zeta", false),
            ("/logs/[a-f]*", "x/logs/data", false),
            ("Projects/**/[Dd]ist", "Projects/x/y/dist/a.js", true),
        ] {
            test(pattern, path, false, want);
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        // No pattern makes it stop or run for ever.
        for p in ["[", "[!", "[]", "[a-", "[[", "[[:", "[[:digit:", "[[:nothing:]]", "[[.", "[[.ab.]]", "[a-[:digit:]]", "a\\", "[\\", "[a-\\", "[[.a.]-", "[a-[.c.]]"] {
            let hit = Blocklist::new(&[p.to_string()]).is_blocked("b", false);
            assert_eq!(hit, p == "[a-[.c.]]", "{p:?}");
        }
        assert!(!Blocklist::new(&["*a*a*a*a*a*a*a*a*a*a*a*b".into()]).is_blocked(&"a".repeat(200), false));
        assert!(Blocklist::new(&["[\u{e9}]t\u{e9}".into()]).is_blocked("E\u{301}te\u{301}", false));
    }

    #[test]
    fn what_a_bracket_kept_here_is_known_after_the_update() {
        let ever = as_they_were(Some(vec!["file[1].txt".into(), "*.log".into()]));
        assert_eq!(ever[..3], ["file[1].txt", "*.log", "file\\[1].txt"]);
        assert!(Blocklist::new(&ever[2..3]).is_blocked("a/file[1].txt", false) && !Blocklist::new(&ever[2..3]).is_blocked("file1.txt", false));
        assert_eq!(as_they_were(Some(ever.clone()))[..3], ever[..3]);
        assert!(!as_they_were(None).contains(&MAC_HELPERS.to_string()), "it was in no list");
    }

    #[test]
    fn names_that_the_server_does_not_take() {
        for n in ["a.part", "a/B.PART", "x.filepart", "dir.part/in.txt"] {
            assert!(server_refuses(n), "{n}");
        }
        for n in ["part", "a.parts", "a.part.zip", "department"] {
            assert!(!server_refuses(n), "{n}");
        }
        assert!([".DS_Store", "Desktop.ini", "Icon\r", "._x"].iter().all(|n| is_harmless(n)) && ![".git", "Icon", "x.ini"].iter().any(|n| is_harmless(n)));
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
    fn a_change_keeps_the_notes_and_every_other_line() {
        let add = |p: &'static str| move |l: &mut Vec<String>| {
            l.push(p.into());
            Ok(())
        };
        let take = |p: &'static str| move |l: &mut Vec<String>| {
            l.retain(|x| x.trim() != p);
            Ok(())
        };
        let text = "# mine\r\n\r\n  *.raw  \r\nprivate\r\n# end";
        assert_eq!(edit(text.as_bytes(), add("new")).unwrap(), format!("{text}\r\nnew\r\n").as_bytes());
        assert_eq!(edit(text.as_bytes(), take("*.raw")).unwrap(), b"# mine\r\n\r\nprivate\r\n# end");
        assert_eq!(edit(b"a\nb\n", add("c")).unwrap(), b"a\nb\nc\n", "the line ends of the file");
        assert_eq!(edit(b"", add("c")).unwrap(), b"c\r\n");
        // An ANSI save, UTF-8 with a mark, and UTF-16.
        assert_eq!(edit(b"Gr\xFC\xDFe\r\n*.raw\r\n", take("*.raw")).unwrap(), b"Gr\xFC\xDFe\r\n");
        assert_eq!(edit(b"\xEF\xBB\xBFa\r\n", add("\u{e9}")).unwrap(), b"\xEF\xBB\xBFa\r\n\xC3\xA9\r\n");
        for le in [true, false] {
            let enc = |s: &str| -> Vec<u8> {
                let units = std::iter::once(0xFEFFu16).chain(s.encode_utf16());
                units.flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }).collect()
            };
            assert_eq!(edit(&enc("# \u{e9}\u{10a}\r\nx\r\ny"), take("x")).unwrap(), enc("# \u{e9}\u{10a}\r\ny"));
            assert_eq!(edit(&enc("x"), add("y")).unwrap(), enc("x\r\ny\r\n"));
        }
        assert!(edit(text.as_bytes(), |_| Err("no".into())).is_err());
    }

    #[test]
    fn nothing_is_added_that_blocks_everything() {
        for p in ["*", "**", "/*", "*/", "?*", "*.*", "**/*", " ", "/", "# note", "a\nb", "a\\b", "[!x]*"] {
            assert!(super::add(p).is_err(), "{p:?}");
        }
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

    #[test]
    fn a_line_that_is_taken_out_counts_until_it_is_dealt_with() {
        let none = Blocks { list: Arc::default(), before: None, gone: Arc::default(), unsure: Arc::default(), ever: Arc::new(vec!["build".into(), "*.raw".into()]) };
        let store = BlocklistStore(Mutex::new(Current { time: None, read: true, lines: vec![], now: none }));
        let set = |lines: &[&str]| {
            let mut c = store.lock();
            c.lines = lines.iter().map(|l| l.to_string()).collect();
            (c.changed(), c.now.clone())
        };
        // At the start: "*.raw" was taken out while the app was closed.
        let (grown, now) = set(&["build"]);
        assert!(!grown && now.lines_went() && now.is_blocked("a/x.raw", false) && !now.is_listed("a/x.raw", false) && now.is_listed("a/build", true));
        // A line that is new counts from now on, also when it goes again before anybody has dealt with it.
        let (grown, new) = set(&["build", "private"]);
        assert!(grown && new.ever.contains(&"private".to_string()));
        assert!(!set(&["build"]).0);
        assert!(store.lock().now.is_blocked("private/a", false));
        // Dealt with is what was gone then, and no more.
        assert_eq!(*store.dealt_with(&now), ["build", "private"]);
        let now = store.lock().now.clone();
        assert!(!now.is_blocked("a/x.raw", false) && now.is_blocked("private/a", false) && now.lines_went());
        assert_eq!(*store.dealt_with(&now), ["build"]);
        assert!(!store.lock().now.lines_went());
        // Single items that are still to be compared.
        store.set_unsure(["a/dir".to_string()].into());
        let now = store.lock().now.clone();
        assert!(now.is_blocked("a/dir", true) && now.is_blocked("a/dir/deep/x", false) && !now.is_blocked("a/dir2", true) && !now.is_blocked("a", true));
    }
}
