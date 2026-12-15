//! Local deletions go to the desktop trash (freedesktop.org Trash spec), so a file deleted because it
//! was deleted on the server can still be restored here too: the home trash (~/.local/share/Trash), or
//! for a folder on another file system that file system's own `$topdir/.Trash-$uid`. Nothing is ever
//! deleted permanently: when no trash can take the item, it stays where it is and the error is reported
//! (the next pass tries again).

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    io::Write,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::Context;
use percent_encoding::{percent_encode, AsciiSet, CONTROLS};

const PATH_ENC: &AsciiSet = &CONTROLS.add(b' ').add(b'%').add(b'"').add(b'#').add(b'?').add(b'[').add(b']').add(b'\\').add(b'\n');

fn home_trash() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".local/share"))
        .join("Trash")
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Returned (instead of trying again) while an item that could not be trashed is in its backoff. The
/// item stays where it is; the failure was reported when it happened.
#[derive(Debug)]
pub struct InBackoff;

impl std::fmt::Display for InBackoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "trash failed recently; waiting before the next try")
    }
}

impl std::error::Error for InBackoff {}

const BACKOFF_FIRST: Duration = Duration::from_secs(60);
const BACKOFF_MAX: Duration = Duration::from_secs(3600);

/// Items that failed to go to the trash: (failures so far, earliest next try).
static FAILED: Mutex<Option<HashMap<PathBuf, (u32, Instant)>>> = Mutex::new(None);

/// Forgets every backoff (the next `trash` tries again at once). For tests and for a changed trash setup.
#[doc(hidden)]
pub fn reset_backoff() {
    *FAILED.lock().unwrap() = None;
}

fn backoff_for(failures: u32) -> Duration {
    BACKOFF_FIRST.saturating_mul(1u32 << failures.saturating_sub(1).min(10)).min(BACKOFF_MAX)
}

/// Moves `path` to the trash. Never deletes: if it can't be moved, it is left in place and an error returned.
/// An item that failed is not tried again for a while (1 minute, doubling up to 1 hour): the error is
/// returned once per try, and `InBackoff` (to be ignored by the caller) in between.
pub fn trash(path: &Path) -> anyhow::Result<()> {
    let now = Instant::now();
    if let Some((_, next)) = FAILED.lock().unwrap().as_ref().and_then(|m| m.get(path)) {
        if now < *next {
            return Err(InBackoff.into());
        }
    }
    let r = trash_with(path, &home_trash());
    let mut g = FAILED.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    match &r {
        Ok(()) => {
            m.remove(path);
        }
        Err(_) => {
            let n = m.get(path).map_or(0, |f| f.0) + 1;
            m.insert(path.to_path_buf(), (n, now + backoff_for(n)));
        }
    }
    r
}

fn trash_with(path: &Path, home_trash: &Path) -> anyhow::Result<()> {
    let Ok(md) = fs::symlink_metadata(path) else { return Ok(()) };
    let abs = fs::canonicalize(path.parent().unwrap_or(Path::new("/")))?
        .join(path.file_name().context("no file name")?);
    let home_err = match move_to(path, &abs, home_trash, None) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    // The home trash is on another file system (a rename can't reach it): that file system's own trash.
    let home_dev = fs::metadata(nearest_existing(home_trash)).map(|m| m.dev()).ok();
    if home_dev != Some(md.dev()) {
        if let Some(top) = topdir(&abs, md.dev()) {
            let uid = unsafe { libc::getuid() };
            let dir = top.join(format!(".Trash-{uid}"));
            match move_to(path, &abs, &dir, Some(&top)) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("could not move {} to the trash ({home_err:#}); kept, will try again", path.display())
                    })
                }
            }
        }
    }
    Err(home_err).with_context(|| format!("could not move {} to the trash; kept, will try again", path.display()))
}

fn nearest_existing(p: &Path) -> &Path {
    p.ancestors().find(|a| a.exists()).unwrap_or(Path::new("/"))
}

/// The top directory of the file system holding `abs` (device `dev`): the highest ancestor on that device.
fn topdir(abs: &Path, dev: u64) -> Option<PathBuf> {
    let mut top = None;
    for a in abs.ancestors().skip(1) {
        match fs::metadata(a) {
            Ok(m) if m.dev() == dev => top = Some(a.to_path_buf()),
            _ => break,
        }
    }
    top
}

/// Moves `path` (whose absolute name is `abs`) into the trash directory `base`. `topdir`: for a
/// file-system trash, the info file's Path is relative to it (the spec's rule for those trashes).
fn move_to(path: &Path, abs: &Path, base: &Path, topdir: Option<&Path>) -> anyhow::Result<()> {
    let (files, info) = (base.join("files"), base.join("info"));
    if topdir.is_some() && !base.exists() {
        fs::DirBuilder::new().mode(0o700).create(base)?;
    }
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;
    // Names are bytes: not every file name is UTF-8.
    let name = trash_name(abs.file_name().unwrap_or(OsStr::new("item")).as_bytes());
    let shown = match topdir.and_then(|t| abs.strip_prefix(t).ok()) {
        Some(rel) => rel.to_path_buf(),
        None => abs.to_path_buf(),
    };
    for n in 0..1000 {
        let mut candidate = name.clone();
        if n > 0 {
            candidate.extend_from_slice(format!(".{n}").as_bytes());
        }
        let candidate = std::ffi::OsString::from_vec(candidate);
        let mut info_name = candidate.clone();
        info_name.push(".trashinfo");
        let info_path = info.join(info_name);
        let target = files.join(&candidate);
        // Creating the .trashinfo file first reserves the name (the spec's way to avoid races).
        let Ok(mut f) = fs::OpenOptions::new().write(true).create_new(true).open(&info_path) else { continue };
        // A leftover in files/ without a .trashinfo (or one made meanwhile) is never replaced by a rename.
        if fs::symlink_metadata(&target).is_ok() {
            drop(f);
            let _ = fs::remove_file(&info_path);
            continue;
        }
        let mut text = b"[Trash Info]\nPath=".to_vec();
        text.extend(percent_encode(shown.as_os_str().as_bytes(), PATH_ENC).to_string().into_bytes());
        text.extend(format!("\nDeletionDate={}\n", chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")).into_bytes());
        if let Err(e) = f.write_all(&text) {
            drop(f);
            let _ = fs::remove_file(&info_path);
            return Err(e.into());
        }
        drop(f);
        return match fs::rename(path, &target) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&info_path);
                Err(e.into())
            }
        };
    }
    anyhow::bail!("trash is full of {}", String::from_utf8_lossy(&name))
}

/// Longest name used in `files/` (the .trashinfo name adds ".N.trashinfo": 255 bytes is the limit).
const MAX_TRASH_NAME: usize = 200;

/// The name an item gets in the trash: its own, or when too long for a .trashinfo file name, cut to fit
/// with the extension kept and a short hash of the full name added (the spec allows any name in `files/`;
/// the original is in the .trashinfo's Path).
fn trash_name(name: &[u8]) -> Vec<u8> {
    if name.len() <= MAX_TRASH_NAME {
        return name.to_vec();
    }
    let dot = name.iter().rposition(|b| *b == b'.').filter(|d| *d > 0 && name.len() - d <= 16);
    let (stem, ext) = name.split_at(dot.unwrap_or(name.len()));
    let h = name.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3));
    let suffix = format!("~{:08x}", h as u32);
    let keep = MAX_TRASH_NAME - suffix.len() - ext.len();
    let mut out = stem[..keep.min(stem.len())].to_vec();
    out.extend_from_slice(suffix.as_bytes());
    out.extend_from_slice(ext);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cs-trash-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn moves_files_and_folders_to_the_trash() {
        let d = scratch("ok");
        let t = d.join("Trash");
        fs::write(d.join("a.txt"), "a").unwrap();
        fs::create_dir_all(d.join("dir/sub")).unwrap();
        fs::write(d.join("dir/sub/b.txt"), "b").unwrap();
        trash_with(&d.join("a.txt"), &t).unwrap();
        trash_with(&d.join("dir"), &t).unwrap();
        assert!(!d.join("a.txt").exists() && !d.join("dir").exists());
        assert_eq!(fs::read_to_string(t.join("files/a.txt")).unwrap(), "a");
        assert_eq!(fs::read_to_string(t.join("files/dir/sub/b.txt")).unwrap(), "b");
        assert!(fs::read_to_string(t.join("info/a.txt.trashinfo")).unwrap().contains("Path=/"));
        // A second item of the same name gets its own slot.
        fs::write(d.join("a.txt"), "again").unwrap();
        trash_with(&d.join("a.txt"), &t).unwrap();
        assert_eq!(fs::read_to_string(t.join("files/a.txt.1")).unwrap(), "again");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_trash_that_fails_never_deletes() {
        let d = scratch("fail");
        // The trash can't be created (a file is in the way): same file system, so no other trash either.
        fs::write(d.join("Trash"), "not a folder").unwrap();
        fs::write(d.join("keep.txt"), "precious").unwrap();
        fs::create_dir_all(d.join("dir")).unwrap();
        fs::write(d.join("dir/inner.txt"), "inner").unwrap();
        let e = trash_with(&d.join("keep.txt"), &d.join("Trash")).unwrap_err();
        assert!(format!("{e:#}").contains("kept"), "{e:#}");
        assert!(trash_with(&d.join("dir"), &d.join("Trash")).is_err());
        assert_eq!(fs::read_to_string(d.join("keep.txt")).unwrap(), "precious");
        assert_eq!(fs::read_to_string(d.join("dir/inner.txt")).unwrap(), "inner");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_item_is_done() {
        let d = scratch("gone");
        trash_with(&d.join("nothing"), &d.join("Trash")).unwrap();
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn topdir_is_the_highest_ancestor_on_the_device() {
        let d = scratch("top");
        let dev = fs::metadata(&d).unwrap().dev();
        let top = topdir(&d.join("x"), dev).unwrap();
        assert!(d.starts_with(&top));
        assert_eq!(fs::metadata(&top).unwrap().dev(), dev);
        if let Some(parent) = top.parent() {
            assert_ne!(fs::metadata(parent).unwrap().dev(), dev);
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn never_replaces_a_leftover_in_files() {
        let d = scratch("leftover");
        let t = d.join("Trash");
        fs::create_dir_all(t.join("files")).unwrap();
        fs::write(t.join("files/a.txt"), "old leftover, no .trashinfo").unwrap();
        fs::write(d.join("a.txt"), "new").unwrap();
        trash_with(&d.join("a.txt"), &t).unwrap();
        assert_eq!(fs::read_to_string(t.join("files/a.txt")).unwrap(), "old leftover, no .trashinfo");
        assert_eq!(fs::read_to_string(t.join("files/a.txt.1")).unwrap(), "new");
        assert!(!t.join("info/a.txt.trashinfo").exists(), "the reservation of the taken name is released");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn very_long_names_are_trashed_under_a_short_name() {
        let d = scratch("long");
        let t = d.join("Trash");
        let name = format!("{}.txt", "x".repeat(250));
        fs::write(d.join(&name), "long").unwrap();
        trash_with(&d.join(&name), &t).unwrap();
        assert!(!d.join(&name).exists());
        let files: Vec<_> = fs::read_dir(t.join("files")).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        let n = files[0].file_name().to_string_lossy().to_string();
        assert!(n.len() <= MAX_TRASH_NAME && n.ends_with(".txt") && n.starts_with("xxx"), "{n}");
        let info = fs::read_to_string(t.join("info").join(format!("{n}.trashinfo"))).unwrap();
        assert!(info.contains(&name), "the original name is in Path=");
        // Same long name again: its own slot.
        fs::write(d.join(&name), "long2").unwrap();
        trash_with(&d.join(&name), &t).unwrap();
        assert_eq!(fs::read_dir(t.join("files")).unwrap().count(), 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn non_utf8_names_are_percent_encoded_from_their_bytes() {
        let d = scratch("bytes");
        let t = d.join("Trash");
        let name = std::ffi::OsString::from_vec(b"caf\xe9 \xff.txt".to_vec());
        if fs::write(d.join(&name), "x").is_err() {
            return; // a file system that only takes UTF-8 names
        }
        trash_with(&d.join(&name), &t).unwrap();
        assert!(!d.join(&name).exists());
        assert_eq!(fs::read(t.join("files").join(&name)).unwrap(), b"x");
        let info = fs::read(t.join("info").join({
            let mut n = name.clone();
            n.push(".trashinfo");
            n
        }))
        .unwrap();
        let info = String::from_utf8(info).expect("the info file is plain ASCII/UTF-8");
        assert!(info.contains("/caf%E9%20%FF.txt\n"), "{info}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn backoff_doubles_up_to_an_hour() {
        assert_eq!(backoff_for(1), Duration::from_secs(60));
        assert_eq!(backoff_for(2), Duration::from_secs(120));
        assert_eq!(backoff_for(3), Duration::from_secs(240));
        assert_eq!(backoff_for(40), BACKOFF_MAX);
    }

    #[test]
    fn a_failed_item_is_not_retried_during_its_backoff() {
        let d = scratch("backoff");
        let p = d.join("keep.txt");
        fs::write(&p, "precious").unwrap();
        // Failing trash through the public entry: XDG_DATA_HOME points into a file, so no trash can be made.
        fs::write(d.join("blocker"), "x").unwrap();
        std::env::set_var("XDG_DATA_HOME", d.join("blocker"));
        let first = trash(&p).unwrap_err();
        assert!(first.downcast_ref::<InBackoff>().is_none(), "{first:#}");
        let second = trash(&p).unwrap_err();
        assert!(second.downcast_ref::<InBackoff>().is_some(), "{second:#}");
        assert_eq!(fs::read_to_string(&p).unwrap(), "precious");
        std::env::remove_var("XDG_DATA_HOME");
        let _ = fs::remove_dir_all(&d);
    }
}
