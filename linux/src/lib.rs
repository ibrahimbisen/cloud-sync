//! Cloud Sync for Linux: keeps a local folder in two-way sync with a Nextcloud (or any WebDAV) folder.

pub mod blocklist;
pub mod config;
pub mod dav;
pub mod engine;
pub mod plan;
pub mod state;
pub mod trash;
pub mod update;
pub mod update_notice;

/// Opens the engine for a configuration: WebDAV client, state database, skip list.
pub fn open_engine(cfg: &config::Config, password: &str, state_file: &std::path::Path) -> anyhow::Result<engine::Engine> {
    let dav = dav::Dav::new(&cfg.dav_url, &cfg.user, password);
    let db = state::State::open(state_file)?;
    let bl = blocklist::Blocklist::load(&config::blocklist_file());
    let pairing = format!("{}\n{}\n{}", cfg.dav_url.trim_end_matches('/'), cfg.user, cfg.folder.display());
    engine::Engine::new(cfg.folder.clone(), dav, db, bl, &pairing)
}
