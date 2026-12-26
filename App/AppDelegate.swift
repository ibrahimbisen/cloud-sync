import AppKit
import FileProvider
import ServiceManagement
import SwiftUI

/// Menu bar app: registers the File Provider domain, polls every 60 s, watches reachability,
/// shows status and transfer progress, edits the block list and runs "Upload to Cloud…".
final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate, NSWindowDelegate {
    private var statusItem: NSStatusItem!
    private let menu = NSMenu()
    let domain = Config.makeDomain()
    var manager: NSFileProviderManager? { NSFileProviderManager(for: domain) }
    private var store: Store?
    private let reach = Reachability()
    private let pending = PendingWatcher()
    private let uploader = Uploader()
    private var timers: [Timer] = []
    private var ticks = 0
    private var menuOpen = false
    private var domainError: String?
    private var counters: (up: Int64, down: Int64, at: TimeInterval)?
    private var speedUp: Double = 0
    private var speedDown: Double = 0
    private var blocklistWindow: NSWindow?
    private var prefsWindow: NSWindow?
    private var shareWindows: [NSWindow] = []
    private var syncRequestedAt: TimeInterval?
    private let appStartedAt = Date().timeIntervalSince1970

    // live menu parts (updated in place while the menu is open)
    private var menuSignature = ""
    private var rows: [String: ProgressRow] = [:]

    func applicationDidFinishLaunching(_ notification: Notification) {
        let me = NSRunningApplication.current
        if NSRunningApplication.runningApplications(withBundleIdentifier: Bundle.main.bundleIdentifier ?? "")
            .contains(where: { $0.processIdentifier != me.processIdentifier }) {
            NSApp.terminate(nil)                         // already running
            return
        }
        Blocklist.ensureFile()
        store = try? Store()
        DispatchQueue.global(qos: .utility).async { ZipCache.shared.purge() }   // expired folder-zip files
        Self.installMainMenu()

        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        showIcon(ActivityIcon.plain)
        statusItem.button?.toolTip = "Cloud Sync"
        menu.delegate = self
        menu.autoenablesItems = false
        setUpWindows()

        Notify.observe(Notify.changed) { [weak self] in self?.refreshSoon() }
        Notify.observe(Notify.openURL) { Self.openRequestedURL() }
        Notify.observe(Notify.reset) { [weak self] in self?.store = try? Store(); self?.refresh() }
        Notify.observe(Notify.recheck) { [weak self] in self?.reach.check() }
        Notify.observe(Notify.share) { [weak self] in self?.openShareRequest() }
        Notify.observe(Notify.keep) { [weak self] in self?.openKeepRequest() }
        Notify.observe(Notify.live) { [weak self] in self?.openLiveRequest() }
        MainActor.assumeIsolated {
            LiveDocsModel.shared.onMakeLive = { [weak self] in self?.makeLiveFromPanel() }
            LiveDocsModel.shared.reload()
        }

        reach.onChange = { [weak self] ok in self?.reachabilityChanged(ok) }
        reach.start()
        Relay.shared.start()     // the extension's way to the server if macOS blocks it from the local network
        pending.onUpdate = { [weak self] in self?.refresh() }
        pending.nameForID = { [weak self] id in self?.store?.item(id)?.name }
        // Known on the server, nothing local to upload (a folder, or a file not on this Mac), under "Keep Only in Cloud".
        // Also deleted items (a tombstone, no record): the system is still removing them here, nothing to send.
        pending.isCleanup = { [weak self] id, folder, downloaded in
            guard let st = self?.store else { return false }
            guard let r = st.item(id) else { return st.tombstoneTime(id) != nil }
            guard folder || r.isDir || !downloaded else { return false }
            return st.isInCloudOnlyFolder(r)
        }
        uploader.onChange = { [weak self] in DispatchQueue.main.async { self?.refresh() } }
        LiveTraffic.shared.onChange = { [weak self] in DispatchQueue.main.async { self?.refreshSoon() } }
        uploader.onFinish = { [weak self] in DispatchQueue.main.async { self?.signalWorkingSet() } }

        let poll = Timer(timeInterval: 60, repeats: true) { [weak self] _ in self?.pollTick() }
        let ui = Timer(timeInterval: 1, repeats: true) { [weak self] _ in self?.tick() }
        let frozen = Timer(timeInterval: 600, repeats: true) { [weak self] _ in self?.cleanFrozen() }
        for t in [poll, ui, frozen] { RunLoop.main.add(t, forMode: .common); timers.append(t) }
        DispatchQueue.main.asyncAfter(deadline: .now() + 60) { [weak self] in self?.cleanFrozen() }

        migrateAccount()
        setupDomain()
        if Config.user.isEmpty || Keychain.noPassword || Config.defaults.bool(forKey: Config.Key.authFailed) {
            Self.ui { if Config.user.isEmpty { self.openWindow(.signIn) } else { self.signIn() } }
        }
        let openAtLogin = Config.defaults.object(forKey: Config.Key.openAtLogin) as? Bool ?? true
        if openAtLogin, SMAppService.mainApp.status != .enabled { try? SMAppService.mainApp.register() }
        refresh()

        let launchedAt = Date().timeIntervalSince1970
        Updater.shared.isBusy = { [weak self] in self?.busyForUpdate() ?? false }
        Updater.shared.unsavedWork = { MainActor.assumeIsolated { !LiveDocsModel.shared.unsavedNames.isEmpty } }
        Updater.shared.uploadRunning = { [weak self] in self?.uploader.running ?? false }
        Updater.shared.syncWorking = { [weak self] in
            guard let self else { return nil }
            if self.domainError != nil { return false }          // e.g. the file service's "database is locked"
            guard self.reach.isReachable == true else { return nil }
            return Config.defaults.double(forKey: Config.Key.lastPoll) > launchedAt
        }
        Updater.shared.extensionAnswered = {
            max(Config.defaults.double(forKey: Config.Key.extensionAlive),
                Config.defaults.double(forKey: Config.Key.lastPoll)) > launchedAt
        }
        Updater.shared.start()
    }

    /// Files transfer: an update would interrupt them.
    private func busyForUpdate() -> Bool {
        // The helper stops the extension: not while it had uploads going in the last minute (a re-import, gaps between files).
        UpdatePolicy.busy(uploadToCloud: uploader.running, speed: speedUp + speedDown, ops: (store?.ops() ?? []).map(\.state),
                          uploadsBusyAt: Config.defaults.double(forKey: Config.Key.uploadsBusyAt),
                          unsavedWork: Updater.shared.unsavedWork(), signingIn: signingIn() || checkingLogin,
                          now: Date().timeIntervalSince1970)
    }

    @objc private func checkForUpdates() { Updater.shared.check(manual: true) }

    func applicationWillTerminate(_ notification: Notification) {
        Relay.shared.stop()
    }

    /// Quitting with a Live Docs window open: save its last edits first (they may still sit in the page's debounce),
    /// for at most 3 s. Uses Task.sleep for the cap: while termination is pending the run loop is in a modal mode.
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard MainActor.assumeIsolated({ LiveDocsModel.shared.hasWindows }) else { return .terminateNow }
        var replied = false
        // Changes the server has not taken by then (no connection, a save still going) are not dropped without a
        // word: until 4.5.18 the app quit on them. The person chooses; "Don't Quit" leaves the windows as they are.
        let reply = { @MainActor in
            guard !replied else { return }
            replied = true
            NSApp.reply(toApplicationShouldTerminate: LiveUnsaved.drop(LiveDocsModel.shared.unsavedNames, quitting: true))
        }
        Task { @MainActor in await LiveDocsModel.shared.flushAll(); reply() }
        Task { @MainActor in try? await Task.sleep(nanoseconds: 3_000_000_000); reply() }
        return .terminateLater
    }

    /// The app has no menu bar of its own (menu bar extra), but key equivalents still go through NSApp.mainMenu:
    /// without an Edit menu, ⌘C/⌘V/⌘X/⌘A/⌘Z never reach a Live Docs page or any text field.
    static func installMainMenu() {
        let main = NSMenu()
        func sub(_ title: String, _ items: [NSMenuItem]) {
            let m = NSMenu(title: title)
            for i in items { m.addItem(i) }
            let holder = NSMenuItem(title: title, action: nil, keyEquivalent: "")
            holder.submenu = m
            main.addItem(holder)
        }
        func item(_ title: String, _ sel: String, _ key: String, _ mods: NSEvent.ModifierFlags = .command) -> NSMenuItem {
            let i = NSMenuItem(title: title, action: Selector(sel), keyEquivalent: key)   // nil target: first responder
            i.keyEquivalentModifierMask = mods
            return i
        }
        sub("Cloud Sync", [])                    // no ⌘H: without a Dock icon, hidden windows would be hard to get back
        sub("File", [item("Close Window", "performClose:", "w")])
        sub("Edit", [item("Undo", "undo:", "z"), item("Redo", "redo:", "z", [.command, .shift]), .separator(),
                     item("Cut", "cut:", "x"), item("Copy", "copy:", "c"), item("Paste", "paste:", "v"),
                     item("Paste and Match Style", "pasteAsPlainText:", "v", [.command, .option, .shift]),
                     item("Delete", "delete:", ""), item("Select All", "selectAll:", "a")])
        let zoomIn2 = item("Zoom In", "liveZoomIn:", "=")            // ⌘= as well as ⌘+ (same key, no Shift)
        zoomIn2.isHidden = true; zoomIn2.allowsKeyEquivalentWhenHidden = true
        sub("View", [item("Reload Page", "liveReloadPage:", "r", [.command, .shift]), .separator(),
                     item("Actual Size", "liveActualSize:", "0"), item("Zoom In", "liveZoomIn:", "+"), zoomIn2,
                     item("Zoom Out", "liveZoomOut:", "-")])
        NSApp.mainMenu = main
    }

    // MARK: - Domain and sync

    private var settingUpDomain = false       // one setupDomain at a time (menu opens can call it again)

    private func setupDomain() {
        guard Config.hasContainer else { domainError = "App Group container unavailable"; return }
        guard !settingUpDomain else { return }
        settingUpDomain = true
        // A true first run (no item in the database, so nothing to lose and nothing to resync) adds the domain at once;
        // only a database with items is worth the slow retries against a short or empty list.
        let firstRun = (store?.itemCount() ?? 0) == 0
        lookUpDomain(triesLeft: firstRun ? 1 : Self.domainLookups) { domains, error in
            if let error { self.domainError = error.localizedDescription; self.settingUpDomain = false; return }
            let existing = domains.first(where: { $0.identifier == self.domain.identifier })
            if let existing, !existing.supportsSyncingTrash {
                self.domainError = nil
                self.settingUpDomain = false
                self.signalWorkingSet()
                return
            }
            if existing == nil, domains.isEmpty {
                // Empty after every try: fileproviderd restarting also answers that. Not taken for "missing": add()
                // says. It fails if the domain is there (nothing is touched then) and succeeds only when it was
                // missing, and then the old database goes (renamed, never deleted) before anything uses the new domain.
                NSLog("Cloud Sync: macOS lists no domain at all after %ld lookups: asking to add ours; the database is left alone unless that succeeds", Self.domainLookups)
                NSFileProviderManager.add(self.domain) { error in
                    DispatchQueue.main.async {
                        if let error {
                            NSLog("Cloud Sync: domain not added (%@): taken as there already, database kept", error.localizedDescription)
                            self.domainError = nil
                            self.settingUpDomain = false
                            self.refresh()
                            return
                        }
                        // Apple's header: add() on an identifier that exists "will update the display name ... and
                        // succeed"; it fails (NSFileWriteFileExistsError) only if the new domain's folder is already on
                        // disk. So a success does not prove the domain was missing. A domain that was missing gets a
                        // new, empty folder; one that was there (the list was short) has its folder with the files
                        // (placeholders included). Backed up only if that folder can be read and is empty.
                        self.domainFolderState { state in
                            if state == .empty {
                                NSLog("Cloud Sync: domain was missing (its new folder is empty): database renamed to a backup, starting empty")
                                self.startOver()
                            } else {
                                NSLog("Cloud Sync: domain was probably there already (its folder is %@): database kept",
                                      state == .populated ? "not empty" : "not readable")
                            }
                            self.domainError = nil
                            self.settingUpDomain = false
                            self.refresh()
                        }
                    }
                }
                return
            }
            // Fresh domain: start from an empty database (the old one is renamed to a backup, never deleted).
            NSLog("Cloud Sync: %@", existing != nil
                  ? "domain has the old settings (trash syncing): moving the database to a backup and adding it again"
                  : "domain missing in \(Self.domainLookups) lookups (\(domains.count) other domain(s)): moving the database to a backup and adding it")
            guard self.startOver() else {
                self.domainError = "The old database could not be moved to a backup; the domain was not added."
                self.settingUpDomain = false
                self.refresh()
                return
            }
            NSFileProviderManager.add(self.domain) { error in
                DispatchQueue.main.async {
                    self.domainError = error?.localizedDescription
                    self.settingUpDomain = false
                    self.refresh()
                }
            }
        }
    }

    /// Closes the database, moves it away (Store.wipe: a backup, or deleted if it has no items) and opens an empty
    /// one. False, with the old database still in place and reopened, if that failed.
    @discardableResult
    private func startOver() -> Bool {
        store = nil
        let moved = Store.wipe()
        if !moved { NSLog("Cloud Sync: the database could not be moved to a backup; it stays in use") }
        store = try? Store()
        if moved { Notify.post(Notify.reset) }
        return moved
    }

    private enum FolderState { case empty, populated, unknown }

    /// Whether the domain's folder in ~/Library/CloudStorage has anything in it (hidden files ignored).
    private func domainFolderState(_ done: @escaping (FolderState) -> Void) {
        guard let manager else { done(.unknown); return }
        manager.getUserVisibleURL(for: .rootContainer) { root, _ in
            var state = FolderState.unknown
            if let root {
                let scoped = root.startAccessingSecurityScopedResource()
                if let names = try? FileManager.default.contentsOfDirectory(atPath: root.path) {
                    state = names.contains { !$0.hasPrefix(".") } ? .populated : .empty
                }
                if scoped { root.stopAccessingSecurityScopedResource() }
            }
            DispatchQueue.main.async { done(state) }
        }
    }

    /// macOS's domain lists, on the main queue. A list without our domain is asked for again (`domainLookups` times
    /// in all, `domainLookupGaps` apart, about a minute): right after login or while fileproviderd restarts it can come
    /// back short, or empty, for a while, and a missing domain means starting over with an empty database.
    static let domainLookups = 5, domainLookupGaps: [Double] = [5, 10, 15, 30]

    private func lookUpDomain(triesLeft: Int, _ done: @escaping ([NSFileProviderDomain], Error?) -> Void) {
        NSFileProviderManager.getDomainsWithCompletionHandler { domains, error in
            DispatchQueue.main.async {
                let found = domains.contains { $0.identifier == self.domain.identifier }
                guard error == nil, !found, triesLeft > 1 else { done(domains, error); return }
                let gap = Self.domainLookupGaps[min(Self.domainLookups - triesLeft, Self.domainLookupGaps.count - 1)]
                NSLog("Cloud Sync: domain not in macOS's list (%ld other domain(s)); asking again in %.0f s",
                      domains.count, gap)
                DispatchQueue.main.asyncAfter(deadline: .now() + gap) {
                    self.lookUpDomain(triesLeft: triesLeft - 1, done)
                }
            }
        }
    }

    /// What macOS answered to the last request for a server check (nil = accepted). A refusal (domain gone, file
    /// service switched off in System Settings) used to vanish: Sync Now did nothing and said nothing.
    private var signalError: String?

    func signalWorkingSet() {
        guard let manager else { setSignalError("macOS has no Cloud Sync folder (domain missing)"); return }
        manager.signalEnumerator(for: .workingSet) { [weak self] error in
            DispatchQueue.main.async { self?.setSignalError(error?.localizedDescription) }
        }
    }

    private func setSignalError(_ text: String?) {
        guard signalError != text else { return }
        signalError = text
        if let text { NSLog("Cloud Sync: macOS refused the server-check request: %@", text) }
        refresh()
    }

    private let frozenCleanup = FrozenCleanup()
    private var cleaningFrozen = false

    /// Block-listed items gone from this Mac (FrozenCleanup): a minute after launch, then every 10 minutes.
    /// The app does it: only it can look at the files (the extension's sandbox can't).
    private func cleanFrozen() {
        guard !cleaningFrozen, reach.isReachable == true, let manager else { return }
        cleaningFrozen = true
        let cleanup = frozenCleanup
        let pendingItems = pending.items           // the menu's last look at the pending set
        manager.getUserVisibleURL(for: .rootContainer) { root, _ in
            Task.detached(priority: .utility) {
                var report: FrozenCleanup.Report?
                if let root, let st = try? Store() {
                    let scoped = root.startAccessingSecurityScopedResource()
                    report = await cleanup.run(store: st, root: root, pending: pendingItems)
                    if scoped { root.stopAccessingSecurityScopedResource() }
                }
                DispatchQueue.main.async {
                    self.cleaningFrozen = false
                    guard let report, report.changed else { return }
                    NSLog("Cloud Sync: block list cleanup: %@", report.description)
                    self.backlog.recount()
                    self.signalWorkingSet()
                    self.refresh()
                }
            }
        }
    }

    private func pollTick() {
        // blocklist.txt edited outside "Blocked Files…" (by hand or a script): apply it the same way.
        let sig = BlocklistStore.shared.current.signature
        if let last = blocklistSig, last != sig { blocklistChanged() } else { blocklistSig = sig }
        // Also while the app's own status check says "offline": the extension judges the server itself (its checks use
        // WebDAV, not only status.php), and a status.php that a proxy or a captive page answers wrongly kept every
        // server check away for good. A real outage costs one quick failed request a minute.
        signalWorkingSet()
        pending.refresh(manager)
        if reach.isReachable == true { confirmAccount() }     // a sign-in saved offline: see confirmAccount
    }
    private var blocklistSig: String?

    private func reachabilityChanged(_ ok: Bool) {
        if ok {
            // Back online: retry everything that failed with "server unreachable" now, not after the system's backoff.
            manager?.signalErrorResolved(NSFileProviderError(.serverUnreachable)) { _ in }
            signalWorkingSet()
            confirmAccount()
        }
        refresh()
    }

    /// A sign-in saved while the server was unreachable is checked once the server answers (back online, and each
    /// minute until then: see pollTick). The rules and the pause after a refused login are in AccountConfirm.
    private func confirmAccount() { accountConfirm.check() }
    private lazy var accountConfirm = AccountConfirm(.init(
        mark: { Config.defaults.string(forKey: Config.Key.idUnconfirmed) },
        setMark: { mark in
            if let mark { Config.defaults.set(mark, forKey: Config.Key.idUnconfirmed) }
            else { Config.defaults.removeObject(forKey: Config.Key.idUnconfirmed) }
        },
        user: { Config.user },
        userID: { Config.userID },
        password: { Keychain.password() },
        whoami: { user, password in try await WebDAV.whoami(user: user, password: password) },
        onMain: { work in Self.ui(work) },
        correct: { [unowned self] id in
            NSLog("Cloud Sync: the server's user ID for this login is not the one saved offline; corrected")
            Config.defaults.set(id, forKey: Config.Key.userID)
            self.manager?.signalErrorResolved(NSFileProviderError(.notAuthenticated)) { _ in }
            self.manager?.signalErrorResolved(NSFileProviderError(.serverUnreachable)) { _ in }
            self.signalWorkingSet()
            self.refresh()
        },
        otherAccount: { [unowned self] user, id, password in self.finishSignIn(user: user, id: id, password: password) }))

    @objc private func syncNow() {
        syncRequestedAt = Date().timeIntervalSince1970
        // The extension's check ignores its minimum gap (10 s, 60 s, 90 s while files transfer) for this request.
        Config.defaults.set(syncRequestedAt, forKey: Config.Key.syncNowAt)
        refresh()
        // Asked at once, not after the status check: one slow status.php answer (8 s) used to cancel the whole
        // request. The extension has its own reachability check and says "offline" itself.
        signalWorkingSet()
        reach.check { [weak self] ok in
            guard let self else { return }
            guard ok else { self.syncRequestedAt = nil; self.refresh(); return }
            self.manager?.signalErrorResolved(NSFileProviderError(.serverUnreachable)) { _ in }
            self.signalWorkingSet()
        }
        pending.refresh(manager)
    }

    // MARK: - Status

    private var shownIcon = ""

    private func showIcon(_ name: String) {
        guard name != shownIcon, let button = statusItem?.button else { return }
        let i = NSImage(systemSymbolName: name, accessibilityDescription: ActivityIcon.label(name))
        i?.isTemplate = true
        button.image = i
        shownIcon = name
    }

    private var iconUp = ActivityIcon.Side(), iconDown = ActivityIcon.Side()
    private var iconMoving = false               // an arrow shows: look every second, so that it goes in time

    /// The menu-bar icon: the menu's state, and the directions in which files move. Bytes: the extension's counters
    /// and what this app itself sends and gets ("Upload to Cloud", Live Docs). Nothing is read for it alone.
    private func updateIcon(_ s: Snapshot, stored: (up: Int64, down: Int64)?) {
        let now = Date().timeIntervalSince1970
        let live = LiveTraffic.shared.now
        func rowAt(_ ops: [OpRecord], own: Bool) -> Double? { own ? now : ops.map(\.updated).max() }
        let up = iconUp.update(rowAt: rowAt(s.uploads, own: uploader.sending.count > 0 || live.sending > 0),
                               bytes: stored.map { $0.up + uploader.bytesSent + live.sent }, now: now)
        let down = iconDown.update(rowAt: rowAt(s.downloads, own: live.getting > 0),
                                   bytes: stored.map { $0.down + live.got }, now: now)
        iconMoving = up || down
        showIcon(ActivityIcon.symbol(base: s.icon, up: up, down: down))
    }

    /// Every second while the menu is open, something transfers or the icon shows an arrow; otherwise every 3 s.
    private func tick() {
        ticks += 1
        let busy = speedUp + speedDown > 0 || uploader.running || transferring || iconMoving
        if menuOpen || busy || ticks % 3 == 0 || windowsOpen { refresh() }
    }

    private var refreshPending = false

    /// Coalesces bursts of change notifications (e.g. 500 files dropped in) to at most 4 refreshes a second.
    private func refreshSoon() {
        guard !refreshPending else { return }
        refreshPending = true
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) { self.refreshPending = false; self.refresh() }
    }

    private func refresh() {
        if store == nil || store?.isReplaced == true { store = try? Store() }
        // The extension just saw the server fail: confirm now instead of waiting for the next scheduled check.
        if reach.isReachable == true, ReachCache.get(okMaxAge: 0, failMaxAge: 10) == false { reach.check() }
        // Both 0: the counters could not be read (or the database is new). Not a start for the icon's count.
        let stored = store?.byteCounters()
        if let c = stored {
            let up = c.up + uploader.bytesSent
            let now = Date().timeIntervalSince1970
            if let l = counters, now - l.at > 0.2 {
                let dt = now - l.at
                let u = Double(max(0, up - l.up)) / dt
                let d = Double(max(0, c.down - l.down)) / dt
                speedUp = u == 0 ? 0 : speedUp * 0.3 + u * 0.7
                speedDown = d == 0 ? 0 : speedDown * 0.3 + d * 0.7
            }
            counters = (up, c.down, now)
        }
        let snap = snapshot()
        transferring = !snap.transfers.isEmpty
        updateIcon(snap, stored: stored.flatMap { $0.up + $0.down > 0 ? $0 : nil })
        statusItem?.button?.toolTip = "Cloud Sync: " + snap.title
        if menuOpen { updateMenu(snap) }
        if windowsOpen { MainActor.assumeIsolated { windows?.push(WindowState.make(windowFacts(snap))) } }
    }

    /// Everything the menu shows, computed once per refresh.
    private struct Snapshot {
        var title = ""
        var subtitle = ""
        var tone = MenuHeader.Tone.ok
        var icon = ActivityIcon.plain            // plain also while files only wait: updateIcon adds the arrows
        var uploads: [OpRecord] = []
        var downloads: [OpRecord] = []
        var pendingItems: [(name: String, waiting: Bool)] = []
        var usb = false
        var summary: String?
        var transfers = TransferSummary()
        var held = 0                             // gone from the server, here until the user agrees (RemovalQuestion)
        var fileCount: Int { uploads.count + downloads.count + pendingItems.count + (usb ? 1 : 0) }
    }

    private var transferring = false
    private var meterUp = TransferMeter(), meterDown = TransferMeter()
    private var systemUp: Progress?, systemDown: Progress?
    private let backlog = PinnedBacklog()            // pinned files on the Mac and still to come (the system's total misses most)
    private let pump = DownloadPump()                // asks macOS for the missing pinned files, sweeps the zip cache
    private var lastPinnedLeft = 0
    private var lastTransfers: TransferSummary?

    /// Overall progress of everything transferring now. Runs on every refresh, also while the menu is closed.
    private func transferSummary(_ s: Snapshot, waiting: Int) -> TransferSummary {
        let now = Date().timeIntervalSince1970
        if systemUp == nil, let m = manager {
            systemUp = m.globalProgress(for: .uploading)
            systemDown = m.globalProgress(for: .downloading)
        }
        func system(_ p: Progress?) -> (done: Int, total: Int)? {
            guard let p, !p.isFinished, let total = p.fileTotalCount, total > 0 else { return nil }
            return (p.fileCompletedCount ?? 0, total)
        }
        func partial(_ ops: [OpRecord]) -> Double {
            ops.reduce(0) { $0 + ($1.total > 0 ? min(1, Double($1.done) / Double($1.total)) : 0) }
        }
        let c = store?.fileCounters() ?? (up: 0, down: 0)
        let down = system(systemDown)
        // Recount (if the database changed) every 3 s while pinned files are missing, every 15 s while downloading,
        // otherwise every 30 s, and right after a pin from this app.
        let pinned = backlog.value
        let left = pinned?.left ?? 0
        backlog.refresh(maxAge: left > 0 ? 3 : (!s.downloads.isEmpty || down != nil ? 15 : 30))
        // Missing pinned files: ask macOS for them (cached ones first). Just finished: sweep the cache now.
        if left > 0 || pump.cacheLeft > 0 || lastPinnedLeft > 0 { pump.tick(manager, force: left == 0 && lastPinnedLeft > 0) }
        lastPinnedLeft = left
        var t = TransferSummary()
        t.up = meterUp.update(counter: c.up, active: s.uploads.count, partial: partial(s.uploads), waiting: waiting,
                              system: system(systemUp), now: now)
        t.down = meterDown.update(counter: c.down, active: s.downloads.count, partial: partial(s.downloads), waiting: 0,
                                  system: down, pinned: pinned, ready: pump.ready, now: now)
        if uploader.running, uploader.total > 0 {                // "Upload to Cloud" sends files itself: add them
            let n = uploader.counts, sending = uploader.sending
            var u = t.up ?? TransferMeter.Side()
            let done = n.sent + n.existing
            u.done += done; u.active += sending.count; u.total += max(uploader.total - n.failed, done + sending.count)
            u.progress = min(Double(u.total), u.progress + Double(done) + sending.partial)
            t.up = u
        }
        t = t.holding(lastTransfers)
        lastTransfers = t
        return t
    }

    private var opOrder: [String: Int] = [:]
    private var opNext = 0

    /// Files keep their place in the list while they transfer (the database returns the last changed first).
    private func inOrder(_ ops: [OpRecord]) -> [OpRecord] {
        for o in ops.reversed() where opOrder[o.id] == nil { opOrder[o.id] = opNext; opNext += 1 }
        if opOrder.count > 2000 { let live = Set(ops.map(\.id)); opOrder = opOrder.filter { live.contains($0.key) } }
        return ops.sorted { (opOrder[$0.id] ?? 0) < (opOrder[$1.id] ?? 0) }
    }

    private func snapshot() -> Snapshot {
        if let t = testSnapshot { return t }
        var s = Snapshot()
        let ops = store?.ops() ?? []
        s.uploads = inOrder(ops.filter { $0.state == "active" && $0.kind == "upload" })
        s.downloads = inOrder(ops.filter { $0.state == "active" && $0.kind == "download" })
        s.transfers = transferSummary(s, waiting: ops.filter { $0.state == "waiting" && $0.kind == "upload" }.count)
        let opNames = Set(ops.map(\.name))
        s.pendingItems = ops.filter { $0.state == "waiting" }.map { ($0.name, true) }
            + ops.filter { $0.state == "active" && $0.kind != "upload" && $0.kind != "download" }.map { ($0.name, false) }
            + pending.names.filter { !opNames.contains($0) }.map { ($0, false) }
        s.held = store?.approvedRemovals == nil ? store?.heldCount() ?? 0 : 0      // (answered: gone at the next check)
        s.usb = uploader.running
        s.summary = uploader.running ? nil : uploader.summary
        let count = ops.count + pending.names.filter { !opNames.contains($0) }.count + (uploader.running ? uploader.remaining : 0)
        let authFailed = Config.user.isEmpty || Keychain.noPassword || Config.defaults.bool(forKey: Config.Key.authFailed)
        let active = ops.contains { $0.state == "active" } || uploader.running
        let skipped = store?.skippedCount() ?? 0
        let lastPoll = Config.defaults.double(forKey: Config.Key.lastPoll)
        let checked = lastPoll > 0 ? "Checked " + DateFormatter.localizedString(
            from: Date(timeIntervalSince1970: lastPoll), dateStyle: .none, timeStyle: .short) : "Not checked yet"
        let skippedText = skipped > 0 ? " · \(skipped) skipped by block list" : ""

        // "Sync Now": spin until the extension finished checking the server (at least ~1 s, at most 15 s)
        if let t = syncRequestedAt {
            let now = Date().timeIntervalSince1970
            if (lastPoll > t && now - t > 1.2) || now - t > 15 { syncRequestedAt = nil }
        }
        let ups = s.uploads.count + (uploader.running ? max(uploader.remaining, 1) : 0)
        let downs = max(s.downloads.count, s.transfers.down?.left ?? 0)       // pinned: every file still to come
        let pinnedLeft = backlog.left, cacheLeft = pump.cacheLeft
        func files(_ n: Int) -> String { "\(TransferSummary.n(n)) file\(n == 1 ? "" : "s")" }

        if let e = domainError {
            s.title = "Something went wrong"; s.subtitle = e; s.tone = .error; s.icon = "exclamationmark.icloud"
        } else if let e = signalError {
            s.title = "macOS does not answer Cloud Sync"; s.subtitle = e; s.tone = .error; s.icon = "exclamationmark.icloud"
        } else if authFailed {
            s.title = "Sign in needed"; s.subtitle = "Choose Sign In…"; s.tone = .error; s.icon = "exclamationmark.icloud"
        } else if LocalNetwork.recentlyBlocked {
            s.title = "Local Network blocked"
            s.subtitle = "Turn on Cloud Sync in Privacy & Security → Local Network"
            s.tone = .error; s.icon = "exclamationmark.icloud"
        } else if reach.isReachable == false {
            s.title = "Offline"
            s.subtitle = count > 0 ? "\(count) change\(count == 1 ? "" : "s") will upload when the server is back" : "Server unreachable"
            s.tone = .offline; s.icon = "icloud.slash"
        } else if active {
            // Files still to come that nothing is fetching right now (macOS starts no downloads while it is busy
            // with the uploads of a re-import): "waiting", not "downloading 123,243" next to 0 KB/s.
            if ups > 0 && downs > 0 && s.downloads.isEmpty {
                s.title = "Uploading \(files(ups)), \(TransferSummary.n(downs)) waiting to download"
            } else if ups > 0 && downs > 0 { s.title = "Uploading \(files(ups)), downloading \(TransferSummary.n(downs))" }
            else if downs > 0 { s.title = "Downloading \(files(downs))" }
            else if ups > 0 { s.title = "Uploading \(files(ups))" }
            else { s.title = "Syncing \(count) item\(count == 1 ? "" : "s")" }
            s.subtitle = "↑ \(Self.rate(speedUp))   ↓ \(Self.rate(speedDown))"
            s.tone = .busy; s.icon = ActivityIcon.working
        } else if syncRequestedAt != nil {
            s.title = "Checking for changes…"; s.subtitle = "cloud.bisencloud.com"; s.tone = .busy; s.icon = ActivityIcon.working
        } else if s.held > 0 {
            s.title = RemovalQuestion.status(s.held); s.subtitle = "Kept on this Mac until you decide"
            s.tone = .error; s.icon = "exclamationmark.icloud"
        } else if count > 0 {
            s.title = "\(count) item\(count == 1 ? "" : "s") waiting"; s.subtitle = checked + skippedText
            s.tone = .busy
        } else if let d = s.transfers.down, d.left > 0, d.stalled {
            // "Always Keep on This Mac" files missing and macOS isn't taking any: say so, never "Up to date".
            s.title = "Waiting for macOS to download \(files(d.left))"
            s.subtitle = d.ready > 0 ? "\(TransferSummary.n(d.ready)) getting ready in the download cache" : checked
            s.tone = .busy
        } else if let d = s.transfers.down, d.left > 0 {
            s.title = "Downloading \(files(d.left))"
            s.subtitle = d.ready > 0 ? "\(TransferSummary.n(d.ready)) getting ready in the download cache" : checked
            s.tone = .busy
        } else if s.transfers.total > s.transfers.done {
            s.title = "Getting files ready…"; s.subtitle = checked; s.tone = .busy
        } else if pinnedLeft > 0 {
            s.title = "Waiting for macOS to download \(files(pinnedLeft))"; s.subtitle = checked
            s.tone = .busy
        } else if cacheLeft > 0 {
            s.title = "Finishing downloads…"; s.subtitle = "Clearing the download cache"
            s.tone = .busy
        } else if reach.isReachable == nil {
            s.title = "Connecting…"; s.subtitle = "cloud.bisencloud.com"; s.tone = .offline
        } else if (lastPoll > 0 ? Date().timeIntervalSince1970 - lastPoll : Date().timeIntervalSince1970 - appStartedAt) > 600 {
            // Reachable, nothing transfers, and no server check finished for 10 minutes (the app asks every minute):
            // "Up to date" would be a lie. Sync Now asks again.
            s.title = "Not checking the server"; s.subtitle = checked + " · choose Sync Now"; s.tone = .busy; s.icon = "exclamationmark.icloud"
        } else if pending.cleanupCount > 0 {
            // "Keep Only in Cloud" still emptying folders on this Mac: nothing to sync, so not "waiting".
            let n = pending.cleanupCount
            s.title = "Up to date"; s.subtitle = "Removing \(n) item\(n == 1 ? "" : "s") from this Mac"; s.tone = .ok
        } else {
            s.title = "Up to date"; s.subtitle = checked + skippedText; s.tone = .ok
        }
        if !Config.remoteRoot.isEmpty { s.subtitle += " · \(Config.remoteRoot)" }
        return s
    }

    // MARK: - The panel, settings and sign-in windows (WebWindows.swift)
    //
    // They show the numbers of `snapshot` and call the same actions as the menu. The menu stays: it opens with a right
    // click and with "More" in the panel, and takes over when the page can't be shown.
    // `defaults write com.ibrahimbisen.cloudsync oldMenu -bool YES` (then start the app again): only the old menu and windows.

    private var windows: WebWindows?                 // nil: the old menu and windows only
    private var commands: WindowCommands?
    /// The panel and the settings are what the user sees now (not the old menu alone): they ask about held removals.
    private var windowsAsk: Bool { MainActor.assumeIsolated { windows?.available ?? false } }
    private var windowsOpen: Bool { MainActor.assumeIsolated { windows?.isOpen ?? false } }

    private func setUpWindows() {
        let commands = WindowCommands(.init(
            manager: { [weak self] in self?.manager },
            store: { [weak self] in self?.store },
            signIn: { [weak self] in self?.signIn() },
            syncNow: { [weak self] in self?.syncNow() },
            setUpDomain: { [weak self] in self?.setupDomain() },
            checkServer: { [weak self] in self?.signalWorkingSet() },
            blocklistChanged: { [weak self] in self?.blocklistChanged() },
            heldRemovals: { [weak self] in self?.store?.heldRemovals()?.json },
            approveRemovals: { [weak self] token in
                guard let self, let store = self.store, store.approveRemovals(token: token) else { return false }
                self.syncNow()
                return true
            }))
        self.commands = commands
        if !UserDefaults.standard.bool(forKey: "oldMenu") {
            windows = MainActor.assumeIsolated {
                WebWindows(.init(
                    state: { [weak self] in self.map { WindowState.make($0.windowFacts($0.snapshot())) } ?? [:] },
                    run: { commands.run($0, $1) },
                    menu: { [weak self] in self?.menu.popUp(positioning: nil, at: $0, in: nil) ?? false },
                    old: { [weak self] in self?.openOld($0, page: $1) },
                    opening: { [weak self] in self?.windowOpens() }))
            }
        }
        guard windows != nil else { statusItem.menu = menu; return }
        statusItem.button?.target = self
        statusItem.button?.action = #selector(iconClicked)
        statusItem.button?.sendAction(on: [.leftMouseUp, .rightMouseUp])
    }

    @objc private func iconClicked() {
        let e = NSApp.currentEvent
        if e?.type == .rightMouseUp || e?.modifierFlags.contains(.control) == true {
            MainActor.assumeIsolated { windows?.hidePanel() }
            openMenu()
        } else {
            MainActor.assumeIsolated { windows?.togglePanel(under: statusItem.button) }
        }
    }

    /// The menu under the icon. With a menu of its own the icon would open it at every click, so it has it only now.
    private func openMenu() {
        statusItem.menu = menu
        statusItem.button?.performClick(nil)         // returns when the menu has closed
        if windows != nil { statusItem.menu = nil }
    }

    private func openWindow(_ kind: WindowKind, page: String? = nil) {
        MainActor.assumeIsolated { if let windows { windows.open(kind, page: page) } else { openOld(kind, page: page) } }
    }

    private func openOld(_ kind: WindowKind, page: String?) {
        switch kind {
        case .panel: openMenu()
        case .settings: if page == "blocked" { showBlocklist() } else { showPreferences() }
        case .signIn: signIn()
        }
    }

    @objc private func openSettings() { openWindow(.settings) }
    @objc private func openBlockedFiles() { openWindow(.settings, page: "blocked") }

    /// As when the menu opens.
    private func windowOpens() {
        if domainError != nil { setupDomain() }
        pending.refresh(manager)
        commands?.lookUpFolder { [weak self] in self?.refresh() }
        MainActor.assumeIsolated { LiveDocsModel.shared.reload() }   // for "More"
    }

    private func windowFacts(_ s: Snapshot) -> WindowFacts {
        var f = WindowFacts()
        f.title = s.title
        f.subtitle = s.subtitle
        switch s.tone {
        case .ok: f.tone = .ok
        case .busy: f.tone = .busy
        case .offline: f.tone = .offline
        case .error: f.tone = .error
        }
        f.warns = s.icon == "exclamationmark.icloud"
        f.checking = syncRequestedAt != nil
        f.reachable = reach.isReachable
        f.user = Config.user
        f.server = Config.realHost
        f.version = "\(Updater.current)"
        f.folder = commands?.folder
        f.signInNeeded = Keychain.noPassword || Config.defaults.bool(forKey: Config.Key.authFailed)
        f.signingIn = checkingLogin
        f.held = s.held
        f.domainError = domainError
        f.signalError = signalError
        f.localNetworkBlocked = LocalNetwork.recentlyBlocked
        f.quotaFullAt = Config.defaults.double(forKey: Config.Key.quotaFullAt)
        f.lastPoll = Config.defaults.double(forKey: Config.Key.lastPoll)
        f.uploads = s.uploads
        f.downloads = s.downloads
        f.ops = store?.ops() ?? []
        f.pendingNames = pending.names
        f.transfers = s.transfers
        f.speedUp = speedUp
        f.speedDown = speedDown
        if s.usb { f.sending = (uploader.current, min(uploader.bytesSent, uploader.bytesTotal), uploader.bytesTotal) }
        f.notice = s.summary
        f.history = store?.history(limit: 50) ?? []
        f.notices = store?.notices() ?? []
        f.openAtLogin = SMAppService.mainApp.status == .enabled
        f.offlineNames = Config.offlineNames
        f.filesAtOnce = Config.maxTransfers
        f.blocked = Blocklist.load()
        let relayed = Config.defaults.bool(forKey: Config.Key.relayActive)
        f.connection = relayed ? "Through Cloud Sync (Local Network workaround)" : f.localNetworkBlocked ? "Local Network blocked" : "Direct"
        f.path = { [store] id in store?.relPath(of: id) }
        return f
    }

    // MARK: - Menu

    private let header = MenuHeader.Model()

    func menuWillOpen(_ m: NSMenu) {
        if m === liveSubmenu { liveSubmenuOpen = true }
        guard m === menu else { return }        // submenus have their own delegate calls
        if domainError != nil { setupDomain() }   // a startup hiccup must not stick until the next launch
        pending.refresh(manager)
        menuSignature = ""
        menuOpen = false                         // this build may replace the static part; later ones (while open) don't
        updateMenu(snapshot())
        menuOpen = true
        MainActor.assumeIsolated { LiveDocsModel.shared.reload() }   // the Live Docs submenu fills in for next time
    }

    func menuDidClose(_ m: NSMenu) {
        if m === liveSubmenu { liveSubmenuOpen = false }
        if m === menu { menuOpen = false; liveSubmenuOpen = false }
    }

    private var liveSubmenuOpen = false      // while it's open the menu's shape stays put (rows only update in place)

    /// Rebuilds the menu when its shape changes; otherwise only updates texts and progress bars.
    private func updateMenu(_ s: Snapshot) {
        let files = filesOpen
            ? [s.uploads.prefix(Self.shownFiles).map(\.id).joined(separator: ","), s.downloads.prefix(Self.shownFiles).map(\.id).joined(separator: ","),
               s.pendingItems.prefix(8).map(\.name).joined(separator: "|"), String(s.pendingItems.count),
               String(s.uploads.isEmpty), String(s.downloads.isEmpty)] : ["closed"]
        let sig = (files + [String(s.transfers.lines.count), String(s.fileCount == 0), s.usb ? "usb" : "", s.summary ?? "", Config.user])
            .joined(separator: "#")
        if sig != menuSignature && !liveSubmenuOpen {
            menuSignature = sig
            build(s)
        }
        header.title = s.title
        header.subtitle = s.subtitle
        header.tone = s.tone
        updateRows(s)
    }

    private func action(_ title: String, _ symbol: String, _ sel: Selector, _ key: String = "") {
        let item = NSMenuItem(title: title, action: sel, keyEquivalent: key)
        item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        item.target = self
        menu.addItem(item)
    }

    /// "Live Docs" → every live doc (mine, then shared with me), plus Show All and Make Live.
    private func liveDocsSubmenu() {
        let item = NSMenuItem(title: "Live Docs", action: nil, keyEquivalent: "")
        item.image = NSImage(systemSymbolName: "bolt.horizontal.circle", accessibilityDescription: nil)
        let sub = NSMenu()
        sub.delegate = self                      // filled in menuNeedsUpdate, right before it opens
        liveSubmenu = sub
        item.submenu = sub
        menu.addItem(item)
        fillLiveDocs(sub)
    }

    private weak var liveSubmenu: NSMenu?

    func menuNeedsUpdate(_ m: NSMenu) {
        if m === liveSubmenu { fillLiveDocs(m) }
    }

    /// "Live Docs" → every live doc (mine, then shared with me), Pin to Menu, Show All and Make Live.
    private func fillLiveDocs(_ sub: NSMenu) {
        sub.removeAllItems()
        let (mine, shared) = MainActor.assumeIsolated { (LiveDocsModel.shared.mine, LiveDocsModel.shared.shared) }
        func add(_ docs: [LiveDocInfo], _ heading: String) {
            guard !docs.isEmpty else { return }
            sub.addItem(NSMenuItem.sectionHeader(title: heading))
            for d in docs.prefix(15) {
                let i = NSMenuItem(title: d.name, action: #selector(openLiveDocItem(_:)), keyEquivalent: "")
                i.target = self
                i.representedObject = d.path
                i.toolTip = d.path
                sub.addItem(i)
            }
        }
        add(mine, "Mine")
        add(shared, "Shared with me")
        if mine.isEmpty && shared.isEmpty {
            let none = NSMenuItem(title: "No live docs yet", action: nil, keyEquivalent: "")
            none.isEnabled = false
            sub.addItem(none)
        } else {
            sub.addItem(.separator())
            let pinItem = NSMenuItem(title: "Pin to Menu", action: nil, keyEquivalent: "")
            pinItem.image = NSImage(systemSymbolName: "pin", accessibilityDescription: nil)
            let pinMenu = NSMenu()
            let pinned = Set(MainActor.assumeIsolated { LiveDocsModel.shared.pinned })
            for d in (mine + shared).prefix(30) {
                let i = NSMenuItem(title: d.name, action: #selector(togglePinItem(_:)), keyEquivalent: "")
                i.target = self
                i.representedObject = d.path
                i.state = pinned.contains(d.path) ? .on : .off
                pinMenu.addItem(i)
            }
            pinItem.submenu = pinMenu
            sub.addItem(pinItem)
        }
        sub.addItem(.separator())
        let all = NSMenuItem(title: "Show All…", action: #selector(showLiveDocs), keyEquivalent: "l")
        all.target = self
        sub.addItem(all)
        let make = NSMenuItem(title: "Make Live from HTML…", action: #selector(makeLiveMenu), keyEquivalent: "")
        make.target = self
        sub.addItem(make)
    }

    @objc private func openLiveDocItem(_ sender: NSMenuItem) {
        guard let path = sender.representedObject as? String else { return }
        MainActor.assumeIsolated { LiveDocsModel.shared.open(path: path) }
    }

    @objc private func makeLiveMenu() { makeLiveFromPanel() }

    /// Pinned live docs: one click from the main menu.
    private func pinnedLiveDocs() {
        let docs = MainActor.assumeIsolated { LiveDocsModel.shared.pinnedDocs }
        for d in docs {
            let i = NSMenuItem(title: d.name, action: #selector(openLiveDocItem(_:)), keyEquivalent: "")
            i.target = self
            i.representedObject = d.path
            i.image = NSImage(systemSymbolName: "bolt.horizontal.circle.fill", accessibilityDescription: nil)?
                .withSymbolConfiguration(.init(paletteColors: [.systemOrange]))
            i.toolTip = d.path
            menu.addItem(i)
        }
    }

    @objc private func togglePinItem(_ sender: NSMenuItem) {
        guard let path = sender.representedObject as? String else { return }
        MainActor.assumeIsolated { LiveDocsModel.shared.togglePin(path) }
        menuSignature = ""; staticSignature = ""
    }

    private func view(_ v: NSView) {
        let item = NSMenuItem()
        item.view = v
        if let i = insertAt { menu.insertItem(item, at: i); insertAt = i + 1 } else { menu.addItem(item) }
    }

    private func row(_ key: String, small: Bool) {
        let r = ProgressRow(small: small)
        rows[key] = r
        view(r)
    }

    /// Rebuilds only the status rows at the top while transfers change; the buttons and the Live Docs
    /// submenu below stay the same objects, so an open submenu doesn't flicker or close during uploads.
    private func build(_ s: Snapshot) {
        let staticSig = [s.usb ? "usb" : "", Config.user, windowsAsk ? "" : String(s.held),
                         MainActor.assumeIsolated { LiveDocsModel.shared.pinnedDocs.map(\.path).joined(separator: "|") }].joined(separator: "#")
        // Replacing the static part closes an open Live Docs submenu (and setupDomain/uploads change it while you
        // browse): while the menu is open it stays as it is, except the Upload/Cancel row, which flips in place.
        // The next open rebuilds it (menuWillOpen clears the signature).
        let hasStatic = menu.items.contains(where: { $0.tag == Self.staticTag })
        if !hasStatic || (staticSig != staticSignature && !menuOpen) {
            staticSignature = staticSig
            menu.removeAllItems()
            buildStatic(s)
        } else if staticSig != staticSignature, let up = menu.items.first(where: { $0.tag == Self.staticTag && $0.representedObject as? String == "usb" }) {
            setUploadItem(up, usb: s.usb)
        }
        // The header, the overall bar and "Show files" stay the same views while the files below change, so a click
        // on "Show files" is never lost to a rebuild.
        let lines = s.transfers.lines.count
        let topSig = "\(lines)#\(s.fileCount == 0)"
        if topSig != topSignature || !menu.items.contains(where: { $0.tag == Self.topTag }) {
            topSignature = topSig
            while let first = menu.items.first, first.tag != Self.staticTag { menu.removeItem(first) }
            insertAt = 0                         // view() now inserts at the top, above the static part
            let h = NSHostingView(rootView: MenuHeader(model: header))
            h.frame = NSRect(x: 0, y: 0, width: 320, height: 58)
            view(h)
            overall = lines > 0 ? OverallRow(lines: lines) : nil
            if let overall { view(overall) }
            disclosure = s.fileCount > 0 ? DisclosureRow { [weak self] in self?.toggleFiles() } : nil
            if let disclosure { view(disclosure) }
            for item in menu.items[..<(insertAt ?? 0)] { item.tag = Self.topTag }
        }
        while let i = menu.items.firstIndex(where: { $0.tag != Self.topTag && $0.tag != Self.staticTag }) { menu.removeItem(at: i) }
        insertAt = menu.items.filter { $0.tag == Self.topTag }.count
        rows = [:]
        if filesOpen { buildFiles(s) }
        if let sum = s.summary { view(ListRow(text: sum, detail: "", badge: "Badge-local")) }
        for n in store?.notices() ?? [] {
            let row = ListRow(text: "\(n.name): \(n.error ?? "")", detail: "", badge: nil)
            row.toolTip = n.error
            view(row)
        }
        insertAt = nil
    }

    private func buildFiles(_ s: Snapshot) {
        if s.usb { row("usb", small: false) }
        for (key, ops) in [("up", s.uploads), ("down", s.downloads)] where !ops.isEmpty {
            row(key, small: false)
            for o in ops.prefix(Self.shownFiles) { row("op:" + o.id, small: true) }
        }
        for p in s.pendingItems.prefix(8) {
            view(ListRow(text: p.name, detail: p.waiting ? "waiting" : "", badge: p.waiting ? "Badge-cloud" : "Badge-partial"))
        }
        if s.pendingItems.count > 8 { view(ListRow(text: "+\(s.pendingItems.count - 8) more", detail: "", badge: nil)) }
    }

    private static let topTag = 9_002
    private static let shownFiles = 5            // per direction, when the list is open
    private var topSignature = ""
    private var overall: OverallRow?
    private var disclosure: DisclosureRow?

    /// The per-file list under "Show files" (closed unless opened before; remembered on this Mac).
    private var filesOpen: Bool {
        get { UserDefaults.standard.bool(forKey: "menuFilesOpen") }
        set { UserDefaults.standard.set(newValue, forKey: "menuFilesOpen") }
    }

    private var testSnapshot: Snapshot?

    /// --menu-test: builds the menu with sample transfers and clicks "Show files". Returns the rows above the buttons:
    /// closed, opened, with other files, closed again, idle.
    func testMenu() -> [String] {
        let saved = filesOpen
        defer { filesOpen = saved; testSnapshot = nil }
        filesOpen = false
        func op(_ kind: String, _ n: Int) -> OpRecord {
            OpRecord(id: "\(kind):\(n)", name: "\(kind)\(n)", kind: kind, state: "active", done: 5, total: 10, error: nil, updated: 0)
        }
        func sample(_ from: Int) -> Snapshot {
            var s = Snapshot()
            s.uploads = (from..<from + 8).map { op("upload", $0) }
            s.downloads = [op("download", from)]
            s.transfers.up = .init(done: from, active: 8, total: 30, progress: Double(from) + 4)
            s.transfers.down = .init(done: 0, active: 1, total: 1, progress: 0.5)
            return s
        }
        func shape() -> String {
            menu.items.prefix { $0.tag != Self.staticTag }.map { i in
                i.view.map { String(describing: type(of: $0)).replacingOccurrences(of: "NSHostingView<MenuHeader>", with: "Header") } ?? "item"
            }.joined(separator: " ")
        }
        func click() {
            guard let d = disclosure, let e = NSEvent.mouseEvent(with: .leftMouseUp, location: .zero, modifierFlags: [], timestamp: 0,
                windowNumber: 0, context: nil, eventNumber: 0, clickCount: 1, pressure: 0) else { return }
            d.mouseUp(with: e)
        }
        var out: [String] = []
        testSnapshot = sample(0); updateMenu(snapshot()); out.append(shape())
        menuOpen = true
        let before = disclosure
        click(); out.append(shape())
        testSnapshot = sample(3); updateMenu(snapshot()); out.append(shape() + (disclosure === before ? "" : " (REPLACED)"))
        click(); out.append(shape())
        testSnapshot = Snapshot(); updateMenu(snapshot()); out.append(shape())
        return out
    }

    private func toggleFiles() {
        filesOpen.toggle()
        updateMenu(snapshot())
    }

    private var insertAt: Int?

    private static let staticTag = 9_001
    private var staticSignature = ""

    private func buildStatic(_ s: Snapshot) {
        let start = menu.items.count
        menu.addItem(.separator())
        // (Only when the menu stands alone: the panel and the settings ask the same.)
        if s.held > 0, !windowsAsk { action(RemovalQuestion.menuTitle(s.held), "exclamationmark.triangle", #selector(reviewRemovals)) }
        let sync = NSMenuItem(title: "Sync Now", action: #selector(syncNow), keyEquivalent: "r")   // ⌘R still works
        sync.target = self
        sync.view = MenuButtonRow(title: "Sync Now", shortcut: "⌘R") { [weak self] in self?.syncNow() }
        menu.addItem(sync)
        let up = NSMenuItem()
        up.representedObject = "usb"
        up.target = self
        setUploadItem(up, usb: s.usb)
        menu.addItem(up)
        action("Open Cloud Sync Folder", "folder", #selector(openFolder), "o")
        pinnedLiveDocs()
        liveDocsSubmenu()
        menu.addItem(.separator())
        action("Blocked Files…", "nosign", windows == nil ? #selector(showBlocklist) : #selector(openBlockedFiles), "b")
        action("Settings…", "gearshape", windows == nil ? #selector(showPreferences) : #selector(openSettings), ",")
        if windows != nil { action("History and Old Settings…", "clock", #selector(showPreferences)) }
        action("Check for Updates…", "arrow.down.circle", #selector(checkForUpdates))
        action(Config.user.isEmpty ? "Sign In…" : "Account: \(Config.user)…", "person.crop.circle", #selector(signInAction))
        menu.addItem(.separator())
        let version = NSMenuItem(title: "Cloud Sync \(Updater.current)",
                                 action: nil, keyEquivalent: "")
        version.isEnabled = false
        menu.addItem(version)
        action("Quit Cloud Sync", "power", #selector(quit), "q")
        for item in menu.items[start...] { item.tag = Self.staticTag }
    }

    private func setUploadItem(_ i: NSMenuItem, usb: Bool) {
        i.title = usb ? "Cancel Upload" : "Upload to Cloud…"
        i.action = usb ? #selector(cancelUpload) : #selector(uploadToCloud)
        i.keyEquivalent = usb ? "" : "u"
        i.image = NSImage(systemSymbolName: usb ? "xmark.circle" : "icloud.and.arrow.up", accessibilityDescription: nil)
    }

    private func updateRows(_ s: Snapshot) {
        overall?.update(s.transfers)
        disclosure?.update(open: filesOpen, count: s.fileCount)
        func section(_ key: String, _ ops: [OpRecord], verb: String, speed: Double) {
            guard let r = rows[key], !ops.isEmpty else { return }
            let done = ops.reduce(Int64(0)) { $0 + $1.done }, total = ops.reduce(Int64(0)) { $0 + $1.total }
            let f = total > 0 ? Double(done) / Double(total) : nil
            r.update(title: "\(verb) \(ops.count) file\(ops.count == 1 ? "" : "s")",
                     detail: "\(Self.bytes(done)) of \(Self.bytes(total))" + (speed > 0 ? " · \(Self.rate(speed))" : ""),
                     fraction: f)
            for o in ops.prefix(Self.shownFiles) {
                rows["op:" + o.id]?.update(title: o.name,
                                           detail: o.total > 0 ? "\(Int(min(1, Double(o.done) / Double(o.total)) * 100))%" : "",
                                           fraction: o.total > 0 ? Double(o.done) / Double(o.total) : nil)
            }
        }
        section("up", s.uploads, verb: "Uploading", speed: speedUp)
        section("down", s.downloads, verb: "Downloading", speed: speedDown)
        if let r = rows["usb"] {
            let total = uploader.bytesTotal
            let sent = min(uploader.bytesSent, total)
            r.update(title: "Upload to Cloud: \(min(uploader.finished + 1, max(uploader.total, 1))) of \(uploader.total) · \(uploader.current)",
                     detail: total > 0 ? "\(Self.bytes(sent)) of \(Self.bytes(total))" : "Preparing…",
                     fraction: total > 0 ? Double(sent) / Double(total) : nil)
        }
    }

    private static func bytes(_ n: Int64) -> String { ByteCountFormatter.string(fromByteCount: n, countStyle: .file) }

    private static func rate(_ bps: Double) -> String {
        bps <= 0 ? "0 KB/s" : ByteCountFormatter.string(fromByteCount: Int64(bps), countStyle: .file) + "/s"
    }

    // MARK: - Actions

    @objc private func quit() { NSApp.terminate(nil) }

    @objc private func cancelUpload() { uploader.cancel() }

    @objc private func openFolder() { Self.openFolder(manager) }

    /// The user-visible URL is security scoped: the sandboxed app must start access before handing it to Finder.
    static func openFolder(_ manager: NSFileProviderManager?, done: (() -> Void)? = nil) {
        manager?.getUserVisibleURL(for: .rootContainer) { url, _ in
            DispatchQueue.main.async {
                guard let url else { done?(); return }
                let scoped = url.startAccessingSecurityScopedResource()
                NSWorkspace.shared.open(url)
                DispatchQueue.main.asyncAfter(deadline: .now() + 5) {
                    if scoped { url.stopAccessingSecurityScopedResource() }
                    done?()
                }
            }
        }
    }

    private static func openRequestedURL() {
        guard let s = Config.defaults.string(forKey: Config.Key.openURL), let url = URL(string: s) else { return }
        Config.defaults.removeObject(forKey: Config.Key.openURL)
        NSWorkspace.shared.open(url)
    }

    @objc private func showPreferences() {
        if prefsWindow == nil {
            func pane<V: View>(_ title: String, _ symbol: String, _ view: V) -> NSTabViewItem {
                let host = NSHostingController(rootView: view)
                host.sizingOptions = .preferredContentSize
                let item = NSTabViewItem(viewController: host)
                item.label = title
                item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: title)
                return item
            }
            let tabs = NSTabViewController()
            tabs.tabStyle = .toolbar
            tabs.canPropagateSelectedChildViewControllerTitle = false
            tabs.addTabViewItem(pane("General", "gearshape",
                                     GeneralPane(onOfflineNamesChange: { [weak self] in self?.signalWorkingSet() })))
            tabs.addTabViewItem(pane("Account", "person.crop.circle",
                                     AccountPane(onSignIn: { [weak self] in self?.signIn() })))
            tabs.addTabViewItem(pane("Blocked Files", "nosign",
                                     BlocklistView(onChange: { [weak self] in self?.blocklistChanged() })))
            tabs.addTabViewItem(pane("History", "clock", HistoryPane()))
            let w = NSWindow(contentViewController: tabs)
            w.title = "Cloud Sync Settings"
            w.styleMask = [.titled, .closable]
            w.toolbarStyle = .preference
            w.isReleasedWhenClosed = false
            w.delegate = self
            w.center()
            prefsWindow = w
        }
        NSApp.activate(ignoringOtherApps: true)
        prefsWindow?.makeKeyAndOrderFront(nil)
    }

    /// Finder → "Keep on This Mac for…": ask for the number of days, then pin until then.
    private func openKeepRequest() {
        guard let req = Config.defaults.dictionary(forKey: Config.Key.keepRequest),
              let ids = req["ids"] as? [String], !ids.isEmpty else { return }
        Config.defaults.removeObject(forKey: Config.Key.keepRequest)
        let names = req["names"] as? [String] ?? []
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 80, height: 24))
        field.stringValue = "7"
        field.formatter = { let f = NumberFormatter(); f.minimum = 1; f.maximum = 3650; f.allowsFloats = false; return f }()
        let alert = NSAlert()
        alert.messageText = "Keep on This Mac for how many days?"
        alert.informativeText = (names.count == 1 ? "“\(names[0])”" : "\(ids.count) items")
            + " will download now and go back to cloud only after that."
        alert.accessoryView = field
        alert.addButton(withTitle: "Keep")
        alert.addButton(withTitle: "Cancel")
        alert.window.initialFirstResponder = field
        NSApp.activate(ignoringOtherApps: true)
        guard alert.runModal() == .alertFirstButtonReturn, let days = Int(field.stringValue), days > 0,
              let store = store ?? (try? Store()) else { return }
        let until = Date().addingTimeInterval(Double(days) * 86400).timeIntervalSince1970
        do {
            try store.setKeep(ids, pinned: true, until: until)
        } catch {
            // Nothing was kept: say so, instead of a history line for something that did not happen.
            let failed = NSAlert()
            failed.messageText = "Could not keep the items on this Mac"
            failed.informativeText = "Cloud Sync's database could not be written (\(error)). Nothing was changed. Try again."
            failed.runModal()
            return
        }
        backlog.recount()
        for n in names { store.addHistory(kind: "keep", name: "\(n) (\(days) day\(days == 1 ? "" : "s"))", error: nil) }
        signalWorkingSet()
        Notify.post(Notify.changed)
    }

    @objc private func reviewRemovals() {
        if let store, RemovalQuestion.ask(store) { syncNow() }
        refresh()
    }

    @objc private func showBlocklist() {
        if blocklistWindow == nil {
            let view = BlocklistView(onChange: { [weak self] in self?.blocklistChanged() })
            let w = NSWindow(contentViewController: NSHostingController(rootView: view))
            w.title = "Blocked Files"
            w.styleMask = [.titled, .closable]
            w.isReleasedWhenClosed = false
            w.delegate = self
            w.center()
            blocklistWindow = w
        }
        NSApp.activate(ignoringOtherApps: true)
        blocklistWindow?.makeKeyAndOrderFront(nil)
    }

    func windowWillClose(_ notification: Notification) {
        guard let w = notification.object as? NSWindow else { return }
        DispatchQueue.main.async {                                   // free the SwiftUI views
            if w === self.blocklistWindow { self.blocklistWindow = nil }
            if w === self.prefsWindow { self.prefsWindow = nil }
            self.shareWindows.removeAll { $0 === w }
        }
    }

    // MARK: - Sharing (Finder → "Share…")

    /// Clean window: no visible title bar, content sized to fit.
    @MainActor static func shareWindow(_ model: ShareModel) -> NSWindow {
        let host = NSHostingController(rootView: ShareView(m: model))
        host.sizingOptions = [.preferredContentSize]
        let w = NSWindow(contentViewController: host)
        w.title = "Share “\(model.name)”"
        w.styleMask = [.titled, .closable, .fullSizeContentView]
        w.titleVisibility = .hidden
        w.titlebarAppearsTransparent = true
        w.isMovableByWindowBackground = true
        return w
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        if urls.contains(where: { $0.scheme == "cloudsync" && $0.host == "share" }) { openShareRequest() }
        if urls.contains(where: { $0.scheme == "cloudsync" && $0.host == "keep" }) { openKeepRequest() }
        if urls.contains(where: { $0.scheme == "cloudsync" && $0.host == "settings" }) { openSettings() }
        if urls.contains(where: { $0.scheme == "cloudsync" && $0.host == "live" }) { openLiveRequest() }
        let files = urls.filter(\.isFileURL)
        let live = files.filter { $0.pathExtension.lowercased() == LiveAPI.ext }
        for f in live { openLiveFile(f) }                       // double-clicked .live file → editor, not upload
        let rest = files.filter { $0.pathExtension.lowercased() != LiveAPI.ext }
        if !rest.isEmpty { openFiles(rest) }
    }

    // MARK: - Live Docs

    @objc private func showLiveDocs() {
        MainActor.assumeIsolated { LiveDocsModel.shared.showList() }
    }

    /// Finder → "Make Live Doc" / "Open Live Doc".
    private func openLiveRequest() {
        guard let r = Config.defaults.dictionary(forKey: Config.Key.liveRequest) as? [String: String],
              let path = r["path"] else { return }
        Config.defaults.removeObject(forKey: Config.Key.liveRequest)
        MainActor.assumeIsolated {
            if r["mode"] == "convert" { LiveDocsModel.shared.convert(htmlPath: path) }
            else { LiveDocsModel.shared.open(path: path) }
        }
    }

    private func openLiveFile(_ url: URL) {
        serverPath(of: url) { path in
            MainActor.assumeIsolated {
                if let path { LiveDocsModel.shared.open(path: path) }
                else { self.alert("“\(url.lastPathComponent)” is not in the Cloud Sync folder. Live Docs must be on your Nextcloud.") }
            }
        }
    }

    private func makeLiveFromPanel() {
        manager?.getUserVisibleURL(for: .rootContainer) { root, _ in
            Self.ui {
                let scoped = root?.startAccessingSecurityScopedResource() ?? false
                MainActor.assumeIsolated {
                    LiveDocsModel.shared.chooseHTML(root: root) { url, done in
                        self.serverPath(of: url) { p in Self.ui { MainActor.assumeIsolated { done(p) } } }
                    }
                }
                if scoped { root?.stopAccessingSecurityScopedResource() }
            }
        }
    }

    /// Server path ("/a/b.live") of a file in the Cloud Sync folder; nil if it is elsewhere. Calls back on main.
    private func serverPath(of url: URL, _ done: @escaping (String?) -> Void) {
        NSFileProviderManager.getIdentifierForUserVisibleFile(at: url) { id, domainID, _ in
            Self.ui {
                guard let id, domainID?.rawValue == Config.domainID,
                      let rel = (self.store ?? (try? Store()))?.relPath(of: id.rawValue), !rel.isEmpty else { done(nil); return }
                let root = Config.remoteRoot
                done(root.isEmpty ? "/" + rel : root + "/" + rel)
            }
        }
    }

    private func openShareRequest() {
        guard let r = Config.defaults.dictionary(forKey: Config.Key.shareRequest) as? [String: String],
              let path = r["path"], let name = r["name"], let id = r["id"] else { return }
        Config.defaults.removeObject(forKey: Config.Key.shareRequest)
        let w = MainActor.assumeIsolated {      // always called on the main thread
            Self.shareWindow(ShareModel(path: path, name: name, isDir: r["dir"] == "1", fileID: id))
        }
        w.isReleasedWhenClosed = false
        w.delegate = self
        w.center()
        shareWindows.append(w)
        NSApp.activate(ignoringOtherApps: true)
        w.makeKeyAndOrderFront(nil)
    }

    private func blocklistChanged() {
        blocklistSig = BlocklistStore.shared.current.signature
        // Re-offer excluded local items (some may be allowed now) and re-scan the server.
        manager?.signalErrorResolved(NSFileProviderError(.excludedFromSync)) { _ in }
        signalWorkingSet()
        DispatchQueue.main.asyncAfter(deadline: .now() + 3) { self.refresh() }
    }

    // MARK: - Sign in

    @objc private func signInAction() { signIn() }

    /// Installs from before the sign-in window: keep the account of the stored password.
    private func migrateAccount() {
        guard Config.defaults.string(forKey: Config.Key.user) == nil, let legacy = Keychain.legacyAccount else { return }
        Config.defaults.set(legacy, forKey: Config.Key.user)
    }

    /// The sign-in window: username + app password (also rendered by `--signin-preview`).
    static func makeSignInAlert(user: String, message: String?) -> (NSAlert, NSTextField, NSSecureTextField) {
        let alert = NSAlert()
        alert.messageText = "Sign in to Nextcloud"
        alert.informativeText = (message.map { $0 + "\n\n" } ?? "")
            + "Use your \(Config.realHost) username and an app password.\n"
            + "Create one in Nextcloud: Settings → Security → Devices & sessions."
        let name = NSTextField(frame: NSRect(x: 0, y: 32, width: 300, height: 24))
        name.placeholderString = "Username"
        name.stringValue = user
        let pw = NSSecureTextField(frame: NSRect(x: 0, y: 0, width: 300, height: 24))
        pw.placeholderString = "App password"
        let box = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 56))
        box.addSubview(name)
        box.addSubview(pw)
        name.nextKeyView = pw
        pw.nextKeyView = name
        alert.accessoryView = box
        alert.addButton(withTitle: "Sign In")
        alert.addButton(withTitle: "Cancel")
        alert.window.initialFirstResponder = user.isEmpty ? name : pw
        return (alert, name, pw)
    }

    /// Someone typed something into the sign-in window, or the server is being asked about it. (An open window that nobody
    /// touches does not count: it opens by itself while signed out.)
    private var signingIn: () -> Bool = { false }
    private var checkingLogin = false

    private func signIn(message: String? = nil, user: String? = nil) {
        NSApp.activate(ignoringOtherApps: true)
        let (alert, nameField, pwField) = Self.makeSignInAlert(user: user ?? Config.user, message: message)
        let shown = nameField.stringValue
        signingIn = { !pwField.stringValue.isEmpty || nameField.stringValue != shown }
        defer { signingIn = { false } }
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        let name = nameField.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        let pw = pwField.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, !pw.isEmpty else { signIn(message: "Enter your username and an app password.", user: name); return }
        checkingLogin = true
        refresh()
        Task.detached {
            var id = name, result = 0                        // 0 ok, 1 wrong, 2 unreachable
            do { id = try await WebDAV.whoami(user: name, password: pw) }
            catch DAVError.unauthorized { result = 1 }
            catch DAVError.forbidden { result = 1 }         // it answered, and said no: not "unreachable"
            catch { result = 2 }
            Self.ui {
                self.checkingLogin = false
                if result == 1 { self.signIn(message: "The server rejected that username or app password.", user: name); return }
                var id = id
                if result == 2 {
                    // The server did not say who this is: `id` is only the typed login name (see AccountChange).
                    let first = Config.user.isEmpty
                    switch AccountChange.resolve(oldUser: Config.user, oldID: Config.userID, typed: name, serverID: nil) {
                    case .use(let kept): id = kept
                    case .refuse:
                        self.alert("The server is unreachable, so Cloud Sync cannot tell whether \(name) is the account that is signed in now (\(Config.user)). Nothing was changed. Try again when you are online.")
                        return
                    }
                    // Checked with the server as soon as it answers (confirmAccount).
                    self.accountConfirm.savedOffline(first: first)
                } else {
                    self.accountConfirm.savedOnline()
                }
                self.finishSignIn(user: name, id: id, password: pw)
                if result == 2 { self.alert("Saved. The server is unreachable right now; Cloud Sync will sign in when it is back.") }
            }
        }
    }

    /// Stores the account. Another account than before starts over with an empty Cloud Sync folder.
    private func finishSignIn(user: String, id: String, password: String) {
        let old = Config.user, oldID = Config.userID
        let switching = AccountChange.isSwitch(oldUser: old, oldID: oldID, newID: id)
        // The user ID first, before the login name and the password: the extension and the open windows work for
        // the account they began with and refuse every request once the ID is another one (WebDAV.makeRequest). In
        // any other order a request could go out with the new login while the old ID is still read.
        // A database from before 4.5.18 has no account written down: it gets the old one now, so an extension that
        // starts in the next moment does not take it for the new account's.
        if switching { store?.adoptAccount(current: oldID) }
        Config.defaults.set(id, forKey: Config.Key.userID)
        if old != user { Keychain.delete() }                 // the password is stored under the login name
        Config.defaults.set(user, forKey: Config.Key.user)
        let st = Keychain.setPassword(password)
        guard st == errSecSuccess else {
            // Put the old login back: a changed user ID with the old folder and database would look like "no switch"
            // on the next try and serve the old account's files to the new one.
            Config.defaults.set(old, forKey: Config.Key.user)
            Config.defaults.set(oldID, forKey: Config.Key.userID)
            alert("Could not save the password to the Keychain (error \(st)). Sign in again\(old.isEmpty ? "" : " (the saved password of \(old) may be gone)").")
            refresh()
            return
        }
        Config.defaults.set(false, forKey: Config.Key.authFailed)
        if switching { resetForNewAccount(oldUser: old, oldID: oldID); return }
        manager?.signalErrorResolved(NSFileProviderError(.notAuthenticated)) { _ in }
        signalWorkingSet()
        refresh()
    }

    private func resetForNewAccount(oldUser: String, oldID: String) {
        uploader.cancel()
        NSFileProviderManager.remove(domain, mode: .preserveDirtyUserData) { preserved, error in
            DispatchQueue.main.async {
                // The switch is undone: the old login is put back so it agrees with the folder and database that stay.
                // Its password is already gone (the Keychain holds the new one, or nothing), so signing in is needed.
                func abort(_ why: String) {
                    Config.defaults.set(oldUser, forKey: Config.Key.user)
                    Config.defaults.set(oldID, forKey: Config.Key.userID)
                    Config.defaults.set(true, forKey: Config.Key.authFailed)
                    self.alert("\(why) The sign-in was not applied, and the old account's password is no longer saved: sign in again to the old account (\(oldUser)), or try the new one again.")
                    self.refresh()
                }
                if let error {
                    NSLog("Cloud Sync: old account's folder not removed (%@), database kept", error.localizedDescription)
                    abort("The previous account's Cloud Sync folder could not be removed (\(error.localizedDescription)).")
                    return
                }
                self.store = nil
                guard Store.wipe() else {
                    // The folder is gone but the old database could not be moved: it must not serve the new account.
                    // The domain is added again, so the old account has its (now empty) folder with its database.
                    NSLog("Cloud Sync: account switch aborted: the old database could not be moved to a backup")
                    self.store = try? Store()
                    NSFileProviderManager.add(self.domain) { error in
                        DispatchQueue.main.async {
                            self.domainError = error?.localizedDescription
                            abort("The previous account's database could not be moved to a backup.")
                        }
                    }
                    return
                }
                Config.remoteRoot = ""
                self.store = try? Store()
                NSFileProviderManager.add(self.domain) { error in
                    DispatchQueue.main.async {
                        self.domainError = error?.localizedDescription
                        Notify.post(Notify.reset)
                        self.signalWorkingSet()
                        self.refresh()
                        if let preserved { self.alert("Unsynced files of the previous account were kept in \(preserved.path).") }
                    }
                }
            }
        }
    }

    /// Runs UI work on the main run loop, outside GCD, so modal panels don't stall DispatchQueue.main.
    static func ui(_ block: @escaping () -> Void) {
        RunLoop.main.perform(inModes: [.default]) { block() }
        CFRunLoopWakeUp(CFRunLoopGetMain())
    }

    private func alert(_ text: String) {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.messageText = "Cloud Sync"
        a.informativeText = text
        a.runModal()
    }

    // MARK: - Upload to Cloud (e.g. from a USB drive)

    private var openedURLs: [URL] = []

    /// Folders or files opened with Cloud Sync (dropped on it, or `open -a /Applications/CloudSync.app …`) are
    /// uploaded. After `CloudSync --upload-to <folder>` they go there without asking; otherwise the panel asks.
    private func openFiles(_ urls: [URL]) {
        openedURLs += urls
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(startOpenedUpload), object: nil)
        perform(#selector(startOpenedUpload), with: nil, afterDelay: 1)   // they may arrive in several batches
    }

    @objc private func startOpenedUpload() {
        let urls = openedURLs
        guard !urls.isEmpty else { return }
        // An upload is running: keep the dropped files and ask again in 5 s (they were thrown away before, silently).
        guard !uploader.running else {
            perform(#selector(startOpenedUpload), with: nil, afterDelay: 5)
            return
        }
        openedURLs = []
        guard !uploadNeedsSignIn() else { return }
        let req = Config.defaults.dictionary(forKey: Config.Key.uploadRequest)
        Config.defaults.removeObject(forKey: Config.Key.uploadRequest)
        if let req, let at = req["at"] as? Double, Date().timeIntervalSince1970 - at < 300, let dest = req["dest"] as? String {
            uploader.start(sources: urls, destRel: dest)
            refresh()
        } else {
            manager?.getUserVisibleURL(for: .rootContainer) { root, _ in
                Self.ui { self.chooseDestination(sources: urls, root: root) }
            }
        }
    }

    /// "Upload to Cloud" sends the files itself, so it needs a login and a password at once (else every file fails with 401).
    private func uploadNeedsSignIn() -> Bool {
        guard Config.user.isEmpty || Keychain.noPassword || Config.defaults.bool(forKey: Config.Key.authFailed) else { return false }
        alert("Sign in first (menu: Sign In…), then upload.")
        return true
    }

    @objc private func uploadToCloud() {
        guard !uploader.running, !uploadNeedsSignIn() else { return }
        NSApp.activate(ignoringOtherApps: true)
        let src = NSOpenPanel()
        src.canChooseFiles = true
        src.canChooseDirectories = true
        src.allowsMultipleSelection = true
        src.message = "Choose files or folders to upload (for example from a USB drive). They go straight to the server; nothing is copied to this Mac."
        src.prompt = "Next"
        guard src.runModal() == .OK, !src.urls.isEmpty else { return }
        let sources = src.urls
        manager?.getUserVisibleURL(for: .rootContainer) { root, _ in
            Self.ui { self.chooseDestination(sources: sources, root: root) }
        }
    }

    private func chooseDestination(sources: [URL], root: URL?) {
        guard let root else { alert("The Cloud Sync folder is not ready yet."); return }
        let scoped = root.startAccessingSecurityScopedResource()
        defer { if scoped { root.stopAccessingSecurityScopedResource() } }
        NSApp.activate(ignoringOtherApps: true)
        let dst = NSOpenPanel()
        dst.canChooseFiles = false
        dst.canChooseDirectories = true
        dst.canCreateDirectories = true
        dst.allowsMultipleSelection = false
        dst.directoryURL = root
        dst.message = "Choose the destination folder in Cloud Sync."
        dst.prompt = "Upload Here"
        guard dst.runModal() == .OK, let d = dst.url else { return }
        NSFileProviderManager.getIdentifierForUserVisibleFile(at: d) { id, domainID, _ in
            Self.ui {
                var rel: String?
                if let id, domainID?.rawValue == Config.domainID { rel = self.store?.relPath(of: id.rawValue) }
                if rel == nil { rel = Self.relativePath(d, under: root) }
                guard let destRel = rel else { self.alert("Choose a folder inside Cloud Sync."); return }
                self.uploader.start(sources: sources, destRel: destRel)
                self.refresh()
            }
        }
    }

    private static func relativePath(_ url: URL, under root: URL) -> String? {
        let a = url.standardizedFileURL.resolvingSymlinksInPath().pathComponents
        let b = root.standardizedFileURL.resolvingSymlinksInPath().pathComponents
        guard a.count >= b.count, Array(a.prefix(b.count)) == b else { return nil }
        return a.dropFirst(b.count).joined(separator: "/")
    }
}

/// One menu row: title, detail on the right, progress bar below.
final class ProgressRow: NSView {
    private let title = NSTextField(labelWithString: "")
    private let detail = NSTextField(labelWithString: "")
    private let bar = NSProgressIndicator()

    init(small: Bool) {
        let width: CGFloat = 320, height: CGFloat = small ? 32 : 40, indent: CGFloat = small ? 30 : 14
        super.init(frame: NSRect(x: 0, y: 0, width: width, height: height))
        title.font = small ? .systemFont(ofSize: 12) : .systemFont(ofSize: 13, weight: .semibold)
        title.textColor = small ? .secondaryLabelColor : .labelColor
        title.lineBreakMode = .byTruncatingMiddle
        detail.font = .monospacedDigitSystemFont(ofSize: 11, weight: .regular)
        detail.textColor = .secondaryLabelColor
        detail.alignment = .right
        bar.style = .bar
        bar.isIndeterminate = false
        bar.minValue = 0
        bar.maxValue = 1
        bar.controlSize = small ? .mini : .small
        let detailWidth: CGFloat = small ? 50 : 150
        title.frame = NSRect(x: indent, y: height - 20, width: width - indent - detailWidth - 18, height: 16)
        detail.frame = NSRect(x: width - detailWidth - 14, y: height - 20, width: detailWidth, height: 16)
        bar.frame = NSRect(x: indent, y: small ? 5 : 7, width: width - indent - 14, height: small ? 8 : 12)
        [title, detail, bar].forEach(addSubview)
    }

    required init?(coder: NSCoder) { fatalError() }

    func update(title t: String, detail d: String, fraction: Double?) {
        title.stringValue = t
        detail.stringValue = d
        if let fraction {
            if bar.isIndeterminate { bar.stopAnimation(nil); bar.isIndeterminate = false }
            bar.doubleValue = max(0, min(1, fraction))
        } else if !bar.isIndeterminate {
            bar.isIndeterminate = true
            bar.startAnimation(nil)
        }
    }
}

/// Reads the system's pending set (items waiting to sync, e.g. edits made while offline).
final class PendingWatcher: NSObject, NSFileProviderEnumerationObserver {
    private(set) var names: [String] = []
    var onUpdate: (() -> Void)?
    private var enumerator: NSFileProviderPendingSetEnumerator?
    private var collected: [String] = []
    private var busy = false
    /// The last pass's items (id, parent, name), for FrozenCleanup.ghosts. Main queue.
    private(set) var items: [FrozenCleanup.PendingItem] = []
    private var collectedItems: [FrozenCleanup.PendingItem] = []

    func refresh(_ manager: NSFileProviderManager?) {
        guard let manager, !busy else { return }
        busy = true
        collected = []
        collectedItems = []
        collectedCleanup = 0
        let e = manager.enumeratorForPendingItems()
        enumerator = e
        e.enumerateItems(for: self, startingAt: NSFileProviderPage.initialPageSortedByName as NSFileProviderPage)
    }

    /// "Keep Only in Cloud" leftovers (work on this Mac only, nothing to upload), counted apart from waiting changes.
    private(set) var cleanupCount = 0
    private var collectedCleanup = 0
    /// True if the item is in a "Keep Only in Cloud" folder and has nothing to upload (set by the app; main queue).
    var isCleanup: ((_ id: String, _ isFolder: Bool, _ downloaded: Bool) -> Bool)?

    func didEnumerate(_ updatedItems: [NSFileProviderItem]) {
        // Trash is not synced (supportsSyncingTrash = false), so the system keeps it in the pending set forever.
        let real = updatedItems.filter { $0.itemIdentifier != .trashContainer }
        // After "Keep Only in Cloud" the system empties each folder on this Mac and lists every item as pending
        // meanwhile, though nothing goes to the server. Those are counted apart, not shown as waiting.
        let infos = real.map { item in
            (id: item.itemIdentifier.rawValue,
             folder: item.contentType?.conforms(to: .folder) ?? false,
             downloaded: item.isDownloaded ?? false,
             busy: item.isUploading == true || item.uploadingError != nil,
             label: label(item))
        }
        let pend = real.map { FrozenCleanup.PendingItem(id: $0.itemIdentifier.rawValue,
                                                        parent: $0.parentItemIdentifier.rawValue, name: $0.filename) }
        DispatchQueue.main.async {
            self.collectedItems += pend
            for i in infos {
                if !i.busy, self.isCleanup?(i.id, i.folder, i.downloaded) == true { self.collectedCleanup += 1 }
                else { self.collected.append(i.label) }
            }
        }
    }

    /// Name of an item in our database (set by the app; main queue).
    var nameForID: ((String) -> String?)?

    /// Pending items can come without a filename (seen 2026-11-05: a blank menu row). Never show an empty row.
    private func label(_ item: NSFileProviderItem) -> String {
        if !item.filename.isEmpty { return item.filename }
        if item.itemIdentifier == .rootContainer { return Config.domainName + " folder" }
        if let name = nameForID?(item.itemIdentifier.rawValue), !name.isEmpty { return name }
        return "Unnamed item (\(item.itemIdentifier.rawValue))"
    }

    func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
        DispatchQueue.main.async {
            if let nextPage, self.collected.count < 500, self.collectedCleanup < 20000 {
                self.enumerator?.enumerateItems(for: self, startingAt: nextPage)
                return
            }
            self.names = self.collected
            self.items = self.collectedItems
            self.cleanupCount = self.collectedCleanup
            self.finish()
        }
    }

    func finishEnumeratingWithError(_ error: Error) {
        DispatchQueue.main.async { self.finish() }
    }

    private func finish() {
        enumerator?.invalidate()
        enumerator = nil
        busy = false
        onUpdate?()
    }
}

/// Top of the menu: status in the same icons as the Finder badges.
struct MenuHeader: View {
    enum Tone { case ok, busy, offline, error }

    final class Model: ObservableObject {
        @Published var title = "Cloud Sync"
        @Published var subtitle = ""
        @Published var tone = Tone.ok
    }

    @ObservedObject var model: Model

    var body: some View {
        HStack(spacing: 11) {
            icon.frame(width: 28, height: 28)
            VStack(alignment: .leading, spacing: 1) {
                Text(model.title).font(.system(size: 13, weight: .semibold))
                Text(model.subtitle).font(.system(size: 11)).foregroundStyle(.secondary).lineLimit(1)
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 14)
        .frame(width: 320, height: 58, alignment: .leading)
    }

    @ViewBuilder private var icon: some View {
        switch model.tone {
        case .ok: badge("Badge-local")
        case .busy: Spinner()
        case .offline: badge("Badge-cloud").opacity(0.55)
        case .error: Image(systemName: "exclamationmark.circle.fill").resizable().foregroundStyle(.red)
        }
    }

    private func badge(_ name: String) -> some View {
        Image(nsImage: NSImage(named: name) ?? NSImage()).resizable().interpolation(.high)
    }
}

/// A plain menu row with the Finder badge icon (pending files, last upload result).
final class ListRow: NSView {
    init(text: String, detail: String, badge: String?) {
        super.init(frame: NSRect(x: 0, y: 0, width: 320, height: 24))
        let icon = NSImageView(frame: NSRect(x: 16, y: 5, width: 14, height: 14))
        if let badge { icon.image = NSImage(named: badge) }
        let label = NSTextField(labelWithString: text)
        label.font = .systemFont(ofSize: 12)
        label.lineBreakMode = .byTruncatingMiddle
        label.frame = NSRect(x: 38, y: 4, width: detail.isEmpty ? 266 : 200, height: 16)
        let right = NSTextField(labelWithString: detail)
        right.font = .systemFont(ofSize: 11)
        right.textColor = .secondaryLabelColor
        right.alignment = .right
        right.frame = NSRect(x: 240, y: 4, width: 66, height: 16)
        [icon, label, right].forEach(addSubview)
    }

    required init?(coder: NSCoder) { fatalError() }
}

/// Yellow circle (same as the Finder "syncing" badge) with turning arrows.
private struct Spinner: View {
    @State private var turning = false
    var body: some View {
        ZStack {
            Circle().fill(Color(red: 1, green: 0.776, blue: 0.039))
            Image(systemName: "arrow.triangle.2.circlepath")
                .font(.system(size: 13, weight: .bold))
                .foregroundStyle(.white)
                .rotationEffect(.degrees(turning ? 360 : 0))
                .animation(.linear(duration: 1.1).repeatForever(autoreverses: false), value: turning)
        }
        .onAppear { turning = true }
    }
}

/// Looks like a normal menu item, but clicking it does not close the menu.
final class MenuButtonRow: NSView {
    private let label = NSTextField(labelWithString: "")
    private let key = NSTextField(labelWithString: "")
    private let run: () -> Void
    private var hover = false { didSet { needsDisplay = true; colors() } }

    init(title: String, shortcut: String, run: @escaping () -> Void) {
        self.run = run
        super.init(frame: NSRect(x: 0, y: 0, width: 320, height: 24))
        label.stringValue = title
        label.font = .menuFont(ofSize: 0)
        label.frame = NSRect(x: 18, y: 3, width: 220, height: 18)
        key.stringValue = shortcut
        key.font = .menuFont(ofSize: 0)
        key.alignment = .right
        key.frame = NSRect(x: 230, y: 3, width: 76, height: 18)
        [label, key].forEach(addSubview)
        colors()
    }

    required init?(coder: NSCoder) { fatalError() }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: bounds, options: [.mouseEnteredAndExited, .activeAlways], owner: self))
    }

    override func draw(_ dirtyRect: NSRect) {
        guard hover else { return }
        NSColor.selectedContentBackgroundColor.setFill()
        NSBezierPath(roundedRect: bounds.insetBy(dx: 5, dy: 0), xRadius: 6, yRadius: 6).fill()
    }

    override func mouseEntered(with event: NSEvent) { hover = true }
    override func mouseExited(with event: NSEvent) { hover = false }
    override func mouseUp(with event: NSEvent) { run() }

    private func colors() {
        label.textColor = hover ? .white : .labelColor
        key.textColor = hover ? NSColor.white.withAlphaComponent(0.85) : .tertiaryLabelColor
    }
}
