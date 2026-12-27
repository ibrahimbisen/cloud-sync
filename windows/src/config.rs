//! Fixed settings, file locations, the signed-in account, and the app password
//! (kept in Windows Credential Manager, never in a file).

use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
#[cfg(all(windows, not(test)))]
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_FLAGS,
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    },
};

/// Same server as the Mac app.
pub const HOST: &str = "cloud.bisencloud.com";
pub const APP_NAME: &str = "Cloud Sync";
/// (Tests register folders under a name of their own, never the installed app's.)
pub const PROVIDER_NAME: &str = if cfg!(test) { "CloudSyncTest" } else { "CloudSync" };
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(not(test))]
const CRED_TARGET: &str = "CloudSync:cloud.bisencloud.com";

pub fn server_url() -> String {
    #[cfg(all(test, windows))]
    if let Some(url) = for_tests::server() {
        return url;
    }
    format!("https://{HOST}")
}

/// Tests never use the data folder, the sync folder or the saved password of the app that may be installed on the
/// same PC: this file gives them others.
#[cfg(test)]
pub mod for_tests {
    use std::{path::PathBuf, sync::Mutex};

    static DATA: Mutex<Option<PathBuf>> = Mutex::new(None);
    #[cfg(windows)]
    static SERVER: Mutex<Option<String>> = Mutex::new(None);

    /// The stand-in server takes the place of the real one, also for a sign-in.
    #[cfg(windows)]
    pub fn use_server(url: &str) {
        *SERVER.lock().unwrap() = Some(url.into());
    }

    #[cfg(windows)]
    pub(crate) fn server() -> Option<String> {
        SERVER.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) static PASSWORD: Mutex<Option<String>> = Mutex::new(None);

    /// The folder that takes the place of %LOCALAPPDATA%\CloudSync. Without this call: one under %TEMP%.
    #[cfg(windows)]
    pub fn use_data_dir(dir: PathBuf) {
        *DATA.lock().unwrap() = Some(dir);
    }

    pub(super) fn data_dir() -> PathBuf {
        let set = DATA.lock().unwrap_or_else(|e| e.into_inner()).clone();
        set.unwrap_or_else(|| std::env::temp_dir().join(format!("cloudsync-tests-{}", std::process::id())))
    }
}

#[cfg(test)]
pub fn data_dir() -> PathBuf {
    let d = for_tests::data_dir();
    let _ = fs::create_dir_all(&d);
    d
}

/// %LOCALAPPDATA%\CloudSync: database, settings, block list, log.
#[cfg(not(test))]
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = base.join("CloudSync");
    let _ = fs::create_dir_all(&d);
    d
}

#[cfg(test)]
pub fn sync_root() -> PathBuf {
    data_dir().join(APP_NAME)
}

/// %USERPROFILE%\Cloud Sync: the folder shown in File Explorer.
#[cfg(not(test))]
pub fn sync_root() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\"))
        .join(APP_NAME)
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Settings {
    /// Login name (Basic auth).
    pub user: String,
    /// Nextcloud user ID (WebDAV paths); usually the login name.
    pub user_id: String,
}

impl Settings {
    fn path() -> PathBuf {
        data_dir().join("settings.json")
    }

    pub fn load() -> Settings {
        fs::read(Self::path())
            .ok()
            .and_then(|d| serde_json::from_slice(&d).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        // Write beside it, then replace: a crash can't leave a half-written file (which reads as "not signed in").
        let tmp = Self::path().with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&tmp, Self::path())?;
        Ok(())
    }

    pub fn signed_in(&self) -> bool {
        !self.user.is_empty() && password().is_some()
    }
}

#[cfg(all(windows, not(test)))]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The app password from Credential Manager.
#[cfg(all(windows, not(test)))]
pub fn password() -> Option<String> {
    let target = wide(CRED_TARGET);
    let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
    unsafe {
        CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None, &mut cred).ok()?;
        let c = &*cred;
        let blob = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
        };
        CredFree(cred as *const _);
        String::from_utf8(blob).ok().filter(|p| !p.is_empty())
    }
}

#[cfg(all(windows, not(test)))]
pub fn set_password(user: &str, password: &str) -> anyhow::Result<()> {
    let mut target = wide(CRED_TARGET);
    let mut username = wide(user);
    let mut blob = password.as_bytes().to_vec();
    let cred = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(username.as_mut_ptr()),
        ..Default::default()
    };
    unsafe { CredWriteW(&cred, 0)? };
    Ok(())
}

#[cfg(all(windows, not(test)))]
pub fn clear_password() {
    let target = wide(CRED_TARGET);
    unsafe {
        let _ = CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None);
    }
}

#[cfg(all(not(windows), not(test)))]
pub fn password() -> Option<String> {
    None
}

#[cfg(test)]
pub fn password() -> Option<String> {
    for_tests::PASSWORD.lock().unwrap().clone()
}

#[cfg(all(windows, test))]
pub fn set_password(_user: &str, password: &str) -> anyhow::Result<()> {
    *for_tests::PASSWORD.lock().unwrap() = Some(password.to_string());
    Ok(())
}

#[cfg(all(windows, test))]
pub fn clear_password() {
    *for_tests::PASSWORD.lock().unwrap() = None;
}

// MARK: - Log (%LOCALAPPDATA%\CloudSync\log.txt, kept under ~5 MB)

static LOG: Mutex<()> = Mutex::new(());

pub fn log(msg: impl AsRef<str>) {
    let _g = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let path = data_dir().join("log.txt");
    if fs::metadata(&path).map(|m| m.len() > 5_000_000).unwrap_or(false) {
        let _ = fs::rename(&path, data_dir().join("log.old.txt"));
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg.as_ref());
    }
}

#[macro_export]
macro_rules! logf {
    ($($t:tt)*) => { $crate::config::log(format!($($t)*)) };
}
