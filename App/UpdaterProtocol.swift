import Foundation

/// XPC interface of CloudSyncUpdater, the small helper that replaces the app (see Updater/main.swift).
/// The sandboxed app can't write /Applications or mount a disk image; the helper is not sandboxed. launchd starts it
/// on demand (SMAppService agent, Contents/Library/LaunchAgents/PBF542K4U3.com.ibrahimbisen.cloudsync.updater.plist) when the
/// app connects to the Mach service UpdateSigning.helperService. Both sides check the other's code signature.
@objc protocol UpdaterHelperProtocol {
    /// The helper's version and the path of the app that asked.
    func ping(reply: @escaping (String) -> Void)

    /// Phase 1: copies the disk image from `dmg`, checks its signature, mounts it, checks the app and the extension
    /// inside (team PBF542K4U3, bundle ids, `version` newer than the installed app) and stages it next to the installed
    /// app. Replies (true, "") when ready, or (false, reason) and changes nothing.
    /// Phase 2 starts right after a successful reply: the helper waits until the calling app has quit (the app quits
    /// itself after the reply), swaps in the new app, and opens it. On failure after the swap began it puts the old
    /// app back and opens that.
    func install(dmg: FileHandle, version: String, reply: @escaping (Bool, String) -> Void)

    /// Restarts the File Provider daemon (fileproviderd, a per-user agent that launchd starts again at once) when the
    /// new extension did not start syncing after an update, then quits and reopens the app.
    func restartFileService(reply: @escaping (Bool, String) -> Void)
}
