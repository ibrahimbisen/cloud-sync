import Foundation
import Security
import Darwin

// CloudSyncUpdater: replaces CloudSync.app with a verified new version. Not sandboxed; launched by launchd on demand
// (SMAppService agent, see Updater/PBF542K4U3.com.ibrahimbisen.cloudsync.updater.plist) when the app connects over XPC.
// Built by build.sh with swiftc from this file, App/UpdateCore.swift and App/UpdaterProtocol.swift.
//
// Command-line use (tests; CI runs these on the freshly built DMG):
//   CloudSyncUpdater --install-dmg <dmg> --target <path/CloudSync.app> --version <v>
//       the same checks and swap as an update, without XPC, without waiting for an app or opening it
//   CloudSyncUpdater --verify-app <path/CloudSync.app>     only the code signature checks

let helperVersion = "1"

// MARK: - Log (~/Library/Logs/CloudSync Updater.log)

enum Log {
    static let url = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Logs/CloudSync Updater.log")
    static let lock = NSLock()
    static func write(_ s: String) {
        let line = "\(ISO8601DateFormatter.string(from: Date(), timeZone: .current, formatOptions: [.withInternetDateTime])) \(s)\n"
        FileHandle.standardError.write(Data(line.utf8))
        lock.withLock {
            if let a = try? FileManager.default.attributesOfItem(atPath: url.path), (a[.size] as? Int ?? 0) > 1_000_000 {
                try? FileManager.default.removeItem(at: url.appendingPathExtension("old"))
                try? FileManager.default.moveItem(at: url, to: url.appendingPathExtension("old"))
            }
            if !FileManager.default.fileExists(atPath: url.path) { FileManager.default.createFile(atPath: url.path, contents: nil) }
            if let h = try? FileHandle(forWritingTo: url) { h.seekToEndOfFile(); h.write(Data(line.utf8)); try? h.close() }
        }
    }
}

struct Refused: Error, CustomStringConvertible { let description: String; init(_ s: String) { description = s } }

// MARK: - Checks

enum Check {
    /// Valid signature of `url` (app bundle, appex or disk image) that meets `requirement`. Nested code included.
    static func signature(_ url: URL, requirement: String, nested: Bool = true) throws {
        var code: SecStaticCode?
        var st = SecStaticCodeCreateWithPath(url as CFURL, [], &code)
        guard st == errSecSuccess, let code else { throw Refused("\(url.lastPathComponent): not signed or unreadable (\(st))") }
        var req: SecRequirement?
        st = SecRequirementCreateWithString(requirement as CFString, [], &req)
        guard st == errSecSuccess, let req else { throw Refused("bad requirement (\(st))") }
        let flags = SecCSFlags(rawValue: kSecCSCheckAllArchitectures | kSecCSStrictValidate | (nested ? kSecCSCheckNestedCode : 0))
        var err: Unmanaged<CFError>?
        st = SecStaticCodeCheckValidityWithErrors(code, flags, req, &err)
        if st != errSecSuccess {
            let why = err.map { CFErrorCopyDescription($0.takeRetainedValue()) as String } ?? "OSStatus \(st)"
            throw Refused("\(url.lastPathComponent): signature check failed: \(why)")
        }
    }

    static func info(_ app: URL) -> [String: Any] {
        (NSDictionary(contentsOf: app.appendingPathComponent("Contents/Info.plist")) as? [String: Any]) ?? [:]
    }

    /// The app, its File Provider extension and everything nested: our team, our bundle ids. Returns its version.
    @discardableResult
    static func app(_ app: URL) throws -> SemVer {
        try signature(app, requirement: UpdateSigning.requirement(identifier: UpdateSigning.appID))
        let ext = app.appendingPathComponent("Contents/PlugIns/CloudSyncFileProvider.appex")
        guard FileManager.default.fileExists(atPath: ext.path) else { throw Refused("no File Provider extension in the app") }
        try signature(ext, requirement: UpdateSigning.requirement(identifier: UpdateSigning.extensionID))
        let i = info(app)
        guard i["CFBundleIdentifier"] as? String == UpdateSigning.appID else { throw Refused("wrong bundle id \(i["CFBundleIdentifier"] ?? "-")") }
        guard let vs = i["CFBundleShortVersionString"] as? String, let v = SemVer(vs) else { throw Refused("no version in the app") }
        return v
    }
}

// MARK: - Tools

@discardableResult
func run(_ tool: String, _ args: [String]) -> (Int32, String) {
    let p = Process()
    p.executableURL = URL(fileURLWithPath: tool)
    p.arguments = args
    let pipe = Pipe()
    p.standardOutput = pipe
    p.standardError = pipe
    do { try p.run() } catch { return (-1, "\(error)") }
    let out = pipe.fileHandleForReading.readDataToEndOfFile()
    p.waitUntilExit()
    return (p.terminationStatus, String(decoding: out, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines))
}

let lsregister = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"

func removeQuarantine(_ root: URL) {
    var paths = [root.path]
    if let e = FileManager.default.enumerator(atPath: root.path) { while let p = e.nextObject() as? String { paths.append(root.path + "/" + p) } }
    for p in paths { removexattr(p, "com.apple.quarantine", XATTR_NOFOLLOW) }
}

// MARK: - Installing

final class Installer {
    let target: URL          // the installed app, e.g. /Applications/CloudSync.app
    let work: URL            // temporary folder (disk image, mount point)
    let staging: URL         // next to the target (same volume, so the swap is a rename)
    var staged: URL { staging.appendingPathComponent(target.lastPathComponent) }

    init(target: URL) {
        self.target = target.standardizedFileURL
        work = FileManager.default.temporaryDirectory.appendingPathComponent("CloudSyncUpdate-\(UUID().uuidString)")
        staging = self.target.deletingLastPathComponent().appendingPathComponent(".CloudSync-update-\(UUID().uuidString.prefix(8))")
    }

    /// The installed app must be ours before anything is replaced.
    func installedVersion() throws -> SemVer {
        guard target.pathExtension == "app" else { throw Refused("not an app: \(target.path)") }
        do { return try Check.app(target) } catch { throw Refused("installed app at \(target.path) is not Cloud Sync: \(error)") }
    }

    /// Phase 1: copy, check, mount, check again, stage. Nothing outside `work` and `staging` is touched.
    func prepare(dmgData source: FileHandle?, dmgPath: URL?, version: String) throws {
        guard let want = SemVer(version) else { throw Refused("bad version '\(version)'") }
        let installed = try installedVersion()
        try FileManager.default.createDirectory(at: work, withIntermediateDirectories: true)
        let dmg = work.appendingPathComponent("update.dmg")
        if let source {
            FileManager.default.createFile(atPath: dmg.path, contents: nil)
            let out = try FileHandle(forWritingTo: dmg)
            var total = 0
            while let d = try source.read(upToCount: 1 << 20), !d.isEmpty {
                total += d.count
                if total > 1 << 30 { throw Refused("disk image too large") }
                out.write(d)
            }
            try out.close()
        } else if let dmgPath {
            try FileManager.default.copyItem(at: dmgPath, to: dmg)
        }
        removeQuarantine(dmg)
        try Check.signature(dmg, requirement: UpdateSigning.dmgRequirement, nested: false)
        Log.write("disk image signature OK (team \(UpdateSigning.team))")

        let mnt = work.appendingPathComponent("mnt")
        try FileManager.default.createDirectory(at: mnt, withIntermediateDirectories: true)
        let (code, out) = run("/usr/bin/hdiutil", ["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint", mnt.path, dmg.path])
        guard code == 0 else { throw Refused("cannot mount the disk image: \(out)") }
        defer {
            if run("/usr/bin/hdiutil", ["detach", mnt.path, "-quiet"]).0 != 0 { run("/usr/bin/hdiutil", ["detach", mnt.path, "-force", "-quiet"]) }
        }
        let src = mnt.appendingPathComponent("CloudSync.app")
        guard FileManager.default.fileExists(atPath: src.path) else { throw Refused("no CloudSync.app in the disk image") }
        try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: false)
        let (dc, dout) = run("/usr/bin/ditto", [src.path, staged.path])
        guard dc == 0 else { throw Refused("copy failed: \(dout)") }
        run(lsregister, ["-u", src.path])

        // The copy that will be installed is the one checked.
        let new = try Check.app(staged)
        guard new.major == want.major, new.minor == want.minor, new.patch == want.patch else {
            throw Refused("the app in the disk image is \(new), expected \(version)")
        }
        guard new >= installed else { throw Refused("\(new) is older than the installed \(installed)") }
        removeQuarantine(staged)    // Developer ID signed, not notarized: without this Gatekeeper would block the first launch
        Log.write("staged \(new) (app and extension signatures OK, team \(UpdateSigning.team)); installed is \(installed)")
    }

    /// Phase 2: swap the staged app with the installed one. Rolls back if the second step of a non-atomic swap fails.
    func swap() throws {
        if renamex_np(staged.path, target.path, UInt32(RENAME_SWAP)) == 0 {
            Log.write("swapped in the new app (atomic)")
        } else {
            let e = errno
            Log.write("atomic swap not possible (errno \(e)), using two renames")
            let old = staging.appendingPathComponent("old.app")
            guard rename(target.path, old.path) == 0 else { throw Refused("cannot move the old app (errno \(errno))") }
            guard rename(staged.path, target.path) == 0 else {
                let e2 = errno
                _ = rename(old.path, target.path)
                throw Refused("cannot move the new app into place (errno \(e2)); the old app was put back")
            }
            _ = rename(old.path, staged.path)
        }
        // `staged` is now the old app: forget it (extra copies with our bundle id confuse Local Network privacy).
        run(lsregister, ["-u", staged.path])
        run(lsregister, ["-f", target.path])
    }

    func cleanUp() {
        if FileManager.default.fileExists(atPath: staged.path) { run(lsregister, ["-u", staged.path]) }
        try? FileManager.default.removeItem(at: staging)
        try? FileManager.default.removeItem(at: work)
    }
}

// MARK: - Processes

func isRunning(_ pid: pid_t) -> Bool { kill(pid, 0) == 0 || errno == EPERM }

func waitForExit(_ pid: pid_t, seconds: Double) -> Bool {
    let end = Date().addingTimeInterval(seconds)
    while isRunning(pid) { if Date() > end { return false }; usleep(200_000) }
    return true
}

func appPath(of pid: pid_t) -> URL? {
    var buf = [CChar](repeating: 0, count: 4096)
    guard proc_pidpath(pid, &buf, UInt32(buf.count)) > 0 else { return nil }
    // …/CloudSync.app/Contents/MacOS/CloudSync
    let exe = URL(fileURLWithPath: String(cString: buf))
    let app = exe.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    return app.pathExtension == "app" ? app : nil
}

func open(_ app: URL) {
    let (c, out) = run("/usr/bin/open", [app.path])
    Log.write(c == 0 ? "opened \(app.path)" : "could not open \(app.path): \(out)")
}

/// Quits the File Provider extension of this user (the system starts the new one when it's needed).
func stopExtension() { run("/usr/bin/pkill", ["-U", String(getuid()), "-x", "CloudSyncFileProvider"]) }

// MARK: - XPC service

let busy = NSLock()
var installing = false
let queue = DispatchQueue(label: "updater")

final class Handler: NSObject, UpdaterHelperProtocol {
    let pid: pid_t
    init(pid: pid_t) { self.pid = pid }

    func ping(reply: @escaping (String) -> Void) {
        reply("CloudSyncUpdater \(helperVersion), app \(appPath(of: pid)?.path ?? "?")")
    }

    func install(dmg: FileHandle, version: String, reply: @escaping (Bool, String) -> Void) {
        let started: Bool = busy.withLock {
            if installing { return false }
            installing = true
            return true
        }
        guard started else { reply(false, "an update is already running"); return }
        let pid = self.pid
        queue.async {
            defer { busy.withLock { installing = false } }
            guard let target = appPath(of: pid) else { reply(false, "cannot find the app of process \(pid)"); return }
            Log.write("update to \(version) requested by pid \(pid) (\(target.path))")
            let inst = Installer(target: target)
            do {
                try inst.prepare(dmgData: dmg, dmgPath: nil, version: version)
            } catch {
                Log.write("REFUSED: \(error)")
                inst.cleanUp()
                reply(false, "\(error)")
                return
            }
            reply(true, "")
            // Phase 2: the app quits itself now (Live Docs save their last edits first).
            if !waitForExit(pid, seconds: 60) {
                Log.write("app still running after 60 s: asking it to quit")
                kill(pid, SIGTERM)
                if !waitForExit(pid, seconds: 15) { Log.write("app did not quit; update cancelled"); inst.cleanUp(); return }
            }
            stopExtension()
            do {
                try inst.swap()
                Log.write("installed \(version) at \(target.path)")
            } catch {
                Log.write("INSTALL FAILED: \(error)")
            }
            inst.cleanUp()
            open(target)
            exitSoon()
        }
    }

    func restartFileService(reply: @escaping (Bool, String) -> Void) {
        let pid = self.pid
        guard let target = appPath(of: pid) else { reply(false, "cannot find the app"); return }
        Log.write("restarting fileproviderd and the app (asked by pid \(pid))")
        reply(true, "")
        queue.async {
            if !waitForExit(pid, seconds: 30) { kill(pid, SIGTERM); _ = waitForExit(pid, seconds: 10) }
            stopExtension()
            let (c, out) = run("/usr/bin/killall", ["fileproviderd"])   // launchd starts it again right away
            Log.write(c == 0 ? "fileproviderd restarted" : "killall fileproviderd: \(out)")
            sleep(3)
            open(target)
            exitSoon()
        }
    }
}

func exitSoon() { DispatchQueue.global().asyncAfter(deadline: .now() + 5) { exit(0) } }

final class ListenerDelegate: NSObject, NSXPCListenerDelegate {
    func listener(_ listener: NSXPCListener, shouldAcceptNewConnection c: NSXPCConnection) -> Bool {
        // Only Cloud Sync itself (Developer ID, team PBF542K4U3) may talk to the helper.
        c.setCodeSigningRequirement(UpdateSigning.requirement(identifier: UpdateSigning.appID))
        c.exportedInterface = NSXPCInterface(with: UpdaterHelperProtocol.self)
        c.exportedObject = Handler(pid: c.processIdentifier)
        c.resume()
        return true
    }
}

// MARK: - Main

let args = CommandLine.arguments
func arg(_ name: String) -> String? { args.firstIndex(of: name).flatMap { $0 + 1 < args.count ? args[$0 + 1] : nil } }

if let app = arg("--verify-app") {
    do { print("OK \(try Check.app(URL(fileURLWithPath: app)))"); exit(0) } catch { print("REFUSED: \(error)"); exit(1) }
}
if let dmg = arg("--install-dmg") {
    guard let t = arg("--target"), let v = arg("--version") else { print("usage: --install-dmg <dmg> --target <app> --version <v>"); exit(2) }
    let inst = Installer(target: URL(fileURLWithPath: t))
    do {
        try inst.prepare(dmgData: nil, dmgPath: URL(fileURLWithPath: dmg), version: v)
        try inst.swap()
        inst.cleanUp()
        print("OK installed \(try Check.app(inst.target)) at \(inst.target.path)")
        exit(0)
    } catch {
        inst.cleanUp()
        print("REFUSED: \(error)")
        exit(1)
    }
}

let delegate = ListenerDelegate()
let listener = NSXPCListener(machServiceName: UpdateSigning.helperService)
listener.delegate = delegate
listener.resume()
Log.write("CloudSyncUpdater \(helperVersion) started")
// Quit when idle for 10 minutes; launchd starts it again on the next connection.
Timer.scheduledTimer(withTimeInterval: 600, repeats: true) { _ in if !busy.withLock({ installing }) { exit(0) } }
RunLoop.main.run()
