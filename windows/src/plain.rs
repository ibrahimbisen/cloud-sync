//! What went wrong, in words for the user. The log has the whole chain of reasons, with codes and paths; the windows
//! have only what is made here.
//!
//! Before, the windows showed the errors as they came: "moving the old Cloud Sync folder aside: Access is denied. (os
//! error 5)".

use crate::{dav::DavError, update};

/// A sentence for the user, given where the error was made: `fs::rename(..).context(Told("…".into()))`.
#[derive(Debug)]
pub struct Told(pub String);

impl std::fmt::Display for Told {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Told {}

/// Why something that was deleted, renamed or moved on this PC is not so on the server. As text (`{}`) it is for the log.
#[derive(Debug, Clone, PartialEq)]
pub enum Refused {
    /// The server says that this account has no right to it.
    NotAllowed,
    /// Another device changed the file, and this PC did not have that version.
    Changed,
    /// The same for something in the folder: what.
    NotKnown(String),
    /// Something in the folder changed while it was looked through.
    Moving,
    /// The server does not say what an item in the folder is: which.
    Unclear(String),
    /// An item of the block list is in the folder: which.
    Blocked(String),
    /// It is outside of Cloud Sync now, and not all of it is on this disk.
    NotWhole,
    /// Nothing says where it, or something in it, went while Cloud Sync was closed.
    Untraced,
    /// Something that the server has in the folder is still wanted here: where it is, or is to be.
    Needed(String),
    /// No right to rename or move it.
    RenameNotAllowed,
    /// Its new name would keep it on this PC only, and not all of it can be downloaded.
    NotHere,
    /// The new name is that of another item there.
    NameTaken,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::NotAllowed | Refused::RenameNotAllowed => write!(f, "the server does not allow it"),
            Refused::Changed => write!(f, "changed on the server since this PC saw it"),
            Refused::NotKnown(what) => write!(f, "the server has an item in it this PC doesn't have as it is: {what}"),
            Refused::Moving => write!(f, "it changed on the server while it was listed"),
            Refused::Unclear(what) => write!(f, "the server gives no details of an item in it: {what}"),
            Refused::Blocked(what) => write!(f, "the server has an item of the block list in it: {what}"),
            Refused::NotWhole => write!(f, "it left Cloud Sync, and its content is only on the server"),
            Refused::Untraced => write!(f, "nothing says where it, or something in it, went while Cloud Sync was closed"),
            Refused::Needed(what) => write!(f, "the server has something in it that is still here: {what}"),
            Refused::NameTaken => write!(f, "the server has another item of that name"),
            Refused::NotHere => write!(f, "with that name it would be on this PC only, and not all of it could be downloaded"),
        }
    }
}

impl Refused {
    pub fn plain(&self) -> String {
        match self {
            Refused::NotAllowed => "The server does not allow you to delete it.".into(),
            Refused::Changed => "It was changed online, and this PC did not have the new version yet.".into(),
            Refused::NotKnown(what) if !crate::names::windows_name_ok(name_in(what)) => format!("{} in it is only online: Windows can\u{2019}t show an item with that name.", quoted(what)),
            Refused::NotKnown(what) => format!("{} in it was added or changed online, and this PC did not have that yet.", quoted(what)),
            Refused::Moving => "Something in it was changed online at the same time.".into(),
            Refused::Unclear(what) => format!("The server can\u{2019}t say what {} in it is.", quoted(what)),
            Refused::Blocked(what) => format!("{} in it is on your list of blocked files, and is still online.", quoted(what)),
            Refused::RenameNotAllowed => "The server does not allow you to rename or move it.".into(),
            Refused::NotHere => "With that name it is not synced, so all of it has to be on this PC first, and it could not be downloaded.".into(),
            Refused::NotWhole => "It was moved out of Cloud Sync before all of it was downloaded, so the only complete copy is online.".into(),
            Refused::Untraced => "Cloud Sync was closed, and can\u{2019}t tell whether it was deleted or moved to another place.".into(),
            Refused::Needed(_) => "Something in it was moved to another folder, and the server doesn\u{2019}t have that yet.".into(),
            Refused::NameTaken => "The server already has another item with the new name.".into(),
        }
    }
}

/// The name in "folder/name (why)", as `dav::unknown_below` puts it, or in a path.
fn name_in(what: &str) -> &str {
    let path = [" (not on this PC)", " (another item on this PC)", " (changed on the server)"].iter().find_map(|why| what.strip_suffix(why)).unwrap_or(what);
    path.rsplit('/').next().unwrap_or(path)
}

fn quoted(what: &str) -> String {
    format!("\u{201c}{}\u{201d}", name_in(what).replace(char::is_control, "?"))
}

/// One sentence or two for the user.
pub fn plain(e: &anyhow::Error) -> String {
    known(e).unwrap_or_else(|| "Something unexpected went wrong. The log in Settings says more.".into())
}

/// None: nothing is known about an error of this kind.
pub fn known(e: &anyhow::Error) -> Option<String> {
    if let Some(Told(text)) = e.downcast_ref::<Told>() {
        return Some(text.clone());
    }
    e.downcast_ref::<DavError>().map(server).or_else(|| e.chain().find_map(one))
}

fn one(e: &(dyn std::error::Error + 'static)) -> Option<String> {
    if let Some(Told(text)) = e.downcast_ref() {
        return Some(text.clone());
    }
    if let Some(d) = e.downcast_ref::<DavError>() {
        return Some(server(d));
    }
    if let Some(p) = e.downcast_ref::<update::Problem>() {
        return Some(match p {
            update::Problem::Offline(_) => "GitHub can\u{2019}t be reached. Check the internet connection.".into(),
            update::Problem::Malformed(_) => "GitHub gave an answer that Cloud Sync can\u{2019}t read.".into(),
            update::Problem::Cut { .. } => "The download ended too early.".into(),
            p => p.to_string(),
        });
    }
    if let Some(io) = e.downcast_ref::<std::io::Error>() {
        return Some(file(io));
    }
    #[cfg(windows)]
    if let Some(w) = e.downcast_ref::<windows::core::Error>() {
        let code = w.code().0 as u32;
        // (0x8007xxxx: one of the codes that `std::io` has, too.)
        return Some(if code >> 16 == 0x8007 { windows_error((code & 0xffff) as i32) } else { format!("Windows reported an error (0x{code:08X}).") });
    }
    if e.is::<rusqlite::Error>() {
        return Some("Cloud Sync can\u{2019}t read or write its own data on this PC. The disk may be full.".into());
    }
    None
}

fn server(e: &DavError) -> String {
    match e {
        DavError::Unauthorized => "The server does not accept the sign-in.".into(),
        DavError::NotFound => "It is not on the server any more.".into(),
        DavError::Forbidden => "The server does not allow this for your account.".into(),
        DavError::Exists | DavError::Precondition => "It was changed on the server at the same time.".into(),
        DavError::Unreachable(_) => "The server can\u{2019}t be reached. Check the internet connection.".into(),
        DavError::Http(507) => "Your online storage is full.".into(),
        DavError::Http(423) => "It is locked online, probably because somebody has it open.".into(),
        DavError::Http(c @ 500..) => format!("The server has a problem of its own (error {c})."),
        DavError::Http(c) => format!("The server refused it (error {c})."),
        DavError::Bad(_) => "The server gave an answer that Cloud Sync can\u{2019}t read.".into(),
        DavError::Broken(_) => "The answer of the server was not complete.".into(),
        DavError::Paused => "Cloud Sync is paused.".into(),
        DavError::Local(_) => "The file can\u{2019}t be read on this PC.".into(),
        DavError::Changed => "The file was changed while it was sent.".into(),
        DavError::InUse => "Another program has the file open.".into(),
        DavError::Unclear(_) => "The server gives no details of an item.".into(),
    }
}

/// Of a file or folder on this PC.
pub fn file(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match (e.raw_os_error(), e.kind()) {
        #[cfg(windows)]
        (Some(code), _) => windows_error(code),
        (_, PermissionDenied) => "Windows does not allow it.".into(),
        (_, NotFound) => "The file or folder is not there any more.".into(),
        (_, StorageFull) => "There is no space left on this PC.".into(),
        _ => "A file on this PC can\u{2019}t be read or written.".into(),
    }
}

#[cfg(windows)]
fn windows_error(code: i32) -> String {
    match code {
        2 | 3 => "The file or folder is not there any more.".into(),
        5 | 19 | 1314 => "Windows does not allow it.".into(),
        23 | 1117 | 1392 | 1393 => "Windows can\u{2019}t read or write the disk there. The disk may have a problem.".into(),
        32 | 33 => "Another program has it open.".into(),
        39 | 112 => "There is no space left on this PC.".into(),
        111 | 206 => "The name is too long for Windows, together with its folders.".into(),
        123 => "Windows does not allow this name.".into(),
        362 => "Cloud Sync is not connected to File Explorer. Quit it and start it again.".into(),
        c => format!("Windows reported an error (number {c})."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn the_user_gets_words_and_the_log_the_details() {
        let denied = || std::io::Error::from_raw_os_error(5);
        let e = Err::<(), _>(denied()).context(Told("The old folder can\u{2019}t be moved.".into())).context("the start").unwrap_err();
        assert_eq!(plain(&e), "The old folder can\u{2019}t be moved.");
        assert!(format!("{e:#}").contains("os error 5"), "the log: {e:#}");
        let e = Err::<(), _>(DavError::Unreachable("io: connection reset".into())).context("checking the new sign-in").unwrap_err();
        assert_eq!(plain(&e), "The server can\u{2019}t be reached. Check the internet connection.");
        assert_eq!(plain(&anyhow::Error::from(update::Problem::Offline("dns".into()))), "GitHub can\u{2019}t be reached. Check the internet connection.");
        assert!(known(&anyhow::anyhow!("k/x is not in the store")).is_none());
        #[cfg(windows)]
        {
            assert_eq!(plain(&anyhow::Error::from(denied())), "Windows does not allow it.");
            let w = windows::core::Error::from_hresult(windows::core::HRESULT(0x8007_0020u32 as i32));
            assert_eq!(plain(&anyhow::Error::from(w)), "Another program has it open.");
        }
    }

    #[test]
    fn a_refusal_is_told_without_paths_and_codes() {
        for r in [Refused::NotAllowed, Refused::Changed, Refused::NotKnown("a::b/c.txt (not on this PC)".into()), Refused::Moving, Refused::Unclear("a::b/c".into()), Refused::Blocked("a::b/c".into()), Refused::NotHere, Refused::RenameNotAllowed, Refused::NameTaken, Refused::NotWhole, Refused::Untraced, Refused::Needed("a::b".into())] {
            assert!(r.plain().ends_with('.') && !r.plain().contains("::") && !r.plain().contains("error"), "{r:?}");
        }
        assert!(Refused::NotKnown("a/Why?.txt (not on this PC)".into()).plain().starts_with("\u{201c}Why?.txt\u{201d} in it is only online"));
        assert!(Refused::NotKnown("a/b.txt (changed on the server)".into()).plain().starts_with("\u{201c}b.txt\u{201d} in it was added or changed"));
        assert!(Refused::Blocked("a/b.raw".into()).plain().contains("\u{201c}b.raw\u{201d}"));
        assert!(Refused::Blocked("a/b.raw".into()).to_string().contains("a/b.raw"), "the log has the path");
    }

    /// Whatever goes wrong, nothing technical is in the windows.
    #[test]
    fn no_error_reaches_the_user_raw() {
        let raw = "C:\\x: os error (os error 5) 0x1 a::b";
        let all: Vec<anyhow::Error> = vec![
            anyhow::anyhow!("{raw}"),
            DavError::Bad(raw.into()).into(),
            DavError::Unreachable(raw.into()).into(),
            DavError::Broken(raw.into()).into(),
            DavError::Local(raw.into()).into(),
            DavError::Unclear(raw.into()).into(),
            DavError::InUse.into(),
            DavError::Http(500).into(),
            update::Problem::Offline(raw.into()).into(),
            update::Problem::Malformed(raw.into()).into(),
            std::io::Error::other(raw).into(),
            std::io::Error::from_raw_os_error(5).into(),
            rusqlite::Error::InvalidParameterName(raw.into()).into(),
        ];
        for e in all {
            for text in [Some(plain(&e)), crate::feed::reason(&e, None).map(|r| r.text)].into_iter().flatten() {
                assert!(!text.contains("os error") && !text.contains("0x1") && !text.contains("::") && text.ends_with('.'), "{e:?}: {text}");
            }
        }
    }
}
