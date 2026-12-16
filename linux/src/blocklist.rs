//! gitignore-style skip list, same rules as the Mac app (Shared/Blocklist.swift) and the Windows app.
//! Paths are relative to the sync folder, "/"-separated.
//!  - `node_modules`, `*.log`, `.Trash*`  match a file or folder name at any depth
//!  - `Projects/**/dist`, `/build`       match a path from the root (`**` = any number of folders)
//!  - a trailing `/` matches folders only; `#` starts a comment
//! Anything inside a skipped folder is skipped too. Matching ignores case, like the Mac app.
//! Skipped items are never uploaded, downloaded or deleted: the list only stops syncing.

use std::{fs, path::Path};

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
    pub fn load(file: &Path) -> Blocklist {
        match fs::read_to_string(file) {
            Ok(text) => Blocklist::new(&text.lines().map(String::from).collect::<Vec<_>>()),
            Err(_) => {
                if let Some(dir) = file.parent() {
                    let _ = fs::create_dir_all(dir);
                }
                let _ = fs::write(file, DEFAULTS.join("\n") + "\n");
                Blocklist::defaults()
            }
        }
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

/// `*` and `?` wildcards, case-insensitive.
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
