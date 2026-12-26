import AppKit
import FileProvider
import ServiceManagement

/// Does what the page's buttons ask for, with the app's existing parts. Everything runs on the main thread; what takes
/// time answers later.
final class WindowCommands {
    /// What only AppDelegate can do.
    struct App {
        var manager: () -> NSFileProviderManager?
        var store: () -> Store?
        var signIn: () -> Void                   // the sign-in dialog (username and app password: never in the page)
        var syncNow: () -> Void
        var setUpDomain: () -> Void
        var checkServer: () -> Void              // asks macOS for a server check
        var blocklistChanged: () -> Void
        /// The removals that wait for the user (Store.heldRemovals), as the contract has them: JSON text. nil: none.
        var heldRemovals: () -> String?
        /// The user agreed to exactly the list with this token. False: it is another list now, and nothing is removed.
        var approveRemovals: (_ token: String) -> Bool
    }

    private static let nothingHeld = "No removals are waiting for you right now. If Cloud Sync has just started, wait until it has checked the server."

    private let app: App
    /// Where the sync folder is, for the settings window. Asked for at each opening.
    private(set) var folder: String?

    init(_ app: App) { self.app = app }

    func lookUpFolder(_ done: @escaping () -> Void) {
        app.manager()?.getUserVisibleURL(for: .rootContainer) { url, _ in
            DispatchQueue.main.async {
                guard let path = url?.path, path != self.folder else { return }
                self.folder = path
                done()
            }
        }
    }

    func run(_ command: WindowCommand, _ answer: @escaping (WindowAnswer) -> Void) {
        switch command {
        case .signIn, .signInAgain:
            answer(.done())
            AppDelegate.ui(app.signIn)           // (a dialog keeps the thread: not inside of a call from the page)
        case .syncNow:
            app.syncNow()
            answer(.done())
        case .openFolder: show(.rootContainer, select: false, answer)
        case .showItem(let path):
            // Only what the database has: no other path of this Mac can be meant.
            guard let store = app.store(), let id = store.id(forRel: path), id != Store.rootID else {
                answer(.failed("“\((path as NSString).lastPathComponent)” is not in the Cloud Sync folder any more."))
                return
            }
            show(NSFileProviderItemIdentifier(id), select: true, answer)
        case .openWeb: open("https://\(Config.realHost)/apps/files", answer)
        case .openReleaseNotes: open("https://github.com/\(GitHubRelease.repository)/releases", answer)
        case .openBlocklistFile:
            Blocklist.ensureFile()
            answer(NSWorkspace.shared.open(Config.blocklistURL) ? .done("Changes to the file count within a minute.")
                   : .failed("The list could not be opened."))
        case .addBlocked(let p): changeBlocklist(answer) { BlockedNames.adding(p, to: $0) }
        case .removeBlocked(let p): changeBlocklist(answer) { BlockedNames.removing(p, from: $0) }
        case .setStartAtLogin(let on): answer(startAtLogin(on))
        case .setOfflineNames(let on):
            Config.defaults.set(on, forKey: Config.Key.offlineNames)
            app.checkServer()
            answer(.done())
        case .setFilesAtOnce(let n):
            Config.maxTransfers = n
            answer(.done())
        case .retry(let id): answer(retry(id))
        case .heldRemovals:
            answer(app.heldRemovals().map { .done($0) } ?? .failed(Self.nothingHeld))
        case .approveRemovals(let token):
            guard app.heldRemovals() != nil else { answer(.failed(Self.nothingHeld)); return }
            answer(app.approveRemovals(token) ? .done() : .failed("The list has changed since you looked at it. Please look at it again."))
        case .checkUpdate:
            Updater.shared.check(manual: true)   // shows its answer itself
            answer(.done())
        case .quit:
            answer(.done())
            AppDelegate.ui { MainActor.assumeIsolated { NSApp.terminate(nil) } }
        case .missing(let name):
            NSLog("Cloud Sync window: %@ is not a thing of the Mac app", name)
            answer(.failed("Cloud Sync for Mac can’t do that."))
        }
    }

    private func open(_ address: String, _ answer: (WindowAnswer) -> Void) {
        let ok = URL(string: address).map { NSWorkspace.shared.open($0) } ?? false
        answer(ok ? .done() : .failed("The browser could not be opened."))
    }

    /// Opens the folder, or shows an item in its folder. The user-visible URL is security scoped: the sandboxed app
    /// must start access before handing it to Finder.
    private func show(_ id: NSFileProviderItemIdentifier, select: Bool, _ answer: @escaping (WindowAnswer) -> Void) {
        guard let manager = app.manager() else { answer(.failed("The Cloud Sync folder is not ready yet.")); return }
        manager.getUserVisibleURL(for: id) { url, _ in
            DispatchQueue.main.async {
                guard let url else {
                    answer(.failed(select ? "Finder does not have this item right now." : "The Cloud Sync folder is not ready yet."))
                    return
                }
                let scoped = url.startAccessingSecurityScopedResource()
                if select { NSWorkspace.shared.activateFileViewerSelecting([url]) } else { NSWorkspace.shared.open(url) }
                if scoped { DispatchQueue.main.asyncAfter(deadline: .now() + 5) { url.stopAccessingSecurityScopedResource() } }
                answer(.done())
            }
        }
    }

    private func changeBlocklist(_ answer: (WindowAnswer) -> Void, _ change: ([String]) -> BlockedNames.Change) {
        // The file is there but could not be read, so nothing is known of the user's list: saving would replace it.
        guard let lines = Blocklist.read() else {
            answer(.failed("The block list file can’t be read right now. Nothing was changed."))
            return
        }
        switch change(lines) {
        case .refused(let why): answer(.failed(why))
        case .lines(let new):
            do { try Blocklist.save(new) } catch {
                answer(.failed("The block list could not be saved: \(error.localizedDescription)"))
                return
            }
            app.blocklistChanged()
            answer(.done())
        }
    }

    private func startAtLogin(_ on: Bool) -> WindowAnswer {
        let item = SMAppService.mainApp
        do {
            if on { try item.register() } else if item.status != .notRegistered { try item.unregister() }
        } catch {
            // register() also throws while macOS waits for the user's yes: that is no failure.
            if !on || item.status != .requiresApproval {
                return .failed("macOS did not accept the change: \(error.localizedDescription)")
            }
        }
        Config.defaults.set(on, forKey: Config.Key.openAtLogin)
        return .done(on && item.status == .requiresApproval ? "macOS needs your approval: System Settings, General, Login Items." : nil)
    }

    private func retry(_ id: String) -> WindowAnswer {
        switch WindowState.Retry(rawValue: id) {
        case .domain: app.setUpDomain()
        case .macOS: app.checkServer()
        case .localNetwork: app.syncNow()
        case .quota:
            // As the extension does it by itself after 10 minutes: macOS sends the parked files again, and if the
            // storage is still full the extension says so again.
            Config.defaults.set(0.0, forKey: Config.Key.quotaFullAt)
            app.manager()?.signalErrorResolved(NSFileProviderError(.insufficientQuota)) { _ in }
        case nil: return .failed("There is nothing to try again: this is settled.")
        }
        return .done()
    }
}
