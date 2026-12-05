import Foundation

/// XPC interface of CloudSyncUpdater, the small helper that replaces the app (see Updater/main.swift).
/// The sandboxed app can't write /Applications or mount a disk image; the helper is an XPC service of the app
/// (Contents/XPCServices/CloudSyncUpdater.xpc) that is not sandboxed. launchd starts it when the app connects to
/// UpdateSigning.helperService. Both sides check the other's code signature.
@objc protocol UpdaterHelperProtocol {
    /// The helper's version and the path of the app that asked.
    func ping(reply: @escaping (String) -> Void)

    /// Copies the disk image from `dmg`, checks its signature, mounts it, checks the app and the extension inside
    /// (team PBF542K4U3, bundle ids, `version` not older than the installed app), stages it next to the installed app
    /// and swaps the two folders in one atomic rename. Replies (true, "") when the new app is in place, or
    /// (false, reason) and the installed app is unchanged. After (true, "") the app must quit: a detached step of the
    /// helper waits for that, stops the old extension and opens the new app.
    func install(dmg: FileHandle, version: String, reply: @escaping (Bool, String) -> Void)

    /// Restarts the File Provider daemon (fileproviderd, a per-user agent that launchd starts again at once) when the
    /// new extension did not start syncing after an update, then quits and reopens the app.
    func restartFileService(reply: @escaping (Bool, String) -> Void)
}
