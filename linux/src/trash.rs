//! Local deletions go to the desktop trash (freedesktop.org Trash spec: ~/.local/share/Trash), so a
//! file deleted because it was deleted on the server can still be restored here too. If the trash is
//! on another file system, the item is deleted (the server keeps it in its own trash bin).

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};

const PATH_ENC: &AsciiSet = &CONTROLS.add(b' ').add(b'%').add(b'"').add(b'#').add(b'?').add(b'[').add(b']').add(b'\\').add(b'\n');

fn trash_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".local/share"))
        .join("Trash")
}

pub fn trash(path: &Path) -> anyhow::Result<()> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    match move_to_trash(path) {
        Ok(()) => Ok(()),
        Err(_) => {
            let md = fs::symlink_metadata(path)?;
            if md.is_dir() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
            Ok(())
        }
    }
}

fn move_to_trash(path: &Path) -> anyhow::Result<()> {
    let base = trash_dir();
    let (files, info) = (base.join("files"), base.join("info"));
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("item").to_string();
    let abs = fs::canonicalize(path.parent().unwrap_or(Path::new("/")))?.join(&name);
    for n in 0..1000 {
        let candidate = if n == 0 { name.clone() } else { format!("{name}.{n}") };
        let info_path = info.join(format!("{candidate}.trashinfo"));
        // Creating the .trashinfo file first reserves the name (the spec's way to avoid races).
        let Ok(mut f) = fs::OpenOptions::new().write(true).create_new(true).open(&info_path) else { continue };
        let text = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            utf8_percent_encode(&abs.to_string_lossy(), PATH_ENC),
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
