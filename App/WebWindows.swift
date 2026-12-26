import AppKit
import WebKit

/// The menu-bar panel, the settings window and the sign-in window, each a web view with the shared page (WindowPage).
/// Nothing runs while no window was opened; some minutes after the last one closed the web views are let go.
///
/// When the page does not start or keeps crashing, `available` is false for a while and `old` opens the menu or the
/// old window in its place, also for the click that is waiting.
@MainActor
final class WebWindows: NSObject, NSWindowDelegate, WKNavigationDelegate {
    struct App {
        var state: () -> [String: Any]
        var run: (WindowCommand, @escaping (WindowAnswer) -> Void) -> Void
        /// The app's own menu, with its top left corner there (screen coordinates). True if something was chosen.
        var menu: (NSPoint) -> Bool
        /// The old menu or window for this one.
        var old: (WindowKind, String?) -> Void
        /// A window is about to open: a good moment to look at what is only looked at now and then.
        var opening: () -> Void
    }

    static let panelSize = NSSize(width: 360, height: 484)
    static let settingsSize = NSSize(width: 880, height: 608)
    static let signInSize = NSSize(width: 440, height: 496)
    private static let tooLong = 10.0            // a page that has not drawn itself by then never will
    private static let releaseAfter = 180.0
    private static let mostCrashes = 3, crashesIn = 300.0

    private final class Show {
        let page: String?
        init(_ page: String?) { self.page = page }
    }

    private final class View {
        let kind: WindowKind
        let window: NSWindow
        let web: WKWebView
        var loading = false, ready = false, visible = false, placed = false
        var want: Show?                          // from the click until the page has drawn itself
        var page: String?                        // the settings page asked for last
        var sent = ""                            // the state that the page has
        init(_ kind: WindowKind, _ window: NSWindow, _ web: WKWebView) { self.kind = kind; self.window = window; self.web = web }
    }

    private let app: App
    private let files: URL
    private var views: [View] = []
    private weak var icon: NSStatusBarButton?
    private var panelHiddenAt = -Double.infinity
    private var outside: Any?                    // the watch for clicks in other apps, while the panel is open
    private var crashes: [Double] = []
    private var failures = 0
    private var oldUntil = 0.0
    private var closedCount = 0

    /// nil: the page is not in the app.
    init?(_ app: App, files: URL? = Bundle.main.resourceURL) {
        guard let files, WindowPage.complete(files) else { return nil }
        self.app = app
        self.files = files
        super.init()
    }

    private static var now: Double { ProcessInfo.processInfo.systemUptime }

    var available: Bool { Self.now >= oldUntil }
    var isOpen: Bool { views.contains { $0.visible || $0.want != nil } }

    // MARK: Opening and closing

    /// The click on the menu-bar icon.
    func togglePanel(under button: NSStatusBarButton?) {
        icon = button
        if let v = view(.panel), v.visible || v.want != nil { hide(v); return }
        // The click that took the focus from the panel has closed it: it must not open it again.
        guard Self.now - panelHiddenAt > 0.3 else { return }
        open(.panel)
    }

    func open(_ kind: WindowKind, page: String? = nil) {
        guard available else { app.old(kind, page); return }
        let v = view(kind) ?? make(kind)
        if page != nil { v.page = page }
        if v.visible {
            front(v)
            if let page { WindowPage.post(["type": "show", "page": page], to: v.web) }
            return
        }
        guard v.want == nil else { return }      // on its way
        let show = Show(page)
        v.want = show
        app.opening()
        if v.ready { tell(v, page: page) } else { load(v) }
        after(Self.tooLong) { [weak self, weak v] in
            guard let self, let v, v.want === show else { return }
            self.giveUp("the page did not start in \(Int(Self.tooLong)) s")
        }
    }

    /// Sends the newest state to the windows that are open.
    func push(_ state: [String: Any]) {
        guard let text = WindowPage.text(state) else { NSLog("Cloud Sync window: the state is no JSON"); return }
        for v in views where v.ready && (v.visible || v.want != nil) && v.sent != text {
            v.sent = text
            WindowPage.post(["type": "state", "state": state], to: v.web)
        }
    }

    private func view(_ kind: WindowKind) -> View? { views.first { $0.kind == kind } }

    private func after(_ seconds: Double, _ work: @escaping @MainActor () -> Void) {
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds) { MainActor.assumeIsolated { work() } }
    }

    private func load(_ v: View) {
        guard !v.loading, let url = URL(string: WindowPage.address(v.kind)) else { return }
        v.loading = true
        v.ready = false
        v.sent = ""
        v.web.load(URLRequest(url: url))
    }

    /// The state first, then what to show. The page answers "rendered".
    private func tell(_ v: View, page: String?) {
        v.sent = ""
        push(app.state())
        WindowPage.post(["type": "show", "page": page.map { $0 as Any } ?? NSNull()], to: v.web)
    }

    /// The page has drawn itself: now the window is shown, never an empty one.
    private func reveal(_ v: View) {
        guard v.want != nil else { return }
        v.want = nil
        v.visible = true
        failures = 0
        place(v)
        front(v)
        if v.kind == .panel, outside == nil {
            outside = NSEvent.addGlobalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) { [weak self] _ in
                MainActor.assumeIsolated { self?.hidePanel() }
            }
        }
    }

    private func front(_ v: View) {
        // The panel takes the keys without making Cloud Sync the active app; a window needs that to be in front.
        if v.kind != .panel { NSApp.activate(ignoringOtherApps: true) }
        if v.window.isMiniaturized { v.window.deminiaturize(nil) }
        v.window.makeKeyAndOrderFront(nil)
        v.window.makeFirstResponder(v.web)
    }

    func hidePanel() { if let v = view(.panel) { hide(v) } }

    private func hide(_ v: View) {
        guard v.visible || v.want != nil else { return }
        v.want = nil
        v.visible = false
        v.window.orderOut(nil)
        if v.kind == .panel {
            panelHiddenAt = Self.now
            if let outside { NSEvent.removeMonitor(outside) }
            outside = nil
        }
        closed()
    }

    /// Lets the web views go when nothing was opened for a while.
    private func closed() {
        closedCount += 1
        let count = closedCount
        after(Self.releaseAfter) { [weak self] in
            guard let self, count == self.closedCount, !self.isOpen else { return }
            self.letGo()
        }
    }

    private func letGo() {
        let all = views
        views = []
        if let outside { NSEvent.removeMonitor(outside) }
        outside = nil
        for v in all {
            v.want = nil
            v.visible = false
            v.window.delegate = nil
            v.web.navigationDelegate = nil
            v.web.configuration.userContentController.removeScriptMessageHandler(forName: WindowPage.handler)
            v.web.stopLoading()
            v.window.orderOut(nil)
            v.window.contentView = nil
        }
    }

    /// The new windows don't work now: the old ones for 1 minute, then 10, then an hour, also for what is open.
    private func giveUp(_ why: String) {
        let wait = [60.0, 600, 3600][min(failures, 2)]
        failures += 1
        oldUntil = Self.now + wait
        NSLog("Cloud Sync window: %@; using the menu and the old windows for %.0f min", why, wait / 60)
        let open = views.filter { $0.visible || $0.want != nil }.map { ($0.kind, $0.page) }
        letGo()
        let old = app.old
        AppDelegate.ui { for (kind, page) in open { old(kind, page) } }     // (not inside of a call from the web view)
    }

    // MARK: The windows

    private func make(_ kind: WindowKind) -> View {
        let ear = PageEar { [weak self] m in MainActor.assumeIsolated { self?.heard(m) } }
        let size = kind == .panel ? Self.panelSize : kind == .settings ? Self.settingsSize : Self.signInSize
        let web = WindowPage.webView(size: size, files: files, ear: ear)
        web.navigationDelegate = self
        web.underPageBackgroundColor = Self.background
        let rect = NSRect(origin: .zero, size: size)
        let window: NSWindow
        if kind == .panel {
            let p = KeyPanel(contentRect: rect, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: true)
            p.level = .statusBar
            p.hidesOnDeactivate = false          // (Cloud Sync is not the active app while its panel is open)
            p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient, .ignoresCycle]
            p.isOpaque = false
            p.backgroundColor = .clear
            p.hasShadow = true
            let box = NSView(frame: rect)
            box.wantsLayer = true
            box.layer?.cornerRadius = 12
            box.layer?.cornerCurve = .continuous
            box.layer?.masksToBounds = true
            box.addSubview(web)
            p.contentView = box
            window = p
        } else {
            let style: NSWindow.StyleMask = kind == .settings ? [.titled, .closable, .miniaturizable, .resizable] : [.titled, .closable]
            window = NSWindow(contentRect: rect, styleMask: style, backing: .buffered, defer: true)
            window.contentMinSize = NSSize(width: 360, height: 320)
            window.titlebarAppearsTransparent = true         // the title bar in the colour of the page
            window.backgroundColor = Self.background
            window.contentView = web
        }
        window.title = kind == .panel ? "Cloud Sync" : kind == .settings ? "Cloud Sync Settings" : "Sign in to Cloud Sync"
        window.isReleasedWhenClosed = false
        window.delegate = self
        let v = View(kind, window, web)
        views.append(v)
        return v
    }

    /// --bg of .mac in windows/ui/app.css.
    private static let background = NSColor(name: nil) { look in
        look.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? NSColor(srgbRed: 0x1e / 255, green: 0x1e / 255, blue: 0x1e / 255, alpha: 1)
            : NSColor(srgbRed: 0xf5 / 255, green: 0xf5 / 255, blue: 0xf5 / 255, alpha: 1)
    }

    private func place(_ v: View) {
        if v.kind != .panel {
            if !v.placed { v.window.center() }   // later: where the user left it (macOS brings it back from a lost screen)
            v.placed = true
            return
        }
        let screen = icon?.window?.screen ?? NSScreen.main
        guard let screen else { return }
        var at = NSRect(x: screen.visibleFrame.maxX, y: screen.visibleFrame.maxY, width: 0, height: 0)
        if let icon, let w = icon.window { at = w.convertToScreen(icon.convert(icon.bounds, to: nil)) }
        v.window.setFrame(WindowPlace.panel(under: at, on: screen.visibleFrame, size: Self.panelSize), display: true)
    }

    // MARK: The page

    private func heard(_ m: WKScriptMessage) {
        guard let v = views.first(where: { $0.web === m.webView }), m.frameInfo.isMainFrame else { return }
        guard let text = m.body as? String, let said = FromPage.parse(text) else {
            NSLog("Cloud Sync window: refused a message")
            return
        }
        switch said {
        case .ready:
            v.loading = false
            v.ready = true
            if v.want != nil || v.visible { tell(v, page: v.page) }
        case .rendered: reveal(v)
        case .close: hide(v)
        case .openSettings(let page): open(.settings, page: page)
        case .openSignIn: open(.signIn)
        case .menu:
            let f = v.window.frame
            // (Not inside of this call: a menu keeps the thread until it closes.)
            AppDelegate.ui { MainActor.assumeIsolated {
                if self.app.menu(NSPoint(x: f.maxX - 48, y: f.minY + 48)) { self.hide(v) }
            } }
        case .command(let id, let command):
            app.run(command) { [weak self, weak v] answer in
                MainActor.assumeIsolated {
                    guard let self, let v, v.ready else { return }
                    // The state with the change in it goes first, so that the page doesn't show the old one again.
                    self.push(self.app.state())
                    WindowPage.post(answer.message(id: id), to: v.web)
                }
            }
        }
    }

    /// The page stays where it is: no link, no drop of a file, no other address.
    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        guard let v = views.first(where: { $0.web === webView }), v.loading, action.targetFrame?.isMainFrame == true,
              action.request.url?.absoluteString == WindowPage.address(v.kind) else {
            NSLog("Cloud Sync window: refused to open another page")
            decisionHandler(.cancel)
            return
        }
        decisionHandler(.allow)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) { failed(webView, error) }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) { failed(webView, error) }

    private func failed(_ web: WKWebView, _ error: Error) {
        guard let v = views.first(where: { $0.web === web }), v.loading else { return }
        giveUp("the page did not load: \(error.localizedDescription)")
    }

    /// The page's process ended: the page is loaded again, in the window that is open. Again and again: the old windows.
    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        guard let v = views.first(where: { $0.web === webView }) else { return }
        v.loading = false
        v.ready = false
        v.sent = ""
        crashes = crashes.filter { Self.now - $0 < Self.crashesIn } + [Self.now]
        NSLog("Cloud Sync window: the process of the page ended (%ld in 5 minutes)", crashes.count)
        if crashes.count >= Self.mostCrashes {
            crashes = []
            giveUp("the page ended again and again")
        } else if v.visible || v.want != nil {
            load(v)
            after(Self.tooLong) { [weak self, weak v] in
                guard let self, let v, v.visible, !v.ready else { return }
                self.giveUp("the page did not come back")
            }
        }
    }

    // MARK: NSWindowDelegate

    func windowWillClose(_ notification: Notification) {
        if let v = views.first(where: { $0.window === notification.object as? NSWindow }) { hide(v) }
    }

    func windowDidResignKey(_ notification: Notification) {
        if let v = view(.panel), v.visible, v.window === notification.object as? NSWindow { hide(v) }
    }
}

/// A window without a title bar does not take the keys by itself.
private final class KeyPanel: NSPanel {
    override var canBecomeKey: Bool { true }
}
