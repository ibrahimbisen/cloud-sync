import Foundation
import WebKit

/// The page's files and the only addresses that exist for it. They are bundled (windows/ui, one set for both apps) and
/// given to the web view through a scheme of our own: no file: address, nothing from the network.
enum WindowPage {
    static let scheme = "cloudsync-page"
    static let origin = scheme + "://app"
    static let handler = "cloudsync"                 // window.webkit.messageHandlers.<handler>

    /// As in windows/src/ui/assets.rs: no inline code, nothing from elsewhere, and (trusted types, where WebKit knows
    /// them) no text can become HTML even by mistake.
    static let policy = "default-src 'none'; script-src 'self'; style-src 'self'; base-uri 'none'; form-action 'none'; "
        + "frame-ancestors 'none'; require-trusted-types-for 'script'; trusted-types 'none'"

    static func address(_ kind: WindowKind) -> String { "\(origin)/index.html?view=\(kind.rawValue)" }

    /// The bundled file for a request, and its type. Everything else is refused.
    static func file(method: String?, address a: String) -> (name: String, type: String)? {
        guard method == nil || method == "GET" else { return nil }
        if a == origin + "/app.css" { return ("app.css", "text/css; charset=utf-8") }
        if a == origin + "/app.js" { return ("app.js", "text/javascript; charset=utf-8") }
        if WindowKind.allCases.contains(where: { address($0) == a }) { return ("index.html", "text/html; charset=utf-8") }
        return nil
    }

    /// Are the three files in this folder?
    static func complete(_ folder: URL) -> Bool {
        ["index.html", "app.css", "app.js"].allSatisfy { FileManager.default.fileExists(atPath: folder.appendingPathComponent($0).path) }
    }

    /// A web view that has only the page: nothing kept on disk, no new windows, no links to other places.
    @MainActor
    static func webView(size: NSSize, files folder: URL, ear: WKScriptMessageHandler) -> WKWebView {
        let cfg = WKWebViewConfiguration()
        cfg.websiteDataStore = .nonPersistent()
        cfg.preferences.javaScriptCanOpenWindowsAutomatically = false
        cfg.preferences.tabFocusesLinks = true       // Tab goes to every button, as in the Windows app
        cfg.setURLSchemeHandler(PageFiles(folder), forURLScheme: scheme)
        cfg.userContentController.add(ear, name: handler)
        let web = WKWebView(frame: NSRect(origin: .zero, size: size), configuration: cfg)
        web.allowsBackForwardNavigationGestures = false
        web.allowsLinkPreview = false
        web.autoresizingMask = [.width, .height]
        return web
    }

    /// Says something to the page. The text goes in as an argument, never as code.
    @MainActor
    static func post(_ message: [String: Any], to web: WKWebView) {
        guard let json = text(message) else { return }
        web.callAsyncJavaScript("window.cloudSync.receive(json)", arguments: ["json": json], in: nil, in: .page) { result in
            if case .failure(let e) = result { NSLog("Cloud Sync window: the page did not take a message: %@", e.localizedDescription) }
        }
    }

    /// Sorted, so that the same state is the same text.
    static func text(_ message: [String: Any]) -> String? {
        guard JSONSerialization.isValidJSONObject(message),
              let d = try? JSONSerialization.data(withJSONObject: message, options: [.sortedKeys]) else { return nil }
        return String(decoding: d, as: UTF8.self)
    }
}

/// Answers every request of the page from the bundle, at once.
@MainActor
final class PageFiles: NSObject, WKURLSchemeHandler {
    private let folder: URL
    init(_ folder: URL) { self.folder = folder }

    func webView(_ webView: WKWebView, start task: WKURLSchemeTask) {
        guard let url = task.request.url,
              let f = WindowPage.file(method: task.request.httpMethod, address: url.absoluteString),
              let data = try? Data(contentsOf: folder.appendingPathComponent(f.name)),
              let answer = HTTPURLResponse(url: url, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: [
                  "Content-Type": f.type, "Content-Length": String(data.count), "Content-Security-Policy": WindowPage.policy,
                  "X-Content-Type-Options": "nosniff", "Referrer-Policy": "no-referrer", "Cache-Control": "no-store",
              ]) else {
            task.didFailWithError(URLError(.unsupportedURL))
            return
        }
        task.didReceive(answer)
        task.didReceive(data)
        task.didFinish()
    }

    func webView(_ webView: WKWebView, stop task: WKURLSchemeTask) {}      // (answered already)
}

/// Hears the page. The content controller keeps its handlers alive, so this one holds nothing strongly.
final class PageEar: NSObject, WKScriptMessageHandler {
    private let heard: (WKScriptMessage) -> Void
    init(_ heard: @escaping (WKScriptMessage) -> Void) { self.heard = heard }

    func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage) { heard(message) }
}
