//! Reads a folder on this disk with everything the engine wants to know of each item in it: size, time, NTFS id and
//! what kind of placeholder it is. Windows hands that out for a whole folder at once.
//!
//! Before, each item was opened for it, several times over. With 443,000 items the start took about five minutes
//! before the app was connected, and as long again after that.

use std::{
    ffi::OsString,
    fs, io,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};

use windows::{
    Wdk::Storage::FileSystem::RtlSetThreadPlaceholderCompatibilityMode,
    Win32::{
        Foundation::{ERROR_NO_MORE_FILES, HANDLE},
        Storage::{
            CloudFilters::{
                CfGetPlaceholderStateFromAttributeTag, CF_PLACEHOLDER_STATE, CF_PLACEHOLDER_STATE_IN_SYNC, CF_PLACEHOLDER_STATE_INVALID,
                CF_PLACEHOLDER_STATE_PARTIAL, CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK, CF_PLACEHOLDER_STATE_PLACEHOLDER,
            },
            FileSystem::{
                FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_PINNED,
                FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_UNPINNED, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY,
            },
        },
    },
};

/// One item of a folder.
#[derive(Debug, Clone)]
pub struct Found {
    pub name: OsString,
    pub is_dir: bool,
    /// A link to another place: never followed.
    pub is_link: bool,
    pub size: u64,
    /// Modification time (Unix seconds).
    pub mtime: i64,
    /// Bytes set aside for it on this disk (0 for a file that is only in the cloud).
    pub on_disk: i64,
    pub local_id: i64,
    /// None: made here, no placeholder.
    pub placeholder: Option<Flags>,
    pub pinned: bool,
    pub unpinned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    pub in_sync: bool,
    /// A folder: Windows has not filled it yet. A file: not all of it is on this disk.
    pub partial: bool,
}

/// Shows this thread the placeholders as what they are, for as long as it lives. (Windows can hide them.)
struct Exposed(i8);
impl Exposed {
    fn new() -> Exposed {
        const PHCM_EXPOSE_PLACEHOLDERS: i8 = 2;
        Exposed(unsafe { RtlSetThreadPlaceholderCompatibilityMode(PHCM_EXPOSE_PLACEHOLDERS) })
    }
}
impl Drop for Exposed {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { RtlSetThreadPlaceholderCompatibilityMode(self.0) };
        }
    }
}

/// Every item in the folder `dir`, or an error: never a part of them.
pub fn read(dir: &Path) -> io::Result<Vec<Found>> {
    let exposed = Exposed::new();
    if exposed.0 < 0 {
        return Err(io::Error::other("Windows does not show the placeholders to this thread"));
    }
    let handle = fs::OpenOptions::new().access_mode(FILE_LIST_DIRECTORY.0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(dir)?;
    // (u64: the records must lie at a multiple of 8.)
    let mut buf = vec![0u64; 8 * 1024];
    let mut out = Vec::new();
    let mut class = FileIdBothDirectoryRestartInfo;
    loop {
        let size = std::mem::size_of_val(buf.as_slice());
        if let Err(e) = unsafe { GetFileInformationByHandleEx(HANDLE(handle.as_raw_handle()), class, buf.as_mut_ptr().cast(), size as u32) } {
            return if e.code() == ERROR_NO_MORE_FILES.to_hresult() { Ok(out) } else { Err(io::Error::from_raw_os_error(e.code().0 & 0xffff)) };
        }
        class = FileIdBothDirectoryInfo;
        let mut at = 0;
        loop {
            // Windows wrote whole records, each `NextEntryOffset` after the one before it, the name behind the last field.
            let (r, name) = unsafe {
                let p = buf.as_ptr().cast::<u8>().add(at).cast::<FILE_ID_BOTH_DIR_INFO>();
                let name = std::slice::from_raw_parts((&raw const (*p).FileName).cast::<u16>(), (*p).FileNameLength as usize / 2);
                (&*p, OsString::from_wide(name))
            };
            if name != "." && name != ".." {
                out.push(found(r, name)?);
            }
            if r.NextEntryOffset == 0 {
                break;
            }
            at += r.NextEntryOffset as usize;
        }
    }
}

fn found(r: &FILE_ID_BOTH_DIR_INFO, name: OsString) -> io::Result<Found> {
    let has = |bit: u32| r.FileAttributes & bit != 0;
    // For a reparse point the field for extended attributes holds its tag.
    let tag = if has(FILE_ATTRIBUTE_REPARSE_POINT.0) { r.EaSize } else { 0 };
    let state = unsafe { CfGetPlaceholderStateFromAttributeTag(r.FileAttributes, tag) };
    if state == CF_PLACEHOLDER_STATE_INVALID {
        return Err(io::Error::other("Windows can't tell what kind of placeholder an item is"));
    }
    let is = |bit: CF_PLACEHOLDER_STATE| state.0 & bit.0 != 0;
    const NAME_SURROGATE: u32 = 0x2000_0000; // symbolic links and junctions, as in std's `is_symlink`
    Ok(Found {
        name,
        is_dir: has(FILE_ATTRIBUTE_DIRECTORY.0),
        is_link: tag & NAME_SURROGATE != 0,
        size: r.EndOfFile as u64,
        mtime: (r.LastWriteTime - 116_444_736_000_000_000).div_euclid(10_000_000),
        on_disk: r.AllocationSize,
        local_id: r.FileId,
        placeholder: is(CF_PLACEHOLDER_STATE_PLACEHOLDER).then(|| Flags {
            in_sync: is(CF_PLACEHOLDER_STATE_IN_SYNC),
            partial: is(CF_PLACEHOLDER_STATE_PARTIAL) || is(CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK),
        }),
        pinned: has(FILE_ATTRIBUTE_PINNED.0),
        unpinned: has(FILE_ATTRIBUTE_UNPINNED.0),
    })
}

impl Found {
    /// A folder whose content is on this disk: it can be looked into without asking the server for its list.
    pub fn is_filled_dir(&self) -> bool {
        self.is_dir && !self.is_link && !self.placeholder.is_some_and(|p| p.partial)
    }

    /// The item may have something to send, or a download or a freeing of space to do. `row`: what the store has at
    /// its place. (`Core::sync_path` decides; this only spares it the items for which it would do nothing.)
    pub fn needs_a_look(&self, row: Option<&crate::store::Item>) -> bool {
        if self.is_link {
            return false;
        }
        let Some(p) = self.placeholder.filter(|p| p.in_sync) else { return true };
        if self.is_dir {
            return self.pinned && !row.is_some_and(|r| r.listed);
        }
        // A program can add to a file and Windows still calls it in sync: its size and time then differ from the
        // server's version.
        let same = row.is_some_and(|r| crate::names::same_version(self.size, self.mtime, &r.e));
        !same || (self.pinned && p.partial) || (self.unpinned && (!p.partial || self.on_disk > 0))
    }
}
