//! gitignore-style block list, same rules as the Mac app. Paths are relative to the sync root, "/"-separated.
//!  - `node_modules`, `*.log`, `.Trash*`  match a file or folder name at any depth
//!  - `Projects/**/dist`, `/build`       match a path from the root (`**` = any number of folders)
//!  - a trailing `/` matches folders only; `#` starts a comment
//! Anything inside a blocked folder is blocked too. Edit %LOCALAPPDATA%\CloudSync\blocklist.txt.

use std::{fs, path::PathBuf, sync::Mutex, time::SystemTime};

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

/// `*` and `?` wildcards; case-insensitive like Windows.
fn glob(p: &str, s: &str) -> bool {
    let p: Vec<char> = p.to_lowercase().chars().collect();
    let s: Vec<char> = s.to_lowercase().chars().collect();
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
            let text = fs::read_to_string(file()).unwrap_or_else(|_| DEFAULTS.join("\n"));
            let pats: Vec<String> = text.lines().map(String::from).collect();
            *c = (m.or(Some(SystemTime::UNIX_EPOCH)), std::sync::Arc::new(Blocklist::new(&pats)));
        }
        c.1.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
