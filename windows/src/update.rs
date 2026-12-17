//! Update rules without UI or network: version compare, release file names, the signed release manifest, and when
//! to ask. Same rules as the Mac app (App/UpdateCore.swift). This file is identical in windows/src and linux/src.
//!
//! The release folder on the server ("Applications/Cloud Sync Application", filled by tools/fetch-release.sh) holds
//! CloudSync-<version>-mac.dmg, -windows-setup.exe, -linux-x86_64.tar.gz and -manifest.json. The manifest is signed
//! with ed25519 by release.yml (secret UPDATE_SIGNING_KEY); only files it lists with a matching SHA-256 and size are
//! installed (Windows) or announced (Linux).

use std::{cmp::Ordering, collections::HashMap, io::Read};

use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

/// Server folder of the releases, relative to the account root.
pub const FOLDER: &str = "Applications/Cloud Sync Application";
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

/// A manifest is a few hundred bytes. A bigger file of that name is refused before it is downloaded (callers check
/// the listed size): it was read into memory whole, whatever its size.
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
}
