//! Linux: a notice, no automatic install. `cloudsync run` checks the shared release folder on the server
//! (update::FOLDER) at start and every 30 minutes; when it holds a newer CloudSync-<version>-linux-x86_64.tar.gz
//! that the signed manifest lists, it logs one line and saves the notice for `cloudsync status`, which says how to
//! install it. `cloudsync check-update` checks now.

use std::{fs, path::PathBuf};

use crate::{
    config::{self, Config},
    dav::Dav,
    update::{self, Kind, Version},
};

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Notice {
    pub version: String,
    pub file: String,
    /// Server path, relative to the account.
    pub server_path: String,
    /// The same file in the synced folder, if the whole account is synced.
    pub local_path: Option<PathBuf>,
    pub sha256: String,
    pub checked: i64,
}

fn notice_file() -> PathBuf {
    config::data_dir().join("update.json")
}

/// The account's WebDAV root for a Nextcloud files URL (…/remote.php/dav/files/<user>[/sub/folder]), and the
/// sub folder the sync uses. None for other WebDAV servers (no release folder there).
pub fn account_root(dav_url: &str) -> Option<(String, String)> {
    const MARK: &str = "/remote.php/dav/files/";
    let url = dav_url.trim_end_matches('/');
    let i = url.find(MARK)?;
    let rest = &url[i + MARK.len()..];
    let (user, sub) = rest.split_once('/').unwrap_or((rest, ""));
    if user.is_empty() {
        return None;
    }
    Some((format!("{}{MARK}{user}", &url[..i]), sub.to_string()))
}

/// The saved notice, if it is still newer than this program.
pub fn load() -> Option<Notice> {
    let n: Notice = serde_json::from_slice(&fs::read(notice_file()).ok()?).ok()?;
    let current = Version::parse(config::VERSION)?;
    (Version::parse(&n.version)? > current).then_some(n)
}

/// Checks the server now. Ok(None) = up to date (or not a Nextcloud server). A newer file without a valid signed
/// manifest is not announced (logged as an error instead).
pub fn check(cfg: &Config, password: &str) -> anyhow::Result<Option<Notice>> {
    check_with_keys(cfg, password, update::TRUSTED_KEYS)
}

/// `check` with other trusted keys (tests).
pub fn check_with_keys(cfg: &Config, password: &str, keys: &[&str]) -> anyhow::Result<Option<Notice>> {
    let Some((root, sub)) = account_root(&cfg.dav_url) else { return Ok(None) };
    let dav = Dav::new(&root, &cfg.user, password);
    let entries = match dav.propfind(update::FOLDER, 1) {
        Ok(e) => e,
        Err(crate::dav::DavError::NotFound) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let name_of = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let names: Vec<String> = entries.iter().filter(|e| !e.is_dir).map(|e| name_of(&e.path)).collect();
    let current = Version::parse(config::VERSION).ok_or_else(|| anyhow::anyhow!("own version"))?;
    // The newest newer file that the signed manifest vouches for; a file without one is skipped (and reported if
    // nothing else qualifies), so a stray file can't hide a real release.
    let mut candidates = names.clone();
    let mut refused: Vec<String> = vec![];
    while let Some(file) = update::newest(&candidates, Kind::Linux, &current) {
        candidates.retain(|n| n != &file.name);
        match vouched(&dav, &entries, &file, keys) {
            Ok(sha256) => {
                let server_path = format!("{}/{}", update::FOLDER, file.name);
                let local = sub.is_empty().then(|| cfg.folder.join(update::FOLDER).join(&file.name)).filter(|p| p.exists());
                let n = Notice {
                    version: file.version_text.clone(),
                    file: file.name.clone(),
                    server_path,
                    local_path: local,
                    sha256,
                    checked: chrono::Utc::now().timestamp(),
                };
                let _ = config::write_private(&notice_file(), &serde_json::to_vec_pretty(&n)?);
                return Ok(Some(n));
            }
            Err(e) => refused.push(format!("{e:#}")),
        }
    }
    let _ = fs::remove_file(notice_file());
    if !refused.is_empty() {
        anyhow::bail!("{}", refused.join("; "));
    }
    Ok(None)
}

/// The SHA-256 the signed manifest gives for `file`, or why it can't be trusted.
fn vouched(dav: &Dav, entries: &[crate::dav::Entry], file: &update::UpdateFile, keys: &[&str]) -> anyhow::Result<String> {
    let name_of = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let mname = update::manifest_name(&file.version_text);
    let Some(mentry) = entries.iter().find(|e| name_of(&e.path) == mname) else {
        anyhow::bail!("{} is on the server but its signed manifest is missing; not announcing it", file.name);
    };
    if mentry.size > update::MAX_MANIFEST_BYTES {
        anyhow::bail!("{}: {mname} is {} bytes, no manifest is that big; not announcing it", file.name, mentry.size);
    }
    let tmp = config::data_dir().join(".manifest.tmp");
    fs::create_dir_all(config::data_dir())?;
    let mut out = fs::File::create(&tmp)?;
    dav.get(&mentry.path, &mut out)?;
    drop(out);
    let data = fs::read(&tmp)?;
    let _ = fs::remove_file(&tmp);
    let manifest = update::verify_manifest(&data, keys, Some(&file.version_text))
        .map_err(|e| anyhow::anyhow!("{}: {e}; not announcing it", file.name))?;
    match manifest.file(&file.name) {
        Some(m) => Ok(m.sha256.clone()),
        None => anyhow::bail!("the signed manifest does not list {}; not announcing it", file.name),
    }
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
    let mut v = vec![format!("Cloud Sync {} is available (you have {})", n.version, config::VERSION)];
    match &n.local_path {
        Some(p) => v.push(format!("File:      {}", p.display())),
        None => v.push(format!("File:      {} on your Nextcloud (download it from there)", n.server_path)),
    }
    v.push(format!("SHA-256:   {} (from the signed manifest)", n.sha256));
    v.push(format!(
        "Install:   echo '{}  {}' | sha256sum -c && tar xzf {} && install -m 755 {}/cloudsync {} && systemctl --user restart cloudsync",
        n.sha256, n.file, n.file, dir, exe
    ));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_roots() {
        assert_eq!(
            account_root("https://cloud.example.com/remote.php/dav/files/jdoe"),
            Some(("https://cloud.example.com/remote.php/dav/files/jdoe".into(), "".into()))
        );
        assert_eq!(
            account_root("https://cloud.example.com/remote.php/dav/files/jdoe/"),
            Some(("https://cloud.example.com/remote.php/dav/files/jdoe".into(), "".into()))
        );
        assert_eq!(
            account_root("https://x.org/nc/remote.php/dav/files/a%40b.c/Work/Sub"),
            Some(("https://x.org/nc/remote.php/dav/files/a%40b.c".into(), "Work/Sub".into()))
        );
        assert_eq!(account_root("http://127.0.0.1:8765/smoke"), None);
        assert_eq!(account_root("https://x.org/remote.php/dav/files/"), None);
    }
}
