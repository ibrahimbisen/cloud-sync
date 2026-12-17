import AppKit
import WebKit

// MARK: - Live Docs, app mode: an interactive HTML page whose saved data syncs
//
// The page runs as written. Its `localStorage` is replaced (before any page code runs) by a copy of the data
// block in the .live file; every change goes to Swift, which saves it with If-Match and merges three ways
// (LiveAppFile.merge) when someone else saved first. Other people's changes reach the page by reloading it
// with the merged data — but only while you aren't typing in a field.
//
// Per-person UI state a page keeps in localStorage (a filter, a sort key) syncs like any other data; we can't tell
// it apart. What keeps it from disturbing you: a remote change only causes a reload when, after the three-way merge,
// the page is actually missing something (a save that only repeats values you already have changes nothing); keys
// you changed since the last agreed copy keep your value in the merge; and pages that handle "cloudsync-update" or
// "storage" events are updated in place, never reloaded. A page that does neither is reloaded, which resets state
// it keeps only in JS (e.g. diagram click filters) — add a "storage" listener to the page to avoid that.

@MainActor
protocol LiveWindow: AnyObject {
    var path: String { get }
    var window: NSWindow { get }
    var onClose: ((LiveWindow) -> Void)? { get set }
    func show()
    /// Saves what the page holds now (edits still inside the page's debounce too). Used on quit and close.
    func flush() async
    /// After `flush`: the page holds changes the server did not take. Closing the window now loses them.
    var unsaved: Bool { get }
}

/// Before a Live window closes on changes that are not on the server.
@MainActor
enum LiveUnsaved {
    /// Asks. True = close (or quit) and lose them.
    static func drop(_ names: [String], quitting: Bool) -> Bool {
        guard !names.isEmpty else { return true }
        let a = NSAlert()
        a.alertStyle = .warning
        a.messageText = names.count == 1 ? "“\(names[0])” has changes that are not saved"
                                         : "\(names.count) live docs have changes that are not saved"
        a.informativeText = (names.count == 1 ? "" : names.joined(separator: ", ") + ".\n")
            + "The server has not taken them (no connection, or it refused them). Keep the window open: they are saved "
            + "when the server answers, and you can copy what you need. If you \(quitting ? "quit" : "close it") now they are lost."
        a.addButton(withTitle: quitting ? "Don’t Quit" : "Keep Open")
        a.addButton(withTitle: quitting ? "Quit and Lose Changes" : "Close and Lose Changes")
        NSApp.activate(ignoringOtherApps: true)
        return a.runModal() == .alertSecondButtonReturn
    }
}

@MainActor
final class LiveAppWindow: NSObject, LiveWindow, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate,
                           WKScriptMessageHandler, WKDownloadDelegate {
    typealias Storage = LiveAppFile.Storage

    let path: String
    let window: NSWindow
    var onClose: ((LiveWindow) -> Void)?
    private let web: WKWebView
    private let api = LiveAPI.Server()   // the server calls of the account that opened this window
    private var html: String
    private var etag: String
    private var server: Storage          // last known server copy
    private var base: Storage            // what the page and the server last agreed on (merge base)
    private var page: Storage            // what the page holds now
    private var canEdit = true
    private var wasEditor = false        // the server let this person save while the window was open (LiveAppFile.stranded)
    private var busy = false             // a save/fetch is in flight
    private var syncs = 0                // finished syncs: a reload that awaited the page checks nothing moved meanwhile
    private var pageGen = 0              // bumped when Swift replaces the page's data (reload, live update)
    private var reloading = false
    private var ticking = false
    private var reloadPending = false
    private var codeChanged = false      // the page's HTML changed on the server: reload even if the data didn't
    private var unreadable = false       // the file's data block can't be read: show the page, never save or merge
    private var pageStale = false        // the page holds edits made while read only: never take them as data
    private var missing = 0              // ticks since the file went missing (404); polls slowly until it's back
    private var crashes: [Date] = []
    private var crashedOut = false       // stopped restarting a page that keeps crashing: say so, whatever else happens
    private var gone = false
    private var timer: Timer?
    private var downloads: [ObjectIdentifier: URL] = [:]
    /// --live-app-e2e: act as a viewer without write permission (one from the start: `wasEditor` goes too).
    var testReadOnly = false { didSet { if testReadOnly { wasEditor = false } } }
    /// Opens a link in the browser (replaced in tests so they never launch one).
    static var openExternal: (URL) -> Void = { NSWorkspace.shared.open($0) }
    private let statusLabel = NSTextField(labelWithString: "")
    private let statusDot = NSView()

    init(path: String, text: String, etag: String) {
        self.path = path
        self.etag = etag
        var s = Storage()
        switch LiveAppFile.parse(text) {
        case .app(let h, let st): html = h; s = st
        case .unreadable(let h, _): html = h; unreadable = true    // read only until the file is fixed
        case .page: html = text
        }
        server = s; base = s; page = s
        let cfg = WKWebViewConfiguration()
        cfg.websiteDataStore = .nonPersistent()
        cfg.preferences.javaScriptCanOpenWindowsAutomatically = false   // window.open only from a click (popup blocker)
        web = WKWebView(frame: NSRect(x: 0, y: 0, width: 1200, height: 820), configuration: cfg)
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1200, height: 820),
                          styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        super.init()
        cfg.userContentController.add(AppWeakHandler(self), name: "liveApp")
        web.navigationDelegate = self
        web.uiDelegate = self
        window.contentView = web
        window.minSize = NSSize(width: 520, height: 400)
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.title = ((path as NSString).lastPathComponent as NSString).deletingPathExtension
        window.setFrameAutosaveName("LiveAppWindow")
        addTitlebarControls()
        LiveZoom.apply(web, path: path)
        load(s)
        startPolling()
    }

    func show() {
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
    }

    // MARK: View menu (⌘+ ⌘- ⌘0, ⇧⌘R)

    @objc func liveZoomIn(_ sender: Any?) { LiveZoom.step(web, path: path, by: 1) }
    @objc func liveZoomOut(_ sender: Any?) { LiveZoom.step(web, path: path, by: -1) }
    @objc func liveActualSize(_ sender: Any?) { LiveZoom.step(web, path: path, by: 0) }

    /// Starts the page again (saving what it holds first) with the newest data it has.
    @objc func liveReloadPage(_ sender: Any?) {
        Task { @MainActor in
            await flush()
            guard !gone else { return }
            if pageStale || LiveAppFile.same(page, server) { load(server) }
            else { load(page, keepBase: true) }
            idleStatus()
        }
    }

    /// For the --live-app-e2e check.
    func testEval(_ js: String) async -> Any? {
        try? await web.callAsyncJavaScript(js, arguments: [:], contentWorld: .page)
    }
    var testStatus: String { statusLabel.stringValue }

    // MARK: Title bar: status

    /// A small pill on the right of the title bar: colored dot + status, centered with the title.
    private func addTitlebarControls() {
        statusLabel.font = .systemFont(ofSize: 11, weight: .medium)
        statusLabel.textColor = .secondaryLabelColor
        statusLabel.lineBreakMode = .byTruncatingTail
        statusDot.wantsLayer = true
        statusDot.layer?.cornerRadius = 3.5
        let pill = NSView()
        pill.wantsLayer = true
        pill.layer?.cornerRadius = 10
        pill.layer?.backgroundColor = NSColor.quaternaryLabelColor.withAlphaComponent(0.12).cgColor
        for v in [statusDot, statusLabel] as [NSView] { v.translatesAutoresizingMaskIntoConstraints = false; pill.addSubview(v) }
        pill.translatesAutoresizingMaskIntoConstraints = false
        let holder = NSView(frame: NSRect(x: 0, y: 0, width: 260, height: 28))
        holder.addSubview(pill)
        NSLayoutConstraint.activate([
            statusDot.widthAnchor.constraint(equalToConstant: 7), statusDot.heightAnchor.constraint(equalToConstant: 7),
            statusDot.leadingAnchor.constraint(equalTo: pill.leadingAnchor, constant: 9),
            statusDot.centerYAnchor.constraint(equalTo: pill.centerYAnchor),
            statusLabel.leadingAnchor.constraint(equalTo: statusDot.trailingAnchor, constant: 6),
            statusLabel.trailingAnchor.constraint(equalTo: pill.trailingAnchor, constant: -10),
            statusLabel.centerYAnchor.constraint(equalTo: pill.centerYAnchor),
            pill.heightAnchor.constraint(equalToConstant: 20),
            pill.centerYAnchor.constraint(equalTo: holder.centerYAnchor),
            pill.trailingAnchor.constraint(equalTo: holder.trailingAnchor, constant: -10),
            pill.leadingAnchor.constraint(greaterThanOrEqualTo: holder.leadingAnchor),
        ])
        let acc = NSTitlebarAccessoryViewController()
        acc.view = holder
        acc.layoutAttribute = .trailing
        window.addTitlebarAccessoryViewController(acc)
        status("Loading…")
    }

    private static let unreadableStatus = "Read only — can't read this file's data"
    private static let strandedStatus = "Read only now — your last changes are not saved. Copy what you need"

    private func status(_ s: String) {
        let s = crashedOut ? "Page keeps crashing — close and reopen" : s
        statusLabel.stringValue = s
        statusLabel.toolTip = s == Self.unreadableStatus
            ? "The data block at the end of this .live file is damaged or was edited by hand. CloudSync won't save over it. "
              + "Fix or restore the file (Nextcloud keeps versions); this window picks it up by itself." : nil
        let l = s.lowercased()
        let color: NSColor = l.contains("offline") || l.contains("failed") || l.contains("too much") || l.contains("deleted")
            || l.contains("can't read") || l.contains("crash") || l.contains("not saved") ? .systemOrange
            : l.contains("read only") ? .systemGray
            : l.contains("saving") || l.contains("updat") || l.contains("loading") || l.contains("waiting") ? .systemBlue
            : .systemGreen
        statusDot.layer?.backgroundColor = color.cgColor
    }

    /// The resting status.
    private func idleStatus(_ ok: String = "Live") {
        status(unreadable ? Self.unreadableStatus : canEdit ? ok : stranded ? Self.strandedStatus : "Read only")
    }

    /// The person could save and no longer can, and the page holds changes of its own (LiveAppFile.stranded).
    private var stranded: Bool {
        !gone && !unreadable && !pageStale
            && LiveAppFile.stranded(wasEditor: wasEditor, canEdit: canEdit, base: base, page: page, server: server)
    }

    // MARK: Loading the page with its data

    /// Starts the page fresh with `data`. `keepBase`: the page reloads itself (or crashed) — its unsaved edits stay
    /// unsaved, so the merge base must not move or they'd look agreed and be lost.
    private func load(_ data: Storage, restore: String = "null", keepBase: Bool = false) {
        if !keepBase { base = data; pageGen += 1 }
        page = data
        pageStale = unreadable
        codeChanged = false                          // the page now runs the current HTML
        reloadPending = keepBase && !unreadable &&   // still missing someone's change? (a read-only viewer never re-checks)
            !LiveAppFile.same(LiveAppFile.merge(base: base, local: data, remote: server), data)
        let ucc = web.configuration.userContentController
        ucc.removeAllUserScripts()
        ucc.addUserScript(WKUserScript(source: Self.shim(seed: data, restore: restore, local: LiveLocalKeys.values(path)), injectionTime: .atDocumentStart,
                                       forMainFrameOnly: true))
        web.loadHTMLString(html, baseURL: nil)       // about:blank: no file access, no server origin
    }

    /// Reload with the newest data, keeping the scroll position. Waits while a field has focus.
    /// Never runs beside a save: it gives up when one ran meanwhile, and the save asks again when done.
    private func reloadIfIdle() async {
        guard reloadPending, !gone, !reloading, !busy, !unreadable else { return }
        reloading = true
        defer { reloading = false }
        let round = syncs
        func moved() -> Bool { busy || syncs != round || gone || unreadable }
        let editing = (try? await web.callAsyncJavaScript("return !!(window.__cloudsyncEditing && window.__cloudsyncEditing())",
                                                         arguments: [:], contentWorld: .page)) as? Bool ?? false
        if editing { status("Update waiting — click outside the field"); return }
        let fresh = await dump()                    // nil: page unreadable (or stale) — skip the live path, just reload
        if let d = fresh { page = d }
        guard reloadPending, !moved() else { return }
        // A read-only viewer never saves, so it never waits for a save: `base` is the server copy its page was loaded
        // from; when the server moved on, the page gets the server's data (edits it made locally can't be kept anyway).
        if canEdit {
            let want = LiveAppFile.merge(base: base, local: page, remote: server)
            guard LiveAppFile.same(want, server) else { return }                // save first
            if !codeChanged && LiveAppFile.same(page, server) { base = page; reloadPending = false; return }   // nothing missing
        } else if stranded {
            // Could save before, can't now: a reload with the server's data would drop what the page holds. It stays
            // as it is, to read and to copy, until the window is closed (which asks first).
            status(Self.strandedStatus); return
        } else if !codeChanged && (LiveAppFile.same(base, server) || LiveAppFile.same(page, server)) {
            base = server; reloadPending = false; return
        }
        let next = server, prev = page              // what this round shows; the page must still hold `prev`
        // A page that handles the "cloudsync-update" event (and calls preventDefault) updates itself: no reload.
        if !codeChanged && fresh != nil {
            let r = try? await web.callAsyncJavaScript(
                "return window.__cloudsyncTryLive ? window.__cloudsyncTryLive(next, prev) : 'reload'",
                arguments: ["next": next, "prev": prev], contentWorld: .page) as? String
            if r == "live" {                         // the page now holds `next`, whatever moved meanwhile
                base = next; page = next; pageGen += 1
                reloadPending = !LiveAppFile.same(next, server)
                status("Updated")
                return
            }
            if r == "changed" && canEdit {           // edited since we looked: that save goes first, then we try again
                if let d = await dump(), !LiveAppFile.same(d, prev) { page = d; return }
            }                                        // …unless Swift sees no change (data the bridge can't carry): reload
        }
        // Otherwise reload, and put back what you had set on screen: filters, search, checkboxes, scroll.
        var restore = "null"
        if let ui = try? await web.callAsyncJavaScript("return window.__cloudsyncUIState ? JSON.stringify(window.__cloudsyncUIState()) : null",
                                                     arguments: [:], contentWorld: .page) as? String,
           ui.utf8.count < 2_000_000, (try? JSONSerialization.jsonObject(with: Data(ui.utf8))) is [String: Any] {
            restore = ui
        }
        // Last look: an edit made while we asked would be lost by the reload — save it first.
        if canEdit, let d = await dump(), !LiveAppFile.same(d, prev) { page = d; return }
        guard !moved() else { return }
        load(next, restore: restore)
        status("Updated")
    }

    private func dump() async -> Storage? {
        guard !pageStale else { return nil }
        let r = try? await web.callAsyncJavaScript("return window.__cloudsyncDump ? window.__cloudsyncDump() : null",
                                                   arguments: [:], contentWorld: .page)
        return pageStale ? nil : Self.validStorage(r)
    }

    /// dump(), or nil after `seconds` (callAsyncJavaScript can hang on a stuck page and ignores cancellation).
    private func dump(within seconds: Double) async -> Storage? {
        await withCheckedContinuation { (cont: CheckedContinuation<Storage?, Never>) in
            let once = Once()
            Task { @MainActor in let d = await self.dump(); if once.claim() { cont.resume(returning: d) } }
            Task { @MainActor in
                try? await Task.sleep(nanoseconds: UInt64(seconds * 1e9))
                if once.claim() { cont.resume(returning: nil) }
            }
        }
    }

    @MainActor private final class Once {
        private var done = false
        func claim() -> Bool { defer { done = true }; return !done }
    }

    /// The page is untrusted: accept only a size-capped string → string map.
    private static func validStorage(_ any: Any?) -> Storage? {
        guard let d = any as? [String: Any] else { return nil }
        var out = Storage()
        for (k, v) in d { guard let s = v as? String else { return nil }; out[k] = s }
        return LiveAppFile.size(out) <= LiveAppFile.maxStorageBytes ? out : nil
    }

    // MARK: Page → Swift

    nonisolated func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage) {
        guard message.frameInfo.isMainFrame, let m = message.body as? [String: Any], let type = m["type"] as? String else { return }
        let data = m["data"]
        MainActor.assumeIsolated {
            switch type {
            case "storage":
                guard !self.pageStale else { return }            // edits made while read only are never saved
                guard let d = Self.validStorage(data) else { self.status("Too much data to sync"); return }
                self.page = d
                if self.canEdit && !self.unreadable && !LiveAppFile.same(self.page, self.server) { Task { await self.sync(fetch: false) } }
            case "idle":
                Task { await self.reloadIfIdle() }
            case "local":
                if let d = Self.validStorage(data) { LiveLocalKeys.save(d, for: self.path) }
            default: break
            }
        }
    }

    // MARK: Sync (1 s ETag check, save with If-Match, merge on 412)

    private func startPolling() {
        let t = Timer(timeInterval: 1, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { _ = Task { await self?.tick() } }
        }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    private func tick() async {
        guard !busy, !ticking, !gone else { return }
        if missing > 0 { missing += 1; if missing % 10 != 1 { return } }      // gone from the server: look every 10 s
        ticking = true
        defer { ticking = false }
        if reloadPending { Task { await self.reloadIfIdle() } }               // own Task: a stuck page never stops polling
        do {
            let h = try await api.head(path)
            missing = 0
            canEdit = h.canEdit && !testReadOnly
            if canEdit { wasEditor = true }
            if h.etag != etag { await sync(fetch: true) }
            else if canEdit && !unreadable && !LiveAppFile.same(page, server) { await sync(fetch: false) }
            else if !reloadPending { idleStatus() }
        } catch DAVError.notFound {
            missing = max(missing, 1)                                         // keep looking: it may come back
            status("Moved or deleted on the server")
        } catch {
            status(offline(error, changes: !unreadable && page != server))
        }
    }

    /// The status after a call that got no answer. A window that was open over "Change Account…" is the old
    /// account's: its calls are refused for good (LiveAPI.Server), so "will sync" would not be true.
    private func offline(_ error: Error, changes: Bool) -> String {
        if WebDAV.isOtherAccount(error) {
            return "Signed in to another account — not saved from here" + (changes ? ". Copy what you need" : "")
        }
        return changes ? "Offline — changes kept, will sync" : "Offline"
    }

    private func sync(fetch: Bool) async {
        guard !busy else { return }
        busy = true
        defer { busy = false; syncs += 1 }
        var fetch = fetch
        for _ in 0..<5 {
            do {
                var rewrite = false
                if fetch {
                    let (d, tag) = try await api.get(path)
                    let text = LiveAppFile.decodeText(d)
                    let oldHTML = html
                    etag = tag
                    fetch = false
                    let wasUnreadable = unreadable
                    switch LiveAppFile.parse(text) {
                    case .unreadable(let h, _):
                        // Never merge with or save over data we can't read. The page keeps what it shows; edits from
                        // now on are dropped (status says read only) until someone fixes the file.
                        html = h
                        unreadable = true; pageStale = true; reloadPending = false
                    case .app(let h, let s):
                        (html, server) = (h, s)
                        unreadable = false
                    case .page:
                        html = text                     // page code replaced without the data block: keep the data, put it back
                        unreadable = false
                        rewrite = true
                    }
                    // New code, or fixed after being unreadable (restart the page from the file): reload even if data didn't change.
                    if !unreadable && (wasUnreadable || html != oldHTML) { reloadPending = true; codeChanged = true }
                }
                guard !unreadable else { idleStatus(); break }                 // the one gate before any merge or save
                let target = LiveAppFile.merge(base: base, local: page, remote: server)
                if canEdit && (!LiveAppFile.same(target, server) || rewrite) {
                    guard LiveAppFile.size(target) <= LiveAppFile.maxStorageBytes else { status("Too much data to sync"); return }
                    status("Saving…")
                    let sent = page, gen = pageGen      // what the page had when we sent it
                    etag = try await api.put(path, Data(LiveAppFile.encode(html: html, storage: target).utf8), ifMatch: etag, createOnly: false)
                    server = target
                    wasEditor = true
                    // The server now holds everything in `sent`: that's the new merge base, so edits made during the
                    // save (an undo, a delete) count as edits. Not `target`: the page hasn't got the others' part yet.
                    if gen == pageGen { base = sent }
                }
                // Decide with the page as it is now (it may have changed while we were saving).
                if LiveAppFile.same(page, server) { base = page; if !codeChanged { reloadPending = false } }
                else if !LiveAppFile.same(LiveAppFile.merge(base: base, local: page, remote: server), page) {
                    reloadPending = true                                 // the page is missing someone else's change
                }
                status(reloadPending ? "Updating…" : (canEdit ? "Saved" : "Read only"))
                break
            } catch DAVError.preconditionFailed {
                fetch = true                                             // someone saved first: merge with theirs
            } catch DAVError.forbidden {
                // Until 4.5.18 this said "changes stay on this Mac", and they were gone when the window closed.
                canEdit = false
                idleStatus()
                break
            } catch DAVError.notFound {
                missing = max(missing, 1)
                status("Moved or deleted on the server")
                break
            } catch {
                status(offline(error, changes: true))
                break
            }
        }
        if reloadPending { Task { await self.reloadIfIdle() } }
    }

    // MARK: Navigation: the page stays put; links open in the browser; downloads go to Downloads

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        if action.shouldPerformDownload { decisionHandler(.download); return }
        guard let url = action.request.url else { decisionHandler(.cancel); return }
        let scheme = url.scheme?.lowercased() ?? ""
        let main = action.targetFrame?.isMainFrame ?? true
        if ["about", "blob", "data"].contains(scheme) {
            if main && action.navigationType == .reload {                // page asked to reload: use the current data
                decisionHandler(.cancel)
                Task {                                                   // unsaved edits stay unsaved: keep the base
                    if let d = await self.dump() { self.page = d }
                    guard !self.gone else { return }
                    self.load(self.page, keepBase: true)
                }
                return
            }
            decisionHandler(.allow)
            return
        }
        if ["http", "https"].contains(scheme) && !main { decisionHandler(.allow); return }   // embedded frames
        // Leaving the page: only a link the person clicked opens in the browser; script redirects are dropped.
        if ["http", "https", "mailto"].contains(scheme) && action.navigationType == .linkActivated { Self.openExternal(url) }
        decisionHandler(.cancel)
    }

    func webView(_ webView: WKWebView, decidePolicyFor response: WKNavigationResponse,
                 decisionHandler: @escaping @MainActor (WKNavigationResponsePolicy) -> Void) {
        decisionHandler(response.canShowMIMEType ? .allow : .download)
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) { download.delegate = self }
    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) { download.delegate = self }

    func download(_ download: WKDownload, decideDestinationUsing response: URLResponse, suggestedFilename: String,
                  completionHandler: @escaping @MainActor (URL?) -> Void) {
        let home = String(cString: getpwuid(getuid()).pointee.pw_dir)
        let dir = URL(fileURLWithPath: home).appendingPathComponent("Downloads")
        let name = suggestedFilename.isEmpty ? "download" : (suggestedFilename as NSString).lastPathComponent
        var url = dir.appendingPathComponent(name)
        var n = 2
        while FileManager.default.fileExists(atPath: url.path) {
            let ext = (name as NSString).pathExtension
            let stem = (name as NSString).deletingPathExtension
            url = dir.appendingPathComponent(ext.isEmpty ? "\(stem) \(n)" : "\(stem) \(n).\(ext)")
            n += 1
        }
        downloads[ObjectIdentifier(download)] = url
        completionHandler(url)
        status("Downloading \(url.lastPathComponent)…")
    }

    func downloadDidFinish(_ download: WKDownload) {
        guard let url = downloads.removeValue(forKey: ObjectIdentifier(download)) else { return }
        status("Downloaded \(url.lastPathComponent)")
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }

    func download(_ download: WKDownload, didFailWithError error: Error, resumeData: Data?) {
        let url = downloads.removeValue(forKey: ObjectIdentifier(download))
        status("Download failed\(url.map { ": " + $0.lastPathComponent } ?? "")")
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        if statusLabel.stringValue == "Loading…" { idleStatus() }
    }

    /// The page's process died (crash, or killed for memory): start it again from what it last told us.
    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        guard !gone else { return }
        crashes = crashes.filter { $0.timeIntervalSinceNow > -60 } + [Date()]
        guard crashes.count <= 3 else { crashedOut = true; status(""); return }
        load(page, keepBase: true)
    }

    // MARK: alert / confirm / prompt, new windows

    func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor () -> Void) {
        let a = NSAlert(); a.messageText = message
        a.beginSheetModal(for: window) { _ in completionHandler() }
    }

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor (Bool) -> Void) {
        let a = NSAlert(); a.messageText = message
        a.addButton(withTitle: "OK"); a.addButton(withTitle: "Cancel")
        a.beginSheetModal(for: window) { completionHandler($0 == .alertFirstButtonReturn) }
    }

    func webView(_ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String, defaultText: String?,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor (String?) -> Void) {
        let a = NSAlert(); a.messageText = prompt
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 280, height: 24))
        field.stringValue = defaultText ?? ""
        a.accessoryView = field
        a.addButton(withTitle: "OK"); a.addButton(withTitle: "Cancel")
        a.beginSheetModal(for: window) { completionHandler($0 == .alertFirstButtonReturn ? field.stringValue : nil) }
    }

    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                 for action: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        // Only reached for a click or window.open from a click (javaScriptCanOpenWindowsAutomatically is off).
        if let url = action.request.url, ["http", "https", "mailto"].contains(url.scheme?.lowercased() ?? "") {
            Self.openExternal(url)
        }
        return nil
    }

    // MARK: Close: save the last changes, then let go

    func windowWillClose(_ notification: Notification) {
        timer?.invalidate()
        timer = nil
        Task {
            await self.flush()
            // As for a doc (LiveEditor): changes the server did not take are not dropped without a word.
            if self.unsaved, !LiveUnsaved.drop([self.window.title], quitting: false) {
                self.startPolling()
                self.show()
                return
            }
            self.gone = true
            self.onClose?(self)
        }
    }

    /// The page holds data the server should have and has not (no connection, a save that failed, a person who
    /// could save and no longer can). Not what a viewer from the start changed, nor a page whose data block can't
    /// be read: those are never saved.
    var unsaved: Bool {
        !gone && !unreadable && !pageStale
            && LiveAppFile.unsaved(wasEditor: wasEditor, canEdit: canEdit, base: base, page: page, server: server)
    }

    /// Takes what the page holds now (dump cancels the page's 400 ms debounce) and saves it, waiting for a save
    /// already in flight. Bounded: a hung page or server can't hold up quitting (the caller also caps it).
    func flush() async {
        guard !gone, !unreadable else { return }
        if let d = await dump(within: 1.5) { page = d }
        var waited = 0
        while busy && waited < 50 { try? await Task.sleep(nanoseconds: 100_000_000); waited += 1 }
        guard canEdit, !unreadable, !busy, !LiveAppFile.same(page, server) else { return }
        await sync(fetch: false)
    }

    // MARK: Scripts

    /// Runs before the page's own code: localStorage becomes the synced copy.
    static func shim(seed: Storage, restore: String = "null", local: Storage = [:]) -> String {
        let json = (try? JSONSerialization.data(withJSONObject: seed)).map { String(decoding: $0, as: UTF8.self) } ?? "{}"
        let ljson = (try? JSONSerialization.data(withJSONObject: local)).map { String(decoding: $0, as: UTF8.self) } ?? "{}"
        let llit = (try? JSONSerialization.data(withJSONObject: ljson, options: [.fragmentsAllowed]))
            .map { String(decoding: $0, as: UTF8.self) } ?? "\"{}\""
        // As a string for JSON.parse: an object literal would turn a "__proto__" key into a prototype and drop it.
        let lit = (try? JSONSerialization.data(withJSONObject: json, options: [.fragmentsAllowed]))
            .map { String(decoding: $0, as: UTF8.self) } ?? "\"{}\""
        return """
        (() => {
          const data = Object.create(null);
          for (const [k, v] of Object.entries(JSON.parse(\(lit)))) data[k] = v;
          const has = k => Object.prototype.hasOwnProperty.call(data, k);
          const post = m => { try { webkit.messageHandlers.liveApp.postMessage(m); } catch (e) {} };
          // Per-person keys (which tab is open, filters, sort, view): kept on this Mac only, never synced, so one
          // person switching tabs doesn't switch them for the other. A key counts as per-person when its name ends in
          // tab/view/filter/sort/scroll/panel/theme/zoom (app_tab, activeTab, list-sort…), or when the page lists it
          // in <meta name="cloudsync-local-keys" content="key1, key2">. Until set here, the shared value shows.
          const localData = Object.create(null);
          for (const [k, v] of Object.entries(JSON.parse(\(llit)))) localData[k] = v;
          const hasLocal = k => Object.prototype.hasOwnProperty.call(localData, k);
          const localRe = /(^|[_\\-.:])(tab|tabs|view|views|filter|filters|sort|sorting|scroll|panel|theme|zoom)$/i,
                camelRe = /[a-z0-9](Tab|Tabs|View|Filter|Filters|Sort|Sorting|Scroll|Panel|Theme|Zoom)$/;
          let metaKeys = null;
          const isLocal = k => {
            if (metaKeys === null && document.head) {
              const m = document.head.querySelector('meta[name="cloudsync-local-keys"]');
              if (m || document.readyState !== 'loading') metaKeys = new Set(m ? String(m.content).split(/[\\s,]+/).filter(Boolean) : []);
            }
            return localRe.test(k) || camelRe.test(k) || (!!metaKeys && metaKeys.has(k));
          };
          const postLocal = () => post({ type: 'local', data: Object.fromEntries(Object.entries(localData)) });
          const allKeys = () => Array.from(new Set([...Object.keys(data), ...Object.keys(localData)]));
          const val = k => hasLocal(k) && isLocal(k) ? localData[k] : has(k) ? data[k] : null;
          const known = k => (hasLocal(k) && isLocal(k)) || has(k);
          const copy = () => Object.fromEntries(Object.entries(data));     // own keys, "__proto__" included
          let timer = 0;
          const changed = () => { clearTimeout(timer); timer = setTimeout(() => post({ type: 'storage', data: copy() }), 400); };
          // Which writes came from a control (see the UI-state restore below). While a restore dispatches its events,
          // writes are dropped: putting back what you had on screen must never save an old value over newer data.
          let restoring = false, wrote = false, lastEl = null, lastAt = 0;
          const backed = new Set(), touched = new Set();
          const write = () => {
            if (restoring) { wrote = true; return false; }
            if (lastEl && Date.now() - lastAt < 1000) backed.add(lastEl);    // this control saves into storage
            return true;
          };
          const api = {
            getItem(k) { k = String(k); return val(k); },
            setItem(k, v) { k = String(k); v = String(v);
              if (isLocal(k)) { if (localData[k] !== v) { localData[k] = v; postLocal(); } return; }
              if (data[k] === v || !write()) return; data[k] = v; changed(); },
            removeItem(k) { k = String(k);
              if (isLocal(k)) { if (hasLocal(k)) { delete localData[k]; postLocal(); } return; }
              if (!has(k) || !write()) return; delete data[k]; changed(); },
            clear() {
              if (Object.keys(localData).length) { for (const k in localData) delete localData[k]; postLocal(); }
              if (!Object.keys(data).length || !write()) return; let any = false; for (const k in data) { delete data[k]; any = true; } if (any) changed(); },
            key(i) { return allKeys()[i] ?? null; },
            get length() { return allKeys().length; },
          };
          const store = new Proxy(api, {
            get(t, p) { if (p in t) { const v = t[p]; return typeof v === 'function' ? v.bind(t) : v; }
                        return typeof p === 'string' && known(p) ? val(p) : undefined; },
            set(t, p, v) { api.setItem(p, v); return true; },
            deleteProperty(t, p) { api.removeItem(p); return true; },
            has(t, p) { return p in t || known(p); },
            ownKeys() { return allKeys(); },
            getOwnPropertyDescriptor(t, p) { return known(p) ? { value: val(p), enumerable: true, configurable: true, writable: true } : undefined; },
          });
          Object.defineProperty(window, 'localStorage', { value: store, configurable: false, enumerable: true });
          // Does the page listen for "storage" events? Then someone else's change can reach it without a reload.
          const addEL = window.addEventListener, removeEL = window.removeEventListener, storageListeners = new Set();
          window.addEventListener = function (type, fn, ...rest) {
            if (this === window && String(type) === 'storage' && fn) storageListeners.add(fn);
            return addEL.call(this, type, fn, ...rest);
          };
          window.removeEventListener = function (type, fn, ...rest) {
            if (this === window && String(type) === 'storage') storageListeners.delete(fn);
            return removeEL.call(this, type, fn, ...rest);
          };
          const editing = () => { const a = document.activeElement;
            return !!a && (a.isContentEditable || a.tagName === 'TEXTAREA' || a.tagName === 'SELECT' ||
              (a.tagName === 'INPUT' && !/^(checkbox|radio|button|submit|reset|range|color|file)$/i.test(a.type))); };
          window.__cloudsyncEditing = editing;
          window.__cloudsyncDump = () => { clearTimeout(timer); return copy(); };
          addEL.call(window, 'focusout', () => setTimeout(() => { if (!editing()) post({ type: 'idle' }); }, 0), true);
          // Controls the person changed (real input; tests may set __cloudsyncTrustAll), and the last one, for `write`.
          const onInput = e => {
            const t = e.target;
            if (restoring || !t || !/^(INPUT|SELECT|TEXTAREA)$/.test(t.tagName)) return;
            if (e.isTrusted || window.__cloudsyncTrustAll) touched.add(t);
            lastEl = t; lastAt = Date.now();
          };
          addEL.call(window, 'input', onInput, true);
          addEL.call(window, 'change', onInput, true);
          const elsewhere = e => { if (e.target !== lastEl) lastEl = null; };    // the next action isn't that control's
          addEL.call(window, 'pointerdown', elsewhere, true);
          addEL.call(window, 'keydown', elsewhere, true);

          // Someone else's change, without a reload when the page can take it:
          //   1. pages that listen for "cloudsync-update" and call preventDefault() update themselves;
          //   2. pages that listen for "storage" events get one per changed key (localStorage already holds the new data);
          //   3. everyone else gets a reload that keeps the UI (a page that doesn't listen keeps stale data in memory,
          //      which it would later save back over the other person's change — so no silent in-place update there).
          // `prev` is what Swift last read: if the page changed since, do nothing ('changed') so that edit saves first.
          const fill = o => { for (const k in data) delete data[k]; Object.assign(data, o); };
          window.__cloudsyncTryLive = (next, prev) => {
            const ks = Object.keys(data);
            if (ks.length !== Object.keys(prev).length || ks.some(k => prev[k] !== data[k])) return 'changed';
            fill(next);
            const ev = new CustomEvent('cloudsync-update', { cancelable: true });
            dispatchEvent(ev);
            if (ev.defaultPrevented) return 'live';
            if (storageListeners.size || typeof window.onstorage === 'function') {
              const own = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
              for (const k of new Set([...Object.keys(prev), ...Object.keys(next)])) {
                const o = own(prev, k) ? prev[k] : null, n = own(next, k) ? next[k] : null;
                if (o !== n && !(isLocal(k) && hasLocal(k))) dispatchEvent(new StorageEvent('storage', { key: k, oldValue: o, newValue: n, url: location.href }));
              }
              return 'live';
            }
            fill(prev);                                // not handled: keep the old data until the reload brings the new
            return 'reload';
          };

          // UI state that survives a reload: controls with an id or name (filters, search, toggles) that the person
          // changed. A control is put back only if the reload left it showing what it showed before (if the new data
          // changed it, the data wins), never if it saves into storage (its value comes from the data: putting back
          // an old one would overwrite newer data), and any write its events cause while being put back is dropped
          // and the control reverted. Filters a page keeps only in JS (no control) can't be kept across a reload.
          const controls = () => Array.from(document.querySelectorAll('input,select,textarea'))
            .filter(e => e.type !== 'file' && e.type !== 'password' && (e.id || e.name));
          const keys = () => {                         // a key shared by several controls (rows) is skipped: it's ambiguous
            const all = controls().map(e => [e, e.id ? '#' + e.id
              : 'n:' + e.name + (e.type === 'radio' || e.type === 'checkbox' ? ':' + e.value : '')]), n = {};
            for (const [, k] of all) n[k] = (n[k] || 0) + 1;
            return all.filter(([, k]) => n[k] === 1);
          };
          const read = e => (e.type === 'checkbox' || e.type === 'radio') ? { c: e.checked } : { v: e.value };
          const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
          const snap = () => { const m = {}; for (const [e, k] of keys()) m[k] = read(e); return m; };
          let initial = null;                          // right after load, before any restore
          const restore = \(restore);
          const skip = new Set((restore && Array.isArray(restore.backed)) ? restore.backed : []);
          window.__cloudsyncUIState = () => {
            const changed = {}, bk = new Set(skip);
            for (const [e, k] of keys()) {
              if (backed.has(e)) { bk.add(k); continue; }
              if (!initial || !touched.has(e) || bk.has(k) || !(k in initial)) continue;
              const now = read(e);
              if (!same(now, initial[k])) changed[k] = { was: initial[k], now };
            }
            return { scroll: [scrollX, scrollY], controls: changed, backed: Array.from(bk) };
          };
          const fire = e => { e.dispatchEvent(new Event('input', { bubbles: true })); e.dispatchEvent(new Event('change', { bubbles: true })); };
          const put = (e, v) => { if ('c' in v) e.checked = v.c; else e.value = v.v; };
          addEL.call(window, 'load', () => setTimeout(() => {
            initial = snap();
            if (!restore) return;
            for (const [e, k] of keys()) {
              const r = restore.controls && restore.controls[k];
              if (!r || !r.was || !r.now || skip.has(k) || !same(read(e), r.was)) continue;     // new data changed it: theirs wins
              if ('c' in r.now ? e.checked === r.now.c
                  : e.value === r.now.v || (e.tagName === 'SELECT' && !Array.from(e.options).some(o => o.value === r.now.v))) continue;
              const before = read(e);
              restoring = true; wrote = false;
              try {
                put(e, r.now); fire(e);
                if (wrote) { put(e, before); fire(e); skip.add(k); }            // it saves into storage: leave it to the data
                else touched.add(e);
              } finally { restoring = false; }
            }
            if (restore.scroll) requestAnimationFrame(() => scrollTo(restore.scroll[0], restore.scroll[1]));
          }, 0));
        })();
        """
    }
}

/// Breaks the WKUserContentController → handler retain cycle.
private final class AppWeakHandler: NSObject, WKScriptMessageHandler {
    weak var target: WKScriptMessageHandler?
    init(_ t: WKScriptMessageHandler) { target = t }
    func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage) {
        target?.userContentController(ucc, didReceive: message)
    }
}

/// Page zoom for Live windows (⌘+ ⌘- ⌘0), remembered per file on this Mac.
enum LiveZoom {
    private static let steps: [CGFloat] = [0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3]
    private static func key(_ path: String) -> String { "liveZoom:" + path }
    static func apply(_ web: WKWebView, path: String) {
        let z = UserDefaults.standard.double(forKey: key(path))
        web.pageZoom = z > 0 ? CGFloat(z) : 1
    }
    /// by: +1 / -1 one step, 0 back to 100 %.
    static func step(_ web: WKWebView, path: String, by: Int) {
        var z: CGFloat = 1
        if by != 0 {
            let cur = web.pageZoom
            z = by > 0 ? (steps.first { $0 > cur + 0.001 } ?? steps.last!) : (steps.last { $0 < cur - 0.001 } ?? steps.first!)
        }
        web.pageZoom = z
        UserDefaults.standard.set(Double(z), forKey: key(path))
    }
}

/// Per-person localStorage values (open tab, filters, sort) for each Live file, kept on this Mac only.
enum LiveLocalKeys {
    private static func key(_ path: String) -> String { "liveLocal:" + path }
    static func values(_ path: String) -> [String: String] {
        UserDefaults.standard.dictionary(forKey: key(path)) as? [String: String] ?? [:]
    }
    static func save(_ d: [String: String], for path: String) {
        guard d.reduce(0, { $0 + $1.key.utf8.count + $1.value.utf8.count }) < 1_000_000 else { return }
        UserDefaults.standard.set(d, forKey: key(path))
    }
}
