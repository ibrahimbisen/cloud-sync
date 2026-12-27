//! Transfers when the line, the server or this disk does not do what it should. Each check failed before its fix.

use super::*;
use crate::fake::{Fake, Line};

const MB: usize = 1024 * 1024;

/// A file under %TEMP% that goes away with this.
struct Temp(std::path::PathBuf);
impl Temp {
    fn new(data: &[u8]) -> Temp {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!("cs-transfer-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&p, data).unwrap();
        Temp(p)
    }
    fn open(&self) -> File {
        File::open(&self.0).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n.div_ceil(4) as u32).flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()).take(n).collect()
}

fn count(s: &Fake, what: &str) -> usize {
    s.requests().iter().filter(|r| *r == what).count()
}

/// A page that something in front of the server shows instead of it is no answer of the server.
#[test]
fn a_redirect_to_a_page_is_not_taken_for_success() {
    let s = Fake::start();
    let d = s.dav();
    s.put("a.txt", b"the first text");
    let etag = d.stat("a.txt").unwrap().etag;
    let t = Temp::new(b"the new text");
    s.redirect("PUT", "a.txt");
    let r = d.put("a.txt", &mut t.open(), 12, 1_780_000_001, Pre::Match(&etag));
    assert!(r.is_err(), "the server got nothing, and the upload says {r:?}");
    s.redirect("DELETE", "a.txt");
    assert!(d.delete("a.txt", Some(&etag)).is_err() && s.has("a.txt"));
    // The page is longer than the file.
    s.redirect("GET", "a.txt");
    let mut got = Vec::new();
    let r = d.get_range("a.txt", 0, 14, 0, &etag, |b, _| Ok(got.extend_from_slice(b)));
    assert!(r.is_err() && got.is_empty(), "{:?}", String::from_utf8_lossy(&got));
}

#[test]
fn a_file_that_cannot_be_read_here_does_not_mean_that_the_server_is_away() {
    let s = Fake::start();
    let t = Temp::new(b"text");
    // Opened only to write: every read of it fails.
    let mut f = std::fs::OpenOptions::new().write(true).open(&t.0).unwrap();
    let r = s.dav().put("a.txt", &mut f, 4, 1_780_000_001, Pre::Create);
    assert!(matches!(r, Err(DavError::Local(_))), "{r:?}");
}

/// Nextcloud stores the file and then answers 500 to a time before the second day of 1970.
#[test]
fn a_file_with_no_time_goes_up() {
    let s = Fake::start();
    s.refuse_old_times();
    for (name, time) in [("none.txt", 0), ("day.txt", 86_400), ("before.txt", -5), ("later.txt", 86_401)] {
        let t = Temp::new(b"text");
        let r = s.dav().put(name, &mut t.open(), 4, time, Pre::Create);
        assert!(r.is_ok(), "{name}: {r:?}");
    }
    assert_eq!(s.time_of("later.txt"), Some(86_401));
}

fn big(s: &Fake, d: &Dav, t: &Temp, usn: i64, parts: Option<Parts>) -> (DResult<()>, Option<Parts>) {
    let _ = s;
    let mut f = t.open();
    let size = f.metadata().unwrap().len();
    let mut how = Sending { usn, parts, ..Sending::default() };
    let r = d.put_with("big.bin", &mut f, size, 1_780_000_001, Pre::Create, &mut how);
    (r, how.parts)
}

/// One bad answer in the middle of a big upload does not throw away what is there.
#[test]
fn a_server_error_does_not_begin_a_big_upload_anew() {
    for (what, status) in [("PIECE", 500), ("PIECE", 429), ("PIECE", 401), ("PIECE", 520), ("PIECE", 423), ("JOIN", 423), ("JOIN", 504), ("JOIN", 429)] {
        let s = Fake::start();
        let d = s.dav();
        let data = bytes(66 * MB);
        let t = Temp::new(&data);
        if what == "PIECE" {
            s.before_answer("PUT", "big.bin", {
                let s = s.clone();
                move || s.fail_once("PIECE", "big.bin", status)
            });
        } else {
            s.fail_once("JOIN", "big.bin", status);
        }
        let (r, parts) = big(&s, &d, &t, 7, None);
        assert!(r.is_err());
        let sent = count(&s, "PIECE big.bin");
        let (r, parts) = big(&s, &d, &t, 7, parts);
        assert!(r.is_ok() && parts.is_none(), "{what} {status}: {r:?}");
        assert!(s.get("big.bin").as_ref() == Some(&data));
        let all = count(&s, "PIECE big.bin");
        assert_eq!(all, 5 + (what == "PIECE") as usize, "{what} {status}: {sent} parts, then {all} in all, for 5");
        assert_eq!(s.pieces(), 0);
    }
}

/// A big upload is broken off, and the file is changed before it goes on: the parts of the old version go.
#[test]
fn parts_of_a_file_that_changed_since_do_not_stay_on_the_server() {
    let s = Fake::start();
    let d = s.dav();
    s.before_answer("PUT", "big.bin", {
        let s = s.clone();
        move || s.fail_once("PIECE", "big.bin", 500)
    });
    let (r, parts) = big(&s, &d, &Temp::new(&bytes(66 * MB)), 7, None);
    assert!(r.is_err() && parts.is_some() && s.pieces() > 0);
    let mut data = bytes(66 * MB);
    data[5] ^= 1;
    let (r, parts) = big(&s, &d, &Temp::new(&data), 8, parts);
    assert!(r.is_ok() && parts.is_none(), "{r:?}");
    assert!(s.get("big.bin").as_ref() == Some(&data));
    assert_eq!(s.pieces(), 0);
}

/// The app quits (the PC is shut down) in the middle of it.
#[test]
fn a_big_upload_goes_on_after_the_app_has_quit() {
    let s = Fake::start();
    let d = s.dav();
    let data = bytes(66 * MB);
    let t = Temp::new(&data);
    s.line("PUT", "big.bin", Line::Late(Duration::from_millis(400)), 9);
    let d2 = d.clone();
    let (r, parts) = std::thread::scope(|x| {
        let s = &s;
        x.spawn(move || {
            // (By what was sent, and not by the clock: a PC with much to do had sent nothing after 1.5 s.)
            let begun = std::time::Instant::now();
            while count(s, "PIECE big.bin") < 2 && begun.elapsed() < Duration::from_secs(60) {
                std::thread::sleep(Duration::from_millis(20));
            }
            d2.stop();
        });
        big(&s, &d, &t, 7, None)
    });
    assert!(r.is_err());
    s.heal();
    let before = count(&s, "PIECE big.bin");
    assert!(before >= 1 && parts.is_some(), "{before} parts are there, and nobody knows of them");
    assert!(big(&s, &s.dav(), &t, 7, parts).0.is_ok());
    assert!(s.get("big.bin").as_ref() == Some(&data) && count(&s, "PIECE big.bin") <= 6);
}

/// The server's "too many requests" is about everything this PC sends.
#[test]
fn too_many_requests_holds_back_everything() {
    let s = Fake::start();
    let t = Temp::new(b"text");
    s.fail_once("PUT", "a.txt", 429);
    let r = s.dav().put("a.txt", &mut t.open(), 4, 1_780_000_001, Pre::Create);
    assert!(matches!(r, Err(DavError::Unreachable(_))), "{r:?}");
}

/// A server that refuses a file at once, and does not read it, gives a reason; the line is not at fault.
#[test]
fn a_refusal_before_the_end_of_the_upload_is_seen() {
    let s = Fake::start();
    let t = Temp::new(&bytes(40 * MB));
    s.line("PUT", "a.bin", Line::Refuse(413), 9);
    let r = s.dav().put("a.bin", &mut t.open(), 40 * MB as u64, 1_780_000_001, Pre::Create);
    assert!(matches!(r, Err(DavError::Http(413))), "{r:?}");
}

/// The connection is gone just after the last byte.
#[test]
fn an_upload_without_an_answer_gives_its_place_back() {
    let s = Fake::start();
    let t = Temp::new(b"text");
    s.line("PUT", "a.txt", Line::Late(Duration::from_secs(6)), 1);
    let began = Instant::now();
    let r = s.dav().with_upload_answer(1).put("a.txt", &mut t.open(), 4, 1_780_000_001, Pre::Create);
    assert!(matches!(r, Err(DavError::Unreachable(_))) && began.elapsed() < Duration::from_secs(4), "{r:?}");
}

#[test]
fn a_file_of_any_size_has_at_most_ten_thousand_parts() {
    const GB: u64 = 1 << 30;
    assert_eq!((chunk_size(CHUNK_THRESHOLD), chunk_size(150 * GB)), (CHUNK_SIZE, CHUNK_SIZE));
    for size in [156 * GB, 157 * GB, 400 * GB + 1, 900 * GB] {
        let one = chunk_size(size);
        assert!(size.div_ceil(one) <= MOST_CHUNKS && one < 100 * MB as u64 && one % MB as u64 == 0, "{size}: {one}");
    }
}

#[test]
fn the_password_for_this_app_comes_over_https_only() {
    let answer = |login: &str, poll: &str| serde_json::json!({"login": login, "poll": {"endpoint": poll, "token": "t"}});
    let server = "https://cloud.example.com";
    let of = |login: &str, poll: &str| login_flow(&answer(login, poll), server).is_ok();
    assert!(of("https://cloud.example.com/login/v2/flow/x", "https://cloud.example.com/login/v2/poll"));
    assert!(!of("https://cloud.example.com/login/v2/flow/x", "http://cloud.example.com/login/v2/poll"));
    assert!(!of("file:///C:/Windows/System32/calc.exe", "https://cloud.example.com/login/v2/poll"));
    assert!(!of("", ""));
}

#[test]
fn the_versions_of_an_upload_and_of_another_device_are_told_apart() {
    let now = |etag: &str, size: u64, mtime: i64| Entry { path: "a".into(), id: "1".into(), etag: etag.into(), is_dir: false, size, mtime };
    let t = 1_780_000_000;
    assert_eq!(is_what_was_sent(&now("e", 5, t), Some("e"), 5, t), Some(true));
    assert_eq!(is_what_was_sent(&now("e", 5, t + 9), Some("e"), 5, t), Some(true), "a storage that keeps no times");
    assert_eq!(is_what_was_sent(&now("f", 6, t), Some("e"), 5, t), Some(false));
    assert_eq!(is_what_was_sent(&now("f", 5, t), Some("e"), 5, t), None, "only its content tells");
    assert_eq!(is_what_was_sent(&now("f", 5, t), None, 5, t), Some(true));
    assert_eq!(is_what_was_sent(&now("f", 5, t + 1), None, 5, t), Some(false));
    assert_eq!(is_what_was_sent(&now("f", 5, t + 1), None, 5, 0), Some(true), "its time was not sent");
}
