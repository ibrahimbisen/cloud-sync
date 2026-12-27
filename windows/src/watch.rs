//! Tells what is changed in the Cloud Sync folder, when the watcher of the cloud-filter library has ended.
//!
//! That one reads the whole folder anew when Windows could not keep all changes for it, and ends for good when one folder in
//! it can't be read. This one leaves the looking through to the engine, which passes over what it can't read.

use std::{
    ffi::OsString,
    fs::File,
    io,
    os::windows::{
        ffi::OsStringExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
};

use windows::Win32::{
    Foundation::{ERROR_IO_INCOMPLETE, ERROR_NOTIFY_ENUM_DIR, HANDLE},
    Storage::FileSystem::{
        ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    },
    System::{
        Threading::{CreateEventW, WaitForSingleObject},
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
    },
};

const WORDS: usize = 16 * 1024;

/// What Windows writes to while it runs: it stays at its place in memory until then.
struct Pending {
    dir: File,
    event: OwnedHandle,
    buffer: Box<[u32; WORDS]>,
    state: Box<OVERLAPPED>,
    runs: bool,
}

fn error(e: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(e.code().0 & 0xffff)
}

impl Pending {
    fn handle(&self) -> HANDLE {
        HANDLE(self.dir.as_raw_handle())
    }

    fn start(&mut self) -> io::Result<()> {
        *self.state = OVERLAPPED { hEvent: HANDLE(self.event.as_raw_handle()), ..Default::default() };
        let what = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_ATTRIBUTES | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: the buffer and the OVERLAPPED are on the heap, and `drop` waits until Windows is done with them.
        unsafe { ReadDirectoryChangesW(self.handle(), self.buffer.as_mut_ptr().cast(), (WORDS * 4) as u32, true, what, None, Some(&mut *self.state), None) }.map_err(error)?;
        self.runs = true;
        Ok(())
    }

    /// None: nothing yet. Some(0): more has happened than Windows could keep.
    fn wait(&mut self) -> io::Result<Option<usize>> {
        let mut n = 0;
        // SAFETY: as in `start`.
        let r = unsafe {
            WaitForSingleObject(self.state.hEvent, 300);
            GetOverlappedResult(self.handle(), &*self.state, &mut n, false)
        };
        match r {
            Err(e) if e.code() == ERROR_IO_INCOMPLETE.to_hresult() => return Ok(None),
            _ => self.runs = false,
        }
        match r {
            Err(e) if e.code() == ERROR_NOTIFY_ENUM_DIR.to_hresult() => Ok(Some(0)),
            Err(e) => Err(error(e)),
            Ok(()) => Ok(Some(n as usize)),
        }
    }

    /// The names in the first `n` bytes. None: they make no sense.
    fn names(&self, n: usize) -> Option<Vec<OsString>> {
        let words = &self.buffer[..n.div_ceil(4).min(WORDS)];
        let mut out = Vec::new();
        let mut at = 0;
        loop {
            // (FILE_NOTIFY_INFORMATION: where the next one begins, what was done, the bytes of the name, the name)
            let [next, _, bytes] = *words.get(at..at + 3)? else { return None };
            let units = bytes as usize / 2;
            let name = words.get(at + 3..at + 3 + units.div_ceil(2))?;
            let wide: Vec<u16> = name.iter().flat_map(|w| [*w as u16, (*w >> 16) as u16]).take(units).collect();
            out.push(OsString::from_wide(&wide));
            if next == 0 {
                return Some(out);
            }
            at += next as usize / 4;
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.runs {
            let mut n = 0;
            // SAFETY: as in `start`.
            unsafe {
                let _ = CancelIoEx(self.handle(), Some(&*self.state));
                let _ = GetOverlappedResult(self.handle(), &*self.state, &mut n, true);
            }
        }
    }
}

/// Tells the changed paths below `root` until `stopped`. None: something may have changed that is not told; so it is at the
/// beginning, when everything after it is told already.
pub fn run(root: &Path, stopped: &dyn Fn() -> bool, told: &mut dyn FnMut(Option<Vec<PathBuf>>)) -> io::Result<()> {
    let dir = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY.0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED).0)
        .open(root)?;
    let event = unsafe { CreateEventW(None, true, false, None) }.map_err(error)?;
    // SAFETY: the event was just made, and is nobody else's.
    let event = unsafe { OwnedHandle::from_raw_handle(event.0) };
    let mut p = Pending { dir, event, buffer: Box::new([0; WORDS]), state: Box::default(), runs: false };
    p.start()?;
    told(None);
    while !stopped() {
        let Some(n) = p.wait()? else { continue };
        let names = if n == 0 { None } else { p.names(n) };
        p.start()?; // (first this: what happens from now on is told next time)
        told(names.map(|l| l.into_iter().map(|n| root.join(n)).collect()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn changes_are_told_and_lost_ones_too() {
        let root = std::env::temp_dir().join(format!("cloudsync-tests-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let (tell, told) = mpsc::channel();
        let (go_on, wait) = mpsc::channel::<()>();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop2, root2) = (stop.clone(), root.clone());
        let t = std::thread::spawn(move || {
            run(&root2, &|| stop2.load(std::sync::atomic::Ordering::SeqCst), &mut |p| {
                let hold = p.as_ref().is_some_and(|p| p.iter().any(|p| p.ends_with("hold")));
                tell.send(p).unwrap();
                if hold {
                    wait.recv().unwrap();
                }
            })
        });
        let next = || told.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(next(), None, "at first everything is to be looked at");
        std::fs::write(root.join("sub").join("\u{e4} name.txt"), "x").unwrap();
        while !next().unwrap().iter().any(|p| *p == root.join("sub").join("\u{e4} name.txt")) {}
        // More than fits while nobody listens.
        std::fs::write(root.join("hold"), "x").unwrap();
        while !next().unwrap().iter().any(|p| p.ends_with("hold")) {}
        for i in 0..1500 {
            std::fs::write(root.join(format!("{i:04}{}", "n".repeat(60))), "x").unwrap();
        }
        go_on.send(()).unwrap();
        let mut lost = false;
        for _ in 0..100 {
            match next() {
                None => {
                    lost = true;
                    break;
                }
                Some(p) if p.iter().any(|p| p.ends_with("hold")) => drop(go_on.send(())),
                Some(_) => {}
            }
        }
        assert!(lost, "that changes were lost is told");
        std::fs::write(root.join("after.txt"), "x").unwrap();
        while !next().is_none_or(|l| l.iter().any(|p| p.ends_with("after.txt"))) {}
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(go_on);
        t.join().unwrap().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
