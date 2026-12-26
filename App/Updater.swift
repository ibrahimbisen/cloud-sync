import AppKit
import Security

/// Updates from the GitHub Releases of the public repository (GitHubRelease.repository), read without a login
/// (ReleaseSource.swift): at launch and every 30 minutes it asks for the newest release, and when that is newer it
/// downloads CloudSync-<version>-mac.dmg and its signed manifest into the app group container, verifies them, and
/// installs the update at once, without a question, while nothing transfers (a manual "Check for Updates…" installs
/// even while files transfer). The disk image goes to CloudSyncUpdater (Updater/main.swift), the app's XPC service,
/// which runs outside the sandbox: it checks it again, replaces the app and opens the new one.
/// An install that was started is not tried again by itself for 24 hours, so a failing update cannot loop.
///
/// Verified before installing: the signed manifest (ed25519; its SHA-256 and size of the disk image) and the disk image's
/// Developer ID signature (team PBF542K4U3). Before installing the helper checks the app and its File Provider extension
/// inside (team, bundle ids, version). Anything that fails is refused and logged.
///
/// A check that ends without an answer (offline, GitHub's limit of requests, no public release, files still missing, a
/// cut download) is logged and tried again at the next check; only a manual check shows it.
final class Updater {
    static let shared = Updater()

    enum Key {
        static let snoozed = "updateSnoozed"           // version -> time until which no automatic install of it starts
        static let pending = "updatePending"           // ["version", "from", "at"] written right before the app quits to update
        static let healthChecked = "updateHealthChecked"   // version whose post-update check already restarted the file service
    }

    /// Something transfers (uploads, downloads, waiting changes): don't interrupt with a question.
    var isBusy: () -> Bool = { false }
    /// A Live Docs window holds changes the server has not taken. The app quits to update (the helper ends it 90 s
    /// after the install, whatever a window asks), so no install starts then, a manual one neither. Main thread.
    var unsavedWork: () -> Bool = { false }
    /// "Upload to Cloud" runs: it lives in the app and would end with it, so no install starts then, a manual one neither.
    var uploadRunning: () -> Bool = { false }
    /// After an update: true = the extension synced since this launch, false = online but it didn't, nil = can't tell.
    var syncWorking: () -> Bool? = { nil }
    /// The new extension process ran since the app started (opened its database or began a server check).
    var extensionAnswered: () -> Bool = { true }

    private var timer: Timer?
    private var idleTimer: Timer?
    private var checking = false
    private var installing = false

    static var current: SemVer { SemVer(info: Bundle.main.infoDictionary ?? [:]) ?? SemVer("0.0.0")! }

    static func log(_ s: String) {
        NSLog("Cloud Sync update: %@", s)
        let url = Config.container.appendingPathComponent("update.log")
        let line = "\(ISO8601DateFormatter.string(from: Date(), timeZone: .current, formatOptions: [.withInternetDateTime])) \(s)\n"
        if let a = try? FileManager.default.attributesOfItem(atPath: url.path), (a[.size] as? Int ?? 0) > 500_000 {
            try? FileManager.default.removeItem(at: url)
        }
        if !FileManager.default.fileExists(atPath: url.path) { FileManager.default.createFile(atPath: url.path, contents: nil) }
        if let h = try? FileHandle(forWritingTo: url) { h.seekToEndOfFile(); h.write(Data(line.utf8)); try? h.close() }
    }

    // MARK: - Schedule

    func start() {
        finishPreviousUpdate()
        DispatchQueue.main.asyncAfter(deadline: .now() + 30) { [weak self] in self?.check(manual: false) }
        let t = Timer(timeInterval: UpdatePolicy.checkInterval, repeats: true) { [weak self] _ in self?.check(manual: false) }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    private static var signedIn: Bool { !Config.user.isEmpty && !Keychain.noPassword }

    /// Menu "Check for Updates…" (manual) or the timer. GitHub needs no sign-in: an app that is signed out (perhaps because
    /// of a bug that the update repairs) is updated too, but not in the middle of a sign-in (`isBusy`). Main thread.
    func check(manual: Bool) {
        guard !checking, !installing else { if manual { AppDelegate.ui { self.info("A check for updates is already running.") } }; return }
        checking = true
        let busy = isBusy()
        let snoozed = Config.defaults.dictionary(forKey: Key.snoozed) as? [String: Double] ?? [:]
        Task.detached {
            let result = await Self.find(current: Self.current, snoozed: snoozed, busy: busy, manual: manual)
            DispatchQueue.main.async {
                self.checking = false
                self.handle(result, manual: manual)
            }
        }
    }

    struct Found {
        var decision: UpdatePolicy.Decision = .upToDate
        var dmg: URL?                 // verified disk image, for .install / .waitUntilIdle
        var error: String?
        var notes: [String] = []      // what was checked (CLI output, log)
    }

    /// Asks GitHub, decides, and for an update downloads and verifies it. Never shows UI.
    static func find(current: SemVer, snoozed: [String: Double], busy: Bool, manual: Bool,
                     source: ReleaseSource = .shared) async -> Found {
        var r = Found()
        do {
            let release = try await source.latest(manual: manual)
            r.notes.append("GitHub release \(release.tag): \(release.assets.count) files; this app is \(current)")
            let names = try release.offer(.mac, current: current)
            let decision = UpdatePolicy.decide(names: names, kind: .mac, current: current, snoozed: snoozed,
                                               now: Date().timeIntervalSince1970, busy: busy, manual: manual)
            switch decision {
            case .upToDate, .snoozed: break
            case .install(let f), .waitUntilIdle(let f): r.dmg = try await download(f, of: release, from: source, notes: &r.notes)
            }
            r.decision = decision
        } catch { r.error = "\(error)" }
        return r
    }

    struct Refused: Error, CustomStringConvertible { let description: String }

    /// Downloads into <group container>/Updates (kept until installed or replaced) and verifies.
    private static func download(_ file: UpdateFile, of release: GitHubRelease, from source: ReleaseSource,
                                 notes: inout [String]) async throws -> URL {
        let dir = Config.container.appendingPathComponent("Updates", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        for old in (try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)) ?? []
        where old.lastPathComponent != file.name { try? FileManager.default.removeItem(at: old) }
        let dest = dir.appendingPathComponent(file.name)

        // Signed manifest: required, as on Windows and Linux. Without it whoever can change the release could offer any
        // team-signed DMG, an older build renamed too.
        let manifestName = GitHubRelease.manifestName(file.versionText)
        guard let manifestSize = release.asset(manifestName)?.size else {
            throw ReleaseProblem.incomplete(version: file.versionText, missing: manifestName)
        }
        guard manifestSize < Int64(ReleaseManifest.maxBytes) else {
            throw Refused(description: "refused \(file.name): manifest: \(manifestSize) bytes, no manifest is that big")
        }
        var data = Data()
        try await source.download(manifestName, of: release, size: manifestSize) { data.append($0) }
        let manifest: ReleaseManifest
        do { manifest = try ReleaseManifest.verify(data, expectVersion: file.versionText) }
        catch { throw Refused(description: "refused \(file.name): \(error)") }
        guard let expected = manifest.file(file.name) else {
            throw Refused(description: "refused \(file.name): the manifest does not list it")
        }
        notes.append("manifest signature OK (ed25519, release key); lists \(file.name) sha256 \(expected.sha256.prefix(12))…")

        let have = FileManager.default.fileExists(atPath: dest.path) &&
            (try? FileManager.default.attributesOfItem(atPath: dest.path)[.size] as? Int64) == expected.size
        if !have {
            let tmp = dir.appendingPathComponent(".\(file.name).part")
            defer { try? FileManager.default.removeItem(at: tmp) }     // gone already when the download was good
            try Data().write(to: tmp)
            let out = try FileHandle(forWritingTo: tmp)
            defer { try? out.close() }
            try await source.download(file.name, of: release, size: expected.size) { try out.write(contentsOf: $0) }
            try out.synchronize()
            try? FileManager.default.removeItem(at: dest)
            try FileManager.default.moveItem(at: tmp, to: dest)
            notes.append("downloaded \(file.name) (\(expected.size) bytes) from GitHub")
        }
        do {
            let size = (try FileManager.default.attributesOfItem(atPath: dest.path)[.size] as? Int64) ?? -1
            guard size == expected.size else { throw Refused(description: "refused \(file.name): size \(size), manifest says \(expected.size)") }
            let sha = try sha256Hex(of: dest)
            guard sha == expected.sha256 else { throw Refused(description: "refused \(file.name): SHA-256 \(sha) does not match the manifest") }
            notes.append("SHA-256 matches the manifest")
            do { try checkSignature(dest) } catch { throw Refused(description: "refused \(file.name): \(error)") }
            notes.append("disk image signature OK (Developer ID, team \(UpdateSigning.team))")
        } catch {
            try? FileManager.default.removeItem(at: dest)
            throw error
        }
        return dest
    }

    static func checkSignature(_ url: URL) throws {
        var code: SecStaticCode?
        var req: SecRequirement?
        guard SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
              SecRequirementCreateWithString(UpdateSigning.dmgRequirement as CFString, [], &req) == errSecSuccess, let req else {
            throw Refused(description: "disk image is not signed")
        }
        var err: Unmanaged<CFError>?
        let st = SecStaticCodeCheckValidityWithErrors(code, SecCSFlags(rawValue: kSecCSStrictValidate), req, &err)
        guard st == errSecSuccess else {
            throw Refused(description: "disk image signature: " + (err.map { CFErrorCopyDescription($0.takeRetainedValue()) as String } ?? "OSStatus \(st)"))
        }
    }

    // MARK: - Result

    private func handle(_ r: Found, manual: Bool) {
        for n in r.notes { Self.log(n) }
        if let e = r.error {
            Self.log("check failed: \(e)")
            if manual { AppDelegate.ui { self.info("Could not check for updates.\n\n\(e)\n\nCloud Sync looks again by itself every 30 minutes.") } }
            return
        }
        // This check replaces what an earlier one left waiting.
        idleTimer?.invalidate(); idleTimer = nil
        if let f = UpdatePolicy.waiting(after: r.decision, manual: manual, busy: isBusy()) {
            Self.log("\(f.versionText) available; waiting until no files transfer")
            waitForIdle(f, dmg: r.dmg)
            return
        }
        switch r.decision {
        case .upToDate:
            Self.log("up to date (\(Self.current))")
            if manual { AppDelegate.ui { self.info("Cloud Sync \(Self.current) is up to date.") } }
        case .snoozed(let f, let until):
            Self.log("\(f.versionText) available; an install of it was started in the last 24 hours, no automatic try until \(Date(timeIntervalSince1970: until))")
        case .waitUntilIdle: break               // above
        case .install(let f):
            if let dmg = r.dmg { install(f, dmg: dmg, manual: manual) }
        }
    }

    /// Every 2 minutes: install once nothing transfers (the timer's next check also lands here).
    private func waitForIdle(_ f: UpdateFile, dmg: URL?) {
        guard let dmg else { return }
        idleTimer?.invalidate()
        let t = Timer(timeInterval: UpdatePolicy.busyRetry, repeats: true) { [weak self] t in
            guard let self, !self.isBusy() else { return }
            t.invalidate()
            self.idleTimer = nil
            if !self.installing, FileManager.default.fileExists(atPath: dmg.path) { self.install(f, dmg: dmg, manual: false) }
        }
        RunLoop.main.add(t, forMode: .common)
        idleTimer = t
    }

    private func info(_ text: String) {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.messageText = "Cloud Sync"
        a.informativeText = text
        a.runModal()
    }

    // MARK: - Installing

    /// Connection to CloudSyncUpdater, the app's XPC service (Contents/XPCServices; launchd starts it on demand, no
    /// login item and nothing for the user to approve). It must be signed by the team as the helper.
    static func helperConnection() -> NSXPCConnection {
        let c = NSXPCConnection(serviceName: UpdateSigning.helperService)
        c.remoteObjectInterface = NSXPCInterface(with: UpdaterHelperProtocol.self)
        c.setCodeSigningRequirement(UpdateSigning.requirement(identifier: UpdateSigning.helperID))
        c.resume()
        return c
    }

    private func helper(_ failed: @escaping (String) -> Void) -> UpdaterHelperProtocol? {
        connection?.invalidate()
        let c = Self.helperConnection()
        connection = c
        return c.remoteObjectProxyWithErrorHandler { e in failed("The updater could not be reached: \(e.localizedDescription)") }
            as? UpdaterHelperProtocol
    }
    private var connection: NSXPCConnection?

    /// Installs without asking. Automatic installs are logged; a failure is shown only after a manual check.
    private func install(_ f: UpdateFile, dmg: URL, manual: Bool) {
        guard !installing else { return }
        if unsavedWork() {
            Self.log("\(f.versionText) not installed now: a Live Docs window has changes that are not saved (the next check tries again)")
            if manual { AppDelegate.ui { self.info("Cloud Sync \(f.versionText) was not installed: a Live Docs window has changes that are "
                                                   + "not saved yet.\n\nCheck for updates again when they are saved.") } }
            return
        }
        if uploadRunning() {
            Self.log("\(f.versionText) not installed now: \"Upload to Cloud\" is running (the next check tries again)")
            if manual { AppDelegate.ui { self.info("Cloud Sync \(f.versionText) was not installed: \"Upload to Cloud\" is still running, and "
                                                   + "the update would stop it.\n\nCheck for updates again when it is done.") } }
            return
        }
        installing = true
        idleTimer?.invalidate(); idleTimer = nil
        Self.log("\(manual ? "manual" : "automatic") install of \(f.versionText) (running \(Self.current)): installing now, no question asked")
        // Hold this version for 24 hours first: if the install fails or the app does not change, the next automatic
        // check does not start it again (a manual check does).
        let now = Date().timeIntervalSince1970
        Config.defaults.set(UpdatePolicy.snooze(Config.defaults.dictionary(forKey: Key.snoozed) as? [String: Double] ?? [:],
                                                version: f.versionText, now: now), forKey: Key.snoozed)
        // The XPC error handler runs on another queue: all state changes happen on the main thread. One verdict only
        // (the helper's reply, the XPC error and the watchdog can all come).
        var settled = false
        let failed: (String) -> Void = { msg in
            DispatchQueue.main.async {
                guard !settled else { return }
                settled = true
                Self.log("install of \(f.versionText) failed: \(msg)")
                Config.defaults.removeObject(forKey: Key.pending)
                self.installing = false
                if manual { AppDelegate.ui { self.info("Cloud Sync \(f.versionText) could not be installed.\n\n\(msg)") } }
            }
        }
        guard let handle = try? FileHandle(forReadingFrom: dmg) else { failed("The downloaded update is gone."); return }
        guard let h = helper(failed) else { failed("The updater could not be reached."); return }
        Config.defaults.set(["version": f.versionText, "from": Self.current.description, "at": Date().timeIntervalSince1970],
                            forKey: Key.pending)
        Config.defaults.synchronize()
        // A helper that never answers (a disk image that does not mount) must not block every later update.
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.installTimeout) { failed("The updater did not answer in \(Int(Self.installTimeout / 60)) minutes.") }
        h.install(dmg: handle, version: f.versionText) { ok, msg in
            try? handle.close()
            guard ok else { failed(msg); return }
            DispatchQueue.main.async {
                settled = true                     // installed: the app quits now, nothing may undo that
                Self.log("helper installed \(f.versionText); quitting so the new version opens")
                NSApp.terminate(nil)
            }
        }
    }

    static let installTimeout: TimeInterval = 600

    /// First launch after an update: log it, clean up, and make sure the new extension syncs.
    private func finishPreviousUpdate() {
        guard let p = Config.defaults.dictionary(forKey: Key.pending), let v = p["version"] as? String else { return }
        Config.defaults.removeObject(forKey: Key.pending)
        let dir = Config.container.appendingPathComponent("Updates", isDirectory: true)
        if UpdatePolicy.arrived(v, current: Self.current) {
            Self.log("updated from \(p["from"] as? String ?? "?") to \(Self.current)")
            try? FileManager.default.removeItem(at: dir)
            if Self.signedIn { watchHealth(version: v) }     // signed out, the extension has nothing to sync
        } else {
            Self.log("update to \(v) did not happen; still \(Self.current). See ~/Library/Logs/CloudSync Updater.log")
            AppDelegate.ui { self.info("Cloud Sync could not be updated to \(v) and is still \(Self.current).\n\n"
                                       + "Details are in ~/Library/Logs/CloudSync Updater.log.") }
        }
    }

    /// After replacing the app the file service has sometimes kept the old extension's database locked ("database is
    /// locked") until fileproviderd restarted. If no server check finished within 4 minutes while the server is
    /// reachable and the new extension never answered at all, the helper restarts fileproviderd and the app, once per
    /// update. An extension that runs but whose checks fail (server errors) is left alone: restarting fileproviderd
    /// in the middle of an import has damaged things before (UpdatePolicy.health).
    private func watchHealth(version: String) {
        var waited = 0.0
        let t = Timer(timeInterval: 20, repeats: true) { [weak self] t in
            guard let self else { t.invalidate(); return }
            waited += 20
            switch UpdatePolicy.health(waited: waited, synced: self.syncWorking(), extensionAnswered: self.extensionAnswered(),
                                       restartedBefore: Config.defaults.string(forKey: Key.healthChecked) == version) {
            case .synced:
                Self.log("after the update the extension synced; all good")
                t.invalidate()
            case .leave(let why):
                Self.log(why)
                t.invalidate()
            case .restartFileService:
                t.invalidate()
                Config.defaults.set(version, forKey: Key.healthChecked)
                Config.defaults.synchronize()
                Self.log("the extension has not answered at all for 4 minutes after the update (no database opened, "
                         + "no server check begun): restarting fileproviderd and the app")
                guard let h = self.helper({ Self.log("restart failed: \($0)") }) else { return }
                h.restartFileService { ok, msg in
                    if ok { DispatchQueue.main.async { NSApp.terminate(nil) } } else { Self.log("restart refused: \(msg)") }
                }
            case .giveUp:
                t.invalidate()
            case .wait:
                break
            }
        }
        RunLoop.main.add(t, forMode: .common)
    }
}
