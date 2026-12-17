import AppKit
import WebKit

// MARK: - Live Docs: editor window
//
// The web view (live-editor.html/js, bundled) owns the document and merges edits with Yjs.
// This class only moves file text between the web view and Nextcloud:
//   • every second, a cheap ETag check; if someone else saved, fetch and merge (`live.remote`)
//   • local edit → PUT with If-Match; if the server says 412 (someone saved first) → fetch, merge, save again
// No extra server software: plain WebDAV.

@MainActor
final class LiveEditor: NSObject, LiveWindow, NSWindowDelegate, WKNavigationDelegate, WKScriptMessageHandler {
    private(set) var path: String               // server path of the .live file ("" until a conversion is saved)
    private let convertFrom: String?            // server path of an .html file to turn into a live doc
    private let convertHTML: String?            // or HTML text (a snapshot), saved as `convertBase` in `convertFolder`
    private let convertFolder: String
    private let convertBase: String
    let window: NSWindow
    private let web: WKWebView
    private var etag = ""
    private var canEdit = true
    private var loaded = false
    private var saving = false
    private var dirty = false                   // local edits not yet on the server
    private var checking = false
    private var timer: Timer?
    private var lastSaved: String?              // the doc as last loaded or saved: quitting saves only if it differs
    var onClose: ((LiveWindow) -> Void)?

    init(path: String, convertFrom: String? = nil, convertHTML: String? = nil, folder: String = "", base: String = "") {
        self.path = path
        self.convertFrom = convertFrom
        self.convertHTML = convertHTML
        convertFolder = folder
        convertBase = base
        let cfg = WKWebViewConfiguration()
        cfg.websiteDataStore = .nonPersistent()
        cfg.preferences.javaScriptCanOpenWindowsAutomatically = false
        web = WKWebView(frame: NSRect(x: 0, y: 0, width: 980, height: 760), configuration: cfg)
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 980, height: 760),
                          styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        super.init()
        cfg.userContentController.add(WeakHandler(self), name: "live")
        web.navigationDelegate = self
        window.contentView = web
        window.minSize = NSSize(width: 520, height: 400)
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.title = path.isEmpty ? (convertFrom.map(Self.title) ?? (base.isEmpty ? "Live Doc" : base)) : Self.title(path)
        window.setFrameAutosaveName("LiveEditor")
        guard let page = Bundle.main.url(forResource: "live-editor", withExtension: "html") else {
            window.title = "Live editor missing from the app"
            return
        }
        LiveZoom.apply(web, path: path)
        web.loadFileURL(page, allowingReadAccessTo: page.deletingLastPathComponent())
    }

    // View menu: page zoom (⌘+ ⌘- ⌘0), remembered per file.
    @objc func liveZoomIn(_ sender: Any?) { LiveZoom.step(web, path: path, by: 1) }
    @objc func liveZoomOut(_ sender: Any?) { LiveZoom.step(web, path: path, by: -1) }
    @objc func liveActualSize(_ sender: Any?) { LiveZoom.step(web, path: path, by: 0) }

    func show() {
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
    }

    private static func title(_ p: String) -> String {
        ((p as NSString).lastPathComponent as NSString).deletingPathExtension
    }

    // MARK: Web view → Swift

    nonisolated func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let m = message.body as? [String: Any], let type = m["type"] as? String else { return }
        let text = m["text"] as? String
        let msg = m["message"] as? String
        MainActor.assumeIsolated {
            switch type {
            case "ready": Task { await self.open() }
            case "save": if text != nil { self.dirty = true; Task { await self.save() } }
            case "error": self.status("Error: \(msg ?? "unknown")")
            default: break
            }
        }
    }

    // MARK: Open / convert

    private func open() async {
        do {
            if convertFrom != nil || convertHTML != nil {
                status("Converting…")
                let text: String, base: String, folder: String
                if let src = convertFrom {
                    let (d, _) = try await LiveAPI.get(src)
                    (text, base, folder) = (LiveAppFile.decodeText(d), Self.title(src), parentPath(src))
                } else {
                    (text, base, folder) = (convertHTML ?? "", convertBase, convertFolder)
                }
                try await js("live.load(text, true, title)", ["text": text, "title": base])
                let target = try await LiveAPI.freePath(folder: folder, base: base)
                guard let file = try await serialize() else { return }
                etag = try await LiveAPI.put(target, Data(file.utf8), ifMatch: nil, createOnly: true)
                lastSaved = file
                path = target
                window.title = Self.title(target)
                status("Live — saved as \((target as NSString).lastPathComponent)")
                LiveDocsModel.shared.reload()
            } else {
                status("Loading…")
                let (d, tag) = try await LiveAPI.get(path)
                etag = tag
                canEdit = (try? await LiveAPI.head(path).canEdit) ?? true
                let text = LiveAppFile.decodeText(d)
                // A file that isn't a live doc (e.g. from a newer version) must never be overwritten from here.
                let known = text.isEmpty || LiveAppFile.isDoc(text)
                if !known { canEdit = false }
                try await js("live.load(text, editable, title)",
                             ["text": text, "editable": canEdit, "title": Self.title(path)])
                lastSaved = try? await serialize()
                status(!known ? "Unknown format — read only" : (canEdit ? "Live" : "Read only"))
            }
            loaded = true
            startPolling()
        } catch {
            status("Could not open: \(describe(error))")
        }
    }

    // MARK: Instant updates (1 s ETag check while the window is open)

    private func startPolling() {
        timer?.invalidate()
        let t = Timer(timeInterval: 1, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { _ = Task { await self?.check() } }
        }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    private func check() async {
        guard loaded, !checking, !saving, !path.isEmpty else { return }
        checking = true
        defer { checking = false }
        do {
            let h = try await LiveAPI.head(path)
            if h.etag != etag { try await pull() }
            if dirty { await save() }                       // retry edits made while offline
            else if canEdit { status("Live") }
        } catch DAVError.notFound {
            status("This doc was moved or deleted on the server")
            timer?.invalidate()
        } catch {
            status(dirty ? "Offline — your changes are kept and will sync" : "Offline")
        }
    }

    /// Fetch the server copy and merge it into the open doc.
    private func pull() async throws {
        let (d, tag) = try await LiveAPI.get(path)
        let text = LiveAppFile.decodeText(d)
        // As when the doc is opened: a file that is no live doc (saved by a newer version, or replaced by another
        // kind of file on another device) is never written over from here. Until 4.5.17 its ETag was taken as the
        // doc's own, nothing was merged, and the next keystroke saved this window's doc over that file.
        guard text.isEmpty || LiveAppFile.isDoc(text) else {
            canEdit = false
            dirty = false
            timer?.invalidate()
            status("Replaced on the server by a file that is not a live doc — read only, changes here are not saved")
            return
        }
        try await js("live.remote(text)", ["text": text])
        etag = tag
    }

    // MARK: Save with merge on conflict

    private func save() async {
        guard loaded, canEdit, !path.isEmpty, !saving else { return }
        saving = true
        defer { saving = false }
        for _ in 0..<6 {
            dirty = false
            do {
                guard let file = try await serialize() else { return }
                etag = try await LiveAPI.put(path, Data(file.utf8), ifMatch: etag)
                lastSaved = file
                status("Saved")
                if !dirty { return }                        // more typing arrived during the upload → loop
            } catch DAVError.preconditionFailed {
                dirty = true                                // someone saved first: merge their version, then retry
                do { try await pull() } catch { break }
                if !canEdit { return }                      // no live doc there any more (see pull)
            } catch DAVError.forbidden {
                canEdit = false
                status("Read only — you can't edit this doc")
                return
            } catch {
                dirty = true
                status("Offline — your changes are kept and will sync")
                return
            }
        }
        if dirty { status("Retrying…") }
    }

    // MARK: JS helpers

    private func js(_ body: String, _ args: [String: Any]) async throws {
        _ = try await web.callAsyncJavaScript(body, arguments: args, contentWorld: .page)
    }

    private func serialize() async throws -> String? {
        try await web.callAsyncJavaScript("return live.serialize()", arguments: [:], contentWorld: .page) as? String
    }

    private func status(_ s: String) {
        Task { try? await js("live.setStatus(s)", ["s": s]) }
    }

    private func describe(_ e: Error) -> String { (e as? DAVError)?.description ?? e.localizedDescription }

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
        Task { await self.flush(); self.onClose?(self) }
    }

    /// Saves the doc as it is now, including typing still inside the editor's 300 ms save delay.
    func flush() async {
        guard loaded, canEdit, !path.isEmpty else { return }
        if let t = try? await serialize(), t != lastSaved { dirty = true }
        var waited = 0
        while saving && waited < 50 { try? await Task.sleep(nanoseconds: 100_000_000); waited += 1 }
        if dirty { await save() }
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
