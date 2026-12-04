//! Settings, file locations and the app password.
//!  - settings:   $XDG_CONFIG_HOME/cloudsync/config.json   (~/.config/cloudsync)
//!  - skip list:  $XDG_CONFIG_HOME/cloudsync/blocklist.txt
//!  - state:      $XDG_DATA_HOME/cloudsync/state.sqlite    (~/.local/share/cloudsync)
//!  - password:   the Secret Service (GNOME Keyring, KWallet) or, without one, a 0600 file
//!    $XDG_CONFIG_HOME/cloudsync/password. CLOUDSYNC_PASSWORD overrides both.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_INTERVAL_SECS: u64 = 60;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("cloudsync")
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join("cloudsync")
}

pub fn default_folder() -> PathBuf {
    home().join("CloudSync")
}

pub fn blocklist_file() -> PathBuf {
    config_dir().join("blocklist.txt")
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    /// WebDAV root, e.g. https://cloud.example.com/remote.php/dav/files/jdoe
    pub dav_url: String,
    /// Login name (Basic auth).
    pub user: String,
    /// The local folder kept in sync.
    pub folder: PathBuf,
    /// Seconds between server checks in `cloudsync run`.
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
}

fn default_interval() -> u64 {
    DEFAULT_INTERVAL_SECS
}

impl Config {
    fn path() -> PathBuf {
        config_dir().join("config.json")
    }

    pub fn load() -> anyhow::Result<Config> {
        let data = fs::read(Self::path())
            .map_err(|_| anyhow::anyhow!("not signed in: run `cloudsync login` first"))?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        fs::create_dir_all(config_dir())?;
        write_private(&Self::path(), &serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    /// The account key in the keyring: "user@host".
    pub fn account(&self) -> String {
        let host = self.dav_url.split_once("://").map(|(_, r)| r).unwrap_or(&self.dav_url);
        let host = host.split('/').next().unwrap_or(host);
        format!("{}@{}", self.user, host)
    }
}

/// Writes a file only the user can read (0600), replacing it atomically.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    {
        let mut o = fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

// MARK: - Password

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const SERVICE: &str = "CloudSync";

fn password_file() -> PathBuf {
    config_dir().join("password")
}

/// Where the password is kept, for `cloudsync status`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Vault {
    SecretService,
    File,
    Env,
}

impl std::fmt::Display for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Vault::SecretService => write!(f, "Secret Service (system keyring)"),
            Vault::File => write!(f, "file {} (mode 0600)", password_file().display()),
            Vault::Env => write!(f, "CLOUDSYNC_PASSWORD environment variable"),
        }
    }
}

/// Saves the app password: the Secret Service if it works, otherwise a 0600 file.
pub fn store_password(cfg: &Config, password: &str) -> anyhow::Result<Vault> {
    if keyring::set(&cfg.account(), password) && keyring::get(&cfg.account()).as_deref() == Some(password) {
        let _ = fs::remove_file(password_file());
        return Ok(Vault::SecretService);
    }
    fs::create_dir_all(config_dir())?;
    write_private(&password_file(), password.as_bytes())?;
    Ok(Vault::File)
}

pub fn load_password(cfg: &Config) -> Option<(String, Vault)> {
    if let Some(p) = std::env::var("CLOUDSYNC_PASSWORD").ok().filter(|p| !p.is_empty()) {
        return Some((p, Vault::Env));
    }
    if let Ok(p) = fs::read_to_string(password_file()) {
        let p = p.trim_end_matches(['\n', '\r']).to_string();
        if !p.is_empty() {
            return Some((p, Vault::File));
        }
    }
    keyring::get(&cfg.account()).map(|p| (p, Vault::SecretService))
}

pub fn clear_password(cfg: &Config) {
    keyring::delete(&cfg.account());
    let _ = fs::remove_file(password_file());
}

/// The Secret Service through the `keyring` crate. Each call runs on its own thread with a time limit:
/// a locked keyring on a headless machine must not hang the sync service.
#[cfg(target_os = "linux")]
mod keyring {
    use std::{sync::mpsc, thread, time::Duration};

    fn with_timeout<T: Send + 'static>(f: impl FnOnce() -> Option<T> + Send + 'static) -> Option<T> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(10)).ok().flatten()
    }

    fn entry(account: &str) -> Option<::keyring::Entry> {
        ::keyring::Entry::new(super::SERVICE, account).ok()
    }

    pub fn set(account: &str, password: &str) -> bool {
        let (a, p) = (account.to_string(), password.to_string());
        with_timeout(move || entry(&a)?.set_password(&p).ok()).is_some()
    }

    pub fn get(account: &str) -> Option<String> {
        let a = account.to_string();
        with_timeout(move || entry(&a)?.get_password().ok())
    }

    pub fn delete(account: &str) {
        let a = account.to_string();
        let _ = with_timeout(move || entry(&a)?.delete_credential().ok());
    }
}

/// Other systems (development builds): no keyring, the 0600 file is used.
#[cfg(not(target_os = "linux"))]
mod keyring {
    pub fn set(_: &str, _: &str) -> bool {
        false
    }
    pub fn get(_: &str) -> Option<String> {
        None
    }
    pub fn delete(_: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_key() {
        let c = Config {
            dav_url: "https://cloud.example.com/remote.php/dav/files/jd".into(),
            user: "jd".into(),
            folder: "/tmp/x".into(),
            interval_secs: 60,
        };
        assert_eq!(c.account(), "jd@cloud.example.com");
    }
}
