import AppKit
import WebKit

// MARK: - Live Docs: editor window
//
// The web view (live-editor.html/js, bundled) owns the document and merges edits with Yjs.
// This class is the window and the web view. What moves between the page and Nextcloud is in LiveSession:
//   • every second, a cheap ETag check; if someone else saved, fetch and merge (`live.remote`)
//   • local edit → PUT with If-Match; if the server says 412 (someone saved first) → fetch, merge, save again
//   • the file is gone, replaced or refused → no more typing into a doc that is not saved (see LiveSession.lost)
// No extra server software: plain WebDAV.

@MainActor
final class LiveEditor: NSObject, LiveWindow, NSWindowDelegate, WKNavigationDelegate, WKScriptMessageHandler {
    var path: String { session.path }           // server path of the .live file ("" until a conversion is saved)
    private let convertFrom: String?            // server path of an .html file to turn into a live doc
    private let convertHTML: String?            // or HTML text (a snapshot), saved as `convertBase` in `convertFolder`
    private let convertFolder: String
    private let convertBase: String
    let window: NSWindow
    private let web: WKWebView
    private let page: LiveWebPage
    private let session: LiveSession
    private var timer: Timer?
    var onClose: ((LiveWindow) -> Void)?

    init(path: String, convertFrom: String? = nil, convertHTML: String? = nil, folder: String = "", base: String = "") {
        self.convertFrom = convertFrom
        self.convertHTML = convertHTML
        convertFolder = folder
        convertBase = base
        let cfg = WKWebViewConfiguration()
        cfg.websiteDataStore = .nonPersistent()
        cfg.preferences.javaScriptCanOpenWindowsAutomatically = false
        web = WKWebView(frame: NSRect(x: 0, y: 0, width: 980, height: 760), configuration: cfg)
        page = LiveWebPage(web)
        session = LiveSession(path: path, server: LiveAPI.Server(), page: page)
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 980, height: 760),
                          styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        super.init()
        session.onPath = { [weak self] p in
            self?.window.title = LiveSession.title(p)
            LiveDocsModel.shared.reload()
        }
        cfg.userContentController.add(WeakHandler(self), name: "live")
        web.navigationDelegate = self
        window.contentView = web
        window.minSize = NSSize(width: 520, height: 400)
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.title = path.isEmpty ? (convertFrom.map(LiveSession.title) ?? (base.isEmpty ? "Live Doc" : base)) : LiveSession.title(path)
        window.setFrameAutosaveName("LiveEditor")
        guard let file = Bundle.main.url(forResource: "live-editor", withExtension: "html") else {
            window.title = "Live editor missing from the app"
            return
        }
        LiveZoom.apply(web, path: path)
        web.loadFileURL(file, allowingReadAccessTo: file.deletingLastPathComponent())
    }

    // View menu: page zoom (⌘+ ⌘- ⌘0), remembered per file.
    @objc func liveZoomIn(_ sender: Any?) { LiveZoom.step(web, path: path, by: 1) }
    @objc func liveZoomOut(_ sender: Any?) { LiveZoom.step(web, path: path, by: -1) }
    @objc func liveActualSize(_ sender: Any?) { LiveZoom.step(web, path: path, by: 0) }

    func show() {
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
    }

    // MARK: Web view → Swift

    nonisolated func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let m = message.body as? [String: Any], let type = m["type"] as? String else { return }
        let text = m["text"] as? String
        let msg = m["message"] as? String
        MainActor.assumeIsolated {
            switch type {
            case "ready": Task { await self.open() }
            case "save": if text != nil { self.session.edited() }
            case "error": self.page.setStatus("Error: \(msg ?? "unknown")")
            default: break
            }
        }
    }

    // MARK: Open / convert

    private func open() async {
        if let src = convertFrom { await session.convert(from: src) }
        else if let html = convertHTML { await session.convert(html: html, folder: convertFolder, base: convertBase) }
        else { await session.open() }
        startPolling()
    }

    // MARK: Instant updates (1 s ETag check while the window is open)

    private func startPolling() {
        timer?.invalidate()
        let t = Timer(timeInterval: 1, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { _ = Task { await self?.session.check() } }
        }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    // MARK: Navigation: the page never leaves the bundled editor

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        if let url = action.request.url, url.isFileURL, action.navigationType == .other {
            decisionHandler(.allow)
            return
        }
        // Only a link the person clicked opens in the browser.
        if let url = action.request.url, ["http", "https", "mailto"].contains(url.scheme?.lowercased() ?? ""),
           action.navigationType == .linkActivated {
            LiveAppWindow.openExternal(url)
        }
        decisionHandler(.cancel)
    }

    // MARK: Close

    func windowWillClose(_ notification: Notification) {
        timer?.invalidate()
        timer = nil
        Task {
            await self.flush()
            // The server did not take the last edits (no connection, or no place for them): until 4.5.18 the window
            // closed on them without a word, right after its status line had said they were kept.
            if self.unsaved, !LiveUnsaved.drop([LiveSession.title(self.path)], quitting: false) {
                self.startPolling()
                self.show()
                return
            }
            self.onClose?(self)
        }
    }

    /// Saves the doc as it is now, including typing still inside the editor's 300 ms save delay.
    func flush() async { await session.flush() }

    var unsaved: Bool { session.unsaved }
}

/// The bundled editor page in a web view, as LiveSession sees it.
@MainActor
final class LiveWebPage: LivePage {
    private let web: WKWebView
    init(_ web: WKWebView) { self.web = web }

    func load(_ text: String, editable: Bool, title: String) async throws {
        _ = try await web.callAsyncJavaScript("live.load(text, editable, title)",
                                              arguments: ["text": text, "editable": editable, "title": title], contentWorld: .page)
    }

    func remote(_ text: String) async throws -> String? {
        try await web.callAsyncJavaScript("live.remote(text); return live.serialize()", arguments: ["text": text],
                                          contentWorld: .page) as? String
    }

    func serialize() async throws -> String? {
        try await web.callAsyncJavaScript("return live.serialize()", arguments: [:], contentWorld: .page) as? String
    }

    func setStatus(_ s: String) {
        Task { _ = try? await web.callAsyncJavaScript("live.setStatus(s)", arguments: ["s": s], contentWorld: .page) }
    }
}

/// Breaks the WKUserContentController → handler retain cycle.
private final class WeakHandler: NSObject, WKScriptMessageHandler {
    weak var target: WKScriptMessageHandler?
    init(_ t: WKScriptMessageHandler) { target = t }
    func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage) {
        target?.userContentController(ucc, didReceive: message)
    }
}
