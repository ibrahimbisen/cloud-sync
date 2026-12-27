//! The page, built into the exe, and the only addresses that exist for it.

use super::Kind;

/// `.invalid` can't be a real site (RFC 6761). Nothing is ever asked from the network: every request is answered here.
pub const ORIGIN: &str = "https://cloudsync.invalid";

const HTML: &str = include_str!("../../ui/index.html");
const CSS: &str = include_str!("../../ui/app.css");
const JS: &str = include_str!("../../ui/app.js");

/// No inline code, nothing from elsewhere, and (trusted types) no text can become HTML even by mistake.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; base-uri 'none'; form-action 'none'; \
                   frame-ancestors 'none'; require-trusted-types-for 'script'; trusted-types 'none'";

pub fn page(kind: Kind) -> &'static str {
    match kind {
        Kind::Panel => "https://cloudsync.invalid/index.html?view=panel",
        Kind::Settings => "https://cloudsync.invalid/index.html?view=settings",
        Kind::SignIn => "https://cloudsync.invalid/index.html?view=signIn",
    }
}

/// What the page may load: (content type, bytes). Everything else is refused.
pub fn find(method: &str, uri: &str) -> Option<(&'static str, &'static [u8])> {
    let path = uri.strip_prefix(ORIGIN).filter(|_| method == "GET")?;
    match path {
        "/app.css" => Some(("text/css; charset=utf-8", CSS.as_bytes())),
        "/app.js" => Some(("text/javascript; charset=utf-8", JS.as_bytes())),
        _ if [Kind::Panel, Kind::Settings, Kind::SignIn].iter().any(|k| page(*k) == uri) => Some(("text/html; charset=utf-8", HTML.as_bytes())),
        _ => None,
    }
}

pub fn headers(content_type: &str) -> String {
    format!(
        "Content-Type: {content_type}\r\nContent-Security-Policy: {CSP}\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_page_can_be_loaded() {
        for k in [Kind::Panel, Kind::Settings, Kind::SignIn] {
            assert!(page(k).starts_with(ORIGIN));
            assert!(find("GET", page(k)).is_some());
        }
        assert!(find("GET", "https://cloudsync.invalid/app.js").is_some());
        for uri in [
            "https://cloudsync.invalid/",
            "https://cloudsync.invalid/index.html",
            "https://cloudsync.invalid/index.html?view=panel&x=1",
            "https://cloudsync.invalid/app.js?x",
            "https://cloudsync.invalid/../app.js",
            "https://cloudsync.invalid.example.com/app.js",
            "http://cloudsync.invalid/app.js",
            "https://example.com/app.js",
            "file:///C:/Windows/win.ini",
            "about:blank",
            "",
        ] {
            assert!(find("GET", uri).is_none(), "{uri}");
        }
        assert!(find("POST", "https://cloudsync.invalid/app.js").is_none());
    }

    /// Names of files and error texts must never be read as HTML or code. The page is written so that they can't:
    /// this keeps it that way. (The preview program's `check` also draws hostile names in the real browser.)
    #[test]
    fn the_page_never_makes_html_or_code_from_text() {
        for bad in [
            "innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "createContextualFragment", "DOMParser", "setHTML", "srcdoc", "eval(",
            "Function(", "import(", "javascript:", "fetch(", "XMLHttpRequest", "WebSocket", "window.open", "http://",
        ] {
            let js = JS.replace("http://www.w3.org/2000/svg", "");
            assert!(!js.contains(bad), "app.js uses {bad}");
        }
        // Handlers are only taken from code, never from an attribute: `h` puts "on..." aside.
        assert!(JS.contains(r#"if (k.startsWith("on")) el.handlers[k] = v;"#));
        let html = HTML.to_lowercase();
        assert_eq!(html.matches("<script").count(), 1);
        for bad in [" style=", "<style", " onload", " onclick", " onerror", "http:", "https:", "javascript:"] {
            assert!(!html.contains(bad), "index.html has {bad}");
        }
        assert!(!CSS.contains("url(") && !CSS.contains("@import"));
    }

    #[test]
    fn the_policy_allows_nothing_from_elsewhere() {
        let h = headers("text/html");
        assert!(h.contains("default-src 'none'") && h.contains("require-trusted-types-for 'script'"));
        assert!(!h.contains("unsafe-") && !h.contains('*') && !h.contains("http"));
    }
}
