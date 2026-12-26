import AppKit
import Foundation
import FileProvider
import UniformTypeIdentifiers
import os

let log = Logger(subsystem: "com.ibrahimbisen.cloudsync", category: "extension")

/// Errors in the forms the File Provider system understands.
enum FPErr {
    static func unreachable() -> NSError {
        NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.serverUnreachable.rawValue,
                userInfo: [NSLocalizedDescriptionKey: "Cloud server unreachable. Connect to your home network or VPN."])
    }
    static func notAuthenticated() -> NSError {
        NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.notAuthenticated.rawValue,
                userInfo: [NSLocalizedDescriptionKey: "Cloud Sync needs your Nextcloud app password."])
    }
    static func noSuchItem(_ id: String) -> NSError {
        NSError.fileProviderErrorForNonExistentItem(withIdentifier: NSFileProviderItemIdentifier(id))
    }
    static func excluded() -> NSError {
        NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.excludedFromSync.rawValue)
    }
    static func cancelled() -> NSError { NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError) }
    /// The server is overloaded or slow (HTTP 429/502/503/504, a timeout, a dropped connection), or one request could
    /// not connect: an error for this item only. The system retries the item later and goes on with the others;
    /// "server unreachable" would park every upload.
    static func busy(_ e: Error) -> NSError {
        let text = "The server is busy. Cloud Sync will try again. (\(e))"
        let underlying = NSError(domain: "CloudSync", code: 2, userInfo: [NSLocalizedDescriptionKey: text])
        var info: [String: Any] = [NSUnderlyingErrorKey: underlying, NSLocalizedDescriptionKey: text]
        if case DAVError.notFound = e { info[notThereKey] = true }
        return NSError(domain: NSCocoaErrorDomain, code: NSXPCConnectionReplyInvalid, userInfo: info)
    }
    /// Set in an error that means: the server has nothing at the item's path (SyncEngine.isNotThere).
    static let notThereKey = "CloudSyncNotThere"
    /// The database can't be opened (SyncEngine.storeFailure): macOS retries the call later.
    static func storeUnavailable(_ why: String) -> NSError {
        NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                userInfo: [NSLocalizedDescriptionKey: "Cloud Sync can't open its database (\(why)). It will try again."])
    }
    static func generic(_ e: Error) -> NSError {
        let underlying = NSError(domain: "CloudSync", code: 1, userInfo: [NSLocalizedDescriptionKey: "\(e)"])
        return NSError(domain: NSCocoaErrorDomain, code: NSXPCConnectionReplyInvalid,
                       userInfo: [NSUnderlyingErrorKey: underlying, NSLocalizedDescriptionKey: "\(e)"])
    }
}

/// Calls a block at most once.
final class Once {
    private var fired = false
    private let lock = NSLock()
    /// Returns whether `f` ran (false: it already fired, e.g. cancelled).
    @discardableResult
    func callAsFunction(_ f: () -> Void) -> Bool {
        lock.lock(); let go = !fired; fired = true; lock.unlock()
        if go { f() }
        return go
    }
}

/// All sync logic of the extension: server listings, change tracking, uploads, downloads.
final class SyncEngine {
    static let shared = SyncEngine()
    /// Fields we keep local only (tags, dates Finder sets, xattrs, …).
    static let unsupportedFields: NSFileProviderItemFields = [.lastUsedDate, .tagData, .favoriteRank, .creationDate,
                                                              .extendedAttributes, .fileSystemFlags, .typeAndCreator]
    /// Replaced under `storeLock` (storeError, reopenIfNeeded) while other threads read it: reads take the lock too.
    private var _store: Store
    var store: Store { storeLock.lock(); defer { storeLock.unlock() }; return _store }
    let dav = WebDAV.shared
    lazy var transfers = Transfers(engine: self)
    var domain: NSFileProviderDomain?
    var manager: NSFileProviderManager? { domain.flatMap { NSFileProviderManager(for: $0) } }
    private let storeLock = NSLock()

    lazy var materialized = MaterializedSync(engine: self)
    /// Folder downloads as one zip (ZipPrefetch.swift).
    lazy var zip = ZipPrefetch(engine: self)
    /// Reachable, busy or gone, and the pace of new work (ServerHealth.swift).
    let health = ServerHealth()
    let uploads = UploadLoad()

    /// Why the database could not be opened, or nil. While set, `store` is an empty scratch database that nothing
    /// reads for macOS: every call answers with `storeError()` (macOS retries later) and nothing runs in the background.
    /// A damaged database used to crash the extension at launch (`try!`), and macOS relaunched it in a loop. The file is
    /// never deleted here: the app or the user decides.
    private(set) var storeFailure: String?
    private var storeRetryAt = 0.0          // storeLock

    /// The account this process works for (a user ID): the account of its database when it was opened, or when the
    /// database got its root. Never another one afterwards: work that waits in this process (uploads and deletions
    /// in the transfer gate, a check of the server that is under way) is that account's and must not go out under
    /// the login of the next one (WebDAV.makeRequest asks here). After "Change Account…" macOS ends this process
    /// with the old folder; if it lives on, it ends itself once the app has moved the database away
    /// (`reopenIfNeeded`).
    func account() -> String? { accountLock.withLock { boundAccount } }
    private let accountLock = NSLock()
    private var boundAccount: String?

    private func bind(_ id: String?) {
        accountLock.withLock { if boundAccount == nil, let id, !id.isEmpty { boundAccount = id } }
    }

    private init() {
        Blocklist.ensureFile()
        do {
            _store = try Store()
        } catch {
            log.fault("database could not be opened: \(String(describing: error), privacy: .public); answering with errors until it can")
            storeFailure = String(describing: error)
            _store = Store.scratch()
            storeRetryAt = Date().timeIntervalSince1970 + Self.storeRetryGap
        }
        dav.boundAccount = { [weak self] in self?.account() }
        if storeFailure == nil { storeOpened() }
        health.onOffline = { [weak self] in
            guard let self else { return }
            log.error("server unreachable: several requests in a row got no connection or no answer")
            self.reportedUnreachable()
            ReachCache.set(false)
            Notify.post(Notify.changed)
        }
        health.onNoConnect = { [weak self] in self?.checkLocalNetwork() }
        health.onBack = { [weak self] in
            ReachCache.set(true)
            Notify.post(Notify.changed)
            self?.serverWorks()
        }
        WebDAV.monitor = { [health] outcome in
            switch outcome {
            case .http(let status): health.answered(status)
            case .noConnect: health.noAnswer(connect: true)
            case .noAnswer: health.noAnswer(connect: false)
            }
        }
    }

    static let storeRetryGap = 30.0

    /// Once per opened database: housekeeping that used to run in init.
    private func storeOpened() {
        Config.defaults.set(Date().timeIntervalSince1970, forKey: Config.Key.extensionAlive)
        bind(store.adoptAccount(current: Config.userID))
        store.pruneTombstones()
        store.clearActiveOps()
        if store.meta("badges") != "5" {          // badge design changed: re-report everything once
            try? store.db.tx {
                let seq = store.nextSeq()
                try store.db.run("UPDATE items SET seq = ?", [seq])
                store.setMeta("badges", "5")
            }
        }
    }

    /// nil when the database is open (after another try to open it, at most every `storeRetryGap`); else the error
    /// for macOS, which retries the call later.
    func storeError() -> NSError? {
        var reopened = false
        let failure: String? = storeLock.withLock {
            guard let f = storeFailure else { return nil }
            let now = Date().timeIntervalSince1970
            guard now >= storeRetryAt else { return f }
            storeRetryAt = now + Self.storeRetryGap
            do {
                _store = try Store()
                storeFailure = nil
                reopened = true
                log.notice("database opened after an earlier failure")
                return nil
            } catch {
                storeFailure = String(describing: error)
                log.error("database still can't be opened: \(String(describing: error), privacy: .public)")
                return storeFailure
            }
        }
        if reopened { storeOpened() }
        return failure.map(FPErr.storeUnavailable)
    }

    // MARK: - Download-state badges

    /// Pinned items have no badge of their own: they show their real download state.
    enum Badge: String { case local, partial, cloud }

    func badge(for r: ItemRecord) -> Badge? {
        if r.id == Store.rootID { return nil }
        if !r.isDir { return r.materialized ? .local : .cloud }
        if !r.materialized { return .cloud }
        let s = store.folderStats(r.id)
        if s.files == 0 && s.cloudDirs == 0 { return .local }
        if s.localFiles == 0 { return .cloud }
        if s.localFiles == s.files && s.cloudDirs == 0 { return .local }
        return .partial
    }

    /// The system's materialized set changed: update badges of those items and their folders.
    func applyMaterialized(_ ids: Set<String>) {
        var changed = false
        try? store.db.tx {
            let current = store.materializedIDs()
            let added = ids.subtracting(current).filter { store.item($0) != nil }
            // Handed over moments ago: the system's list may have been taken before it stored them. Read inside the
            // transaction: handedOver records the time before it marks the file (which waits for this transaction),
            // so a file marked downloaded here is always in this set.
            let handed = recentlyHanded()
            let removed = current.subtracting(ids).subtracting(handed)
            guard !added.isEmpty || !removed.isEmpty else { return }
            // To see whether macOS's list ever comes short (a rebuilt macOS database): a big drop is written down.
            if removed.count > 1000 {
                log.notice("materialized set: \(removed.count) of \(current.count) item(s) no longer on the Mac by macOS's list (\(ids.count) listed)")
            }
            store.setMaterialized(Array(added), true)
            store.setMaterialized(Array(removed), false)
            var touched = added.union(removed)
            for id in added.union(removed) { touched.formUnion(store.ancestors(of: id)) }
            touched.remove(Store.rootID)
            store.bump(Array(touched), seq: store.nextSeq())
            changed = true
        }
        if changed { signalWorkingSet() }
    }

    // MARK: - Files handed to macOS (fetchContents done)

    /// A download handed to the system is on the Mac: the database says so within seconds (green check, the menu's
    /// "N of M files done"), not at the next pass over the materialized set (a minute or more apart, see
    /// MaterializedSync). Collected and written every `handedFlush` seconds, folders above re-reported once per write.
    static let handedFlush = 4.0
    private let handedLock = NSLock()
    private var handedNew: Set<String> = []
    private var handedAt: [String: Double] = [:]
    private var handedScheduled = false

    func handedOver(_ id: String) {
        // The database learns it now, not at the flush: macOS stops the extension seconds after its last call, and a
        // flush that never ran left the file "missing" (the menu's count, the app's download pump) until the next
        // pass over the materialized set, which can fail for hours. Only the re-reporting (badges) is batched.
        guard let r = store.item(id), !r.isDir, !r.materialized else { return }
        // The time first, then the mark: applyMaterialized must never see the mark without the time (it would take
        // the file off again from a list of the system's taken before the hand-over).
        handedLock.withLock { handedAt[id] = Date().timeIntervalSince1970 }
        store.setMaterialized([id], true)
        let schedule: Bool = handedLock.withLock {
            handedNew.insert(id)
            if handedScheduled { return false }
            handedScheduled = true
            return true
        }
        if schedule {
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + Self.handedFlush) { [weak self] in self?.flushHanded() }
        }
    }

    private func recentlyHanded() -> Set<String> {
        let now = Date().timeIntervalSince1970
        return handedLock.withLock {
            handedAt = handedAt.filter { now - $0.value < 300 }
            return Set(handedAt.keys)
        }
    }

    private func flushHanded() {
        let ids: Set<String> = handedLock.withLock {
            defer { handedNew = []; handedScheduled = false }
            return handedNew
        }
        guard !ids.isEmpty else { return }
        var changed = false
        try? store.db.tx {
            let added = ids.filter { store.item($0).map { !$0.isDir } ?? false }
            guard !added.isEmpty else { return }
            var touched = Set(added)
            for p in Set(added.compactMap { store.item($0)?.parent }) where p != Store.rootID {
                touched.insert(p)
                touched.formUnion(store.ancestors(of: p))
            }
            touched.remove(Store.rootID)
            store.bump(Array(touched), seq: store.nextSeq())
            changed = true
        }
        if changed {
            signalWorkingSet()
            Notify.post(Notify.changed)
        }
    }

    func reopenIfNeeded() {
        storeLock.lock(); defer { storeLock.unlock() }
        guard storeFailure == nil else { return }       // storeError() retries the open
        guard _store.isReplaced else { return }
        // The app moved the database away. After a sign-in to another account this process still holds work of the
        // old one, and its account does not change (`account`): it ends here, and macOS starts a new process for
        // the new account's folder.
        if let a = account(), !AccountChange.same(a, Config.userID) {
            log.notice("the database was replaced for another account: this process ends, macOS starts a new one")
            exit(0)
        }
        if let s = try? Store() { _store = s }
    }

    // MARK: - Paths

    var remoteRoot: String { Config.remoteRoot }

    func full(_ rel: String) -> String { rel.isEmpty ? remoteRoot : remoteRoot + "/" + rel }

    func fileInfo(_ url: URL) -> (Int64, Date?) {
        let a = try? FileManager.default.attributesOfItem(atPath: url.path)
        return (((a?[.size] as? NSNumber)?.int64Value) ?? 0, a?[.modificationDate] as? Date)
    }

    // MARK: - Reachability and errors

    /// Before a request. Throws "server unreachable" only while the server is known to be gone (ServerHealth: several
    /// requests in a row without a connection or an answer); then it fails fast instead of hanging. A slow or failed
    /// status check alone never fails the request: the request itself is the test.
    /// `pace`: wait for a turn while the server is in trouble or just came back (uploads, changes, downloads; not
    /// listings and polls, which Finder waits for).
    func ensureReachable(pace: Bool = true) async throws {
        if pace { await health.admit() }
        switch await health.check() {
        case .offline:
            reportedUnreachable()
            throw FPErr.unreachable()
        case .ok:
            serverWorks()
            if LocalNetwork.recentlyBlocked { LocalNetwork.setBlocked(false); Notify.post(Notify.changed) }
            if lanLock.withLock({ nameFails }) { checkLocalNetwork() }     // name works again? go direct (≤ every 30 s)
        case .busy:
            break
        }
    }

    // After the system gets "server unreachable" it holds every upload of that kind until the extension calls
    // signalErrorResolved, or until its own long backoff. Only the app called it, and only when its own check
    // flipped from offline to online: after a short hiccup (a slow status.php, a busy server) the app never saw
    // an outage, so items sat "waiting" for a long time. Now the extension resolves it itself once the server answers.
    // Last "server unreachable" returned (0 = none open). An earlier extension process may have left items parked:
    // it leaves a mark in the shared defaults. 4.4.8 started every process "open", so each start (the system stops
    // an idle extension and starts it again, every 10–60 s while it is busy) resolved the error and signalled the
    // working set (a server poll) even though nothing had failed.
    // 4.5.3: versions before it reported an overloaded server as unreachable, and the system keeps such items parked
    // with a backoff of up to hours: the first process of this version releases them once (resolvedFor).
    private var unreachableAt = Config.defaults.bool(forKey: Config.Key.unreachableOpen)
        || Config.defaults.integer(forKey: Config.Key.resolvedFor) < 453 ? 1.0 : 0
    private var resolveScheduled = false

    func reportedUnreachable() {
        let first: Bool = lanLock.withLock {
            defer { unreachableAt = Date().timeIntervalSince1970 }
            return unreachableAt == 0
        }
        if first { Config.defaults.set(true, forKey: Config.Key.unreachableOpen) }
    }

    /// The server answered: if "server unreachable" was returned since the last resolve, release the parked items
    /// (5 s later, and at most once per 5 s). The system then sends them all; ServerHealth lets them in a few at a
    /// time and TransferGate starts with 2 transfers, both growing while the server keeps up.
    func serverWorks() {
        let go: Bool = lanLock.withLock {
            guard unreachableAt > 0, !resolveScheduled else { return false }
            resolveScheduled = true
            return true
        }
        guard go else { return }
        let scheduledAt = Date().timeIntervalSince1970
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 5) { [weak self] in
            guard let self else { return }
            // "Server unreachable" returned during these 5 s stays open: the next answer resolves it.
            let stillOpen: Bool = self.lanLock.withLock {
                defer { self.resolveScheduled = false }
                if self.unreachableAt > scheduledAt { return true }
                self.unreachableAt = 0
                return false
            }
            if !stillOpen { Config.defaults.set(false, forKey: Config.Key.unreachableOpen) }
            Config.defaults.set(453, forKey: Config.Key.resolvedFor)
            log.notice("server answers again: retrying items that failed as unreachable, a few at a time")
            self.health.recovered()
            self.manager?.signalErrorResolved(NSFileProviderError(.serverUnreachable)) { _ in }
            self.signalWorkingSet()
        }
    }

    // MARK: - Local Network privacy and the app's relay

    private var lanCheckedAt = 0.0
    private var lanBlocked = false        // macOS blocks this process from the local network
    private var nameFails = false         // this network's DNS can't find the server (see ServerAddress)
    private var appLaunchedAt = 0.0
    private let lanLock = NSLock()

    /// Called once at startup: follow the app's relay as it starts and stops, and test the network now.
    func startRelayWatch() {
        guard !relayWatched else { return }
        relayWatched = true
        Notify.observe(Notify.relay) { [weak self] in self?.updateRelay() }
        Notify.observe(Notify.reset) { [weak self] in self?.reopenIfNeeded() }     // the app moved the database away
        Notify.observe(Notify.recheck) { [weak self] in
            guard let self else { return }
            self.lanLock.withLock { self.lanCheckedAt = 0 }
            self.checkLocalNetwork()
        }
        checkLocalNetwork()
    }
    private var relayWatched = false

    /// Finds out (at most every 30 s) whether macOS Local Network privacy blocks this process.
    /// Blocked: requests go through the menu bar app's loopback relay (App/Relay.swift).
    func checkLocalNetwork() {
        let now = Date().timeIntervalSince1970
        let go: Bool = lanLock.withLock {
            let go = now - lanCheckedAt > 30
            if go { lanCheckedAt = now }
            return go
        }
        guard go else { return }
        Task.detached { [self] in
            ServerAddress.forget()
            let noName = ServerAddress.lookupFails
            let blocked = noName ? false : await LocalNetwork.isBlocked()
            let changed: Bool = lanLock.withLock {
                defer { lanBlocked = blocked; nameFails = noName }
                return lanBlocked != blocked || nameFails != noName
            }
            if blocked { log.error("Local Network access denied for the extension: using the app's relay") }
            if noName { log.error("the server name doesn't resolve on this network: using the app's relay") }
            if changed || blocked || noName { updateRelay() }
        }
    }

    /// Points the WebDAV session at the app's relay while blocked, or straight at the server.
    func updateRelay() {
        let (blocked, noName) = lanLock.withLock { (lanBlocked, nameFails) }
        let port = blocked || noName ? LocalNetwork.relayPort : nil
        let wasRelay = dav.usesRelay
        dav.setProxy(port: port)
        Config.defaults.set(port != nil, forKey: Config.Key.relayActive)
        if (blocked || noName) && port == nil {
            if blocked { LocalNetwork.setBlocked(true) }       // menu bar shows it once the app runs
            launchApp()
        }
        if port != nil, !wasRelay {
            log.notice("server traffic now goes through the app's relay on port \(port!)")
            ReachCache.set(true)
            health.forgive()
            manager?.signalErrorResolved(NSFileProviderError(.serverUnreachable)) { _ in }
        }
        Notify.post(Notify.changed)
    }

    /// Starts the menu bar app in the background (it runs the relay). At most once a minute.
    private func launchApp() {
        let now = Date().timeIntervalSince1970
        let go: Bool = lanLock.withLock {
            let go = now - appLaunchedAt > 60
            if go { appLaunchedAt = now }
            return go
        }
        guard go else { return }
        // …/CloudSync.app/Contents/PlugIns/CloudSyncFileProvider.appex
        let app = Bundle.main.bundleURL.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let cfg = NSWorkspace.OpenConfiguration()
        cfg.activates = false
        NSWorkspace.shared.openApplication(at: app, configuration: cfg) { _, e in
            if let e { log.error("could not start the app for the relay: \(e.localizedDescription, privacy: .public)") }
        }
    }

    func isOffline(_ e: Error) -> Bool {
        if let d = e as? DAVError { return d.isUnreachable }
        let ns = e as NSError
        return ns.domain == NSFileProviderErrorDomain && ns.code == NSFileProviderError.Code.serverUnreachable.rawValue
    }

    /// Maps any error to one the system accepts. A network failure never becomes "deleted".
    func fpError(_ e: Error, _ id: String? = nil) -> NSError {
        if let d = e as? DAVError {
            switch d {
            case .busy, .unreachable:
                // Overloaded, slow, or one request that did not connect: this item is retried later, the others go
                // on. "Server unreachable" (the system parks every upload) only once ServerHealth says it is gone:
                // WebDAV reported this failure to it before it got here.
                if health.isOffline {
                    reportedUnreachable()
                    return FPErr.unreachable()
                }
                return FPErr.busy(d)
            case .unauthorized:
                Config.defaults.set(true, forKey: Config.Key.authFailed); Notify.post(Notify.changed)
                return FPErr.notAuthenticated()
            case .cancelled: return FPErr.cancelled()
            case .insufficientStorage:
                Config.defaults.set(Date().timeIntervalSince1970, forKey: Config.Key.quotaFullAt)
                return NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.insufficientQuota.rawValue)
            default: return FPErr.generic(e)
            }
        }
        let ns = e as NSError
        if ns.domain == NSFileProviderErrorDomain || ns.domain == NSCocoaErrorDomain { return ns }
        return FPErr.generic(e)
    }

    /// For a create or a change: the server refuses this item for good (403: a read-only share, a file rule), so
    /// macOS is told it cannot be synchronized and stops sending it until the file changes. As a generic error it
    /// was sent again and again forever and stood in the menu as "waiting". Everything else as in fpError.
    func uploadError(_ e: Error, _ id: String? = nil) -> NSError {
        if case DAVError.forbidden = e {
            return NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                           userInfo: [NSLocalizedDescriptionKey: "The server does not allow this change (403)."])
        }
        // The server refuses this name or this file for good (400: a name Nextcloud does not accept, a name too long,
        // "x.part", a backslash; 413 too big for the web server; 414 path too long; 415, 422). As a generic error the
        // system sent it again and again, each time to the same answer, and it stood in the menu as "waiting".
        if case DAVError.http(let code) = e, DAVError.refusesForGood(code) {
            return NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                           userInfo: [NSLocalizedDescriptionKey: "The server does not accept this name or file (HTTP \(code))."])
        }
        return fpError(e, id)
    }

    /// The server has nothing, or another item, at the path this database has for `id`. That is not "deleted": another
    /// device may have renamed the item or a folder above it since the last check. So macOS gets an error it retries, and
    /// the item's folder is listed at the next check, which finds the new place or records the deletion.
    ///
    /// Until 4.5.19 the answer was "no such item". macOS takes that as deleted: it removes its copy, and with it an edit
    /// that came with this very call ("if the item has changes since this call", NSFileProviderReplicatedExtension.h).
    func notFound(_ id: String) async -> NSError {
        if await WebDAV.serverStatus(timeout: 8) {
            let r = id == Store.rootID ? nil : store.item(id)
            let blocked = r.flatMap { r in store.relPath(of: id).map { BlocklistStore.shared.current.isBlocked($0, isDirectory: r.isDir) } } ?? false
            let refused = r?.parent.map { p in refusedFolders.withLock { $0.contains(p) } } ?? false
            switch Store.notThere(blocked: blocked, folderRefused: refused) {
            case .noSuchItem: return FPErr.noSuchItem(id)
            case .cannotSync:
                return NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                               userInfo: [NSLocalizedDescriptionKey: "It is not at its place on the server, and the server does not let you list its folder (403).",
                                          FPErr.notThereKey: true])
            case .again: break
            }
            store.relistFolder(of: id)
            signalWorkingSet()
            return FPErr.busy(DAVError.notFound)
        }
        if health.isOffline {
            reportedUnreachable()
            return FPErr.unreachable()
        }
        return FPErr.busy(DAVError.busy("status check"))       // can't tell right now: this item again later
    }

    /// Folders the server did not let this account list at the last try (403).
    private let refusedFolders = Guarded(Set<String>())

    private func authOK() {
        if Config.defaults.bool(forKey: Config.Key.authFailed) {
            Config.defaults.set(false, forKey: Config.Key.authFailed)
            // The system keeps items that got "not authenticated" parked until told: the password works again.
            manager?.signalErrorResolved(NSFileProviderError(.notAuthenticated)) { _ in }
            Notify.post(Notify.changed)
        }
        // "Quota full" parks items the same way, and nothing told the system when space came back. After a good
        // check, at most every 10 minutes, the items are released (they fail again at once if the quota is still full).
        let at = Config.defaults.double(forKey: Config.Key.quotaFullAt)
        let now = Date().timeIntervalSince1970
        if at > 0, now - at > 600 || at > now {
            Config.defaults.set(0.0, forKey: Config.Key.quotaFullAt)
            manager?.signalErrorResolved(NSFileProviderError(.insufficientQuota)) { _ in }
        }
    }

    // MARK: - Anchors

    /// "generation|seq" = every change up to seq sent. "generation|seq|id" = a page boundary inside a big change set:
    /// everything before seq, plus the changes at seq with an id up to `id` (sorted as text).
    func anchor(_ seq: Int64, id: String? = nil) -> NSFileProviderSyncAnchor {
        NSFileProviderSyncAnchor(rawValue: Data("\(store.generation)|\(seq)" .utf8 + (id.map { Data("|\($0)".utf8) } ?? Data())))
    }

    func parseAnchor(_ a: NSFileProviderSyncAnchor) -> Int64? { parseCursor(a)?.seq }

    func parseCursor(_ a: NSFileProviderSyncAnchor) -> (seq: Int64, id: String?)? {
        guard let s = String(data: a.rawValue, encoding: .utf8) else { return nil }
        let parts = s.split(separator: "|", maxSplits: 2, omittingEmptySubsequences: false)
        guard parts.count == 2 || parts.count == 3, String(parts[0]) == store.generation, let n = Int64(parts[1]),
              n >= store.tombFloor, n <= store.currentSeq else { return nil }
        return (n, parts.count == 3 ? String(parts[2]) : nil)
    }

    // MARK: - Items

    private func rootRecord(_ e: DAVEntry?) -> ItemRecord {
        ItemRecord(id: Store.rootID, parent: nil, name: Config.domainName, isDir: true, etag: e?.etag ?? "", size: 0,
                   mtime: e?.mtime ?? 0, perms: e?.permissions ?? "", listedEtag: nil, pinned: false, missing: false,
                   seq: 0, touched: 0)
    }

    /// Makes sure the root record exists (creates the test folder on the server if needed).
    func ensureRoot() async throws -> ItemRecord {
        if let r = store.item(Store.rootID) {
            // (The account could not be read when the database was opened: now.)
            if account() == nil { bind(store.adoptAccount(current: Config.userID)) }
            return r
        }
        try await ensureReachable(pace: false)
        let path = full("")
        let id = Config.userID                      // whose root the server is asked for
        var e: DAVEntry
        do {
            e = try await dav.stat(path)
        } catch DAVError.notFound where !remoteRoot.isEmpty {
            try await dav.mkcol(path)
            e = try await dav.stat(path)
        }
        // A sign-in came in while the server answered: whose root this is is not sure. The next call asks again.
        guard Config.userID == id else { throw WebDAV.otherAccount }
        if store.item(Store.rootID) == nil { store.upsert(rootRecord(e)) }
        store.setMeta("root_fileid", e.fileID)
        if store.account == nil { store.setAccount(id) }
        bind(store.account ?? id)                   // also when the write failed: this process works for `id`
        return store.item(Store.rootID) ?? rootRecord(e)
    }

    func record(_ id: String) async throws -> ItemRecord {
        if id == Store.rootID {
            if let r = store.item(id) { return r }
            do { return try await ensureRoot() } catch { return rootRecord(nil) }
        }
        guard let r = try lookup(id) else { throw FPErr.noSuchItem(id) }
        return r
    }

    /// The record of an item macOS names, nil when the database does not have it. A database that can't be read is
    /// an error macOS retries, never nil. Until 4.5.17 it was nil: the caller answered "no such item", macOS took
    /// that as "deleted on the server" and removed its copy, and a deletion was answered as done with nothing
    /// deleted on the server.
    func lookup(_ id: String) throws -> ItemRecord? {
        do { return try store.itemChecked(id) } catch { throw FPErr.storeUnavailable(String(describing: error)) }
    }

    /// The item's path below the account folder, nil when it has none (unknown, or its chain of folders is broken).
    /// As in `lookup`: a database that can't be read is an error macOS retries, never nil. Until 4.5.17 it was nil,
    /// and the caller answered "no such item" or took a deletion for done.
    func path(of id: String) throws -> String? {
        do { return try store.relPathChecked(of: id) } catch { throw FPErr.storeUnavailable(String(describing: error)) }
    }

    /// What a folder holds by the database, for an answer to macOS that is the whole content of the folder. As in
    /// `lookup`: a database that can't be read is an error, never "the folder is empty".
    func shown(_ folderID: String) throws -> [ItemRecord] {
        do { return try store.childrenChecked(of: folderID) } catch { throw FPErr.storeUnavailable(String(describing: error)) }
    }

    /// PROPFINDs one server path and stores it under `parentID`.
    /// `listed`: for folders, the listing state to record (nil keeps the old one).
    @discardableResult
    func storeEntry(path: String, parentID: String, local: Bool, listed: String? = nil) async throws -> ItemRecord {
        try storeEntry(try await dav.stat(path), parentID: parentID, local: local, listed: listed)
    }

    /// Stores an entry the server just answered with (no request).
    @discardableResult
    func storeEntry(_ e: DAVEntry, parentID: String, local: Bool, listed: String? = nil) throws -> ItemRecord {
        try store.db.tx {
            let r = Store.record(for: e, parentID: parentID, old: store.item(e.fileID), local: local, listed: listed,
                                 seq: store.nextSeq())
            store.upsert(r)
            store.removeTombstone(e.fileID)
            return r
        }
    }

    // MARK: - Server → Mac

    /// Lists a folder from the server (Finder opened it). Offline: serves what we know.
    func listFolder(_ id: String) async throws -> [ItemRecord] {
        reopenIfNeeded()
        if id == Store.rootID { _ = try await ensureRoot() }
        guard let folder = try lookup(id), folder.isDir, let rel = try path(of: id) else { throw FPErr.noSuchItem(id) }
        // Blocked folder the Mac already has: frozen, show what it holds without asking the server.
        if !rel.isEmpty, BlocklistStore.shared.current.isBlocked(rel, isDirectory: true) { return try shown(id) }
        let started = Date().timeIntervalSince1970
        do {
            try await ensureReachable(pace: false)
            let entries = try await dav.propfind(full(rel), depth: 1)
            authOK()
            return try apply(entries, folderID: id, rel: rel, started: started) + store.heldChildren(of: id)
        } catch {
            if folder.listedEtag != nil, isOffline(error) { return try shown(id) }
            if case DAVError.notFound = error {
                if id == Store.rootID { throw FPErr.busy(error) }      // the account folder is never "deleted"
                if store.removalsWait, store.heldIDs().contains(id) { return try shown(id) }
                throw await notFound(id)
            }
            throw fpError(error, id)
        }
    }

    /// Applies a Depth-1 listing to the database. Returns the visible children.
    ///
    /// Block list: a blocked item that is already known (on the Mac) is frozen. It keeps its record exactly as it is
    /// (never marked missing, never deleted, never updated from the server), so the Mac's copy stays as it is
    /// (downloaded, cloud-only or holding local-only items) and the server's copy is left alone. Blocked items the Mac
    /// doesn't know yet are only recorded as skipped.
    @discardableResult
    func apply(_ entries: [DAVEntry], folderID: String, rel: String, started: Double) throws -> [ItemRecord] {
        let bl = BlocklistStore.shared.current
        if !rel.isEmpty, bl.isBlocked(rel, isDirectory: true) { return try shown(folderID) }   // frozen folder
        let folderPath = full(rel)
        let rootFileID = store.meta("root_fileid")
        let me = entries.first { $0.path == folderPath } ?? entries.first
        // Another folder has this name on the server by now (two names swapped, seen before the folder above was listed):
        // its content is not this folder's. Until 4.5.19 it was taken over, and this folder's own items became "missing".
        guard Store.isListing(of: folderID, me: me) else { throw DAVError.notFound }
        let kids = entries.filter { $0.path != me?.path && $0.fileID != me?.fileID && $0.fileID != rootFileID }
        return try store.db.tx {
            var seq: Int64?
            func bump() -> Int64 {
                if let seq { return seq }
                let s = store.nextSeq(); seq = s; return s
            }
            var visible: [ItemRecord] = []
            var seen = Set<String>()
            var again = false                  // something is left for the next listing
            store.clearSkipped(parent: rel, origin: "server")
            for e in kids {
                let name = e.name
                let childRel = joinPath(rel, name)
                let known = store.item(e.fileID)
                let blocked = bl.isBlocked(childRel, isDirectory: e.isDirectory)
                if blocked { store.addSkipped(path: childRel, parent: rel, origin: "server") }
                if let k = known {
                    // Frozen: blocked where the Mac has it, or blocked under its new server name. Kept as it is.
                    let kRel = k.parent == folderID ? joinPath(rel, k.name) : store.relPath(of: k.id)
                    if blocked || kRel.map({ bl.isBlocked($0, isDirectory: k.isDir) }) == true {
                        seen.insert(k.id)
                        if k.parent == folderID { visible.append(k) }
                        continue
                    }
                }
                if blocked { continue }
                if let k = known, k.touched <= started, Store.isAnother(k, e) {
                    // The server gave the ID of an item it lost to a new one (restored from a backup). The old one is
                    // missing; the new one is taken when that is settled. Until 4.6 it took the old one's place, content
                    // and all, on this Mac.
                    log.notice("the file ID of \(k.name, privacy: .public) names another item now: \(childRel, privacy: .public)")
                    store.noteReused(k.id)
                    again = true
                    continue
                }
                seen.insert(e.fileID)
                if var r = known {
                    if r.touched > started {           // a local change is newer than this listing
                        if r.parent == folderID { visible.append(r) }
                        continue
                    }
                    let visibleChange = r.parent != folderID || r.name != name || r.missing || r.perms != e.permissions
                        || (!r.isDir && (r.etag != e.etag || r.size != e.size)) || abs(r.mtime - e.mtime) > 0.5
                    if visibleChange || r.etag != e.etag {
                        // Another device's doing that macOS has not been handed yet: moved into this folder, or a
                        // file's other version (both are visible changes, so `seq` is new). See ItemRecord.unseen.
                        let fromServer = r.parent != folderID || (!r.isDir && r.etag != e.etag)
                        r.parent = folderID; r.name = name; r.etag = e.etag; r.size = e.size
                        r.mtime = e.mtime; r.perms = e.permissions; r.missing = false
                        if visibleChange { r.seq = bump() }
                        if fromServer { r.cameFromServer() }
                        store.upsert(r)
                    }
                    visible.append(r)
                } else {
                    if let t = store.tombstoneTime(e.fileID), t > started { continue }   // deleted here meanwhile
                    if store.waitsForDeletion(e.fileID) { again = true; continue }      // (see above)
                    store.forgetReused(e.fileID)
                    var r = ItemRecord(id: e.fileID, parent: folderID, name: name, isDir: e.isDirectory, etag: e.etag,
                                       size: e.size, mtime: e.mtime, perms: e.permissions, listedEtag: nil,
                                       pinned: false, missing: false, seq: bump(), touched: 0)
                    r.cameFromServer()
                    store.upsert(r)
                    store.removeTombstone(e.fileID)
                    visible.append(r)
                }
            }
            // Gone from this folder: deleted or moved. Decided at the end of the next poll. Frozen (blocked) items
            // stay: server changes to them, deletions included, are not applied.
            for r in store.children(of: folderID) where !seen.contains(r.id) && r.touched <= started
                && !bl.isBlocked(joinPath(rel, r.name), isDirectory: r.isDir) {
                store.markMissing(r.id)
            }
            if var f = store.item(folderID), let me {
                let changed = f.id != Store.rootID && (abs(f.mtime - me.mtime) > 0.5 || f.perms != me.permissions)
                f.etag = me.etag; f.listedEtag = again ? "" : me.etag; f.mtime = me.mtime; f.perms = me.permissions
                if changed { f.seq = bump() }
                store.upsert(f)
            }
            return visible
        }
    }

    private let pollLock = NSLock()
    private var polling = false

    /// Server → Mac change detection. ETags propagate up in Nextcloud, so only changed, listed folders are fetched.
    private func beginPoll() -> Bool {
        pollLock.lock(); defer { pollLock.unlock() }
        if polling { return false }
        polling = true
        return true
    }

    private func endPoll() {
        pollLock.lock(); polling = false; pollLock.unlock()
    }

    /// Minimum pause between two server checks (end to start), except to go on listing never-opened folders.
    static let pollGap = 10.0
    /// While files upload the check waits its turn: each one lists every folder that took files since the last one,
    /// and on the home server those listings were more than half of all requests (67 PROPFINDs of 10 s next to 49
    /// PUTs of 12 s in 90 s, 2026-12-12), so the uploads went at half speed. That was 3 listings at a time; while files
    /// upload a check now lists one folder at a time (runPoll), so it takes at most one of the server's connections
    /// and a gap of 90 s is enough (300 s held other devices' changes back up to 10 minutes). While anything else
    /// transfers: a minute.
    static let pollGapUploading = 90.0, pollGapBusy = 60.0
    private var pollEndedAt = 0.0           // pollLock
    private var pollMore = false            // pollLock: more never-listed folders left, go on right away
    private var pollStartedAt = 0.0         // pollLock
    private var pollForce = false           // pollLock: "Sync Now" came in while a check ran; one more follows at once

    /// Checks the server in the background, then signals the working set if the database moved meanwhile (so the
    /// system asks for the changes; that call starts no new check within `pollGap`, which ends the round).
    /// Called for every working-set change request (the app signals one a minute, "Sync Now", after transfers).
    /// "Sync Now" (defaults `syncNowAt`) ignores the gap: before, a click within 90 s of the last check (files
    /// uploading) or while one ran did nothing at all.
    func pollSoon() {
        let go: Bool = pollLock.withLock {
            let now = Date().timeIntervalSince1970
            let asked = Config.defaults.double(forKey: Config.Key.syncNowAt)
            if polling {
                if asked > pollStartedAt, now - asked < 120 { pollForce = true }   // that check may have read the server before the click
                return false
            }
            let gap = uploads.busy ? Self.pollGapUploading : transfers.busy ? Self.pollGapBusy : Self.pollGap
            // The last check's end, also an earlier process's (macOS restarts the extension often).
            let last = max(pollEndedAt, min(now, Config.defaults.double(forKey: Config.Key.lastPoll)))
            guard PollGate.mayPoll(now: now, last: last, gap: gap, minGap: Self.pollGap, more: pollMore, force: pollForce, asked: asked) else { return false }
            pollMore = false
            pollForce = false
            pollStartedAt = now
            // Running from here on, not from when the task below gets its turn: the working-set answer looks at
            // `polling` right after this call (waitForPoll) and took "not yet" for "through".
            polling = true
            return true
        }
        guard go else { return }
        Task.detached(priority: .utility) { [self] in
            let before = store.currentSeq
            let more = await runPoll()
            let again: Bool = pollLock.withLock {
                pollEndedAt = Date().timeIntervalSince1970; pollMore = more
                return pollForce
            }
            if more || again || store.currentSeq != before { signalWorkingSet() }
        }
    }

    /// One PROPFIND of the check, patient with a busy server: 45 s for the answer and up to 3 more tries (after 3, 6
    /// and 12 s). The check runs in the background now, so waiting costs nothing; giving up at the first timeout
    /// (15 s) threw the whole check away while uploads kept the server busy, for hours on end.
    private func pollFind(_ rel: String, depth: Int) async throws -> [DAVEntry] {
        var pause: UInt64 = 3
        for attempt in 0... {
            do {
                return try await dav.propfind(full(rel), depth: depth, timeout: 45)
            } catch let e as DAVError {
                guard case .busy = e, attempt < 3, !health.isOffline else { throw e }
                try? await Task.sleep(nanoseconds: pause * 1_000_000_000)
                pause *= 2
            }
        }
        throw DAVError.badResponse
    }

    static let pollParallel = 3

    /// Lists one changed folder for the check and applies it.
    ///
    /// Returns false if this folder could not be listed while the server answers otherwise (locked, an error of
    /// its own, a listing too slow for the timeout): it stays changed and the next check tries again. One such
    /// folder used to end the whole check, every time, so "last poll" never moved and nothing after it ran.
    /// Throws only what concerns the whole server (unreachable, busy, password).
    private func pollFolder(_ f: ItemRecord, blocklist bl: Blocklist) async throws -> Bool {
        guard let rel = store.relPath(of: f.id) else { return true }
        if !rel.isEmpty, bl.isBlocked(rel, isDirectory: true) { return true }     // frozen: server changes not applied
        let started = Date().timeIntervalSince1970
        do {
            let entries = try await pollFind(rel, depth: 1)
            try apply(entries, folderID: f.id, rel: rel, started: started)
            if refusedFolders.withLock({ $0.remove(f.id) }) != nil {
                manager?.signalErrorResolved(NSFileProviderError(.cannotSynchronize)) { _ in }      // see notFound
            }
        } catch let e as DAVError {
            switch Store.trouble(e) {
            case .gone:
                // Also when another folder has the name by now (two folders swapped): the listing of the folder above, which
                // brings the new place, may be older than that. It is read again, and nothing is deleted before.
                guard f.id != Store.rootID else { return true }
                store.markMissing(f.id)
                store.relistFolder(of: f.id)
                return false
            case .refused:
                refusedFolders.withLock { _ = $0.insert(f.id) }       // left as it is; see notFound
                return true
            case .stop: throw e
            case .ask:
                // Timed out four times: the server, or only this folder?
                guard !health.isOffline, await WebDAV.serverStatus(timeout: 8) else { throw e }
            case .later: break
            }
            log.error("check: \(rel, privacy: .public) not listed, left for the next check: \(String(describing: e), privacy: .public)")
            return false
        }
        return true
    }

    /// For the working-set answer: waits until the running check is through, at most `seconds`. Returns true if it
    /// is still running then. Doesn't wait at all while files transfer.
    ///
    /// Why wait: macOS stops the extension seconds after its last call returns, and a check left running in the
    /// background dies with it (4.5.4's first build: "last poll" never moved once the uploads were through). While
    /// files transfer the process stays, so the check goes on in the background and the answer isn't held up.
    func waitForPoll(upTo seconds: Double) async -> Bool {
        let deadline = Date().addingTimeInterval(seconds)
        while pollLock.withLock({ polling }) {
            if transfers.busy { return false }
            if Date() >= deadline { return true }
            try? await Task.sleep(nanoseconds: 100_000_000)
        }
        return false
    }

    /// Returns true if more never-listed folders are left (offline file names): the next check should follow at once.
    @discardableResult
    func poll() async -> Bool {
        guard beginPoll() else { return false }
        return await runPoll()
    }

    /// The check itself; `polling` is already set (beginPoll, pollSoon).
    private func runPoll() async -> Bool {
        defer { endPoll() }

        guard storeError() == nil else { return false }
        Config.defaults.set(Date().timeIntervalSince1970, forKey: Config.Key.extensionAlive)   // the app's update check
        reopenIfNeeded()
        // After a new database (the app moved the old one away) nothing else makes the root record until Finder opens
        // the folder: the check makes it, else server changes would not come in till then.
        do { try await ensureReachable(pace: false) } catch { return false }
        if store.item(Store.rootID) == nil {
            do { _ = try await ensureRoot() } catch { log.error("check: root folder not read: \(String(describing: error), privacy: .public)"); return false }
        }
        if applyBlocklistChange() { crawlSkip = [:] }      // unblocked folders may be listed again
        let bl = BlocklistStore.shared.current
        do {
            guard let root = try await pollFind("", depth: 0).first else { throw DAVError.badResponse }
            authOK()
            if var r = store.item(Store.rootID), r.etag != root.etag { r.etag = root.etag; store.upsert(r) }
            var attempted = Set<String>()
            var notListed = 0
            var told = (seq: store.currentSeq, at: Date().timeIntervalSince1970)
            // `pollParallel` folders at a time: after a big upload every folder that took files has a new ETag
            // (thousands on 2026-12-12), and one at a time that is half an hour of listings.
            while true {
                let batch = Array(store.dirtyFolders().filter { !attempted.contains($0.id) }
                    .prefix(uploads.busy ? 1 : Self.pollParallel))
                if batch.isEmpty { break }
                for f in batch { attempted.insert(f.id) }
                // A long check: hand over what it found so far every half minute instead of all of it at the end.
                let now = Date().timeIntervalSince1970
                if now - told.at > 30 {
                    if store.currentSeq != told.seq { signalWorkingSet() }
                    told = (store.currentSeq, now)
                }
                notListed += try await withThrowingTaskGroup(of: Bool.self) { g in
                    for f in batch { g.addTask { try await self.pollFolder(f, blocklist: bl) } }
                    var failed = 0
                    for try await ok in g where !ok { failed += 1 }
                    return failed
                }
            }
            if notListed > 0 { log.notice("check: \(notListed) folder(s) not listed this time, missing items wait") }
            if try await resolveMissing(deleteGone: notListed == 0) { store.clearUnblocked() }
            let moreNames = try await listUnlistedFolders()
            expireKeeps()
            store.pruneOps(olderThan: 15 * 60)
            Config.defaults.set(Date().timeIntervalSince1970, forKey: Config.Key.lastPoll)
            serverWorks()
            Notify.post(Notify.changed)
            // Offline file names: more folders left, keep going right after this poll (pollSoon signals).
            return moreNames
        } catch {
            _ = fpError(error)
            log.error("poll failed: \(String(describing: error), privacy: .public)")
            return false
        }
    }

    /// Offline file names: lists up to 25 never-opened folders per poll, so every name is on the Mac.
    /// Returns true if more are left.
    private func listUnlistedFolders() async throws -> Bool {
        guard Config.offlineNames else { return false }
        let bl = BlocklistStore.shared.current
        let now = Date().timeIntervalSince1970
        crawlSkip = crawlSkip.filter { $0.value > now }       // skipped for an hour, then tried again
        let batch = Array(store.unlistedFolders(limit: 25 + crawlSkip.count).filter { crawlSkip[$0.id] == nil }.prefix(25))
        for f in batch {
            guard let rel = store.relPath(of: f.id) else { continue }
            if bl.isBlocked(rel, isDirectory: true) { skipCrawl(f.id); continue }    // frozen: not listed
            let started = Date().timeIntervalSince1970
            do {
                let entries = try await pollFind(rel, depth: 1)
                try apply(entries, folderID: f.id, rel: rel, started: started)
            } catch DAVError.notFound {
                store.markMissing(f.id)
            } catch DAVError.forbidden {
                skipCrawl(f.id)          // no permission to list: leave it as it is
            } catch is CancellationError {
                return false                    // cancelled (the process is stopping): not this folder's fault
            } catch let e as DBError {
                throw e                         // the database, not this folder: the check fails and runs again
            } catch let e as DAVError where e.isTransient {
                // The server is busy or gone, or the password: the crawl waits for the next check. Not thrown: the
                // check itself is through, and a throw here failed it after all its work ("last poll" never moved).
                log.notice("offline names: \(rel, privacy: .public) not listed now: \(String(describing: e), privacy: .public)")
                return false
            } catch {
                // This folder only (locked, an error of its own, an answer that doesn't parse): skipped for this
                // process, like a forbidden one. It used to end every check, so "last poll" never moved again.
                log.error("offline names: \(rel, privacy: .public) not listed, skipped: \(String(describing: error), privacy: .public)")
                skipCrawl(f.id)
            }
        }
        return batch.count == 25
    }
    private var crawlSkip: [String: Double] = [:]   // folder id -> when it is tried again; used only inside poll() (one at a time)
    static let crawlSkipFor = 3600.0
    private func skipCrawl(_ id: String) { crawlSkip[id] = Date().timeIntervalSince1970 + Self.crawlSkipFor }

    /// "Keep on This Mac for…": time is up, so back to cloud only (unsynced edits are never thrown away).
    private func expireKeeps() {
        // Not those whose eviction is still running from an earlier check. The rows stay in `keeps` until it is done:
        // the extension is often stopped within seconds, and with the row gone the files stayed on the Mac for good.
        let ids = expiringLock.withLock { () -> [String] in
            let due = store.expiredKeeps().filter { !expiring.contains($0) }
            expiring.formUnion(due)
            return due
        }
        guard !ids.isEmpty else { return }
        do {
            try store.setKeep(ids, pinned: false, keepRows: true)
        } catch {
            // Not unpinned: nothing is evicted and the rows stay, so the next check tries again. (Evicting anyway
            // and dropping the rows left the files "always on this Mac" with no end date.)
            log.error("temporary keep not ended, the database could not be written: \(String(describing: error), privacy: .public)")
            expiringLock.withLock { expiring.subtract(ids) }
            return
        }
        log.info("temporary keep ended: \(ids.count) item(s)")
        evict(ids) { [self] in
            for id in ids { store.addHistory(kind: "expired", name: store.item(id)?.name ?? id, error: nil) }
            store.forgetKeeps(ids)
            expiringLock.withLock { expiring.subtract(ids) }
            Notify.post(Notify.changed)
        }
    }
    private let expiringLock = NSLock()
    private var expiring: Set<String> = []

    /// Items that vanished from a listing and were not found elsewhere are deleted locally.
    /// `deleteGone` false: some changed folder was not listed in this check, and an item moved on the server may be
    /// in it (A → B with B's listing failed: deleted here, then created again at the next check, its download again
    /// if kept on the Mac). Items still at their old place come back; the others stay missing until a full check.
    /// Returns true when nothing was left for a later check.
    private func resolveMissing(deleteGone: Bool) async throws -> Bool {
        guard !store.missingItems().isEmpty else { store.releaseHeld(); return deleteGone }
        // Server slow to say it is well: the missing items wait for the next check (they stay marked), the rest of
        // this one goes on. Throwing here ended the whole check each time the status answer took over 8 s.
        guard await WebDAV.serverStatus(timeout: 8) else {
            log.notice("check: server status not answered in time, missing items wait for the next check")
            return false
        }
        // Protection against false mass deletion: a listing that left an item out (server busy, partial answer)
        // would delete it and everything below it here. Ask the server about each top missing item at its old
        // path first; if it is still there (same file ID), keep it.
        let missing = store.missingItems()
        let missingIDs = Set(missing.map(\.id))
        // What waits for the user's answer was looked at already: one request each at every check would be thousands. It is
        // looked at again when the user agreed, and comes back by itself when its folder is listed with it.
        let held = store.approvedRemovals == nil ? store.heldIDs() : []
        var undecided = Set<String>()       // the server would not say (403, 423, a bad answer, a timeout): not deleted this time
        for r in missing where !missingIDs.contains(r.parent ?? "") && !held.contains(r.id) {
            // (A path that can't be read fails the check: the item must not fall through to the deletion below.)
            guard let rel = try store.relPathChecked(of: r.id) else { continue }
            do {
                let e = try await dav.stat(full(rel))
                if e.fileID == r.id {
                    do {
                        try store.restoreMissing(r.id, from: e)     // new seq: changes made while it was missing reach macOS
                        log.notice("not deleting \(rel, privacy: .public): still on the server")
                    } catch {
                        // Still marked missing in the database, but the server has it: never deleted below.
                        log.error("check: \(rel, privacy: .public) is still on the server but could not be marked so: \(String(describing: error), privacy: .public)")
                        undecided.insert(r.id)
                    }
                }
            } catch DAVError.notFound {
                // really gone (or moved: the new place lists it and clears "missing")
            } catch let e as DAVError {
                // One item the server won't answer for (forbidden, locked, a bad answer, a timeout, an error of its own)
                // used to end the whole check every time, so "last poll" never moved and nothing after this step ran.
                // It only holds back the deletion of that item and its subtree.
                switch e {
                case .unauthorized, .cancelled, .unreachable: throw e
                default:
                    log.error("check: \(rel, privacy: .public) can't be confirmed gone, kept for the next check: \(String(describing: e), privacy: .public)")
                    undecided.insert(r.id)
                }
            }
        }
        guard deleteGone else { return false }
        let bl = BlocklistStore.shared.current
        let unblocked = store.unblockedIDs(), left = try store.leftThere()
        var kept: [String] = []
        func isUndecided(_ r: ItemRecord) -> Bool {
            !undecided.isEmpty && (undecided.contains(r.id) || store.ancestors(of: r.id).contains(where: undecided.contains))
        }
        // Only on this Mac since a rename to a blocked name (leaveOnServer): a deletion on the server is not for that copy.
        func isLeft(_ r: ItemRecord) -> Bool {
            !left.isEmpty && (left.contains(r.id) || store.ancestors(of: r.id).contains(where: left.contains))
        }
        func isFrozen(_ r: ItemRecord) -> Bool { store.relPath(of: r.id).map { bl.isBlocked($0, isDirectory: r.isDir) } ?? false }
        // All of it is looked at together first: much more than people usually delete waits for the user (RemovalCheck).
        let list = store.removals(of: store.missingItems().filter { !isUndecided($0) && !isFrozen($0) && !unblocked.contains($0.id) && !isLeft($0) })
        let listed = Set(list.map(\.id))
        let check = RemovalCheck.decide(list, known: store.itemCount(), before: try store.removalsToday(), serverEmpty: store.serverIsEmpty(bl),
                                        emptied: store.emptied(by: list), waiting: store.removalsWait, approved: store.approvedRemovals)
        if case .hold(let why) = check, try store.hold(list) {
            log.notice("\(list.count) item(s) are gone from the server and stay on this Mac until the user agrees: \(why, privacy: .public)")
            Notify.post(Notify.changed)
        }
        try store.db.tx {
            let seq = store.nextSeq()
            for r in store.missingItems() {
                switch Store.fate(undecided: isUndecided(r), blocked: isFrozen(r), unblocked: unblocked.contains(r.id) || isLeft(r),
                                  counted: listed.contains(r.id), check: check) {
                case .wait, .hold: break
                case .unfreeze:
                    // Blocked (frozen): never deleted here because of the server. Also covers items marked by older versions.
                    try? store.db.run("UPDATE items SET missing = 0 WHERE id = ?", [r.id])
                case .keepHere:
                    // Just taken off the block list, and deleted on the server while it was on it: the files here were
                    // promised to stay. Forgotten without telling macOS, so they stay on this Mac (as for blocked items).
                    log.notice("no longer blocked and gone from the server, kept on this Mac: \(r.name, privacy: .public)")
                    store.forgetSubtree(r.id)
                    if unblocked.contains(r.id) { kept.append(r.id) }
                case .remove: store.deleteSubtree(r.id, tombstone: true, seq: seq)
                }
            }
            if case .remove(let counted) = check {
                try store.noteRemovals(counted)
                // (Nothing in the list, and items missing: the server would not say of those that wait. They still do.)
                if !list.isEmpty || store.missingItems().isEmpty { store.releaseHeld() }
            }
        }
        // macOS offers them again as new items, so they go up: nothing here knows them any more, and an edit in such a
        // folder could never be sent.
        for id in kept {
            manager?.reimportItems(below: NSFileProviderItemIdentifier(id)) { e in
                if let e { log.error("kept item not offered again: \(String(describing: e), privacy: .public)") }
            }
        }
        return undecided.isEmpty
    }

    /// Block list edited. Blocking only stops syncing: items the Mac already has are never deleted, hidden or evicted
    /// here (before 4.4.6 they were reported deleted, so macOS removed the local copies, never-uploaded files
    /// included). They stay frozen as they are on the Mac and on the server (see apply, modify, delete).
    /// Unblocked items: their folders are listed again, so server changes made meanwhile come in. Folders that had
    /// skipped server items are rescanned. Returns true if the list changed.
    @discardableResult
    func applyBlocklistChange() -> Bool {
        let bl = BlocklistStore.shared.current
        let old = store.meta("blocklist_sig")
        if old == bl.signature { return false }
        try? store.db.tx {
            if let old {
                let was = Blocklist(patterns: old.split(separator: "\n").map(String.init))
                func relist(_ id: String) {
                    try? store.db.run("UPDATE items SET listed_etag = '' WHERE id = ? AND listed_etag IS NOT NULL", [id])
                }
                for e in store.subtree(of: Store.rootID) where e.id != Store.rootID
                    && was.isBlocked(e.path, isDirectory: e.isDir) && !bl.isBlocked(e.path, isDirectory: e.isDir) {
                    if e.isDir { relist(e.id) }
                    if let p = store.item(e.id)?.parent { relist(p) }
                    store.noteUnblocked(e.id)       // see resolveMissing
                }
                let parents = Set(store.skipped().filter { $0.origin == "server" }.map { $0.parent })
                for e in store.subtree(of: Store.rootID) where e.isDir && parents.contains(e.path) {
                    try? store.db.run("UPDATE items SET listed_etag = '' WHERE id = ? AND listed_etag IS NOT NULL", [e.id])
                }
                for s in store.skipped() where s.origin == "local"
                    && !bl.isBlocked(s.path, isDirectory: true) && !bl.isBlocked(s.path, isDirectory: false) {
                    store.removeSkipped(path: s.path)
                }
            }
            store.setMeta("blocklist_sig", bl.signature)
        }
        log.info("block list applied")
        return true
    }

    // MARK: - Mac → server

    /// True if a new local item must stay local (block list, symlink). Records it as skipped.
    func isExcluded(_ t: NSFileProviderItem) -> Bool {
        let type = t.contentType ?? .data
        guard let parentRel = store.relPath(of: t.parentItemIdentifier.rawValue) else { return false }
        let name = t.filename.precomposedStringWithCanonicalMapping
        let rel = joinPath(parentRel, name)
        if type.conforms(to: .symbolicLink) || Blocklist.serverRefuses(name)
            || BlocklistStore.shared.current.isBlocked(rel, isDirectory: type.conforms(to: .directory)) {
            store.addSkipped(path: rel, parent: parentRel, origin: "local")
            Notify.post(Notify.changed)
            return true
        }
        return false
    }

    /// The first free "name (conflict DATE n).ext" below `parentRel`. `existing` true: that name is taken by this very
    /// file (same size, modification second and content, see isThisFile), a conflict copy an earlier try made whose
    /// answer was lost (timeout, extension restarted): the caller must not upload it again and make "(conflict … 2)",
    /// "… 3" of the same file at every retry.
    func freeConflictName(parentRel: String, name: String, file: URL, size: Int64, mtime: Date?) async throws -> (String, String, existing: Bool) {
        for n in 1...50 {
            let c = conflictName(name, n: n)
            let p = full(joinPath(parentRel, c))
            do {
                let e = try await dav.stat(p)
                if !e.isDirectory, Store.alreadyUploaded(serverSize: e.size, serverMtime: e.mtime, size: size, mtime: mtime),
                   try await isThisFile(Store.record(for: e, parentID: "", old: nil, local: false, listed: nil, seq: 0), path: p,
                                        file: file, size: size, mtime: mtime) {
                    return (c, p, true)
                }
            } catch DAVError.notFound {
                noteBig(p, size: size, mtime: mtime)
                return (c, p, false)
            }
        }
        throw DAVError.http(409)
    }

    func create(_ t: NSFileProviderItem, fields: NSFileProviderItemFields, contents: URL?,
                options: NSFileProviderCreateItemOptions, progress: Progress) async throws -> (ItemRecord?, NSFileProviderItemFields, Bool) {
        reopenIfNeeded()
        let name = t.filename.precomposedStringWithCanonicalMapping
        let parentID = t.parentItemIdentifier.rawValue
        guard let parent = try lookup(parentID), parent.isDir, let parentRel = try path(of: parentID) else {
            throw FPErr.noSuchItem(parentID)
        }
        let rel = joinPath(parentRel, name)
        let isDir = (t.contentType ?? .data).conforms(to: .directory)
        let pending = fields.intersection(Self.unsupportedFields)
        if isExcluded(t) { throw FPErr.excluded() }
        try await ensureReachable()
        var path = full(rel)
        // A name that differs only in capitals: a folder goes into that one, a file is compared with it as with its own
        // name (below). The other systems can't show both.
        let twin = try await caseTwin(of: name, parentID: parentID, parentRel: parentRel).flatMap { $0.isDirectory == isDir ? $0 : nil }
        if let twin {
            log.notice("the server has this name in other capitals: \(rel, privacy: .public) -> \(twin.name, privacy: .public)")
            path = twin.path
        }

        if isDir {
            var listed: String? = nil
            do {
                try await dav.mkcol(path)
                await FolderNames.shared.made(path)
            } catch DAVError.alreadyExists {
                listed = ""                      // merge: list its server children at the next poll
            } catch DAVError.conflict {
                throw await notFound(parentID)   // renamed or deleted on the server: the next check finds out
            }
            let e = try await dav.stat(path)
            guard e.isDirectory else {
                let existing = try storeEntry(e, parentID: parentID, local: false)
                throw NSError.fileProviderErrorForCollision(with: Item(existing))
            }
            // (One PROPFIND per new folder, not two: on the loaded home server each took 10 s.)
            let r = try storeEntry(e, parentID: parentID, local: true, listed: listed ?? e.etag)
            store.removeSkipped(path: rel)
            if listed != nil { signalWorkingSet() }
            log.info("created folder \(rel, privacy: .public)")
            return (r, pending, false)
        }

        guard let contents else {
            if options.contains(.mayAlreadyExist) {
                do {
                    return (try await storeEntry(path: path, parentID: parentID, local: true), pending, false)
                } catch let e as DAVError where e.isTransient {
                    log.notice("re-import: server not answering (\(String(describing: e), privacy: .public)), retried later: \(rel, privacy: .public)")
                    throw fpError(e)                 // busy/offline: retried, not a refusal that deletes the Mac's file
                } catch is CancellationError {
                    throw FPErr.cancelled()
                } catch {
                    // not found etc.: no matching server item, handled below as before
                }
            }
            // nil without an error means "refused": the system deletes the source from the Mac. Apple's header allows
            // it only for a re-import (mayAlreadyExist) of an item that can't be matched with a server item, which is
            // kept as it was. For anything else (no contents for a file, a symlink) it would silently delete data.
            if options.contains(.mayAlreadyExist) { return (nil, [], false) }
            log.error("create: no contents for a file, not synced: \(rel, privacy: .public)")
            throw NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                          userInfo: [NSLocalizedDescriptionKey: "Cloud Sync can't send this item (no contents)."])
        }
        let (size, fileDate) = fileInfo(contents)
        let mtime = (t.contentModificationDate ?? nil) ?? fileDate
        let put: WebDAV.Sent
        do {
            if twin != nil { throw DAVError.preconditionFailed }
            noteBig(path, size: size, mtime: mtime)
            put = try await dav.uploadSent(file: contents, to: path, size: size, mtime: mtime, ifMatch: nil, createOnly: true, progress: progress)
        } catch DAVError.preconditionFailed {
            // The name is taken on the server.
            let existing = try await storeEntry(path: path, parentID: parentID, local: false)
            // Same size and same modification second (we send X-OC-Mtime): is this very file already there, e.g. a
            // retry after the extension restarted mid-upload? The content decides (isThisFile): until 4.6 size and second
            // did, and another device's file was taken for this one, which was then never sent.
            func alreadyThere() -> (ItemRecord?, NSFileProviderItemFields, Bool) {
                store.setMaterialized([existing.id], true)
                store.markShown([existing])          // this Mac's own file, and macOS gets it as this call's answer
                store.removeSkipped(path: rel)
                log.info("already on server: \(rel, privacy: .public)")
                return (store.item(existing.id) ?? existing, pending, false)
            }
            let sameSize = !existing.isDir && existing.size == size
            let sameSecond = mtime.map({ Int64($0.timeIntervalSince1970) == Int64(existing.mtime) }) == true
            if sameSize, sameSecond, try await isThisFile(existing, path: path, file: contents, size: size, mtime: mtime,
                                                          anySize: options.contains(.mayAlreadyExist)) { return alreadyThere() }
            // Re-import (macOS lost its records and offers every file on the Mac as new) of a file that was edited
            // here meanwhile: the server still holds the very version this Mac had (its content hash is on record), so
            // the Mac's file is that version plus a local edit. Sent as an edit of it (If-Match), not as a conflict
            // copy. 2026-12-10: a live page, rewritten by a routine during the re-import, became
            // a conflict copy, and the server kept the old page.
            // (Also tells an edit that kept the size from the same file: the hash decides, not the size.)
            if let edited = try await reimportEdit(existing, contents: contents, size: size, mtime: mtime, options: options,
                                                   path: path, parentID: parentID, rel: rel, progress: progress) {
                return (edited.item, pending, edited.fetch)
            }
            // Re-import without a record of the server's version, same size but another date: the same size alone
            // isn't the same file (an edit that kept the size was lost that way). The content decides; if it can't
            // be compared, both are kept.
            if sameSize, !sameSecond, options.contains(.mayAlreadyExist), try await sameAsServer(existing, path: path, file: contents) {
                return alreadyThere()
            }
            let (cname, cpath, there) = try await freeConflictName(parentRel: parentRel, name: name, file: contents, size: size, mtime: mtime)
            if !there {
                try await transfers.counting("upload", size) {
                    _ = try await dav.upload(file: contents, to: cpath, size: size, mtime: mtime, ifMatch: nil, createOnly: true, progress: $0)
                }
            }
            let r = try await storeEntry(path: cpath, parentID: parentID, local: true)
            await rememberContent(r, file: contents, size: size, onMac: true)
            signalWorkingSet()
            log.info("name taken, kept both: \(rel, privacy: .public) -> \(cname, privacy: .public)")
            return (r, pending, false)
        } catch DAVError.conflict {
            throw await notFound(parentID)
        }
        // The PUT's answer names the new file (id, ETag): no PROPFIND after it. On the home server a PROPFIND took
        // 7-13 s while files uploaded (2026-12-12), longer than the PUT, and held one of the 20 upload slots.
        let r: ItemRecord
        if let quick = storeUploaded(put, parent: parent, name: name, size: size, mtime: mtime) {
            r = quick
        } else {
            r = try await storeEntry(path: path, parentID: parentID, local: true)
        }
        // Recorded under the version this PUT made (the stat may already see someone else's save: then fetch it).
        var mine = r
        if !put.etag.isEmpty { mine.etag = put.etag }
        let other = replacedMeanwhile(put.etag, r, size: size, mtime: mtime)
        if !other || !put.etag.isEmpty { await rememberContent(mine, file: contents, size: size, onMac: true) }
        store.removeSkipped(path: rel)
        log.info("uploaded new \(rel, privacy: .public)")
        return (r, pending, other)
    }

    /// The server has another version by now than the one just sent (WebDAV.replacedMeanwhile): the Mac must fetch it.
    private func replacedMeanwhile(_ sent: String, _ now: ItemRecord, size: Int64, mtime: Date?) -> Bool {
        WebDAV.replacedMeanwhile(sent: sent, nowETag: now.etag, nowSize: now.size, nowMtime: now.mtime, size: size, mtime: mtime)
    }

    /// Records a file this Mac just created on the server from the PUT's answer alone. Nil (the caller asks the
    /// server) if the answer lacks the id or the ETag, there is no modification date to go by, or the id is known
    /// here as something else. Permissions are the folder's, as for any new file in it; the next listing of the
    /// folder corrects whatever differs.
    private func storeUploaded(_ put: WebDAV.Sent, parent: ItemRecord, name: String, size: Int64, mtime: Date?) -> ItemRecord? {
        guard !put.fileID.isEmpty, !put.etag.isEmpty, let mtime, put.fileID != store.meta("root_fileid") else { return nil }
        return try? store.db.tx { () -> ItemRecord? in
            let old = store.item(put.fileID)
            if let old, old.isDir || old.parent != parent.id || old.name != name { return nil }
            var perms = parent.perms.filter { $0 != "C" && $0 != "K" }
            if parent.perms.contains("C"), !perms.contains("W") { perms += "W" }
            let r = ItemRecord(id: put.fileID, parent: parent.id, name: name, isDir: false, etag: put.etag, size: size,
                               mtime: Double(Int64(mtime.timeIntervalSince1970)), perms: perms, listedEtag: nil,
                               pinned: old?.pinned ?? false, missing: false, seq: store.nextSeq(),
                               touched: Date().timeIntervalSince1970, materialized: true, lazy: old?.lazy ?? false)
            store.upsert(r)
            store.removeTombstone(put.fileID)
            return r
        }
    }

    /// See create(): a re-imported file whose name is taken by the server version this Mac had before. Returns nil
    /// when that can't be shown (no record of the server's version being on this Mac: a download handed to macOS
    /// doesn't count, macOS may have dropped it (Store.reimportMatch); an app-mode .live whose data block is not that
    /// version's, the server copy changed just now): the caller keeps both, as before.
    private func reimportEdit(_ existing: ItemRecord, contents: URL, size: Int64, mtime: Date?,
                              options: NSFileProviderCreateItemOptions, path: String, parentID: String, rel: String,
                              progress: Progress) async throws -> (item: ItemRecord, fetch: Bool)? {
        guard !existing.isDir, options.contains(.mayAlreadyExist), !existing.etag.isEmpty else { return nil }
        let known = store.contentHashes(existing.id)
        guard !known.isEmpty, let localHash = await ContentHash.of(contents) else { return nil }
        switch Store.reimportMatch(localHash: localHash, serverETag: existing.etag, known: known) {
        case .unknown:
            return nil
        case .same:                                              // the same bytes (the size check above missed it)
            store.setMaterialized([existing.id], true)
            store.markShown([existing])                          // as in create(): handed to macOS as the answer
            store.removeSkipped(path: rel)
            log.info("already on server: \(rel, privacy: .public)")
            return (store.item(existing.id) ?? existing, false)
        case .stale:
            // An older version this Mac had (the newer one's download was dropped while macOS rebuilt its records),
            // not an edit: sent with If-Match it would overwrite the server's newer version. Take the server's.
            store.setMaterialized([existing.id], true)
            store.markShown([existing])
            store.removeSkipped(path: rel)
            log.info("older version, not uploaded (re-import): \(rel, privacy: .public)")
            return (store.item(existing.id) ?? existing, true)
        case .edit:
            break
        }
        guard let base = known.first(where: { $0.etag == existing.etag }) else { return nil }
        // App-mode .live: its data may only go up as it is when it is the data of the server's version (see modify()).
        if let live = LiveLocal.isLive(existing.name) ? LiveLocal.read(contents) : nil,
           LiveLocal.dataHash(live.storage) != base.data { return nil }
        let sent: String
        do {
            noteBig(path, size: size, mtime: mtime)
            sent = try await dav.upload(file: contents, to: path, size: size, mtime: mtime, ifMatch: existing.etag,
                                        createOnly: false, progress: progress)
        } catch DAVError.preconditionFailed {
            return nil                                           // saved on the server just now: keep both
        }
        let r = try await storeAfterEdit(existing, sent: sent, path: path, parentID: parentID, size: size, mtime: mtime)
        var mine = r
        if !sent.isEmpty { mine.etag = sent }
        let other = replacedMeanwhile(sent, r, size: size, mtime: mtime)
        if !other || !sent.isEmpty { await rememberContent(mine, file: contents, size: size, hash: localHash, onMac: true) }
        store.removeSkipped(path: rel)
        log.info("uploaded edit (re-import) \(rel, privacy: .public)")
        return (r, other)
    }

    /// See create(): true only if the server's copy has the very bytes of `file` (downloaded and hashed; files up to
    /// sameCheckLimit). False when it differs or can't be compared (too big, gone, refused): the caller keeps both.
    /// Throws when the download fails for a reason that passes (server busy or gone, the password, a cancel): a
    /// comparison that did not finish says nothing, and "different" made a conflict copy of an identical file. The
    /// system retries the item later.
    func sameAsServer(_ existing: ItemRecord, path: String, file: URL, anySize: Bool = false) async throws -> Bool {
        guard !existing.isDir, anySize || existing.size <= Self.sameCheckLimit, let manager,
              let tmp = try? manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString),
              FolderZip.roomForFile(existing.size, free: FolderZip.freeSpace(at: tmp.deletingLastPathComponent())) else { return false }
        defer { try? FileManager.default.removeItem(at: tmp) }
        let resp: HTTPURLResponse
        do {
            resp = try await transfers.counting("download", existing.size) { try await dav.download(path, to: tmp, progress: $0, known: (existing.etag, existing.size)) }
        } catch let e as DAVError where e.isTransient {
            log.notice("compare with the server's copy not finished (\(String(describing: e), privacy: .public)), retried later: \(path, privacy: .public)")
            throw fpError(e)
        } catch is CancellationError {
            throw FPErr.cancelled()
        } catch {
            log.notice("compare with the server's copy failed (\(String(describing: error), privacy: .public)), both kept: \(path, privacy: .public)")
            return false
        }
        guard let serverHash = await ContentHash.of(tmp), let localHash = await ContentHash.of(file),
              Store.sameContent(local: localHash, server: serverHash) else {
            log.notice("compared with the server's copy (\(existing.size) bytes): different or not comparable, both kept: \(path, privacy: .public)")
            return false
        }
        log.info("compared with the server's copy (\(existing.size) bytes): the same")
        var got = existing
        let tag = WebDAV.etag(of: resp)
        if !tag.isEmpty { got.etag = tag }
        await rememberContent(got, file: tmp, size: fileInfo(tmp).0, hash: serverHash, onMac: true)   // the Mac's file's bytes
        return true
    }
    static let sameCheckLimit: Int64 = WebDAV.chunkThreshold

    /// A change made here. An edit of a file that is not at its path on the server any more: the server is searched for
    /// its file ID, once. Found, the edit goes to its new place (as any other edit: with If-Match, else as a conflict
    /// copy beside it); not found, it goes up as a new file under its old name. Until 4.6 the old name was made again
    /// next to the renamed file.
    func modify(_ item: NSFileProviderItem, base: NSFileProviderItemVersion, fields: NSFileProviderItemFields,
                contents: URL?, options: NSFileProviderModifyItemOptions, progress: Progress) async throws -> (ItemRecord?, NSFileProviderItemFields, Bool) {
        func go(_ looked: Found?) async throws -> (ItemRecord?, NSFileProviderItemFields, Bool) {
            try await send(item, base: base, fields: fields, contents: contents, options: options, progress: progress, looked: looked)
        }
        let id = item.itemIdentifier.rawValue
        guard fields.contains(.contents), contents != nil, id != Store.rootID,
              item.parentItemIdentifier != .trashContainer else { return try await go(.unsure) }
        do {
            return try await go(nil)
        } catch where Self.isNotThere(error) {
            let found = try await findAgain(id)
            // Not known whether it is there: a file this Mac still has on record waits for the next check.
            if found == .unsure, try lookup(id) != nil { throw error }
            return try await go(found)
        }
    }

    /// See `modify`. `looked`: what the search for the file ID said, nil before it.
    private func send(_ item: NSFileProviderItem, base: NSFileProviderItemVersion, fields: NSFileProviderItemFields,
                      contents: URL?, options: NSFileProviderModifyItemOptions, progress: Progress,
                      looked: Found?) async throws -> (ItemRecord?, NSFileProviderItemFields, Bool) {
        reopenIfNeeded()
        let id = item.itemIdentifier.rawValue
        guard var r = try (looked == .gone ? nil : lookup(id)) else {
            // Unknown, but blocked where the Mac has it: a frozen item the app forgot (FrozenCleanup) that is still
            // here after all (say, renamed just then). It stays on this Mac as a local-only item; "no such item"
            // would make the system delete it.
            if let parentRel = try path(of: item.parentItemIdentifier.rawValue),
               BlocklistStore.shared.current.isBlocked(joinPath(parentRel, item.filename.precomposedStringWithCanonicalMapping),
                                                       isDirectory: (item.contentType ?? .data).conforms(to: .directory)) {
                throw FPErr.excluded()
            }
            // Deleted on the server (a check recorded it) while it was edited here. "No such item" makes macOS remove
            // its copy together with the edit of this very call: the edit goes up as a new file instead, and macOS
            // takes that one in its place.
            let parentID = item.parentItemIdentifier.rawValue
            if fields.contains(.contents), let contents, parentID != NSFileProviderItemIdentifier.trashContainer.rawValue {
                if looked == nil { throw FPErr.busy(DAVError.notFound) }        // searched for first
                guard try lookup(parentID) != nil else {
                    // Its folder is gone too: macOS hears of both deletions and creates what was edited again.
                    signalWorkingSet()
                    throw FPErr.busy(DAVError.notFound)
                }
                log.notice("edited here, deleted on the server: uploaded as a new file: \(item.filename, privacy: .public)")
                let made = try await create(item, fields: fields, contents: contents, options: [], progress: progress)
                // (No deletion for macOS: it drops the old item itself when the answer is another one.)
                if let new = made.0, new.id != id, store.item(id) != nil { try store.db.tx { store.deleteSubtree(id, tombstone: false, seq: 0) } }
                return (made.0, made.1, true)
            }
            throw FPErr.noSuchItem(id)
        }
        let pending = fields.intersection(Self.unsupportedFields)
        if id == Store.rootID { return (r, pending, false) }
        if item.parentItemIdentifier.rawValue == r.parent { store.moveDone(id) }    // moved back before the move was sent
        let newName = fields.contains(.filename) ? item.filename.precomposedStringWithCanonicalMapping : r.name
        let newParent = fields.contains(.parentItemIdentifier) ? item.parentItemIdentifier.rawValue : (r.parent ?? Store.rootID)
        if newParent == NSFileProviderItemIdentifier.trashContainer.rawValue {
            // Trash is not synced: treat "move to trash" as a delete (Nextcloud keeps its own trash bin).
            // Changed on the server since the version moved to the trash: nothing deleted, the server's version stays.
            // A folder has no contents to fetch: only a file's server version is asked for again.
            if let cur = try await deleteOnServer(id, options: [.recursive], base: base) { return (cur, pending, !cur.isDir) }
            return (nil, [], false)
        }
        /// No place for it in the database (its folder was deleted on the server). With an edit in this call never "no
        /// such item" (see `notFound`): macOS hears of the deletion and creates what was edited again.
        func placeless(_ who: String) -> NSError {
            guard fields.contains(.contents), contents != nil else { return FPErr.noSuchItem(who) }
            signalWorkingSet()
            return FPErr.busy(DAVError.notFound)
        }
        guard let oldRel = try path(of: id) else { throw placeless(id) }
        guard try lookup(newParent) != nil, let newParentRel = try path(of: newParent) else { throw placeless(newParent) }
        let newRel = joinPath(newParentRel, newName)
        if BlocklistStore.shared.current.isBlocked(oldRel, isDirectory: r.isDir) {
            // Blocked after it was synced (frozen): the change stays on this Mac and is not sent. The system keeps the
            // item as a local-only (excluded) item and then calls deleteItem, which leaves the server copy alone (see
            // delete). Nothing is removed from the Mac.
            store.addSkipped(path: newRel, parent: newParentRel, origin: "local")
            Notify.post(Notify.changed)
            throw FPErr.excluded()
        }
        if newRel != oldRel, Blocklist.serverRefuses(newName) || BlocklistStore.shared.current.isBlocked(newRel, isDirectory: r.isDir) {
            // Renamed/moved to a blocked name: it becomes local only, and the server's copy stays as it is. (The system
            // then deletes the item: see forgetIfBlocked. Until 4.6 that deletion went to the server.)
            try await leaveOnServer(r, rel: oldRel, newRel: newRel, newParentRel: newParentRel, edited: fields.contains(.contents) && contents != nil)
            throw FPErr.excluded()
        }
        // Has it a name that syncs again? Only a rename or a move says so: macOS can send something else of the item before
        // the deletion that the note is for, with either name. Its new name still blocked: nothing is sent.
        let nameNow = item.filename.precomposedStringWithCanonicalMapping
        if !Blocklist.serverRefuses(nameNow), let p = try path(of: item.parentItemIdentifier.rawValue),
           !BlocklistStore.shared.current.isBlocked(joinPath(p, nameNow), isDirectory: r.isDir) {
            if fields.contains(.filename) || fields.contains(.parentItemIdentifier) {
                do { try store.forgetLeft(id) } catch { throw FPErr.storeUnavailable(String(describing: error)) }
            }
        } else {
            let stays: Bool
            do { stays = try store.leftThere().contains(id) } catch { throw FPErr.storeUnavailable(String(describing: error)) }
            if stays { throw FPErr.excluded() }
        }
        if newParent != r.parent {
            // Another device put the new folder into this very one meanwhile: the server's order stays (macOS moves the
            // item back from this answer).
            if store.isInside(newParent, folderID: id) {
                log.notice("move refused, the new folder is inside this one on the server: \(oldRel, privacy: .public) -> \(newRel, privacy: .public)")
                return (r, pending, false)
            }
            try store.noteMove(id, to: newParent)       // until it is on the server, its old folder is not deleted there
        }
        try await ensureReachable()

        if newRel != oldRel {
            let from = full(oldRel), to = full(newRel)
            // Is it this item that the server has there? Until 4.5.19 nobody asked, and another device's item that had
            // got the name meanwhile was renamed or moved instead.
            let (place, version) = try await placeForMove(id, from: from, to: to)
            if place == .elsewhere { throw await notFound(id) }
            do {
                if place == .here {
                    try await dav.move(from, to: to, ifMatch: r.isDir ? nil : version)
                } else {
                    log.info("move had landed before: \(oldRel, privacy: .public) -> \(newRel, privacy: .public)")
                }
            } catch DAVError.preconditionFailed {
                let existing: ItemRecord
                do {
                    existing = try await storeEntry(path: full(newRel), parentID: newParent, local: false)
                } catch DAVError.notFound {
                    throw FPErr.busy(DAVError.busy("changed on the server during the rename"))      // the new name is free
                }
                throw NSError.fileProviderErrorForCollision(with: Item(existing))
            } catch DAVError.notFound {
                // A MOVE that landed but whose answer was lost, sent again, gets 404 (the old path is gone). That is
                // not "deleted": an unsent edit of the item would be dropped. Only if the item is at neither path.
                switch try await placeForMove(id, from: from, to: to).0 {
                case .landed: log.info("move had landed before: \(oldRel, privacy: .public) -> \(newRel, privacy: .public)")
                case .here: throw FPErr.busy(DAVError.notFound)      // still there: the 404 was something else
                case .elsewhere: throw await notFound(id)
                }
            } catch DAVError.conflict {
                throw await notFound(newParent)       // renamed or deleted on the server: the next check finds out
            } catch let e as DAVError where Store.refusesRename(e) {
                // The answer is the item as the server has it, so it gets its old name and place back here; an edit in this
                // call goes there. Until 4.6 the new name stayed on this Mac, where nobody else saw it.
                store.moveDone(id)
                store.addHistory(kind: "renameRefused", name: r.name, error: "The server did not allow the rename to “\(newRel)”. The old name is back.")
                log.notice("rename refused by the server (\(String(describing: e), privacy: .public)), undone: \(oldRel, privacy: .public) -> \(newRel, privacy: .public)")
                return try await send(item, base: base, fields: fields.subtracting([.filename, .parentItemIdentifier]),
                                      contents: contents, options: options, progress: progress, looked: looked)
            }
            r = try store.recordMove(id, name: newName, parent: newParent, last: r)
            log.info("moved \(oldRel, privacy: .public) -> \(newRel, privacy: .public)")
        }

        var shouldFetch = false
        if fields.contains(.contents), !r.isDir, let contents {
            let (size, fileDate) = fileInfo(contents)
            let mtime = (item.contentModificationDate ?? nil) ?? fileDate
            let baseTag = base.contentVersion == NSFileProviderItemVersion.beforeFirstSyncComponent
                ? "" : (String(data: base.contentVersion, encoding: .utf8) ?? "")
            // nil: no version is known that this edit was made from. Nothing is replaced then, both are kept.
            let expected = Store.knownETag(base: base.contentVersion, recorded: r.etag, unseen: r.unseen != 0)
            // The system's base version was on this Mac: a later re-import may take the file as an edit of it.
            if !baseTag.isEmpty { store.confirmOnMac([id: baseTag]) }
            let path = full(newRel)
            let live = LiveLocal.isLive(newName) ? LiveLocal.read(contents) : nil
            let known = store.contentHashes(id)                 // newest first
            let baseRow = expected.flatMap { tag in known.first { $0.etag == tag } }
            var localHash: String?
            if known.contains(where: { $0.size == size }) { localHash = await ContentHash.of(contents) }
            // Not an edit: the very bytes the Mac got for (or sent as) its base version. macOS reported such "changes"
            // while the menu bar app saved a .live straight to the server; uploaded with the old ETag they got 412 and
            // a conflict copy each time (17 copies, 2026-11-11). An app-mode .live handed back whole as an older
            // version isn't skipped here: it may be a deliberate restore, so it merges below (its page code with the
            // server's data; nothing is sent when the code is the server's).
            var same = baseRow.flatMap { b in localHash == b.hash ? b : nil }
            if same == nil, let h = localHash, baseRow == nil, let newest = known.first, newest.hash == h {
                same = newest           // we answered with a newer version the system hasn't fetched yet: still our bytes
            }
            if let same {
                do {
                    let e = try await dav.stat(path)
                    guard e.fileID == id else { throw await notFound(id) }      // another item has the name by now
                    let current = try storeEntry(e, parentID: newParent, local: false)
                    store.markShown([current])           // macOS gets it as this call's answer
                    log.info("unchanged, not uploaded: \(newRel, privacy: .public)")
                    return (current, pending, current.etag != same.etag)   // server moved on: take its version
                } catch DAVError.notFound {
                    return (r, pending, false)          // deleted on the server: the next poll removes it here too
                }
            }
            // App-mode .live: data the Mac had in a known version (the base's or older) wasn't edited here, so the
            // server's (maybe newer) data may replace it. Any other data is a new edit: never drop it.
            let liveData = live.map { LiveLocal.dataHash($0.storage) }
            let staleData = liveData.map { d in known.contains { $0.data == d || $0.hash == localHash } } ?? false
            func mergeLive(_ page: LiveLocal.Page) async throws -> (item: ItemRecord, fetch: Bool)? {
                do { return try await mergeLiveApp(page, id: id, path: path, parentID: newParent, keepData: !staleData) }
                catch DAVError.notFound { throw await notFound(id) }
            }
            // Changed on both sides: keep both. The local copy becomes "name (conflict DATE).ext"; returns the server item.
            var keptBoth = true                  // false: the server's copy was this very edit (keepBoth)
            func keepBoth() async throws -> ItemRecord {
                let e: DAVEntry
                do {
                    e = try await dav.stat(path)
                } catch DAVError.notFound {
                    throw await notFound(id)      // moved or deleted on the server: asked again after the next check
                }
                // Another item has the name by now (names swapped, or this one deleted and a new one made). Answering
                // with that one makes macOS take it for this item and remove this one from the Mac.
                guard e.fileID == id else { throw await notFound(id) }
                // Not `local`: it is the server's version. Marked as shown only once this call answers with it, else a
                // failure below would leave it recorded as known here.
                let current = try storeEntry(e, parentID: newParent, local: false)
                store.setMaterialized([id], true)
                // An edit whose PUT or MOVE landed but whose answer was lost comes back as 412 against its own bytes:
                // if the server's copy is the very file, it is adopted (its ETag recorded), no copy of it is made.
                // Too big to compare (over 64 MB): only when this Mac sent such a file there (isThisFile); else a 412
                // after an edit whose answer was lost made a second 64 MB+ upload.
                if try await isThisFile(current, path: path, file: contents, size: size, mtime: mtime) {
                    if size > Self.sameCheckLimit { await rememberContent(current, file: contents, size: size, onMac: true) }
                    log.info("server copy is this very edit (an earlier answer was lost), no conflict copy: \(newRel, privacy: .public)")
                    keptBoth = false
                    store.markShown([current])
                    return store.item(current.id) ?? current
                }
                let (cname, cpath, there) = try await freeConflictName(parentRel: newParentRel, name: newName, file: contents, size: size, mtime: mtime)
                if !there {
                    try await transfers.counting("upload", size) {
                        _ = try await dav.upload(file: contents, to: cpath, size: size, mtime: mtime, ifMatch: nil, createOnly: true, progress: $0)
                    }
                }
                try await storeEntry(path: cpath, parentID: newParent, local: true)
                store.markShown([current])
                signalWorkingSet()
                log.info("conflict, kept both: \(newRel, privacy: .public) + \(cname, privacy: .public)")
                return current
            }
            // App-mode .live: send its bytes as they are only if its data block is the base's (a page-code edit) or new
            // with a known base (edited here: If-Match guards it). Older data, or no record of the base (before this
            // check existed, or right after a merge below, before the system fetched it): merge with the server's.
            var merged: (item: ItemRecord, fetch: Bool)?
            var conflict = false
            if live != nil, let data = liveData {
                let trusted = baseRow != nil && (data == baseRow?.data || !staleData)
                if !trusted, let live {
                    merged = try await mergeLive(live)
                    conflict = merged == nil && !staleData      // new data, the server's differs: an upload would drop it
                }
            }
            if let merged {
                r = merged.item
                shouldFetch = merged.fetch
                log.info("page edit merged with server data: \(newRel, privacy: .public)")
            } else if conflict || expected == nil {     // (never sent without a version: it would replace whatever is there)
                r = try await keepBoth()
                shouldFetch = keptBoth
            } else {
                do {
                    noteBig(path, size: size, mtime: mtime)
                    let sent = try await dav.upload(file: contents, to: path, size: size, mtime: mtime, ifMatch: expected,
                                                    createOnly: false, progress: progress)
                    r = try await storeAfterEdit(r, sent: sent, path: path, parentID: newParent, size: size, mtime: mtime)
                    // Recorded under the version this PUT made: a later save by someone else (seen by the stat) isn't ours.
                    var mine = r
                    if !sent.isEmpty { mine.etag = sent }
                    let other = replacedMeanwhile(sent, r, size: size, mtime: mtime)
                    if !other || !sent.isEmpty { await rememberContent(mine, file: contents, size: size, hash: localHash, onMac: true) }
                    if other { shouldFetch = true }                   // saved again right after us: take that version
                    log.info("uploaded edit \(newRel, privacy: .public)")
                } catch DAVError.preconditionFailed {
                    // App-mode .live: the server has newer data (menu bar app), the Mac newer page code: one file.
                    // Unless the local data is a new edit the server doesn't hold: then keep both.
                    if let live, let m = try await mergeLive(live) {
                        r = m.item
                        shouldFetch = m.fetch
                        log.info("page edit merged with server data: \(newRel, privacy: .public)")
                    } else {
                        r = try await keepBoth()
                        shouldFetch = keptBoth
                    }
                }
            }
        }
        return (r, pending, shouldFetch)
    }

    /// The record of a file whose edit was just sent (`sent` = the new ETag): the server's own answer (PROPFIND). If that
    /// request fails (busy or gone right after a big upload, the home server answers slowly then), the record is made
    /// from the PUT's answer: the edit is on the server, and an error here made the system send the same edit again.
    /// That PUT got 412 against its own version, and for a file over 64 MB (no content comparison) it became a second
    /// upload as a conflict copy. Without an ETag in the answer the error stays.
    private func storeAfterEdit(_ old: ItemRecord, sent: String, path: String, parentID: String, size: Int64,
                                mtime: Date?) async throws -> ItemRecord {
        do {
            return try await storeEntry(path: path, parentID: parentID, local: true)
        } catch DAVError.notFound {
            throw DAVError.notFound
        } catch {
            guard !sent.isEmpty, let mtime else { throw error }
            log.notice("edit sent, the server's record not read (\(String(describing: error), privacy: .public)): kept from the answer: \(path, privacy: .public)")
            return try store.db.tx {
                var r = old
                r.parent = parentID; r.etag = sent; r.size = size; r.mtime = Double(Int64(mtime.timeIntervalSince1970))
                r.touched = Date().timeIntervalSince1970; r.seq = store.nextSeq(); r.materialized = true; r.missing = false
                r.unseen = 0                    // this Mac's own version now
                store.upsert(r)
                store.removeTombstone(r.id)
                return r
            }
        }
    }

    /// Where the server has the item (by file ID) that is to be moved, and its version at the old place (for the MOVE's
    /// If-Match: the very item that was looked at). Network errors propagate.
    private func placeForMove(_ id: String, from: String, to: String) async throws -> (Store.MovePlace, String) {
        func at(_ path: String) async throws -> DAVEntry? {
            do { return try await dav.stat(path) } catch DAVError.notFound { return nil }
        }
        let old = try await at(from)
        if let old, old.fileID == id { return (.here, old.etag) }
        let new = try await at(to)
        return (Store.movePlace(id, atOld: old?.fileID, atNew: new?.fileID), "")
    }

    /// `base`: the version the system deletes (deleteItem's baseVersion). Refused (the system keeps the server's
    /// version) when the server holds a newer one.
    func delete(_ id: String, options: NSFileProviderDeleteItemOptions, base: NSFileProviderItemVersion? = nil) async throws {
        if let cur = try await deleteOnServer(id, options: options, base: base) {
            throw NSError.fileProviderErrorForRejectedDeletion(of: Item(cur))
        }
    }

    /// Deletes on the server, then here. Returns the server's item instead when the deletion was refused because the
    /// item changed there since the version the system deletes (nothing deleted; the system takes that version).
    func deleteOnServer(_ id: String, options: NSFileProviderDeleteItemOptions,
                        base: NSFileProviderItemVersion?) async throws -> ItemRecord? {
        reopenIfNeeded()
        guard let r = try lookup(id), let rel = try path(of: id) else { return nil }   // unknown: nothing on the server
        if id == Store.rootID { throw NSError.fileProviderErrorForRejectedDeletion(of: Item(r)) }
        if try forgetIfBlocked(r, rel: rel) { return nil }
        try await ensureReachable()
        store.moveDone(id)                      // a move of it that never got through is not wanted any more
        let path = full(rel)
        // "Not found" anywhere below means the server copy is already gone: the deletion is done (`finishDelete` with
        // `notThere`: its folder is listed again, in case it only has another name). (Before 4.5.4 a 404 from the checks
        // here came back as a plain error, and the system retried that deletion for good.)

        // Changed on the server since: the deletion is refused and the Mac takes the server's version.
        func refused() async throws -> ItemRecord? {
            let e: DAVEntry
            do { e = try await dav.stat(path) } catch DAVError.notFound { return nil }      // deleted there just now
            guard e.fileID == id else {
                // Another item has the name: this one was renamed or moved by another device. It stays, and the next
                // check brings its new place. (Until 4.5.19 macOS was answered with the other item.)
                store.relistFolder(of: id)
                signalWorkingSet()
                return store.item(id) ?? r
            }
            return try storeEntry(e, parentID: r.parent ?? Store.rootID, local: false)
        }
        // Refused for good (the system keeps the item), not a plain error the system would send again forever. Only a
        // busy or unreachable server, the password or a cancel throw. Logged at the default level with the reason
        // (4.5.12 refused every folder deletion without a word).
        // `told`: a sentence for the user (menu, Settings → History).
        func refuse(_ why: String, told: String? = nil) async throws -> ItemRecord? {
            log.notice("deletion refused, \(r.isDir ? "folder" : "file", privacy: .public) kept (\(why, privacy: .public)): \(rel, privacy: .public)")
            func tell() {
                store.addHistory(kind: "deleteRefused", name: r.name, error: "Not deleted: " + (told ?? "it could not be checked on the server, or the server did not allow it."))
                Notify.post(Notify.changed)
            }
            do {
                if let cur = try await refused() { tell(); return cur }
                return try finishDelete(id, rel, notThere: true)
            } catch let e as DAVError where e.isTransient {
                throw e
            } catch {
                tell()
                return store.item(id) ?? r
            }
        }

        guard r.isDir else {
            // If-Match: the version the system deletes (not the newest ETag here: a poll may have seen another device's
            // edit the Mac never got). Without one nothing is deleted: the request would take whatever is there.
            guard let ifMatch = Store.knownETag(base: base?.contentVersion ?? NSFileProviderItemVersion.beforeFirstSyncComponent,
                                                recorded: r.etag, unseen: r.unseen != 0) else {
                return try await refuse("the version deleted here is not known")
            }
            do {
                try await dav.delete(path, ifMatch: ifMatch)
            } catch DAVError.notFound {
                return try finishDelete(id, rel, notThere: true)
            } catch DAVError.preconditionFailed {
                return try await refuse("changed on the server since the version deleted here", told: "it was changed online meanwhile.")
            } catch DAVError.forbidden {
                return try await refuse("the server does not allow the deletion (403)")
            } catch DAVError.locked {
                return try await refuse("locked on the server (423)")
            }
            return try finishDelete(id, rel)
        }

        // A folder: never If-Match. Sabre (Nextcloud) has no ETag for a collection in its precondition check, so any
        // If-Match on a folder is 412: 4.5.11-12 refused every folder deletion, an empty new one too (2026-12-13).
        // The check is ours instead: everything the server has below it, at every level, must be known here as it
        // is (files at the same ETag), else items another device added or changed would go with it.
        //
        // Something may change on the server while its listings are read, so after them the folder is asked once more:
        // with the ETag it had at the beginning nothing in it was changed, however deep (Nextcloud gives every folder
        // above a change a new one). Else all of it is looked at again, three times at most.
        let looking = Date()
        for attempt in 1...3 {
            // A file moved out of it here whose move is not on the server yet would be deleted with it. The deletion
            // waits; if the move does not get through, the folder stays.
            if let m = try store.movingOut(of: id) {
                let name = store.item(m.id)?.name ?? m.id
                switch Store.moveAnswer(await placeOnMac(m.id, folder: id), age: Date().timeIntervalSince1970 - m.at) {
                case .drop:
                    log.notice("\(name, privacy: .public) is not moved out of \(rel, privacy: .public) any more")
                    store.moveDone(m.id)
                    if try store.movingOut(of: id)?.id == m.id { throw FPErr.storeUnavailable("a note could not be removed") }
                    return try await deleteOnServer(id, options: options, base: base)
                case .wait:
                    log.notice("deletion waits for \(name, privacy: .public), moved out of \(rel, privacy: .public)")
                    throw FPErr.busy(DAVError.busy("\(name) is moved out of the folder first"))
                case .refuse:
                    return try await refuse("\(name) was moved out of it here, and the server has not taken that",
                                            told: "“\(name)” was moved out of it, and that is not online yet.")
                case .refuseOnce:
                    let kept = try await refuse("\(name) was moved out of it here, and macOS does not say where it is now",
                                                told: "“\(name)” had been moved out of it. Please look, and delete the folder again if it is no longer needed.")
                    store.moveDone(m.id)            // (after the refusal: one that failed is asked for again)
                    return kept
                }
            }
            let entries: [DAVEntry]
            let seen: String                 // the folder's version when its content was looked at
            do {
                if options.contains(.recursive) {
                    guard let all = try await folderTree(path, id: id) else {
                        // (Also the answer for a folder too big to walk: that took long, and is not done three times.)
                        if attempt < 3, Date().timeIntervalSince(looking) < 60 { continue }
                        return try await refuse("changed while listed, or too big to check")
                    }
                    entries = all
                } else {
                    entries = try await dav.propfind(path, depth: 1, keepUnclear: true)
                }
                switch store.mayDelete(id, entries: entries, recursive: options.contains(.recursive), root: remoteRoot,
                                       blocklist: BlocklistStore.shared.current) {
                case .go(let etag): seen = etag
                case .notThis: return try await refuse("not the same folder on the server", told: "another folder has its name online.")
                case .notEmpty: throw NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.directoryNotEmpty.rawValue)
                case .blocked(let blocked):
                    return try await refuse("the server has a blocked item below it: \(blocked)",
                                            told: "“\(blocked)” is in it online. Its name is blocked, so this Mac does not show it.")
                case .unseen(let unknown):
                    // Never-listed folders below are marked so the next check lists them: the item is then known
                    // here, and a later deletion can go through (else it would be refused again and again).
                    let marked = store.markUnlistedForListing(under: id)
                    if marked > 0 { log.notice("deletion refused: \(marked) never-listed folder(s) below \(rel, privacy: .public) will be listed at the next check") }
                    // macOS is asked to fetch the changes now: an item it was not handed yet is then shown on the
                    // Mac, and a deletion after that is the user's word on it too.
                    store.resendUnseen(below: id)
                    signalWorkingSet()
                    return try await refuse("the server has an item below it this Mac doesn't have as it is: \(unknown)",
                                            told: "this is in it online, and this Mac did not have it like that: \(unknown)")
                }
                let now = try await dav.stat(path)
                if try !Store.isUnchanged(now, id: id, etag: seen) || store.movingOut(of: id) != nil {
                    if attempt < 3 { continue }
                    return try await refuse("changed while it was looked at", told: "something in it was being changed online.")
                }
            } catch DAVError.notFound {
                return try finishDelete(id, rel, notThere: true)
            } catch let e as DAVError where !e.isTransient {
                return try await refuse("its contents on the server could not be listed: \(e)")
            }
            break
        }
        do {
            try await dav.delete(path)
        } catch DAVError.notFound {
            return try finishDelete(id, rel, notThere: true)
        } catch DAVError.preconditionFailed {
            return try await refuse("the server answered 412 without a precondition")
        } catch DAVError.forbidden {
            return try await refuse("the server does not allow the deletion (403)")
        } catch DAVError.locked {
            return try await refuse("locked on the server (423)")
        }
        return try finishDelete(id, rel)
    }

    /// `notThere`: the server had nothing at the path. The item may only have another name or place there: its folder is
    /// listed again at the next check, which brings it back then. Until 4.5.19 it stayed on the server and was never
    /// shown on this Mac again.
    private func finishDelete(_ id: String, _ rel: String, notThere: Bool = false) throws -> ItemRecord? {
        try store.db.tx {
            if notThere { store.relistFolder(of: id) }
            store.deleteSubtree(id, tombstone: true, seq: store.nextSeq())
        }
        if notThere { signalWorkingSet() }
        log.info("deleted \(rel, privacy: .public)")
        return nil
    }

    /// Everything the server has below a folder, at every level, for the check before deleting it (deleteOnServer). Depth
    /// infinity when the server really answers it; Nextcloud with infinity turned off answers Depth 1 (or an error),
    /// and the files inside the sub-folders were not checked at all: then folder by folder. Nil: the folder changed
    /// while it was listed, or is too big to walk. Throws 404 of the folder itself and errors of the walk.
    private func folderTree(_ path: String, id: String) async throws -> [DAVEntry]? {
        do {
            let all = try await dav.propfind(path, depth: -1, keepUnclear: true)
            if Store.listingRecursed(all, folderID: id) { return all }
            log.notice("delete: Depth infinity answered with one level, listing folder by folder: \(path, privacy: .public)")
        } catch let e as DAVError where e.isTransient && !e.isUnreachable {
            throw e                                              // password, cancel
        } catch DAVError.notFound {
            throw DAVError.notFound
        } catch {
            log.notice("delete: Depth infinity failed (\(String(describing: error), privacy: .public)), listing folder by folder")
        }
        return try await Store.listByLevels(path, folderID: id) { try await self.dav.propfind($0, depth: 1, keepUnclear: true) }
    }

    /// Blocked (frozen) item that the system deletes: a local deletion, or the system dropping an item it keeps
    /// local-only after excludedFromSync (see modify). Not sent: the server copy stays. Forgotten here without a
    /// tombstone (the system already removed it from its own set; a tombstone would report a deletion back).
    /// Returns false if the item isn't blocked.
    ///
    /// `r`, `rel`: the record and path the caller read (`lookup`, `path(of:)`). Until 4.5.17 this read them again
    /// with reads that answer nil when the database can't be read: "not blocked", and the caller went on to delete
    /// the frozen item on the server.
    ///
    /// The same for an item that was renamed to a blocked name here (leaveOnServer): the server's copy comes back under
    /// its name at the next check. Throws when the database can't say: never "not blocked" then.
    func forgetIfBlocked(_ r: ItemRecord, rel: String) throws -> Bool {
        do {
            if r.id != Store.rootID, try store.isLeft(r.id) {
                try store.dropLeft(r.id)
                signalWorkingSet()
                log.info("only on this Mac now, server copy kept: \(rel, privacy: .public)")
                return true
            }
        } catch { throw FPErr.storeUnavailable(String(describing: error)) }
        guard r.id != Store.rootID, BlocklistStore.shared.current.isBlocked(rel, isDirectory: r.isDir) else { return false }
        // Not forgotten when the write fails: the record stays frozen as it is, and the app's FrozenCleanup forgets
        // it once it is gone from this Mac. The server copy is kept either way.
        try? store.db.tx { store.deleteSubtree(r.id, tombstone: false, seq: 0) }
        log.info("blocked, server copy kept: \(rel, privacy: .public)")
        return true
    }

    /// The file from a folder zip (ZipPrefetch), if it is part of one: nil = download it with fetch.
    /// From the cache it is a rename: the content hash was taken while unpacking.
    func fetchFromZip(_ id: String, progress: Progress) async -> (URL, ItemRecord)? {
        reopenIfNeeded()
        guard let (url, r, hash) = await zip.content(id, progress: progress) else { return nil }
        await rememberContent(r, file: url, size: r.size, hash: hash, onMac: false)    // handed over, maybe dropped
        log.debug("from folder zip: \(id, privacy: .public)")
        return (url, r)
    }

    func fetch(_ id: String, progress: Progress) async throws -> (URL, ItemRecord) {
        reopenIfNeeded()
        guard var r = try lookup(id), !r.isDir, let rel = try path(of: id) else { throw FPErr.noSuchItem(id) }
        try await ensureReachable()
        guard let manager else { throw FPErr.generic(DAVError.badResponse) }
        let dest = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
        guard FolderZip.roomForFile(r.size, free: FolderZip.freeSpace(at: dest.deletingLastPathComponent())) else {
            log.error("not enough free disk space for \(r.size) bytes: \(rel, privacy: .public)")
            throw NSError(domain: NSCocoaErrorDomain, code: NSFileWriteOutOfSpaceError)
        }
        let got: String
        do {
            let (path, known) = (full(rel), (etag: r.etag, size: r.size))
            let resp: HTTPURLResponse
            do {
                resp = try await dav.download(path, to: dest, progress: progress, known: known, ifMatch: r.etag)
            } catch DAVError.preconditionFailed {
                // Another version there by now, or another file: what comes without the condition is looked at below.
                resp = try await dav.download(path, to: dest, progress: progress, known: known)
            }
            got = WebDAV.etag(of: resp)
        } catch DAVError.notFound {
            throw await notFound(id)
        }
        r.size = fileInfo(dest).0
        // Not the version on record: a newer one of this file, or another item that has got its name (names swapped on
        // another device). The bytes of another item must not go under this one's id: this Mac would keep them, and an
        // edit of them would replace this item's content on the server.
        if got.isEmpty || got != r.etag {
            var found: DAVEntry?
            do {
                found = try await pollFind(rel, depth: 0).first
            } catch DAVError.notFound {
                // gone meanwhile
            } catch {
                try? FileManager.default.removeItem(at: dest)
                throw error
            }
            guard let now = found, now.fileID == id else {
                try? FileManager.default.removeItem(at: dest)
                throw await notFound(id)
            }
            // The version these bytes are, recorded too: an edit of them is then an edit of that one, not a conflict.
            // (Not when a check gave the item another place meanwhile.)
            if !got.isEmpty, now.etag == got, try path(of: id) == rel {
                r = try storeEntry(now, parentID: r.parent ?? Store.rootID, local: false)
            }
        }
        // Recorded under the version the GET answered with (else the one we report: the bytes are that or newer).
        // See modify()'s unchanged check.
        var mine = r
        if !got.isEmpty { mine.etag = got }
        await rememberContent(mine, file: dest, size: r.size, onMac: false)    // handed over, maybe dropped
        log.info("downloaded \(rel, privacy: .public)")
        return (dest, r)
    }

    // MARK: - Actions

    /// "Always Keep on This Mac" (pin) or "Keep Only in Cloud" (cloudOnly).
    /// Throws when the database can't be written: nothing changed, and Finder is told so.
    func setKeep(_ ids: [String], pinned: Bool) throws {
        do { try store.setKeep(ids, pinned: pinned) } catch { throw FPErr.storeUnavailable(String(describing: error)) }
    }

    /// Removes the local copies but keeps everything in the cloud. Waits for the system to see the new policy.
    func evict(_ ids: [String], done: (() -> Void)? = nil) {
        guard let m = manager else {
            if done != nil { expiringLock.withLock { expiring.subtract(ids) } }     // tried again at the next check
            return
        }
        m.signalEnumerator(for: .workingSet) { _ in }
        Task {
            for id in ids {
                let kept = await evictTree(id, m)
                if kept > 0 {
                    let name = store.item(id)?.name ?? id
                    log.info("keep only in cloud: \(kept) item(s) stay on this Mac in \(name, privacy: .public)")
                    store.addHistory(kind: "cloudonlyPartial", name: name, error: nil)
                    Notify.post(Notify.changed)
                }
            }
            done?()
        }
    }

    /// Evicts one item; returns how many items had to stay on the Mac.
    /// A folder holding things that are never synced (block list: .git, .DS_Store, node_modules…) or unsynced
    /// edits can't be evicted as a whole (nonEvictableChildren): evict what's synced inside it, one level at a time.
    private func evictTree(_ id: String, _ m: NSFileProviderManager) async -> Int {
        switch store.evictable(id) {
        case .all: break
        case .nothing: return 1
        case .inside:
            var kept = 0
            for c in store.children(of: id) where c.materialized { kept += await evictTree(c.id, m) }
            return max(kept, 1)
        }
        for attempt in 1...5 {
            do {
                try await m.evictItem(identifier: NSFileProviderItemIdentifier(id))
                return 0
            } catch {
                let code = (error as NSError).code
                if code == NSFileProviderError.Code.nonEvictableChildren.rawValue, store.item(id)?.isDir == true {
                    var kept = 0
                    for c in store.children(of: id) where c.materialized { kept += await evictTree(c.id, m) }
                    return max(kept, 1)       // the never-synced items themselves
                }
                // unsynced local edits are never thrown away; never-synced items stay
                if code == NSFileProviderError.Code.unsyncedEdits.rawValue
                    || code == NSFileProviderError.Code.nonEvictable.rawValue || attempt == 5 {
                    log.error("keep only in cloud failed for \(self.store.item(id)?.name ?? id, privacy: .public): \(error.localizedDescription, privacy: .public)")
                    return 1
                }
                try? await Task.sleep(nanoseconds: 1_500_000_000)
            }
        }
        return 1
    }

    func webURL(_ id: String) -> URL? {
        if id == Store.rootID || store.item(id) == nil {
            var c = URLComponents(url: Config.server.appendingPathComponent("apps/files/"), resolvingAgainstBaseURL: false)!
            c.queryItems = [URLQueryItem(name: "dir", value: remoteRoot.isEmpty ? "/" : remoteRoot)]
            return c.url
        }
        return Config.server.appendingPathComponent("f/\(id)")
    }

    private let signalLock = NSLock()
    private var signalledAt = 0.0
    private var signalScheduled = false
    static let signalGap = 2.0

    /// Tells the system the working set changed. At most one signal per `signalGap` seconds: a burst (thousands of
    /// merged folders or conflict copies in a re-import, a download batch every 4 s) made the system call
    /// enumerateChanges for each, and fileproviderd was overloaded before. A signal inside the gap is not lost: one
    /// follows at its end.
    func signalWorkingSet() {
        let now = Date().timeIntervalSince1970
        enum Act { case now, later(Double), skip }
        let act: Act = signalLock.withLock {
            if signalScheduled { return .skip }
            if now < signalledAt || now - signalledAt >= Self.signalGap { signalledAt = now; return .now }
            signalScheduled = true
            return .later(signalledAt + Self.signalGap - now)
        }
        switch act {
        case .skip: break
        case .now: manager?.signalEnumerator(for: .workingSet) { _ in }
        case .later(let wait):
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + wait) { [weak self] in
                guard let self else { return }
                self.signalLock.withLock { self.signalScheduled = false; self.signalledAt = Date().timeIntervalSince1970 }
                self.manager?.signalEnumerator(for: .workingSet) { _ in }
            }
        }
    }
}

/// Tracks running transfers for the menu (pending list, speed).
final class Transfers {
    private struct Entry { let kind: String; let progress: Progress; var reported: Int64; var written: Int64 = -1 }

    /// The file came out of a folder zip: its bytes were counted with the zip, don't count them again.
    func skipBytes(_ key: String) {
        lock.lock()
        active[key]?.reported = Int64.max
        lock.unlock()
    }

    private let lock = NSLock()
    private var active: [String: Entry] = [:]
    /// Every call macOS is waiting for (with or without a progress), and how many of them: two fetches of one file
    /// share a key, and the first to end used to untrack both.
    private var running: [String: Int] = [:]
    private var timer: DispatchSourceTimer?
    private unowned let engine: SyncEngine

    /// Uploads, downloads or changes are going on: macOS keeps the extension process for them.
    var busy: Bool { lock.withLock { !running.isEmpty } }

    init(engine: SyncEngine) { self.engine = engine }

    /// A download's row in the database is written `rowDelay` seconds after it began, if it still runs. Most take
    /// milliseconds (a file renamed out of the zip cache) and their row was written and deleted again: a third of the
    /// 52 KB each downloaded file wrote to disk (measured: WAL and checkpoint, 3000 files). `end` takes name and size
    /// from here when no row was written.
    static let rowDelay = 1.0
    private var deferredRows: [String: (name: String, total: Int64)] = [:]    // under `lock`

    func begin(_ key: String, kind: String, name: String, total: Int64, progress: Progress?) {
        let later = kind == "download" && lock.withLock({ running[key] == nil && deferredRows[key] == nil })
        if later {
            lock.withLock { deferredRows[key] = (name, total) }
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + Self.rowDelay) { [weak self] in
                guard let self else { return }
                self.lock.withLock {                // under the lock: `end` can't slip in between the check and the write
                    guard let d = self.deferredRows.removeValue(forKey: key), self.running[key] != nil else { return }
                    self.engine.store.opBegin(key, name: d.name, kind: "download", total: d.total)
                }
                Notify.post(Notify.changed)
            }
        } else {
            engine.store.opBegin(key, name: name, kind: kind, total: total)
        }
        if kind != "download" { engine.uploads.began(key) }
        lock.withLock { running[key, default: 0] += 1 }
        if let progress {
            lock.lock()
            active[key] = Entry(kind: kind, progress: progress, reported: 0)
            startTimer()
            lock.unlock()
        }
        Notify.post(Notify.changed)
    }

    /// Under `lock`.
    private func startTimer() {
        guard timer == nil else { return }
        let t = DispatchSource.makeTimerSource(queue: .global(qos: .utility))
        t.schedule(deadline: .now() + 1, repeating: 1)
        t.setEventHandler { [weak self] in self?.flush() }
        t.resume()
        timer = t
    }

    /// A transfer inside a running upload (a conflict copy, the server's copy read to compare or merge): its bytes
    /// count like any other's, for the speed and the menu-bar icon. No row and no history entry of its own.
    func counting<T>(_ kind: String, _ size: Int64, _ work: (Progress) async throws -> T) async rethrows -> T {
        let key = "part:" + UUID().uuidString, p = Progress(totalUnitCount: max(size, 1))
        lock.withLock { active[key] = Entry(kind: kind, progress: p, reported: 0); startTimer() }
        defer {
            flush()
            lock.withLock {
                active.removeValue(forKey: key)
                if active.isEmpty { timer?.cancel(); timer = nil }
            }
        }
        return try await work(p)
    }

    /// Not a transfer after all (block list: the item stays on this Mac only). No history entry, nothing pending.
    func drop(_ key: String) {
        lock.lock()
        deferredRows[key] = nil
        running[key] = nil
        active.removeValue(forKey: key)
        if active.isEmpty { timer?.cancel(); timer = nil }
        lock.unlock()
        engine.uploads.ended(key)
        engine.store.opRemove(key)
        Notify.post(Notify.changed)
    }

    static func isExcluded(_ e: NSError) -> Bool {
        e.domain == NSFileProviderErrorDomain && e.code == NSFileProviderError.Code.excludedFromSync.rawValue
    }

    func end(_ key: String, error: Error?) {
        flush()
        lock.lock()
        let others = (running[key] ?? 1) - 1
        if others > 0 {                         // another call for the same item is still running: it ends the entry
            running[key] = others
            lock.unlock()
            return
        }
        running[key] = nil
        let unwritten = deferredRows.removeValue(forKey: key)     // began less than `rowDelay` ago: no row in the database
        active.removeValue(forKey: key)
        if active.isEmpty { timer?.cancel(); timer = nil }
        lock.unlock()
        engine.uploads.ended(key)
        // A download that finished without ever having a row (most of them, see `rowDelay`) is written down with the
        // others finishing at the same time: one commit for a burst instead of one each (history and counter: 21 KB
        // for every file). Alone, or at the end of a burst, at once; a burst is written at the latest `batchDelay`
        // seconds after its first file.
        if error == nil, key.hasPrefix("download:"), let unwritten {
            let now = Date().timeIntervalSince1970
            let batch: [(name: String, at: Double)]? = lock.withLock {
                finishedBatch.append((unwritten.name, now))
                if running.isEmpty || finishedBatch.count >= 200 { return takeBatch() }
                if !batchScheduled {
                    batchScheduled = true
                    DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + Self.batchDelay) { [weak self] in
                        guard let self, let b = self.lock.withLock({ self.takeBatch() }) else { return }
                        self.writeBatch(b)
                    }
                }
                return nil
            }
            if let batch { writeBatch(batch) }
            Notify.post(Notify.changed)
            return
        }
        // One commit for the file's bookkeeping, not four: this runs for every file, and the separate commits were most
        // of the extension's disk writes (macOS "disk writes" reports: 2 GB every 10-110 minutes, 2026-12-13 to 15).
        let store = engine.store
        let wait = (error as NSError?).map { !key.hasPrefix("download:") && Self.retryable($0) } ?? false
        let written: Void? = try? store.db.tx {
            // A failed download is not pending work (the system fetches again when the file is opened).
            let known = unwritten.map { OpRecord(id: key, name: $0.name, kind: "download", state: "active", done: 0,
                                                 total: $0.total, error: nil, updated: 0) } ?? store.op(key)
            if let op = known {
                let kind = String(key.prefix { $0 != ":" })
                store.addHistory(kind: kind, name: op.name, error: (error as NSError?)?.localizedDescription)
                if error == nil, op.kind == "upload" || op.kind == "download", !key.hasPrefix("zip:") {
                    store.addFinishedFile(download: op.kind == "download")
                }
            }
            if wait { store.opWaiting(key, error: error?.localizedDescription ?? "") } else { store.opRemove(key) }
        }
        // The transaction couldn't start (the database busy for longer than its timeout): at least the menu's entry
        // must not stay "active".
        if written == nil { if wait { store.opWaiting(key, error: error?.localizedDescription ?? "") } else { store.opRemove(key) } }
        Notify.post(Notify.changed)
    }

    static let batchDelay = 2.0
    private var finishedBatch: [(name: String, at: Double)] = []        // under `lock`
    private var batchScheduled = false                                   // under `lock`

    /// Under `lock`: the finished downloads waiting to be written (nil if none).
    private func takeBatch() -> [(name: String, at: Double)]? {
        batchScheduled = false
        guard !finishedBatch.isEmpty else { return nil }
        defer { finishedBatch = [] }
        return finishedBatch
    }

    private func writeBatch(_ batch: [(name: String, at: Double)]) {
        let store = engine.store
        let written: Void? = try? store.db.tx {
            for b in batch { store.addHistory(kind: "download", name: b.name, error: nil, at: b.at) }
            store.addFinishedFile(download: true, count: batch.count)
        }
        if written == nil { store.addFinishedFile(download: true, count: batch.count) }    // the history may be short, the count not
        Notify.post(Notify.changed)
    }

    private static func retryable(_ e: NSError) -> Bool {
        if e.domain == NSFileProviderErrorDomain {
            return e.code == NSFileProviderError.Code.serverUnreachable.rawValue
                || e.code == NSFileProviderError.Code.notAuthenticated.rawValue
                || e.code == NSFileProviderError.Code.insufficientQuota.rawValue
        }
        if e.domain == NSCocoaErrorDomain { return e.code == NSXPCConnectionReplyInvalid }
        return true
    }

    private func flush() {
        lock.lock()
        var up: Int64 = 0, down: Int64 = 0
        var updates: [(String, Int64)] = []
        for key in Array(active.keys) {
            guard var e = active[key] else { continue }
            // a parent Progress only moves completedUnitCount when a child finishes; fractionCompleted is live
            let fraction = e.progress.fractionCompleted
            let done = fraction.isFinite ? Int64(min(max(fraction, 0), 1) * Double(min(max(e.progress.totalUnitCount, 0), 1 << 60))) : e.reported
            let delta = max(0, done - e.reported)
            if e.kind == "download" { down += delta } else { up += delta }
            e.reported = max(e.reported, done)
            if done != e.written { updates.append((key, done)); e.written = done }
            active[key] = e
        }
        lock.unlock()
        // One write for the whole tick, and only for files that moved: 20 uploads waiting on a slow server were 20
        // separate database commits a second (2.15 GB written in 2 hours, 2026-12-12).
        guard up + down > 0 || !updates.isEmpty else { return }
        let store = engine.store
        try? store.db.tx {
            store.addBytes(up: up, down: down)
            for (k, d) in updates { store.opProgress(k, done: d) }
        }
        if up + down > 0 { Notify.post(Notify.changed) }
    }
}

/// Mirrors the system's materialized set (what is on disk) into the database, for the Finder badges.
final class MaterializedSync: NSObject, NSFileProviderEnumerationObserver {
    private unowned let engine: SyncEngine
    private let lock = NSLock()
    private var running = false
    private var again = false
    private var enumerator: NSFileProviderEnumerator?
    private var collected = Set<String>()
    private var page = NSFileProviderPage.initialPageSortedByName as NSFileProviderPage
    private var retries = 0
    /// A page that fails is asked for again after these pauses, with what was collected kept; then the pass fails.
    static let retryPauses = [3.0, 10.0, 30.0]

    init(engine: SyncEngine) { self.engine = engine }

    /// Each pass lists the whole materialized set (every downloaded item) from the system. Every extension start asked
    /// for one, and while fileproviderd is busy the system stops and starts the extension every 10–60 s: a full
    /// listing each time, most failing ("Couldn't communicate with a helper application", 2026-12-04) and adding to
    /// the load. Passes are now at least `minGap` apart, across extension processes (shared defaults), and after a
    /// failure the gap doubles up to `maxGap`. Badges follow downloads up to a minute later.
    static let minGap = 60.0, maxGap = 900.0

    /// Coalesces bursts of change notifications.
    func schedule() {
        lock.lock()
        if running { again = true; lock.unlock(); return }
        running = true
        lock.unlock()
        let d = Config.defaults
        let gap = min(max(d.double(forKey: Config.Key.materializedPassGap), Self.minGap), Self.maxGap)
        let last = d.double(forKey: Config.Key.materializedPassAt), now = Date().timeIntervalSince1970
        let wait = last > now ? 1 : max(1, last + gap - now)     // a clock set back doesn't block it
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + wait) { self.start() }
    }

    /// Records how the pass went: a success resets the gap. A failure needs nothing more: start() already counted
    /// the pass as failed.
    private func passEnded(ok: Bool) {
        if ok { Config.defaults.set(Self.minGap, forKey: Config.Key.materializedPassGap) }
    }

    /// A pass counts as failed until it finishes. macOS starts an idle extension about once a minute (the app's
    /// working-set signal) and stops it seconds later: every process started a pass over the whole materialized set
    /// (137,000 items), was stopped in the middle ("NSCocoaErrorDomain 4099" 8 s after launch, every minute,
    /// 2026-12-15), never got to passEnded, and so the gap never grew: fileproviderd listed the set every minute for
    /// nothing. Now such passes back off to `maxGap` like any other failure.
    private func start() {
        guard let m = engine.manager else { finish(); return }
        let d = Config.defaults
        let gap = min(max(d.double(forKey: Config.Key.materializedPassGap), Self.minGap), Self.maxGap)
        d.set(Date().timeIntervalSince1970, forKey: Config.Key.materializedPassAt)
        d.set(min(gap * 2, Self.maxGap), forKey: Config.Key.materializedPassGap)
        collected = []
        retries = 0
        page = NSFileProviderPage.initialPageSortedByName as NSFileProviderPage
        let e = m.enumeratorForMaterializedItems()
        enumerator = e
        e.enumerateItems(for: self, startingAt: page)
    }

    func didEnumerate(_ updatedItems: [NSFileProviderItem]) {
        for i in updatedItems {
            collected.insert(i.itemIdentifier.rawValue)
            // Not read: the item's version here is the newest macOS knows, not necessarily what is on the disk, so it
            // can't confirm that a download arrived (Store.reimportMatch). Only an upload from here and modify()'s
            // base version do: a stale local edit would otherwise count as an edit of the server's newer version.
        }
    }

    func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
        if let nextPage {
            page = nextPage
            retries = 0
            enumerator?.enumerateItems(for: self, startingAt: nextPage)
            return
        }
        engine.applyMaterialized(collected)
        passEnded(ok: true)
        finish()
    }

    /// macOS answers "Couldn't communicate with a helper application" (the connection to fileproviderd was cut)
    /// whenever it is busy, e.g. for the days of a re-import (2026-12-12: every pass failed). The page is asked for
    /// again on a new enumerator, a few times, before the pass counts as failed.
    func finishEnumeratingWithError(_ error: Error) {
        let ns = error as NSError
        if retries < Self.retryPauses.count, let m = engine.manager {
            let pause = Self.retryPauses[retries]
            retries += 1
            log.info("materialized set: \(ns.domain, privacy: .public) \(ns.code), page again in \(Int(pause)) s")
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + pause) { [self] in
                enumerator?.invalidate()
                let e = m.enumeratorForMaterializedItems()
                enumerator = e
                e.enumerateItems(for: self, startingAt: page)
            }
            return
        }
        log.error("materialized set: \(error.localizedDescription, privacy: .public) (\(ns.domain, privacy: .public) \(ns.code))")
        passEnded(ok: false)
        finish()
    }

    private func finish() {
        enumerator?.invalidate()
        enumerator = nil
        lock.lock()
        running = false
        let rerun = again
        again = false
        lock.unlock()
        if rerun { schedule() }
    }
}
