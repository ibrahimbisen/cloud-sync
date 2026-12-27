//! The user's own settings (%LOCALAPPDATA%\CloudSync\prefs.json): pause, speed limits, updates. A file of its own, because an
//! older version writes settings.json anew without what it does not know.

use std::{fs, path::PathBuf, sync::Mutex};

use serde::{Deserialize, Serialize};

use crate::{config, control::Control};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Prefs {
    pub paused: bool,
    /// Unix seconds; None: until the user resumes.
    pub paused_until: Option<i64>,
    /// When it began (Unix seconds).
    pub paused_at: Option<i64>,
    /// Bytes per second, 0: none.
    pub upload_limit: u64,
    pub download_limit: u64,
    /// Updates are not installed by themselves: Cloud Sync asks first. (So that "nothing there" means the usual, as in a
    /// file of 4.6.)
    pub ask_before_update: bool,
}

impl Prefs {
    /// Until when it is paused; None: it is not. Some(None): until the user resumes.
    ///
    /// One with an end that has not begun yet, as the clock says, is over: the clock was set back since.
    pub fn pause(&self) -> Option<Option<i64>> {
        let now = chrono::Utc::now().timestamp();
        let goes_on = |until: i64| now < until && self.paused_at.is_none_or(|at| at <= now + 60);
        (self.paused && self.paused_until.is_none_or(goes_on)).then_some(self.paused_until)
    }

    fn end_pause(&mut self) {
        (self.paused, self.paused_until, self.paused_at) = (false, None, None);
    }

    pub fn apply(&self, c: &Control) {
        c.up.set(self.upload_limit);
        c.down.set(self.download_limit);
        match self.pause() {
            Some(until) => c.pause(until),
            None => c.resume(),
        }
    }
}

struct Now {
    /// (Tests change the folder.)
    path: PathBuf,
    prefs: Prefs,
    /// The file says something else: it could not be written.
    unsaved: bool,
}

/// As read from the file.
static NOW: Mutex<Option<Now>> = Mutex::new(None);

fn path() -> PathBuf {
    config::data_dir().join("prefs.json")
}

fn read(now: &mut Option<Now>) -> &mut Now {
    let path = path();
    if now.as_ref().is_none_or(|n| n.path != path) {
        let prefs = fs::read(&path).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default();
        *now = Some(Now { path, prefs, unsaved: false });
    }
    now.as_mut().expect("set above")
}

fn write(now: &Now) -> anyhow::Result<()> {
    let tmp = now.path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&now.prefs)?)?;
    Ok(fs::rename(&tmp, &now.path)?)
}

pub fn get() -> Prefs {
    read(&mut NOW.lock().unwrap_or_else(|e| e.into_inner())).prefs.clone()
}

/// Changes them. Err: the file can't be written, and nothing is changed.
pub fn change(what: impl FnOnce(&mut Prefs)) -> anyhow::Result<Prefs> {
    let mut now = NOW.lock().unwrap_or_else(|e| e.into_inner());
    let now = read(&mut now);
    let mut new = Now { path: now.path.clone(), prefs: now.prefs.clone(), unsaved: false };
    what(&mut new.prefs);
    write(&new)?;
    *now = new;
    Ok(now.prefs.clone())
}

/// The pause is over, also when that can't be written down: then it is tried again later (`follow`). Before, a file that
/// could not be written kept Cloud Sync paused.
pub fn end_pause() {
    let mut now = NOW.lock().unwrap_or_else(|e| e.into_inner());
    let now = read(&mut now);
    now.prefs.end_pause();
    save(now);
}

fn save(now: &mut Now) {
    let r = write(now);
    if let (Err(e), false) = (&r, now.unsaved) {
        crate::logf!("the settings can't be written ({e:#}); trying again later");
    }
    now.unsaved = r.is_err();
}

/// Writes down that a pause has ended by itself, and what could not be written before. Before, the file went on saying
/// "paused until ten": with the clock set back, the next start was paused again.
pub fn follow(c: &Control) {
    let ended = c.take_ended();
    let mut now = NOW.lock().unwrap_or_else(|e| e.into_inner());
    let now = read(&mut now);
    let over = now.prefs.paused && (now.prefs.pause().is_none() || ended.is_some() && now.prefs.paused_until == ended);
    if over {
        now.prefs.end_pause();
    }
    if over || now.unsaved {
        save(now);
    }
}

/// The next `get` reads the file again, as after a restart.
#[cfg(all(test, windows))]
pub fn forget() {
    *NOW.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_install_by_themselves_unless_the_user_turned_that_off() {
        let read = |s: &str| serde_json::from_str::<Prefs>(s).unwrap();
        let old = read(r#"{"paused":true,"pausedUntil":null,"pausedAt":5,"uploadLimit":7,"downloadLimit":0}"#);
        assert!(!old.ask_before_update && old.paused && old.upload_limit == 7, "a file of 4.6");
        let off = Prefs { ask_before_update: true, ..old };
        assert_eq!(read(&serde_json::to_string(&off).unwrap()), off);
    }

    #[test]
    fn a_pause_does_not_come_back_when_the_clock_is_set_back() {
        let now = chrono::Utc::now().timestamp();
        let p = |at: Option<i64>, until: Option<i64>| Prefs { paused: true, paused_until: until, paused_at: at, ..Prefs::default() }.pause();
        assert_eq!(p(Some(now), Some(now + 60)), Some(Some(now + 60)));
        assert_eq!(p(None, Some(now + 60)), Some(Some(now + 60)), "a file of an older version");
        assert_eq!(p(Some(now - 60), Some(now)), None);
        assert_eq!(p(Some(now + 3000), Some(now + 3600)), None, "it begins an hour from now: the clock was set back");
        assert_eq!(p(Some(now + 3000), None), Some(None), "one that has no end stays");
    }
}
