//! When an update is installed by itself, when it waits, and when Cloud Sync gives up on it. Rules only: no window, no
//! network, no file, so they are tested on every OS. updater.rs looks (`Moment`) and does what `step` says.
//!
//! - What runs is never interrupted, however long it takes: an upload, a download, a file that a program opens, a check
//!   of the server, a sign-in, a question, something half typed.
//! - What only waits in the line holds an update back for `PATIENCE`, not for ever. Everything in the line is safe over
//!   a restart (renames and deletes are in the database, changed files are found again), and one file that the server never
//!   takes, or that a program never closes, would keep this PC on an old version. In a pause, or with the server away, the
//!   line does not count at all: it can't move then.
//! - A version whose install was begun and that does not run afterwards is tried again after a day, then after three days,
//!   then not any more by itself. The user can always try it, and a newer version begins anew.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::update::{Decision, UpdateFile, Version};

/// An update that waits looks this often whether it can be installed now. (Nothing is asked of GitHub for it.)
pub const LOOK_AGAIN_SECS: u64 = 10;
/// So long changes in the line hold an update back.
pub const PATIENCE_SECS: i64 = 3600;
/// A program that reads one file after the other has short gaps between two downloads: they are over only after this.
pub const QUIET_SECS: i64 = 30;
/// Before an install GitHub is asked again when its answer is older: the release may have been taken back.
pub const ANSWER_GOOD_SECS: i64 = 5 * 60;

const DAY: i64 = 24 * 3600;
/// The wait after the first and the second try. After one more there is none by itself.
const WAITS: [i64; 2] = [DAY, 3 * DAY];

/// What goes on in the app right now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Moment {
    /// The app quits, or does not answer.
    pub ending: bool,
    /// Signing in or out, or starting.
    pub signing_in: bool,
    /// Uploads and downloads that run, or ran a moment ago.
    pub moving: usize,
    /// The engine works on something: a check of the server, a look through the folder, a delete.
    pub working: bool,
    /// Changes that are to be sent, as far as they can be sent now.
    pub queued: usize,
    /// A box or a menu of the app is open.
    pub question: bool,
    /// Something is typed in a window, or a question is open in it.
    pub typing: bool,
    /// The user has a window of Cloud Sync in front.
    pub window: bool,
}

/// What an update waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    Ending,
    SignIn,
    Transfer,
    Engine,
    Question,
    Typing,
    Window,
    Queue,
}

impl Moment {
    /// None: it is a good moment. `waited`: how many seconds the update has been ready. `asked`: the user has just asked
    /// for it in the window that is in front.
    pub fn wait_for(&self, waited: i64, asked: bool) -> Option<Wait> {
        [
            (self.ending, Wait::Ending),
            (self.signing_in, Wait::SignIn),
            (self.moving > 0, Wait::Transfer),
            (self.working, Wait::Engine),
            (self.question, Wait::Question),
            (self.typing, Wait::Typing),
            (self.window && !asked, Wait::Window),
            (self.queued > 0 && waited < PATIENCE_SECS, Wait::Queue),
        ]
        .into_iter()
        .find_map(|(yes, what)| yes.then_some(what))
    }
}

/// The installs of one version that were begun.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tries {
    pub count: u32,
    /// Unix seconds.
    pub last: i64,
}

pub type AllTries = HashMap<String, Tries>;

/// Whether a version that did not install is tried again by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Again {
    Now,
    /// Unix seconds.
    At(i64),
    Never,
}

pub fn again(tries: Option<&Tries>, now: i64) -> Again {
    let Some(t) = tries.filter(|t| t.count > 0) else { return Again::Now };
    match WAITS.get(t.count as usize - 1) {
        None => Again::Never,
        // (Begun in the future: the clock was set back since. The count still ends it.)
        Some(wait) if t.last <= now && now < t.last.saturating_add(*wait) => Again::At(t.last.saturating_add(*wait)),
        Some(_) => Again::Now,
    }
}

/// An install of `version` begins: written down before the installer runs.
pub fn begun(all: &AllTries, version: &str, now: i64) -> AllTries {
    let mut all = all.clone();
    let t = all.entry(version.to_string()).or_default();
    *t = Tries { count: t.count.saturating_add(1), last: now };
    all
}

/// Only the versions that are still ahead of this one.
pub fn still_ahead(all: &AllTries, current: &Version) -> AllTries {
    all.iter().filter(|(v, _)| Version::parse(v).is_some_and(|v| v > *current)).map(|(v, t)| (v.clone(), *t)).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// There is no newer version (also: it was taken back).
    Nothing,
    /// "Later" was chosen (only when the app asks).
    Later { file: UpdateFile, until: i64 },
    /// The app asks "Update now?", as soon as nothing moves.
    AskWhenIdle(UpdateFile),
    Ask(UpdateFile),
    /// It did not install before.
    HeldBack { file: UpdateFile, again: Again },
    Wait { file: UpdateFile, what: Wait },
    Install(UpdateFile),
}

/// `found`: what update.rs says of the release. With `auto`, "Later" and its own "busy" are not used.
/// `by_user`: the user asked for the update: an install that failed before is tried once more.
pub fn step(found: Decision, auto: bool, by_user: bool, asked: bool, tries: &AllTries, moment: &Moment, waited: i64, now: i64) -> Step {
    let (file, idle) = match found {
        Decision::UpToDate => return Step::Nothing,
        Decision::Snoozed { file, until } if !auto => return Step::Later { file, until },
        Decision::Snoozed { file, .. } | Decision::Ask(file) => (file, true),
        Decision::WaitUntilIdle(file) => (file, false),
    };
    if !auto {
        return if idle { Step::Ask(file) } else { Step::AskWhenIdle(file) };
    }
    match again(tries.get(&file.version_text), now) {
        Again::Now => {}
        _ if by_user => {}
        again => return Step::HeldBack { file, again },
    }
    match moment.wait_for(waited, asked) {
        Some(what) => Step::Wait { file, what },
        None => Step::Install(file),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::{decide, parse_file_name, Kind};

    const NOW: i64 = 1_800_000_000;
    const IDLE: Moment = Moment { ending: false, signing_in: false, moving: 0, working: false, queued: 0, question: false, typing: false, window: false };

    fn found(newer: &[&str]) -> Decision {
        let names: Vec<String> = newer.iter().map(|v| format!("CloudSync-{v}-windows-setup.exe")).collect();
        decide(&names, Kind::Windows, &Version::parse("4.7.0").unwrap(), &HashMap::new(), NOW, false, false)
    }
    fn file(v: &str) -> UpdateFile {
        parse_file_name(&format!("CloudSync-{v}-windows-setup.exe")).unwrap()
    }
    fn auto(m: &Moment, tries: &AllTries, waited: i64, now: i64) -> Step {
        step(found(&["4.7.1"]), true, false, false, tries, m, waited, now)
    }
    fn waits(what: Wait) -> Step {
        Step::Wait { file: file("4.7.1"), what }
    }

    #[test]
    fn installs_without_a_question_when_nothing_goes_on() {
        assert_eq!(auto(&IDLE, &HashMap::new(), 0, NOW), Step::Install(file("4.7.1")));
    }

    #[test]
    fn busy_then_idle() {
        let none = HashMap::new();
        for (m, what) in [
            (Moment { ending: true, ..IDLE }, Wait::Ending),
            (Moment { signing_in: true, ..IDLE }, Wait::SignIn),
            (Moment { moving: 1, ..IDLE }, Wait::Transfer),
            (Moment { working: true, ..IDLE }, Wait::Engine),
            (Moment { question: true, ..IDLE }, Wait::Question),
            (Moment { typing: true, ..IDLE }, Wait::Typing),
            (Moment { window: true, ..IDLE }, Wait::Window),
        ] {
            // Not even after days: what runs is not interrupted.
            for waited in [0, PATIENCE_SECS, 30 * DAY] {
                assert_eq!(auto(&m, &none, waited, NOW), waits(what), "{what:?}");
            }
        }
        assert_eq!(auto(&IDLE, &none, 30 * DAY, NOW), Step::Install(file("4.7.1")));
    }

    #[test]
    fn a_transfer_that_starts_during_the_download_is_seen_right_before_the_install() {
        let none = HashMap::new();
        assert_eq!(auto(&IDLE, &none, 0, NOW), Step::Install(file("4.7.1")), "when it was found");
        assert_eq!(auto(&Moment { moving: 1, ..IDLE }, &none, 20, NOW + 20), waits(Wait::Transfer), "when it was here");
    }

    #[test]
    fn a_stuck_item_holds_an_update_back_for_an_hour_and_not_for_ever() {
        let stuck = Moment { queued: 1, ..IDLE };
        let none = HashMap::new();
        assert_eq!(auto(&stuck, &none, 0, NOW), waits(Wait::Queue));
        assert_eq!(auto(&stuck, &none, PATIENCE_SECS - 1, NOW), waits(Wait::Queue));
        assert_eq!(auto(&stuck, &none, PATIENCE_SECS, NOW), Step::Install(file("4.7.1")));
        // While it is being tried once more, nothing is interrupted.
        assert_eq!(auto(&Moment { moving: 1, ..stuck }, &none, PATIENCE_SECS, NOW), waits(Wait::Transfer));
    }

    #[test]
    fn a_failed_install_is_not_tried_again_and_again() {
        // Every start finds the old version and looks a minute later, for a month.
        let (mut tries, mut at) = (AllTries::new(), Vec::new());
        let mut now = NOW;
        while now < NOW + 30 * DAY {
            if auto(&IDLE, &tries, 0, now) == Step::Install(file("4.7.1")) {
                tries = begun(&tries, "4.7.1", now);
                at.push((now - NOW) / DAY);
            }
            now += 60;
        }
        assert_eq!(at, [0, 1, 4], "three tries, then no more");
        assert_eq!(auto(&IDLE, &tries, 0, now), Step::HeldBack { file: file("4.7.1"), again: Again::Never });
        // The button still works, and a newer version is another matter.
        assert_eq!(step(found(&["4.7.1"]), true, true, false, &tries, &IDLE, 0, now), Step::Install(file("4.7.1")));
        assert_eq!(step(found(&["4.7.1", "4.7.2"]), true, false, false, &tries, &IDLE, 0, now), Step::Install(file("4.7.2")));
        // After "Check now" it is still not tried by itself.
        let tries = begun(&tries, "4.7.1", now);
        assert_eq!(again(tries.get("4.7.1"), now + 300 * DAY), Again::Never);
    }

    #[test]
    fn the_same_version_after_a_restart() {
        let tries = begun(&HashMap::new(), "4.7.1", NOW);
        assert_eq!(auto(&IDLE, &tries, 0, NOW + 60), Step::HeldBack { file: file("4.7.1"), again: Again::At(NOW + DAY) });
        // It did install: nothing is left of it. An older one that never installed goes too.
        let all = begun(&begun(&tries, "4.7.0", NOW), "4.8.0", NOW);
        let current = Version::parse("4.7.1").unwrap();
        assert_eq!(still_ahead(&all, &current).keys().collect::<Vec<_>>(), ["4.8.0"]);
    }

    #[test]
    fn a_clock_that_is_set_back_does_not_hold_an_update_for_years() {
        let tries = begun(&HashMap::new(), "4.7.1", NOW + 400 * DAY);
        assert_eq!(again(tries.get("4.7.1"), NOW), Again::Now);
        let tries = AllTries::from([("4.7.1".into(), Tries { count: 3, last: i64::MAX })]);
        assert_eq!(again(tries.get("4.7.1"), NOW), Again::Never, "nor does it make a loop");
        assert_eq!(again(Some(&Tries { count: u32::MAX, last: 0 }), NOW), Again::Never);
    }

    #[test]
    fn a_release_that_was_taken_back_is_not_installed() {
        assert_eq!(step(found(&[]), true, false, false, &HashMap::new(), &IDLE, 0, NOW), Step::Nothing);
        assert_eq!(step(found(&["4.7.0", "4.6.0"]), true, true, true, &HashMap::new(), &IDLE, 0, NOW), Step::Nothing, "never the same or an older one");
    }

    #[test]
    fn with_the_setting_off_the_app_asks_as_before() {
        let none = HashMap::new();
        let off = |d: Decision| step(d, false, false, false, &none, &Moment { moving: 1, typing: true, ..IDLE }, 0, NOW);
        assert_eq!(off(Decision::Ask(file("4.7.1"))), Step::Ask(file("4.7.1")));
        assert_eq!(off(Decision::WaitUntilIdle(file("4.7.1"))), Step::AskWhenIdle(file("4.7.1")));
        let later = Decision::Snoozed { file: file("4.7.1"), until: NOW + 5 };
        assert_eq!(off(later.clone()), Step::Later { file: file("4.7.1"), until: NOW + 5 });
        // Turned on after "Later": that is a yes.
        assert_eq!(step(later, true, false, false, &none, &IDLE, 0, NOW), Step::Install(file("4.7.1")));
    }

    #[test]
    fn the_user_asks_for_it_in_the_window() {
        let none = HashMap::new();
        let ask = |m: Moment| step(found(&["4.7.1"]), true, true, true, &none, &m, 0, NOW);
        assert_eq!(ask(Moment { window: true, ..IDLE }), Step::Install(file("4.7.1")));
        assert_eq!(ask(Moment { window: true, typing: true, ..IDLE }), waits(Wait::Typing));
        assert_eq!(ask(Moment { window: true, moving: 1, ..IDLE }), waits(Wait::Transfer));
    }
}
