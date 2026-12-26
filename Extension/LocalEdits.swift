import Foundation
import CryptoKit

// MARK: - Telling real local edits from bytes the Mac already had, and app-mode .live edits

/// SHA-256 of a file, to recognize content the Mac got from (or sent to) the server.
enum ContentHash {
    /// Hex digest, read 1 MB at a time on a utility queue: multi-GB files never sit in memory and never block the
    /// Swift concurrency threads. Nil if the file can't be read.
    static func of(_ url: URL) async -> String? {
        await withCheckedContinuation { cont in
            DispatchQueue.global(qos: .utility).async { cont.resume(returning: compute(url)) }
        }
    }

    private static func compute(_ url: URL) -> String? {
        guard let fh = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? fh.close() }
        var sha = SHA256()
        while true {
            let chunk: Data?
            do { chunk = try autoreleasepool { try fh.read(upToCount: 1 << 20) } } catch { return nil }
            guard let chunk, !chunk.isEmpty else { break }
            sha.update(data: chunk)
        }
        return sha.finalize().map { String(format: "%02x", $0) }.joined()
    }
}

/// App-mode .live files as read by the extension (format: Shared/LiveAppFile.swift).
enum LiveLocal {
    struct Page { let data: Data; let html: String; let storage: LiveAppFile.Storage }

    static func isLive(_ name: String) -> Bool { (name as NSString).pathExtension.lowercased() == "live" }

    /// An app-mode file whose data block reads. Nil for a plain page, a damaged block, non-UTF-8 or a huge file.
    static func read(_ url: URL) -> Page? {
        let size = ((try? FileManager.default.attributesOfItem(atPath: url.path)[.size]) as? NSNumber)?.int64Value ?? -1
        guard size >= 0, size <= 64 << 20, let d = try? Data(contentsOf: url),
              let text = String(data: d, encoding: .utf8),
              case .app(let html, let storage) = LiveAppFile.parse(text) else { return nil }
        return Page(data: d, html: html, storage: storage)
    }

    /// Fingerprint of the saved data alone (sorted keys, so the same data always gives the same text).
    static func dataHash(_ storage: LiveAppFile.Storage) -> String {
        let text = LiveAppFile.encode(html: "", storage: storage)
        return SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
    }
}

extension SyncEngine {
    /// Remembers what the Mac's copy of `r` now holds (see the unchanged check in modify()).
    /// `onMac`: the Mac is known to hold these bytes (it sent them, or they are its file's); false for a download
    /// handed to macOS, which macOS may still drop (Store.reimportMatch).
    func rememberContent(_ r: ItemRecord, file: URL, size: Int64, hash: String? = nil, onMac: Bool) async {
        guard !r.isDir, !r.etag.isEmpty else { return }
        var h = hash
        if h == nil { h = await ContentHash.of(file) }
        guard let h else { return }
        let data = LiveLocal.isLive(r.name) ? LiveLocal.read(file).map { LiveLocal.dataHash($0.storage) } : nil
        store.setContentHash(r.id, etag: r.etag, size: size, hash: h, data: data, onMac: onMac)
    }

    /// A real edit of an app-mode .live file whose data block may be older than the server's (the menu bar app saves
    /// the data straight to the server on every change). Sends the local page code with the server's data, If-Match
    /// on the version just read, instead of making a conflict copy. Nil when that isn't possible (the server file is
    /// not a readable app-mode file, or the result wouldn't read back): the caller then keeps both, as before.
    /// `keepData`: the local data may be a new edit (not provably stale): merge only if the server holds the same
    /// data, else nil, so the caller keeps both instead of dropping it.
    /// Returns the server item and whether the Mac must fetch it.
    /// Throws `notFound` when `path` has another item than `id` by now (its page must not get this one's code).
    func mergeLiveApp(_ local: LiveLocal.Page, id: String, path: String, parentID: String,
                      keepData: Bool = false) async throws -> (item: ItemRecord, fetch: Bool)? {
        let tmp = (try? manager?.temporaryDirectoryURL()) ?? FileManager.default.temporaryDirectory
        for _ in 0..<5 {
            let e = try await dav.stat(path)                // the version the PUT below builds on
            guard e.fileID == id else { throw DAVError.notFound }
            let got = tmp.appendingPathComponent(UUID().uuidString)
            defer { try? FileManager.default.removeItem(at: got) }
            let resp = try await transfers.counting("download", e.size) { try await dav.download(path, to: got, progress: $0) }
            guard let server = LiveLocal.read(got) else { return nil }
            if keepData && !LiveAppFile.same(server.storage, local.storage) { return nil }
            if server.html.utf8.elementsEqual(local.html.utf8) {
                // The page code is already on the server: nothing to send. The Mac takes the server's copy unless it
                // already holds exactly that version (then remember so, like a download).
                let cur = try await storeEntry(path: path, parentID: parentID, local: true)
                let dl = WebDAV.etag(of: resp)
                var mine = cur
                mine.etag = dl.isEmpty ? e.etag : dl    // the version these bytes are
                if server.data == local.data {
                    await rememberContent(mine, file: got, size: Int64(server.data.count), onMac: true)   // the Mac's very bytes
                }
                return (cur, cur.etag != mine.etag || server.data != local.data)
            }
            let body = Data(LiveAppFile.encode(html: local.html, storage: server.storage).utf8)
            // Never send a file that wouldn't read back as exactly this page with the server's data.
            guard case .app(let html, let storage)? = String(data: body, encoding: .utf8).map(LiveAppFile.parse),
                  html.utf8.elementsEqual(local.html.utf8), LiveAppFile.same(storage, server.storage) else { return nil }
            let out = tmp.appendingPathComponent(UUID().uuidString)
            defer { try? FileManager.default.removeItem(at: out) }
            try body.write(to: out)
            do {
                try await transfers.counting("upload", Int64(body.count)) {
                    _ = try await dav.upload(file: out, to: path, size: Int64(body.count), mtime: nil, ifMatch: e.etag,
                                             createOnly: false, progress: $0)
                }
            } catch DAVError.preconditionFailed {
                continue                                    // saved again meanwhile: read it again
            }
            let cur = try await storeEntry(path: path, parentID: parentID, local: true)
            return (cur, true)
        }
        throw DAVError.preconditionFailed                   // keeps changing: the system retries later
    }
}
