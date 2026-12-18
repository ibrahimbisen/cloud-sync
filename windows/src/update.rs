//! Update rules without UI or network: version compare, release file names, the signed release manifest, and when
//! to ask. Same rules as the Mac app (App/UpdateCore.swift). This file is identical in windows/src and linux/src.
//!
//! A GitHub Release holds CloudSync-<version>-mac.dmg, -windows-setup.exe, -linux-x86_64.tar.gz and -manifest.json.
//! The manifest is signed with ed25519 by release.yml (secret UPDATE_SIGNING_KEY); only files it lists with a matching
//! SHA-256 and size are installed (Windows) or announced (Linux). github.rs asks GitHub; what its answers mean is here.

use std::{cmp::Ordering, collections::HashMap, io::Read};

use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

/// The public GitHub repository with the releases. It is read without any login.
pub const REPOSITORY: &str = "ibrahimbisen/cloud-sync";
/// Raw ed25519 public keys (base64) whose manifest signatures are trusted. Also in App/UpdateCore.swift and
/// tools/update-signing-public.pem; the private key is the GitHub secret UPDATE_SIGNING_KEY.
pub const TRUSTED_KEYS: &[&str] = &["aT3SDNghZ3XLWyYyKXKQ2OVEOFsNMX9Zn/H8gMo39/0="];
pub const CHECK_INTERVAL_SECS: u64 = 30 * 60;
pub const SNOOZE_SECS: i64 = 24 * 3600;
pub const BUSY_RETRY_SECS: u64 = 2 * 60;

// MARK: - Versions

/// Semver 2.0 precedence: 4.5.0 < 4.5.1 < 4.10.0, 4.5.0-beta < 4.5.0. "4.5" = 4.5.0; "+build" is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<String>,
}

impl Version {
    pub fn parse(text: &str) -> Option<Version> {
        let s = text.trim();
        let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
        let s = s.split('+').next().unwrap_or("");
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let nums: Vec<&str> = core.split('.').collect();
        if !(2..=3).contains(&nums.len()) {
            return None;
        }
        let mut n = [0u64; 3];
        for (i, p) in nums.iter().enumerate() {
            if p.is_empty() || p.len() > 9 || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            n[i] = p.parse().ok()?;
        }
        let pre = match pre {
            None => vec![],
            Some(p) => {
                let ids: Vec<String> = p.split('.').map(str::to_string).collect();
                if ids.iter().any(|i| i.is_empty() || !i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
                    return None;
                }
                ids
            }
        };
        Some(Version { major: n[0], minor: n[1], patch: n[2], pre })
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, o: &Self) -> Ordering {
        let core = (self.major, self.minor, self.patch).cmp(&(o.major, o.minor, o.patch));
        if core != Ordering::Equal {
            return core;
        }
        match (self.pre.is_empty(), o.pre.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Greater, // a release comes after its prereleases
            (false, true) => return Ordering::Less,
            _ => {}
        }
        for (a, b) in self.pre.iter().zip(&o.pre) {
            let an = a.bytes().all(|c| c.is_ascii_digit()).then(|| a.parse::<u64>().ok()).flatten();
            let bn = b.bytes().all(|c| c.is_ascii_digit()).then(|| b.parse::<u64>().ok()).flatten();
            let c = match (an, bn) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => Ordering::Less, // numeric identifiers come before alphanumeric ones
                (None, Some(_)) => Ordering::Greater,
                (None, None) => a.cmp(b),
            };
            if c != Ordering::Equal {
                return c;
            }
        }
        self.pre.len().cmp(&o.pre.len())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

// MARK: - File names

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Mac,
    Windows,
    Linux,
    Manifest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateFile {
    pub name: String,
    pub version: Version,
    /// As written in the name.
    pub version_text: String,
    pub kind: Kind,
}

const SUFFIXES: &[(&str, Kind)] = &[
    ("-mac.dmg", Kind::Mac),
    ("-windows-setup.exe", Kind::Windows),
    ("-linux-x86_64.tar.gz", Kind::Linux),
    ("-manifest.json", Kind::Manifest),
];

/// `CloudSync-<version>-<suffix>`, nothing else (no conflict copies, no partial files, no "Cloud Sync 4.4.8.dmg").
pub fn parse_file_name(name: &str) -> Option<UpdateFile> {
    let rest = name.strip_prefix("CloudSync-")?;
    if name.contains('/') || name.contains('\\') {
        return None;
    }
    for (suffix, kind) in SUFFIXES {
        if let Some(v) = rest.strip_suffix(suffix) {
            if v.is_empty() || v.starts_with('v') || !v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') {
                return None;
            }
            let version = Version::parse(v)?;
            return Some(UpdateFile { name: name.to_string(), version, version_text: v.to_string(), kind: *kind });
        }
    }
    None
}

pub fn manifest_name(version_text: &str) -> String {
    format!("CloudSync-{version_text}-manifest.json")
}

// MARK: - Manifest

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    pub files: Vec<ManifestFile>,
}

impl Manifest {
    pub fn file(&self, name: &str) -> Option<&ManifestFile> {
        self.files.iter().find(|f| f.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    Malformed(String),
    BadSignature,
    WrongVersion(String),
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::Malformed(s) => write!(f, "manifest is malformed ({s})"),
            ManifestError::BadSignature => write!(f, "manifest signature is not valid for any trusted key"),
            ManifestError::WrongVersion(v) => write!(f, "manifest is for version {v}"),
        }
    }
}

impl std::error::Error for ManifestError {}

/// A manifest is a few hundred bytes. A bigger file of that name is refused before it is downloaded (the size in the
/// release is checked): it is read into memory whole.
pub const MAX_MANIFEST_BYTES: u64 = 1_000_000;

/// Checks the signature with `keys` (base64 raw ed25519 public keys), then decodes the payload.
pub fn verify_manifest(data: &[u8], keys: &[&str], expect_version: Option<&str>) -> Result<Manifest, ManifestError> {
    use ManifestError::*;
    let b64 = base64::engine::general_purpose::STANDARD;
    if data.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(Malformed("too large".into()));
    }
    let outer: serde_json::Value = serde_json::from_slice(data).map_err(|_| Malformed("not JSON".into()))?;
    if outer["format"].as_i64() != Some(1) {
        return Err(Malformed("unknown format".into()));
    }
    let payload = outer["payload"].as_str().and_then(|s| b64.decode(s).ok());
    let sig = outer["signature"].as_str().and_then(|s| b64.decode(s).ok());
    let (Some(payload), Some(sig)) = (payload, sig) else {
        return Err(Malformed("payload or signature missing".into()));
    };
    let sig: [u8; 64] = sig.try_into().map_err(|_| Malformed("signature length".into()))?;
    let sig = Signature::from_bytes(&sig);
    let trusted = keys.iter().any(|k| {
        let Some(raw) = b64.decode(k).ok().and_then(|r| <[u8; 32]>::try_from(r).ok()) else { return false };
        let Ok(key) = VerifyingKey::from_bytes(&raw) else { return false };
        key.verify_strict(&payload, &sig).is_ok()
    });
    if !trusted {
        return Err(BadSignature);
    }
    // Only a payload with a valid signature is parsed.
    let p: serde_json::Value = serde_json::from_slice(&payload).map_err(|_| Malformed("payload".into()))?;
    if p["type"].as_str() != Some("cloudsync-release-manifest") {
        return Err(Malformed("payload".into()));
    }
    let version = p["version"].as_str().filter(|v| Version::parse(v).is_some()).ok_or(Malformed("payload".into()))?;
    let mut files = vec![];
    for f in p["files"].as_array().ok_or(Malformed("payload".into()))? {
        let name = f["name"].as_str();
        let size = f["size"].as_u64();
        let sha = f["sha256"].as_str().map(str::to_ascii_lowercase);
        match (name, size, sha) {
            (Some(n), Some(s), Some(h)) if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
                files.push(ManifestFile { name: n.to_string(), size: s, sha256: h })
            }
            _ => return Err(Malformed("file entry".into())),
        }
    }
    if let Some(want) = expect_version {
        if want != version {
            return Err(WrongVersion(version.to_string()));
        }
    }
    Ok(Manifest { version: version.to_string(), files })
}

/// Hex SHA-256 and size of everything `r` yields.
pub fn sha256_hex(mut r: impl Read) -> std::io::Result<(String, u64)> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        h.update(&buf[..n]);
    }
    Ok((h.finalize().iter().map(|b| format!("{b:02x}")).collect(), total))
}

// MARK: - The release on GitHub

/// Why there is no usable release now. All of these end the check; the next check asks again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// 404: the repository is private, or it has no release yet.
    NotPublished,
    /// A draft or a test version (GitHub's "latest release" never is one; checked all the same).
    NotFinal(String),
    /// The release is newer, but a file that is needed is not there (not uploaded yet).
    Incomplete { version: String, missing: String },
    /// GitHub takes no more requests from this network until then (Unix time).
    RateLimited { until: i64 },
    /// No connection, or no answer.
    Offline(String),
    /// The download ended before the end of the file.
    Cut { name: String, got: u64, want: u64 },
    Http(u16),
    /// The answer is not what GitHub sends.
    Malformed(String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Problem::NotPublished => write!(f, "No release of Cloud Sync is public on GitHub at the moment."),
            Problem::NotFinal(t) => write!(f, "The newest release on GitHub ({t}) is not a finished version."),
            Problem::Incomplete { version, missing } => {
                write!(f, "Cloud Sync {version} is on GitHub, but a file of it is not there yet ({missing}).")
            }
            Problem::RateLimited { until } => {
                let t = chrono::DateTime::from_timestamp(*until, 0).map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string());
                write!(f, "GitHub takes no more requests from this network until {}.", t.unwrap_or_else(|| "later".into()))
            }
            Problem::Offline(e) => write!(f, "GitHub could not be reached ({e}). Check the internet connection."),
            Problem::Cut { name, got, want } => write!(f, "The download of {name} ended early, at {got} of {want} bytes."),
            Problem::Http(c) => write!(f, "GitHub answered with an error (HTTP {c})."),
            Problem::Malformed(s) => write!(f, "The answer from GitHub could not be read ({s})."),
        }
    }
}

impl std::error::Error for Problem {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub size: u64,
}

/// A release as `GET /repos/<repository>/releases/latest` gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// "v4.6.0"
    pub tag: String,
    pub version: Version,
    /// "4.6.0", as in the file names.
    pub version_text: String,
    /// Only files that are uploaded to the end.
    pub assets: Vec<Asset>,
}

impl Release {
    /// The URLs in the answer are not used: `download_url` makes them from the tag and the file name.
    pub fn parse(data: &[u8]) -> Result<Release, Problem> {
        let bad = |s: &str| Problem::Malformed(s.to_string());
        let o: serde_json::Value = serde_json::from_slice(data).map_err(|_| bad("not JSON"))?;
        let tag = o["tag_name"].as_str().ok_or_else(|| bad("no tag"))?;
        let version_text = tag.strip_prefix('v').unwrap_or(tag);
        // The rule of the file names decides what a version may look like.
        let version = parse_file_name(&manifest_name(version_text)).ok_or_else(|| bad("the tag is not a version"))?.version;
        let (Some(draft), Some(prerelease)) = (o["draft"].as_bool(), o["prerelease"].as_bool()) else {
            return Err(bad("no release state"));
        };
        if draft || prerelease || !version.pre.is_empty() {
            return Err(Problem::NotFinal(tag.to_string()));
        }
        let mut assets = vec![];
        for a in o["assets"].as_array().ok_or_else(|| bad("no files"))? {
            if a["state"].as_str() != Some("uploaded") {
                continue; // its upload still runs, or broke off
            }
            if let (Some(n), Some(s)) = (a["name"].as_str(), a["size"].as_u64()) {
                assets.push(Asset { name: n.to_string(), size: s });
            }
        }
        Ok(Release { tag: tag.to_string(), version, version_text: version_text.to_string(), assets })
    }

    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }

    /// `base`: "https://github.com" (another server only in tests).
    pub fn download_url(&self, base: &str, name: &str) -> String {
        format!("{base}/{REPOSITORY}/releases/download/{}/{name}", self.tag)
    }

    /// The file for this platform, as the list `decide` takes: empty when the release is not newer than `current`.
    /// A newer release without that file or without the manifest is `Incomplete`.
    pub fn offer(&self, kind: Kind, current: &Version) -> Result<Vec<String>, Problem> {
        if self.version <= *current {
            return Ok(vec![]);
        }
        let suffix = SUFFIXES.iter().find(|(_, k)| *k == kind).map_or("", |(s, _)| s);
        let file = format!("CloudSync-{}{suffix}", self.version_text);
        for name in [&file, &manifest_name(&self.version_text)] {
            if self.asset(name).is_none() {
                return Err(Problem::Incomplete { version: self.version_text.clone(), missing: name.clone() });
            }
        }
        Ok(vec![file])
    }
}

/// What is kept between two checks: the last release with its ETag, and how long GitHub wants no request.
/// Without a login GitHub takes 60 requests an hour from one address, and an answer "not changed" (304) counts too.
#[derive(Debug, Default)]
pub struct ReleaseCheck {
    pub etag: Option<String>,
    release: Option<Release>,
    asked: i64,
    blocked_until: i64,
}

/// An automatic check uses an answer that is younger than this again (the Windows app checks every 2 minutes while
/// an update waits for transfers to end).
const ANSWER_GOOD_SECS: i64 = 25 * 60;

impl ReleaseCheck {
    /// Before a request: the release that is known already, or None = ask GitHub.
    pub fn known(&self, now: i64, manual: bool) -> Result<Option<Release>, Problem> {
        // Two hours: a clock that was set back must not stop the checks for longer.
        if self.blocked_until > now && self.blocked_until - now <= 2 * 3600 {
            return Err(Problem::RateLimited { until: self.blocked_until });
        }
        let fresh = !manual && now >= self.asked && now - self.asked < ANSWER_GOOD_SECS;
        Ok(if fresh { self.release.clone() } else { None })
    }

    /// The answer to the request. `header` gives a header of it by its lower-case name.
    pub fn answer(&mut self, status: u16, header: impl Fn(&str) -> Option<String>, body: &[u8], now: i64) -> Result<Release, Problem> {
        match status {
            200 => {
                // First forgotten: an answer that can't be used must not come back as "not changed".
                (self.etag, self.release) = (None, None);
                let r = Release::parse(body)?;
                (self.etag, self.release, self.asked) = (header("etag"), Some(r.clone()), now);
                Ok(r)
            }
            304 => {
                self.asked = now;
                self.release.clone().ok_or_else(|| Problem::Malformed("not changed, but nothing is known".into()))
            }
            404 => {
                (self.etag, self.release) = (None, None);
                Err(Problem::NotPublished)
            }
            403 | 429 => match pause(status, header, now) {
                Some(until) => {
                    self.blocked_until = until;
                    Err(Problem::RateLimited { until })
                }
                None => Err(Problem::Http(status)),
            },
            s => Err(Problem::Http(s)),
        }
    }
}

/// Until when GitHub wants no request (None: a 403 for another reason): `Retry-After`, or the time the hourly count
/// starts again. At least a minute, at most an hour (the count runs for an hour; a wrong clock here makes no more).
fn pause(status: u16, header: impl Fn(&str) -> Option<String>, now: i64) -> Option<i64> {
    let number = |n: &str| header(n).and_then(|v| v.trim().parse::<i64>().ok());
    let until = if let Some(s) = number("retry-after") {
        now.saturating_add(s)
    } else if number("x-ratelimit-remaining") == Some(0) {
        number("x-ratelimit-reset").unwrap_or(now)
    } else if status == 429 {
        now
    } else {
        return None;
    };
    Some(until.clamp(now + 60, now + 3600))
}

// MARK: - When to ask

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    UpToDate,
    Snoozed { file: UpdateFile, until: i64 },
    WaitUntilIdle(UpdateFile),
    Ask(UpdateFile),
}

/// The newest file of `kind` in `names` that is newer than `current`.
pub fn newest(names: &[String], kind: Kind, current: &Version) -> Option<UpdateFile> {
    names
        .iter()
        .filter_map(|n| parse_file_name(n))
        .filter(|f| f.kind == kind && f.version > *current)
        .max_by(|a, b| a.version.cmp(&b.version))
}

/// Ask about the newest newer version, unless "Later" was chosen for it in the last 24 hours, and only while nothing
/// transfers. A manual check ("Check for Updates…") asks anyway.
pub fn decide(
    names: &[String],
    kind: Kind,
    current: &Version,
    snoozed: &HashMap<String, i64>,
    now: i64,
    busy: bool,
    manual: bool,
) -> Decision {
    let Some(f) = newest(names, kind, current) else { return Decision::UpToDate };
    if manual {
        return Decision::Ask(f);
    }
    if let Some(&until) = snoozed.get(&f.version_text) {
        if until > now {
            return Decision::Snoozed { file: f, until };
        }
    }
    if busy {
        Decision::WaitUntilIdle(f)
    } else {
        Decision::Ask(f)
    }
}

/// "Later" for `version`: not again for 24 hours. Expired entries are dropped.
pub fn snooze(map: &HashMap<String, i64>, version: &str, now: i64) -> HashMap<String, i64> {
    let mut m: HashMap<String, i64> = map.iter().filter(|(_, &t)| t > now).map(|(k, v)| (k.clone(), *v)).collect();
    m.insert(version.to_string(), now + SNOOZE_SECS);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    // A throwaway test key (not the release key); this manifest was signed with openssl like release.yml does.
    const TEST_KEY: &str = "HucC0FpMrMi7DsVOZNRpCPEdCTAQLMtssxgf4ObMSoM=";
    const OTHER_KEY: &str = "0ZwC3l1bQhfSJy+7+322hyw26BbKCBKEU71cwHTL1ZY=";
    const TEST_MANIFEST: &str = r#"{"format": 1, "key": "test", "payload": "eyJ0eXBlIjoiY2xvdWRzeW5jLXJlbGVhc2UtbWFuaWZlc3QiLCJ2ZXJzaW9uIjoiOS45LjkiLCJmaWxlcyI6W3sibmFtZSI6IkNsb3VkU3luYy05LjkuOS1tYWMuZG1nIiwic2l6ZSI6NSwic2hhMjU2IjoiMmNmMjRkYmE1ZmIwYTMwZTI2ZTgzYjJhYzViOWUyOWUxYjE2MWU1YzFmYTc0MjVlNzMwNDMzNjI5MzhiOTgyNCJ9LHsibmFtZSI6IkNsb3VkU3luYy05LjkuOS13aW5kb3dzLXNldHVwLmV4ZSIsInNpemUiOjUsInNoYTI1NiI6IjJjZjI0ZGJhNWZiMGEzMGUyNmU4M2IyYWM1YjllMjllMWIxNjFlNWMxZmE3NDI1ZTczMDQzMzYyOTM4Yjk4MjQifSx7Im5hbWUiOiJDbG91ZFN5bmMtOS45LjktbGludXgteDg2XzY0LnRhci5neiIsInNpemUiOjUsInNoYTI1NiI6IjJjZjI0ZGJhNWZiMGEzMGUyNmU4M2IyYWM1YjllMjllMWIxNjFlNWMxZmE3NDI1ZTczMDQzMzYyOTM4Yjk4MjQifV19", "signature": "2strubRKn5q0SvwDyZsQQZTZ8XTBU5fswSoMUeUc2TpDYksMGP05W5A8IpOhsU92oCBhbzCG4EGPvP7FHffCBQ=="}"#;
    const HELLO_SHA: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn version_compare() {
        assert!(v("4.5.0") > v("4.4.8"));
        assert!(v("4.10.0") > v("4.9.9"), "numeric, not text");
        assert!(v("4.4.10") > v("4.4.9"));
        assert!(v("5.0.0") > v("4.99.99"));
        assert!(v("4.5.0") > v("1.0.0"), "Windows 1.0.0 -> 4.5.0");
        assert_eq!(v("4.5"), v("4.5.0"));
        assert_eq!(v("v4.5.0"), v("4.5.0"));
        assert_eq!(v("4.5.0+build7"), v("4.5.0"));
        assert!(v("4.5.0-beta") < v("4.5.0"));
        assert!(v("4.5.0-beta") > v("4.4.9"));
        assert!(v("1.0.0-alpha") < v("1.0.0-alpha.1"));
        assert!(v("1.0.0-alpha.1") < v("1.0.0-alpha.beta"));
        assert!(v("1.0.0-beta.2") < v("1.0.0-beta.11"));
        assert!(v("1.0.0-rc.1") < v("1.0.0"));
        assert_eq!(v("4.6.0-beta.2").to_string(), "4.6.0-beta.2");
        for bad in ["", "4", "4.5.x", "4..5", "4.5.0.1", "4.5.0-", "4.5.0-be ta", "-1.0.0", "4.5.0-a..b", "１.2.3"] {
            assert!(Version::parse(bad).is_none(), "rejects {bad:?}");
        }
    }

    #[test]
    fn file_names() {
        let w = parse_file_name("CloudSync-4.5.0-windows-setup.exe").unwrap();
        assert_eq!((w.kind, w.version_text.as_str()), (Kind::Windows, "4.5.0"));
        assert_eq!(parse_file_name("CloudSync-4.5.0-mac.dmg").unwrap().kind, Kind::Mac);
        assert_eq!(parse_file_name("CloudSync-4.5.0-linux-x86_64.tar.gz").unwrap().kind, Kind::Linux);
        assert_eq!(parse_file_name("CloudSync-4.5.0-manifest.json").unwrap().kind, Kind::Manifest);
        assert_eq!(parse_file_name("CloudSync-4.6.0-beta.2-windows-setup.exe").unwrap().version_text, "4.6.0-beta.2");
        for bad in [
            "Cloud Sync 4.4.8.dmg",
            "CloudSync-4.5.0-windows-setup.exe.part",
            ".CloudSync-4.5.0-windows-setup.exe.part",
            "CloudSync--windows-setup.exe",
            "CloudSync-latest-windows-setup.exe",
            "CloudSync-4.5.0-windows-setup (conflict 2026-12-04).exe",
            "CloudSync-v4.5.0-windows-setup.exe",
            "CloudSync-4.5.0 copy-windows-setup.exe",
            "CloudSync-Setup-1.0.0.exe",
            "cloudsync-4.5.0-windows-setup.exe",
            "CloudSync-4.5.0-windows-setup.EXE",
        ] {
            assert!(parse_file_name(bad).is_none(), "ignores {bad:?}");
        }
    }

    #[test]
    fn manifest_good() {
        let m = verify_manifest(TEST_MANIFEST.as_bytes(), &[TEST_KEY], Some("9.9.9")).unwrap();
        assert_eq!(m.version, "9.9.9");
        assert_eq!(m.files.len(), 3);
        let f = m.file("CloudSync-9.9.9-windows-setup.exe").unwrap();
        assert_eq!((f.size, f.sha256.as_str()), (5, HELLO_SHA));
        assert!(verify_manifest(TEST_MANIFEST.as_bytes(), &[OTHER_KEY, TEST_KEY], None).is_ok(), "any trusted key");
        assert_eq!(sha256_hex(&b"hello"[..]).unwrap(), (HELLO_SHA.to_string(), 5));
    }

    #[test]
    fn manifest_wrong_key() {
        assert_eq!(verify_manifest(TEST_MANIFEST.as_bytes(), &[OTHER_KEY], None), Err(ManifestError::BadSignature));
        assert_eq!(verify_manifest(TEST_MANIFEST.as_bytes(), TRUSTED_KEYS, None), Err(ManifestError::BadSignature));
        assert_eq!(verify_manifest(TEST_MANIFEST.as_bytes(), &["not a key"], None), Err(ManifestError::BadSignature));
    }

    #[test]
    fn manifest_bad() {
        let b64 = base64::engine::general_purpose::STANDARD;
        let mut o: serde_json::Value = serde_json::from_str(TEST_MANIFEST).unwrap();
        let payload = b64.decode(o["payload"].as_str().unwrap()).unwrap();
        // payload changed (9.9.9 -> 9.9.8), signature kept
        let changed = String::from_utf8(payload.clone()).unwrap().replace("\"9.9.9\"", "\"9.9.8\"");
        o["payload"] = b64.encode(changed).into();
        assert_eq!(verify_manifest(o.to_string().as_bytes(), &[TEST_KEY], None), Err(ManifestError::BadSignature));
        // signature changed
        let mut sig = b64.decode(o["signature"].as_str().unwrap()).unwrap();
        sig[10] ^= 1;
        o["payload"] = b64.encode(&payload).into();
        o["signature"] = b64.encode(&sig).into();
        assert_eq!(verify_manifest(o.to_string().as_bytes(), &[TEST_KEY], None), Err(ManifestError::BadSignature));
        assert_eq!(
            verify_manifest(TEST_MANIFEST.as_bytes(), &[TEST_KEY], Some("9.9.8")),
            Err(ManifestError::WrongVersion("9.9.9".into()))
        );
        assert!(matches!(verify_manifest(b"{}", &[TEST_KEY], None), Err(ManifestError::Malformed(_))));
        assert!(matches!(verify_manifest(b"garbage", &[TEST_KEY], None), Err(ManifestError::Malformed(_))));
        for k in TRUSTED_KEYS {
            let raw: [u8; 32] = b64.decode(k).unwrap().try_into().unwrap();
            assert!(VerifyingKey::from_bytes(&raw).is_ok(), "release key is a valid ed25519 key");
        }
    }

    #[test]
    fn busy_and_snooze() {
        let names: Vec<String> = [
            "CloudSync-4.4.9-windows-setup.exe",
            "CloudSync-4.5.0-windows-setup.exe",
            "CloudSync-4.6.0-mac.dmg",
            "CloudSync-4.5.0-manifest.json",
            "CloudSync-Setup-9.9.9.exe",
            "Older CloudSync Versions",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let none = HashMap::new();
        let now = 1_000_000;
        let f450 = parse_file_name("CloudSync-4.5.0-windows-setup.exe").unwrap();
        let d = |cur: &str, sn: &HashMap<String, i64>, busy: bool, manual: bool, t: i64, list: &[String]| {
            decide(list, Kind::Windows, &v(cur), sn, t, busy, manual)
        };
        assert_eq!(d("1.0.0", &none, false, false, now, &names), Decision::Ask(f450.clone()), "newest windows file");
        assert_eq!(d("4.5.0", &none, false, false, now, &names), Decision::UpToDate);
        assert_eq!(d("4.6.0", &none, false, false, now, &names), Decision::UpToDate, "no downgrade");
        assert_eq!(d("1.0.0", &none, true, false, now, &names), Decision::WaitUntilIdle(f450.clone()));
        assert_eq!(d("1.0.0", &none, true, true, now, &names), Decision::Ask(f450.clone()), "manual asks while busy");
        let s = snooze(&none, "4.5.0", now);
        assert_eq!(s["4.5.0"], now + 24 * 3600);
        assert_eq!(d("1.0.0", &s, false, false, now, &names), Decision::Snoozed { file: f450.clone(), until: now + 86400 });
        assert_eq!(d("1.0.0", &s, true, false, now, &names), Decision::Snoozed { file: f450.clone(), until: now + 86400 });
        assert_eq!(d("1.0.0", &s, false, false, now + 86401, &names), Decision::Ask(f450.clone()), "after 24 h");
        assert_eq!(d("1.0.0", &s, false, true, now, &names), Decision::Ask(f450.clone()), "manual ignores Later");
        let mut more = names.clone();
        more.push("CloudSync-4.6.0-windows-setup.exe".into());
        let f460 = parse_file_name("CloudSync-4.6.0-windows-setup.exe").unwrap();
        assert_eq!(d("1.0.0", &s, false, false, now, &more), Decision::Ask(f460), "newer version despite Later");
        let s2 = snooze(&s, "4.6.0", now + 25 * 3600);
        assert!(!s2.contains_key("4.5.0") && s2.contains_key("4.6.0"), "expired snoozes dropped");
        assert_eq!(d("1.0.0", &none, false, false, now, &[]), Decision::UpToDate);
    }

    /// An answer of GitHub, cut down to what is read (and some of what is not).
    fn release_json(tag: &str, draft: bool, pre: bool, assets: &[(&str, u64, &str)]) -> Vec<u8> {
        let a: Vec<_> = assets
            .iter()
            .map(|(n, s, st)| serde_json::json!({"name": n, "size": s, "state": st, "browser_download_url": "https://example.org/x"}))
            .collect();
        serde_json::json!({"tag_name": tag, "name": "Cloud Sync", "draft": draft, "prerelease": pre, "assets": a}).to_string().into_bytes()
    }

    const FULL: &[(&str, u64, &str)] = &[
        ("CloudSync-9.9.9-mac.dmg", 5, "uploaded"),
        ("CloudSync-9.9.9-windows-setup.exe", 6, "uploaded"),
        ("CloudSync-9.9.9-linux-x86_64.tar.gz", 7, "uploaded"),
        ("CloudSync-9.9.9-manifest.json", 800, "uploaded"),
        ("SHA256SUMS", 300, "uploaded"),
    ];

    #[test]
    fn release_parsing() {
        let r = Release::parse(&release_json("v9.9.9", false, false, FULL)).unwrap();
        assert_eq!((r.tag.as_str(), r.version_text.as_str(), r.assets.len()), ("v9.9.9", "9.9.9", 5));
        assert_eq!(r.asset("CloudSync-9.9.9-manifest.json").unwrap().size, 800);
        assert_eq!(
            r.download_url("https://github.com", "CloudSync-9.9.9-mac.dmg"),
            "https://github.com/ibrahimbisen/cloud-sync/releases/download/v9.9.9/CloudSync-9.9.9-mac.dmg",
            "the URL in the answer is not used"
        );
        assert_eq!(Release::parse(&release_json("v9.9.9", true, false, FULL)), Err(Problem::NotFinal("v9.9.9".into())), "draft");
        assert_eq!(Release::parse(&release_json("v9.9.9", false, true, FULL)), Err(Problem::NotFinal("v9.9.9".into())), "prerelease");
        assert_eq!(Release::parse(&release_json("v9.9.9-beta", false, false, &[])), Err(Problem::NotFinal("v9.9.9-beta".into())), "a test version");
        for tag in ["latest", "", "v", "vv1.2.3", "v1.2.3/../../x", "v1.2.3+b", " v1.2.3", "v1.2.3?x=1"] {
            assert!(matches!(Release::parse(&release_json(tag, false, false, FULL)), Err(Problem::Malformed(_))), "tag {tag:?}");
        }
        for bad in ["", "<html>", "[]", "{}", r#"{"tag_name":"v1.2.3","assets":[]}"#, r#"{"tag_name":"v1.2.3","draft":false,"prerelease":false}"#] {
            assert!(matches!(Release::parse(bad.as_bytes()), Err(Problem::Malformed(_))), "{bad:?}");
        }
    }

    #[test]
    fn release_offer() {
        let r = Release::parse(&release_json("v9.9.9", false, false, FULL)).unwrap();
        assert_eq!(r.offer(Kind::Windows, &v("4.5.18")).unwrap(), ["CloudSync-9.9.9-windows-setup.exe"]);
        assert_eq!(r.offer(Kind::Linux, &v("4.5.18")).unwrap(), ["CloudSync-9.9.9-linux-x86_64.tar.gz"]);
        assert!(r.offer(Kind::Windows, &v("9.9.9")).unwrap().is_empty(), "the same version");
        assert!(r.offer(Kind::Windows, &v("10.0.0")).unwrap().is_empty(), "no downgrade");
        let names = r.offer(Kind::Windows, &v("4.5.18")).unwrap();
        assert!(matches!(decide(&names, Kind::Windows, &v("4.5.18"), &HashMap::new(), 0, false, false), Decision::Ask(f) if f.version_text == "9.9.9"));
        // The manifest is not there, or its upload is not finished.
        let incomplete = |missing: &str| Err(Problem::Incomplete { version: "9.9.9".into(), missing: missing.into() });
        let r = Release::parse(&release_json("v9.9.9", false, false, &FULL[..3])).unwrap();
        assert_eq!(r.offer(Kind::Windows, &v("4.5.18")), incomplete("CloudSync-9.9.9-manifest.json"));
        assert_eq!(r.offer(Kind::Windows, &v("9.9.9")), Ok(vec![]), "files of a version that is installed do not matter");
        let half = [("CloudSync-9.9.9-windows-setup.exe", 6, "starter"), FULL[3]];
        let r = Release::parse(&release_json("v9.9.9", false, false, &half)).unwrap();
        assert_eq!(r.offer(Kind::Windows, &v("4.5.18")), incomplete("CloudSync-9.9.9-windows-setup.exe"));
        // A file of another version in the release is not taken.
        let other = [("CloudSync-9.9.8-windows-setup.exe", 6, "uploaded"), FULL[3]];
        let r = Release::parse(&release_json("v9.9.9", false, false, &other)).unwrap();
        assert_eq!(r.offer(Kind::Windows, &v("4.5.18")), incomplete("CloudSync-9.9.9-windows-setup.exe"));
    }

    #[test]
    fn release_answers() {
        let none = |_: &str| None;
        let etag = |n: &str| (n == "etag").then(|| "W/\"abc\"".to_string());
        let body = release_json("v9.9.9", false, false, FULL);
        let mut c = ReleaseCheck::default();
        assert_eq!(c.known(1000, false), Ok(None), "nothing known: ask");
        let r = c.answer(200, etag, &body, 1000).unwrap();
        assert_eq!(c.etag.as_deref(), Some("W/\"abc\""));
        assert_eq!(c.known(1000 + 120, false), Ok(Some(r.clone())), "two minutes later: no new request");
        assert_eq!(c.known(1000 + 120, true), Ok(None), "a manual check always asks");
        assert_eq!(c.known(1000 + 1800, false), Ok(None), "the next check asks");
        assert_eq!(c.known(900, false), Ok(None), "the clock was set back");
        assert_eq!(c.answer(304, none, b"", 2800), Ok(r.clone()), "not changed: the release from before");
        assert_eq!(c.known(2900, false), Ok(Some(r.clone())));
        // Server errors keep what is known.
        assert_eq!(c.answer(502, none, b"", 5000), Err(Problem::Http(502)));
        assert_eq!(c.answer(304, none, b"", 5000), Ok(r.clone()));
        // Private, or the release was taken back: forgotten.
        assert_eq!(c.answer(404, none, b"", 7000), Err(Problem::NotPublished));
        assert!(c.etag.is_none() && c.known(7000, false) == Ok(None));
        assert!(matches!(c.answer(304, none, b"", 7000), Err(Problem::Malformed(_))));
        // An answer that can't be used leaves no ETag.
        c.answer(200, etag, &body, 8000).unwrap();
        assert!(c.answer(200, etag, b"<html>", 8100).is_err() && c.etag.is_none() && c.known(8100, false) == Ok(None));
    }

    #[test]
    fn rate_limit() {
        let now = 1_000_000;
        let ask = |status: u16, h: &[(&str, &str)]| {
            let mut c = ReleaseCheck::default();
            let h: HashMap<String, String> = h.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
            let e = c.answer(status, |n| h.get(n).cloned(), b"", now).unwrap_err();
            (c, e)
        };
        let limited = |t: i64| Problem::RateLimited { until: t };
        let (c, e) = ask(403, &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "1001500")]);
        assert_eq!(e, limited(now + 1500));
        assert_eq!(c.known(now + 1499, true), Err(limited(now + 1500)), "no request before that, a manual one neither");
        assert_eq!(c.known(now + 1500, false), Ok(None), "then it asks again");
        assert_eq!(c.known(now - 10_000, false), Ok(None), "the clock was set back by hours: not stuck");
        assert_eq!(ask(429, &[("retry-after", "120")]).1, limited(now + 120));
        assert_eq!(ask(429, &[]).1, limited(now + 60), "at least a minute");
        assert_eq!(ask(429, &[("retry-after", "0")]).1, limited(now + 60));
        assert_eq!(ask(403, &[("retry-after", "999999")]).1, limited(now + 3600), "at most an hour");
        assert_eq!(ask(403, &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "5")]).1, limited(now + 60), "the clock here is ahead");
        assert_eq!(ask(403, &[("x-ratelimit-remaining", "12")]).1, Problem::Http(403), "refused for another reason");
    }
}
