import FileProvider
import Foundation

// The engine's part of the rules in Shared/AgreedRules.swift.

/// Listings of folders that new items go into, to see names that differ only in capitals. One listing per folder and
/// minute: each file of a big upload would else cost another request.
actor FolderNames {
    static let shared = FolderNames()
    static let keep = 60.0
    private var lists: [String: (at: Double, task: Task<[DAVEntry], Error>)] = [:]

    func entries(_ path: String, _ list: @escaping @Sendable () async throws -> [DAVEntry]) async throws -> [DAVEntry] {
        let now = Date().timeIntervalSince1970
        lists = lists.filter { now - $0.value.at < Self.keep }
        if let known = lists[path] { return try await known.task.value }
        let task = Task { try await list() }
        lists[path] = (now, task)
        do { return try await task.value } catch { lists[path] = nil; throw error }
    }

    /// A folder this Mac has just made: nothing is in it.
    func made(_ path: String) { lists[path] = (Date().timeIntervalSince1970, Task { [] }) }

    func forget(_ path: String) { lists[path] = nil }
}

extension SyncEngine {
    /// The server's item in the parent whose name differs from `name` only in capitals (another device made it).
    /// Errors that pass are thrown; a folder that can't be listed for another reason counts as having none.
    func caseTwin(of name: String, parentID: String, parentRel: String) async throws -> DAVEntry? {
        let parent = full(parentRel)
        do {
            let entries = try await FolderNames.shared.entries(parent) { [dav] in try await dav.propfind(parent, depth: 1) }
            guard let twin = Store.caseTwin(of: name, in: entries.filter { $0.path != parent }) else { return nil }
            // The listing may be a minute old, and a program that saves by delete and create has just removed it.
            do { return try await dav.stat(twin.path) } catch DAVError.notFound { await FolderNames.shared.forget(parent); return nil }
        } catch DAVError.notFound {
            throw await notFound(parentID)
        } catch let e as DAVError where !e.isTransient {
            return nil
        }
    }

    /// The server's file is the one that is to be sent: the content decides. A file too big to compare is only taken
    /// for it when this Mac sent such a file to that place before (its answer was lost). `anySize` (a re-import): big ones
    /// are compared too. Without a record of them each would go up once more as a conflict copy, which is as much
    /// traffic, and twice the space on the server.
    func isThisFile(_ e: ItemRecord, path: String, file: URL, size: Int64, mtime: Date?, anySize: Bool = false) async throws -> Bool {
        guard !e.isDir, e.size == size else { return false }
        if size > Self.sameCheckLimit {
            if store.isOwnUpload(path, serverSize: e.size, serverMtime: e.mtime, size: size, mtime: mtime) { return true }
            if !anySize { return false }
        }
        // This version's content may be on record: no download then.
        if !e.etag.isEmpty, let known = store.contentHashes(e.id).first(where: { $0.etag == e.etag }), let mine = await ContentHash.of(file) {
            return Store.sameContent(local: mine, server: known.hash)
        }
        return try await sameAsServer(e, path: path, file: file, anySize: anySize)
    }

    func noteBig(_ path: String, size: Int64, mtime: Date?) {
        if size > Self.sameCheckLimit { store.noteSent(path, size: size, mtime: mtime) }
    }

    /// An item was renamed to a blocked name here. Nothing is sent: the server's copy keeps its name, for this Mac too,
    /// and the renamed one stays as a local item. macOS downloads what is not on this Mac before it makes the item
    /// local ("excluded from sync"), so the server must have this very item to give; else the rename is refused for now.
    func leaveOnServer(_ r: ItemRecord, rel: String, newRel: String, newParentRel: String, edited: Bool) async throws {
        if !store.isAllHere(r), r.isDir || !edited {
            try await ensureReachable()
            let e: DAVEntry
            do { e = try await dav.stat(full(rel)) } catch DAVError.notFound { throw await notFound(r.id) }
            guard e.fileID == r.id else { throw await notFound(r.id) }
        }
        let first: Bool
        do { first = try store.noteLeft(r.id) } catch { throw FPErr.storeUnavailable(String(describing: error)) }
        store.addSkipped(path: newRel, parent: newParentRel, origin: "local")
        if first {
            let name = newRel.split(separator: "/").last.map(String.init) ?? newRel
            store.addHistory(kind: "onlyHere", name: name, error: "Only on this Mac: the name is blocked. Online it is still “\(r.name)”.")
            log.notice("renamed to a blocked name, server copy left as it is: \(rel, privacy: .public) -> \(newRel, privacy: .public)")
        }
        Notify.post(Notify.changed)
    }

    /// Where macOS has an item now, seen from a folder that is being deleted.
    func placeOnMac(_ id: String, folder: String) async -> Store.MovedItem {
        guard let manager else { return .unknown }
        func url(_ id: String) async -> (URL?, Error?) {
            await withCheckedContinuation { c in
                manager.getUserVisibleURL(for: NSFileProviderItemIdentifier(id)) { c.resume(returning: ($0, $1)) }
            }
        }
        let (item, error) = await url(id)
        guard let item else {
            let e = error.map { $0 as NSError }
            return e?.domain == NSFileProviderErrorDomain && e?.code == NSFileProviderError.Code.noSuchItem.rawValue ? .gone : .unknown
        }
        guard let top = await url(folder).0 else { return .outside }        // the folder is gone, the item is not
        return item.standardizedFileURL.path.hasPrefix(top.standardizedFileURL.path + "/") ? .inside : .outside
    }

    /// `looked`: whether the server was searched for the file already (modify).
    enum Found { case here, gone, unsure }

    /// The server has nothing at the path of a file that was edited here: looks for its file ID. `here`: found, and
    /// recorded at its place by now. `gone`: the account has no such file (or it is where nothing is synced).
    /// `unsure`: the server does not answer such a question.
    func findAgain(_ id: String) async throws -> Found {
        do {
            let paths: [String]
            do {
                paths = try await dav.find(fileID: id)
            } catch let e as DAVError where e.isUnreachable {
                // Only the search is too slow (or a proxy ends it): not a reason to try for ever, the edit would never go up.
                guard await WebDAV.serverStatus(timeout: 8) else { throw e }
                log.notice("search for a file ID took too long: \(String(describing: e), privacy: .public)")
                return .unsure
            }
            guard let rel = Store.place(in: paths, root: remoteRoot, blocklist: BlocklistStore.shared.current) else { return .gone }
            let e = try await dav.stat(full(rel))
            guard e.fileID == id else { return .unsure }
            try storeEntry(e, parentID: try await folderID(at: parentPath(rel)), local: false)
            signalWorkingSet()
            log.notice("edited here, renamed or moved on the server: it goes to \(rel, privacy: .public)")
            return .here
        } catch let e as DAVError {
            if e.isTransient { throw e }
            log.notice("search for a file ID not answered: \(String(describing: e), privacy: .public)")
            return .unsure
        }
    }

    /// The ID of a server folder below the sync root; it and the folders above it are recorded if they are not yet.
    private func folderID(at rel: String, depth: Int = 0) async throws -> String {
        if rel.isEmpty { return Store.rootID }
        guard depth < 64 else { throw DAVError.badResponse }
        let e = try await dav.stat(full(rel))
        if let r = store.item(e.fileID), r.isDir, !r.missing, store.relPath(of: r.id) == rel { return r.id }
        return try storeEntry(e, parentID: try await folderID(at: parentPath(rel), depth: depth + 1), local: false).id
    }

    /// The error says that the server has nothing at the item's path (or no folder for it).
    static func isNotThere(_ e: Error) -> Bool {
        switch e as? DAVError {
        case .notFound?, .conflict?: return true
        case nil: return (e as NSError).userInfo[FPErr.notThereKey] as? Bool == true
        default: return false
        }
    }
}
