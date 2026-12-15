//! Local deletions go to the desktop trash (freedesktop.org Trash spec), so a file deleted because it
//! was deleted on the server can still be restored here too: the home trash (~/.local/share/Trash), or
//! for a folder on another file system that file system's own `$topdir/.Trash-$uid`. Nothing is ever
//! deleted permanently: when no trash can take the item, it stays where it is and the error is reported
//! (the next pass tries again).

use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

use anyhow::Context;
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};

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

/// Moves `path` to the trash. Never deletes: if it can't be moved, it is left in place and an error returned.
pub fn trash(path: &Path) -> anyhow::Result<()> {
    trash_with(path, &home_trash())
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
            let uid = fs::metadata(home()).map(|m| m.uid()).unwrap_or_else(|_| md.uid());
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
    let name = abs.file_name().and_then(|n| n.to_str()).unwrap_or("item").to_string();
    let shown = match topdir.and_then(|t| abs.strip_prefix(t).ok()) {
        Some(rel) => rel.to_path_buf(),
        None => abs.to_path_buf(),
    };
    for n in 0..1000 {
        let candidate = if n == 0 { name.clone() } else { format!("{name}.{n}") };
        let info_path = info.join(format!("{candidate}.trashinfo"));
        // Creating the .trashinfo file first reserves the name (the spec's way to avoid races).
        let Ok(mut f) = fs::OpenOptions::new().write(true).create_new(true).open(&info_path) else { continue };
        let text = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            utf8_percent_encode(&shown.to_string_lossy(), PATH_ENC),
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
        );
        f.write_all(text.as_bytes())?;
        drop(f);
        return match fs::rename(path, files.join(&candidate)) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&info_path);
                Err(e.into())
            }
        };
    }
    anyhow::bail!("trash is full of {name}")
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
}
