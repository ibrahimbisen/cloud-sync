//! Cloud Sync for Linux: keeps a local folder in two-way sync with a Nextcloud (or any WebDAV) folder.

pub mod blocklist;
pub mod config;
pub mod dav;
pub mod engine;
pub mod github;
pub mod plan;
pub mod propfind;
pub mod state;
pub mod trash;
pub mod update;
pub mod update_notice;

/// Opens the engine for a configuration: WebDAV client, state database, skip list.
pub fn open_engine(cfg: &config::Config, password: &str, state_file: &std::path::Path) -> anyhow::Result<engine::Engine> {
    let dav = dav::Dav::new(&cfg.dav_url, &cfg.user, password);
    let db = state::State::open(state_file)?;
    let bl = load_blocklist()?;
    let pairing = format!("{}\n{}\n{}", cfg.dav_url.trim_end_matches('/'), cfg.user, cfg.folder.display());
    engine::Engine::new(cfg.folder.clone(), dav, db, bl, &pairing)
}

/// The skip list from its file. An error when the file is there but cannot be read: syncing with another list than
/// the user's would upload what the list keeps on this machine only.
pub fn load_blocklist() -> anyhow::Result<blocklist::Blocklist> {
    use anyhow::Context;
    let file = config::blocklist_file();
    blocklist::Blocklist::load(&file).with_context(|| format!("the skip list {} cannot be read", file.display()))
}

/// The skip list file as it is now, given to the engine when it differs from `current` (the file was edited while
/// `cloudsync run` runs). Returns the new list, or None when nothing changed. An error (the file is there but cannot
/// be read, or the engine could not take the list) leaves the engine with the list it has.
pub fn reload_blocklist(
    eng: &mut engine::Engine,
    current: &blocklist::Blocklist,
    file: &std::path::Path,
) -> anyhow::Result<Option<blocklist::Blocklist>> {
    use anyhow::Context;
    let fresh = blocklist::Blocklist::load(file).with_context(|| format!("the skip list {} cannot be read", file.display()))?;
    if fresh.signature() == current.signature() {
        return Ok(None);
    }
    eng.set_blocklist(blocklist::Blocklist::new(&fresh.patterns())).context("could not apply the new skip list")?;
    Ok(Some(fresh))
}

/// The saved settings and password, when they differ from the ones a running `cloudsync run` holds. After a 401 the
/// service uses this to pick up a new app password (`cloudsync login` while the service runs) without a restart.
pub fn credentials_changed(cfg: &config::Config, password: &str) -> Option<(config::Config, String)> {
    let fresh = config::Config::load().ok()?;
    let (pw, _) = config::load_password(&fresh)?;
    (fresh != *cfg || pw != password).then_some((fresh, pw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_password_is_noticed() {
        let dir = std::env::temp_dir().join(format!("cs-lib-creds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        std::env::set_var("CLOUDSYNC_PASSWORD", "old-pw");
        let cfg = config::Config {
            dav_url: "http://127.0.0.1:1/dav".into(),
            user: "u".into(),
            folder: dir.join("f"),
            interval_secs: 60,
        };
        cfg.save().unwrap();
        assert_eq!(credentials_changed(&cfg, "old-pw"), None);
        std::env::set_var("CLOUDSYNC_PASSWORD", "new-pw");
        assert_eq!(credentials_changed(&cfg, "old-pw"), Some((cfg.clone(), "new-pw".to_string())));
        let mut moved = cfg.clone();
        moved.user = "other".into();
        moved.save().unwrap();
        assert_eq!(credentials_changed(&cfg, "new-pw"), Some((moved, "new-pw".to_string())));
        std::env::remove_var("CLOUDSYNC_PASSWORD");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
