//! Reads a WebDAV multistatus answer (PROPFIND) while it arrives.
//!
//! Before, the whole answer was read into memory (up to 512 MB) and turned into a tree of it, several times that
//! size: a folder with a few hundred thousand items could take gigabytes for one listing. Now memory holds the
//! entries, not the text. What is read is the same (the unit tests compare the two readers on the same answers):
//! elements go by their local names, a property counts when its <propstat> has no status or a 200 one, and the
//! text of an element is its first child when that is text. The same file is in the Linux and the Windows app.

use std::{
    collections::HashMap,
    io::{BufReader, Read},
};

use xml::reader::{ErrorKind, XmlEvent};

/// The body, and whether it has given its last byte: an error after that is an answer that stopped early.
struct Watched<R> {
    body: R,
    ended: bool,
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.body.read(buf)?;
        self.ended |= n == 0 && !buf.is_empty();
        Ok(n)
    }
}

/// The properties that are kept, by local name.
const KEPT: [&str; 6] = ["getetag", "getlastmodified", "getcontentlength", "fileid", "size", "permissions"];

/// One <response> of the answer.
#[derive(Debug, Default, PartialEq)]
pub struct Response {
    /// The text of its first <href>, as sent (None: no <href>, or one without text).
    pub href: Option<String>,
    /// The kept properties the server answered with 200, trimmed (the last one sent counts).
    pub props: HashMap<&'static str, String>,
    /// A <collection/> was among them.
    pub is_dir: bool,
}

#[derive(Debug)]
pub enum Error {
    /// The answer stopped arriving or ended before its end: the connection, not its text.
    Transport(String),
    /// The answer is not XML.
    Syntax(String),
}

#[derive(Default)]
struct PropStat {
    status: Option<String>,
    props: Vec<(&'static str, String)>,
    is_dir: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Want {
    Href,
    Status,
    Prop(&'static str),
}

/// Calls `each` for every <response>, in the order of the answer. Nothing of a broken or cut answer counts: the
/// caller must drop what `each` got when this returns an error.
pub fn read(body: impl Read, mut each: impl FnMut(Response)) -> Result<(), Error> {
    let mut parser = xml::ParserConfig::new()
        .cdata_to_characters(true)
        .whitespace_to_characters(true)
        .ignore_comments(false)
        .create_reader(BufReader::with_capacity(64 * 1024, Watched { body, ended: false }));
    let mut depth = 0usize;
    let mut resp: Option<(usize, Response, bool)> = None; // its depth, the response, an <href> was seen
    let mut stat: Option<(usize, PropStat)> = None;
    // The element whose text is wanted: its depth, what it is, and its text once its first child was seen.
    let mut want: Option<(usize, Want, Option<Option<String>>)> = None;
    loop {
        let event = match parser.next() {
            Ok(event) => event,
            // The text was whole XML up to its last byte and then stopped: it was cut on the way. The parser calls
            // most of these a syntax error, so ask the body, not the parser.
            Err(e) if matches!(e.kind(), ErrorKind::Io(_) | ErrorKind::UnexpectedEof) || parser.source().get_ref().ended => {
                return Err(Error::Transport(e.to_string()));
            }
            Err(e) => return Err(Error::Syntax(e.to_string())),
        };
        match event {
            XmlEvent::StartElement { name, .. } => {
                depth += 1;
                if let Some((_, _, text)) = &mut want {
                    text.get_or_insert(None); // its first child is an element: it has no text
                }
                let name = name.local_name.as_str();
                match (&mut resp, &mut stat) {
                    (None, _) if name == "response" => resp = Some((depth, Response::default(), false)),
                    (Some((d, _, href_seen)), None) if depth == *d + 1 => match name {
                        "href" if !*href_seen => {
                            *href_seen = true;
                            want = Some((depth, Want::Href, None));
                        }
                        "propstat" => stat = Some((depth, PropStat::default())),
                        _ => {}
                    },
                    (Some(_), Some((d, ps))) => {
                        if name == "status" && depth == *d + 1 && ps.status.is_none() {
                            ps.status = Some(String::new());
                            want = Some((depth, Want::Status, None));
                        } else if name == "collection" {
                            ps.is_dir = true;
                        } else if let Some(kept) = KEPT.iter().find(|k| **k == name) {
                            want = Some((depth, Want::Prop(kept), None));
                        }
                    }
                    _ => {}
                }
            }
            XmlEvent::Characters(s) => {
                if let Some((d, _, text)) = &mut want {
                    if *d == depth && text.is_none() {
                        *text = Some(Some(s));
                    }
                }
            }
            XmlEvent::EndElement { .. } => {
                if want.as_ref().is_some_and(|w| w.0 == depth) {
                    let (_, what, text) = want.take().unwrap();
                    let text = text.flatten();
                    match (what, &mut resp, &mut stat) {
                        (Want::Href, Some((_, r, _)), _) => r.href = text,
                        (Want::Status, _, Some((_, ps))) => ps.status = Some(text.unwrap_or_default()),
                        (Want::Prop(name), _, Some((_, ps))) => {
                            if let Some(t) = text {
                                ps.props.push((name, t.trim().to_string()));
                            }
                        }
                        _ => {}
                    }
                }
                if stat.as_ref().is_some_and(|s| s.0 == depth) {
                    let (_, ps) = stat.take().unwrap();
                    let status = ps.status.unwrap_or_default();
                    if let (true, Some((_, r, _))) = (status.is_empty() || status.contains(" 200"), &mut resp) {
                        r.is_dir |= ps.is_dir;
                        r.props.extend(ps.props);
                    }
                }
                if resp.as_ref().is_some_and(|r| r.0 == depth) {
                    each(resp.take().unwrap().1);
                }
                depth -= 1;
            }
            XmlEvent::Comment(_) | XmlEvent::ProcessingInstruction { .. } => {
                if let Some((d, _, text)) = &mut want {
                    if *d == depth {
                        text.get_or_insert(None); // its first child is not text: it has no text
                    }
                }
            }
            XmlEvent::EndDocument => return Ok(()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reader these apps had before: the whole answer as one tree. It stays here as the measure for the new one.
    fn tree(xml: &str) -> Result<Vec<Response>, String> {
        let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for resp in doc.descendants().filter(|n| n.tag_name().name() == "response") {
            let href = resp.children().find(|n| n.tag_name().name() == "href").and_then(|n| n.text());
            let mut props = HashMap::new();
            let mut is_dir = false;
            for ps in resp.children().filter(|n| n.tag_name().name() == "propstat") {
                let status =
                    ps.children().find(|n| n.tag_name().name() == "status").and_then(|n| n.text()).unwrap_or("");
                if !status.is_empty() && !status.contains(" 200") {
                    continue;
                }
                for p in ps.descendants() {
                    let name = p.tag_name().name();
                    if name == "collection" {
                        is_dir = true;
                    } else if let (Some(kept), Some(t)) = (KEPT.iter().find(|k| **k == name), p.text()) {
                        props.insert(*kept, t.trim().to_string());
                    }
                }
            }
            out.push(Response { href: href.map(str::to_string), props, is_dir });
        }
        Ok(out)
    }

    fn stream(xml: &[u8]) -> Result<Vec<Response>, Error> {
        let mut out = Vec::new();
        read(xml, |r| out.push(r))?;
        Ok(out)
    }

    /// One item as Nextcloud sends it: the properties it has with 200, the ones it does not have with 404.
    fn item(href: &str, dir: bool, id: u32) -> String {
        let (kind, len, missing) = if dir {
            ("<d:resourcetype><d:collection/></d:resourcetype>", String::new(), "<d:getcontentlength/>")
        } else {
            ("<d:resourcetype/>", format!("<d:getcontentlength>{}</d:getcontentlength>", id * 7), "<oc:nope/>")
        };
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>\
             <d:getlastmodified>Tue, 01 Dec 2026 10:00:00 GMT</d:getlastmodified>\
             <d:getetag>&quot;etag{id}&quot;</d:getetag>{len}{kind}<oc:fileid>{id}</oc:fileid><oc:size>{}</oc:size>\
             </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>\
             <d:propstat><d:prop>{missing}</d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>\
             </d:response>",
            id * 7
        )
    }

    fn nextcloud(items: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?>\n<d:multistatus xmlns:d=\"DAV:\" xmlns:s=\"http://sabredav.org/ns\" \
             xmlns:oc=\"http://owncloud.org/ns\" xmlns:nc=\"http://nextcloud.org/ns\">{items}</d:multistatus>"
        )
    }

    /// Answers of the kinds servers send, and odd ones a server may send.
    fn answers() -> Vec<String> {
        let mut all = vec![
            nextcloud(&(item("/remote.php/dav/files/u/", true, 1) + &item("/remote.php/dav/files/u/a%20b.txt", false, 2))),
            // No prefixes (wsgidav), spread over lines, the status before the properties, no status at all.
            "<?xml version='1.0' encoding='UTF-8'?>\n<multistatus xmlns=\"DAV:\">\n  <response>\n    <href>\n      /dav/x/\n    </href>\n    \
             <propstat>\n      <status>HTTP/1.1 200 OK</status>\n      <prop>\n        <resourcetype>\n          <collection/>\n        \
             </resourcetype>\n        <getetag>  W/\"abc\"  </getetag>\n      </prop>\n    </propstat>\n  </response>\n  <response>\n    \
             <href>/dav/x/f</href>\n    <propstat>\n      <prop>\n        <getcontentlength>12</getcontentlength>\n      </prop>\n    \
             </propstat>\n  </response>\n</multistatus>\n"
                .to_string(),
            // Text given in other ways: a character by its number, CDATA, an "&" in a name, a full URL.
            nextcloud(
                "<d:response><d:href>https://cloud.example/remote.php/dav/files/u/M&#252;ller%20&amp;%20Co/</d:href>\
                 <d:propstat><d:prop><d:getetag><![CDATA[\"c<d>\"]]></d:getetag><oc:fileid>7</oc:fileid>\
                 <d:resourcetype><d:collection></d:collection></d:resourcetype></d:prop>\
                 <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
            ),
            // What must not count: a refused property, an empty one, one outside a <propstat>, an item without a
            // usable <href>, a second <href>, a second <status>, and an <href> inside a property.
            nextcloud(
                "<d:response><d:href>/a</d:href><d:getetag>outside</d:getetag>\
                 <d:propstat><d:prop><d:getetag>refused</d:getetag><d:resourcetype><d:collection/></d:resourcetype></d:prop>\
                 <d:status>HTTP/1.1 403 Forbidden</d:status></d:propstat>\
                 <d:propstat><d:prop><oc:fileid>9</oc:fileid><oc:size></oc:size><d:getcontentlength/>\
                 <d:owner><d:href>/principals/u</d:href></d:owner></d:prop>\
                 <d:status>HTTP/1.1 200 OK</d:status><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>\
                 <d:response><d:href/><d:propstat><d:prop><oc:fileid>10</oc:fileid></d:prop></d:propstat></d:response>\
                 <d:response><d:propstat><d:prop><oc:fileid>11</oc:fileid></d:prop></d:propstat></d:response>\
                 <d:response><d:href>/first</d:href><d:href>/second</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>\
                 <d:response><d:href><!-- a note -->/after-a-note</d:href></d:response>\
                 <d:response><d:href>/before<!-- a note -->/after</d:href>\
                 <d:propstat><d:prop><oc:fileid><x/>12</oc:fileid><d:getetag>e<x/>f</d:getetag></d:prop></d:propstat></d:response>",
            ),
            nextcloud(""),
            "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>/x</D:href>\
             <D:propstat><D:prop><D:getetag>\"1\"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
             </D:response></D:multistatus>"
                .to_string(),
        ];
        // A large folder.
        let many: String = (0..20_000).map(|i| item(&format!("/remote.php/dav/files/u/big/f{i}.bin"), i % 50 == 0, i)).collect();
        all.push(nextcloud(&many));
        all
    }

    #[test]
    fn reads_what_the_tree_reader_read() {
        for xml in answers() {
            let want = tree(xml.trim_start_matches('\u{feff}')).expect("the tree reader takes it");
            let got = stream(xml.as_bytes()).unwrap_or_else(|e| panic!("{e:?} for {}", &xml[..xml.len().min(300)]));
            assert_eq!(got.len(), want.len());
            for (g, w) in got.iter().zip(&want) {
                assert_eq!(g, w);
            }
        }
        // The answers above do hold what they are there for.
        let odd = stream(answers()[3].as_bytes()).unwrap();
        assert_eq!(odd.len(), 6);
        assert_eq!(odd[0].props.get("fileid").map(String::as_str), Some("9"));
        assert!(!odd[0].is_dir && !odd[0].props.contains_key("getetag"));
        assert!(!odd[0].props.contains_key("size") && !odd[0].props.contains_key("getcontentlength"));
        assert_eq!((odd[1].href.as_deref(), odd[2].href.as_deref()), (None, None));
        assert_eq!(odd[3].href.as_deref(), Some("/first"));
        assert_eq!((odd[4].href.as_deref(), odd[5].href.as_deref()), (None, Some("/before")));
        assert_eq!(odd[5].props.get("getetag").map(String::as_str), Some("e"));
        assert!(!odd[5].props.contains_key("fileid"));
        let text = stream(answers()[2].as_bytes()).unwrap();
        assert_eq!(text[0].href.as_deref(), Some("https://cloud.example/remote.php/dav/files/u/M\u{fc}ller%20&%20Co/"));
        assert_eq!(text[0].props.get("getetag").map(String::as_str), Some("\"c<d>\""));
        assert!(text[0].is_dir);
    }

    /// An answer that stops early is an error at every place it can stop, and an error of the connection once
    /// the list has begun: a shorter list would read as "the rest was deleted on the server".
    #[test]
    fn a_cut_answer_is_an_error_never_a_shorter_list() {
        let xml = nextcloud(&(item("/remote.php/dav/files/u/", true, 1) + &item("/remote.php/dav/files/u/\u{e4}\u{4e2d}.txt", false, 2)));
        let full = xml.as_bytes();
        let begun = xml.find("<d:response>").unwrap();
        for cut in 0..full.len() {
            let mut seen = 0;
            let r = read(&full[..cut], |_| seen += 1);
            assert!(r.is_err(), "cut at {cut} of {} gave a list of {seen}", full.len());
            if cut >= begun {
                assert!(matches!(r, Err(Error::Transport(_))), "cut at {cut}: {r:?}");
            }
        }
        assert_eq!(stream(full).unwrap().len(), 2);
    }

    /// A connection that breaks while the answer arrives.
    #[test]
    fn a_read_error_is_an_error_of_the_connection() {
        struct Breaks<'a>(&'a [u8]);
        impl Read for Breaks<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_empty() {
                    return Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset"));
                }
                let n = self.0.len().min(buf.len()).min(97);
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let xml = nextcloud(&item("/remote.php/dav/files/u/a.txt", false, 2));
        let r = read(Breaks(&xml.as_bytes()[..xml.len() - 20]), |_| {});
        assert!(matches!(r, Err(Error::Transport(_))), "{r:?}");
        // Text that is not XML is the server's fault, not the connection's.
        assert!(matches!(stream(b"<html><body><p>Maintenance<br></body></html>"), Err(Error::Syntax(_))));
        assert!(matches!(stream(b"{\"error\": \"busy\"}"), Err(Error::Syntax(_))));
    }
}
