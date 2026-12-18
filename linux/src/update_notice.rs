//! Linux: a notice, no automatic install. `cloudsync run` asks GitHub for the newest release at start and every
//! 30 minutes; when it is newer and its signed manifest lists CloudSync-<version>-linux-x86_64.tar.gz, it logs one
//! line and saves the notice for `cloudsync status`, which says how to download and install it.
//! `cloudsync check-update` checks now. No sign-in is needed, and nothing of the account is sent to GitHub.

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    config,
    github::Source,
    update::{self, Kind, Version},
};

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Notice {
    pub version: String,
    pub file: String,
    /// Where to download it.
    pub url: String,
    pub sha256: String,
    pub checked: i64,
}

fn notice_file() -> PathBuf {
    config::data_dir().join("update.json")
}

/// The saved notice, if it is still newer than this program.
pub fn load() -> Option<Notice> {
    load_from(&notice_file())
}

/// A notice of 4.5.18 or older has no `url` (the file was on the Nextcloud server): it is not read.
fn load_from(file: &Path) -> Option<Notice> {
    let n: Notice = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    let current = Version::parse(config::VERSION)?;
    (Version::parse(&n.version)? > current).then_some(n)
}

/// Asks GitHub now. Ok(None) = up to date. A newer release without a valid signed manifest is not announced (an
/// error instead). An error keeps the notice there is: GitHub being away does not make it wrong.
pub fn check(src: &mut Source, manual: bool) -> anyhow::Result<Option<Notice>> {
    let now = chrono::Utc::now().timestamp();
    check_with(src, manual, now, update::TRUSTED_KEYS, &notice_file())
}

fn check_with(src: &mut Source, manual: bool, now: i64, keys: &[&str], notice: &Path) -> anyhow::Result<Option<Notice>> {
    let current = Version::parse(config::VERSION).ok_or_else(|| anyhow::anyhow!("own version"))?;
    let release = src.latest(now, manual)?;
    let names = release.offer(Kind::Linux, &current)?;
    let Some(file) = update::newest(&names, Kind::Linux, &current) else {
        let _ = fs::remove_file(notice);
        return Ok(None);
    };
    let mname = update::manifest_name(&file.version_text);
    let size = release.asset(&mname).map_or(0, |a| a.size);
    if size > update::MAX_MANIFEST_BYTES {
        anyhow::bail!("{mname} is {size} bytes, no manifest is that big; not announcing {}", file.name);
    }
    let mut data = vec![];
    src.download(&release, &mname, size, &mut data)?;
    let manifest = update::verify_manifest(&data, keys, Some(&file.version_text))
        .map_err(|e| anyhow::anyhow!("{}: {e}; not announcing it", file.name))?;
    let Some(listed) = manifest.file(&file.name) else {
        anyhow::bail!("the signed manifest does not list {}; not announcing it", file.name);
    };
    let n = Notice {
        version: file.version_text.clone(),
        url: release.download_url("https://github.com", &file.name),
        file: file.name,
        sha256: listed.sha256.clone(),
        checked: now,
    };
    if let Some(dir) = notice.parent() {
        fs::create_dir_all(dir)?;
    }
    let _ = config::write_private(notice, &serde_json::to_vec_pretty(&n)?);
    Ok(Some(n))
}

/// Log line for `cloudsync run`.
pub fn log_line(n: &Notice) -> String {
    format!(
        "update available: Cloud Sync {} (this is {}); see `cloudsync status` for how to install {}",
        n.version,
        config::VERSION,
        n.file
    )
}

/// Lines for `cloudsync status`.
pub fn describe(n: &Notice) -> Vec<String> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.local/bin/cloudsync".into());
    let dir = n.file.trim_end_matches(".tar.gz");
    vec![
        format!("Cloud Sync {} is available (you have {})", n.version, config::VERSION),
        format!("Download:  curl -fLO {}", n.url),
        format!("SHA-256:   {} (from the signed manifest)", n.sha256),
        format!(
            "Install:   echo '{}  {}' | sha256sum -c && tar xzf {} && install -m 755 {}/cloudsync {} && systemctl --user restart cloudsync",
            n.sha256, n.file, n.file, dir, exe
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{github::stand_in::*, update::Problem};

    // Signed with a throwaway test key (not the release key): lists CloudSync-99.0.0-linux-x86_64.tar.gz = "hello".
    const TEST_KEY: &str = "HucC0FpMrMi7DsVOZNRpCPEdCTAQLMtssxgf4ObMSoM=";
    const MANIFEST: &str = r#"{"format": 1, "key": "test", "payload": "eyJ0eXBlIjoiY2xvdWRzeW5jLXJlbGVhc2UtbWFuaWZlc3QiLCJ2ZXJzaW9uIjoiOTkuMC4wIiwiZmlsZXMiOlt7Im5hbWUiOiJDbG91ZFN5bmMtOTkuMC4wLWxpbnV4LXg4Nl82NC50YXIuZ3oiLCJzaXplIjo1LCJzaGEyNTYiOiIyY2YyNGRiYTVmYjBhMzBlMjZlODNiMmFjNWI5ZTI5ZTFiMTYxZTVjMWZhNzQyNWU3MzA0MzM2MjkzOGI5ODI0In1dfQ==", "signature": "S4fFKFpIffiZ2rZXc6pTDvdCbWBH0eyyzyZgav8jhz8QGjav98RcjOFeFXUmF/iItV6ziFFtfzP/fEr57VHKCA=="}"#;

    fn files(version: &str, manifest: bool) -> Vec<(String, &'static [u8])> {
        let mut f = vec![(format!("CloudSync-{version}-linux-x86_64.tar.gz"), &b"hello"[..])];
        if manifest {
            f.push((update::manifest_name(version), MANIFEST.as_bytes()));
        }
        f
    }

    #[test]
    fn notice_from_a_release() {
        let dir = std::env::temp_dir().join(format!("cs-notice-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let notice = dir.join("data/update.json");
        let s = Server::start();
        let mut src = s.source();
        let mut check = |keys: &[&str]| check_with(&mut src, true, 1000, keys, &notice);

        s.publish("0.1.0", &files("0.1.0", false));
        assert_eq!(check(&[TEST_KEY]).unwrap(), None, "nothing newer");
        s.publish("99.0.0", &files("99.0.0", false));
        let e = check(&[TEST_KEY]).unwrap_err().downcast::<Problem>().unwrap();
        assert!(matches!(e, Problem::Incomplete { .. }), "no manifest: not announced ({e})");
        assert!(load_from(&notice).is_none());

        s.publish("99.0.0", &files("99.0.0", true));
        let n = check(&[TEST_KEY]).unwrap().expect("notice");
        assert_eq!((n.version.as_str(), n.sha256.as_str()), ("99.0.0", "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"));
        assert_eq!(load_from(&notice), Some(n.clone()));
        let lines = describe(&n).join("\n");
        assert!(lines.contains("sha256sum -c"), "{lines}");
        assert!(
            lines.contains("https://github.com/ibrahimbisen/cloud-sync/releases/download/v99.0.0/CloudSync-99.0.0-linux-x86_64.tar.gz"),
            "{lines}"
        );
        assert_eq!(s.requests.lock().unwrap().iter().filter(|q| q.contains(".tar.gz")).count(), 0, "only the manifest is downloaded");

        // The same manifest is refused with the real release key, and one for another version with any key.
        let e = check(update::TRUSTED_KEYS).unwrap_err().to_string();
        assert!(e.contains("signature"), "{e}");
        s.publish("99.1.0", &files("99.1.0", true));
        let e = check(&[TEST_KEY]).unwrap_err().to_string();
        assert!(e.contains("manifest is for version 99.0.0"), "{e}");
        // GitHub away, or the repository private: an error, and the notice stays.
        s.set_latest(Reply::status(404));
        assert!(check(&[TEST_KEY]).is_err());
        assert_eq!(load_from(&notice), Some(n));
        // A notice written by an older version is not read.
        fs::write(&notice, r#"{"version":"99.0.0","file":"f","server_path":"p","local_path":null,"sha256":"00","checked":1}"#).unwrap();
        assert!(load_from(&notice).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
