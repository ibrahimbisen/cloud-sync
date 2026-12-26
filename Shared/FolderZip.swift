import Foundation
import Compression
import CryptoKit

// Whole-folder downloads as one zip (see Extension/ZipPrefetch.swift for when and how the extension uses them).
//
// A home Nextcloud answers about 4–5 logged-in requests a second, so a folder of thousands of small files took hours
// one GET at a time. Nextcloud's WebDAV server streams a folder as one archive instead: a GET on the folder with
// `Accept: application/zip` (apps/dav ZipFolderPlugin, Nextcloud 30 and later; the old
// /index.php/apps/files/ajax/download.php is gone). `?files=["a","b"]` limits it to some children of the folder.
// The archive is a streamed zip: files stored (not compressed), sizes in data descriptors and in the central
// directory, zip64 always on. Entries are "<folder name>/…" for a whole folder and bare names with `files`. Files
// the server could not read completely are listed in a "missing_files.json" at the archive's top.

// MARK: - Zip reader

enum ZipError: Error, CustomStringConvertible {
    case notZip, truncated, unsupported(String), crc(String), size(String), report

    var description: String {
        switch self {
        case .notZip: return "not a zip archive"
        case .truncated: return "zip archive cut short"
        case .unsupported(let s): return "unsupported zip entry (\(s))"
        case .crc(let n): return "checksum mismatch in \(n)"
        case .size(let n): return "size mismatch in \(n)"
        case .report: return "unreadable missing_files.json"
        }
    }
}

struct ZipEntry {
    var name: String
    var method: UInt16
    var crc: UInt32
    var compressedSize: UInt64
    var size: UInt64
    var headerOffset: UInt64
    var isDirectory: Bool { name.hasSuffix("/") }
}

/// Reads a finished zip file through its central directory (zip64 included). Extracts stored and deflated entries and
/// checks each one's CRC-32 and size, so a broken or partial download never yields a file.
final class ZipReader {
    let fileSize: UInt64
    private(set) var entries: [ZipEntry] = []
    private let fh: FileHandle
    private var cdOffset: UInt64 = 0

    init(url: URL) throws {
        fh = try FileHandle(forReadingFrom: url)
        fileSize = try fh.seekToEnd()
        try readDirectory()
    }

    deinit { try? fh.close() }

    private func read(_ off: UInt64, _ n: Int) throws -> Data {
        guard n >= 0, off <= fileSize, UInt64(n) <= fileSize - off else { throw ZipError.truncated }
        try fh.seek(toOffset: off)
        // The pool: see `extract` below.
        return try autoreleasepool {
            guard let d = try fh.read(upToCount: n), d.count == n else { throw ZipError.truncated }
            return Data(d)                 // start index 0
        }
    }

    private static func u16(_ d: Data, _ i: Int) -> UInt16 { UInt16(d[i]) | UInt16(d[i + 1]) << 8 }
    private static func u32(_ d: Data, _ i: Int) -> UInt32 { UInt32(u16(d, i)) | UInt32(u16(d, i + 2)) << 16 }
    private static func u64(_ d: Data, _ i: Int) -> UInt64 { UInt64(u32(d, i)) | UInt64(u32(d, i + 4)) << 32 }

    private func readDirectory() throws {
        guard fileSize >= 22 else { throw ZipError.notZip }
        let tailLen = Int(min(fileSize, 22 + 65_535))
        let tailStart = fileSize - UInt64(tailLen)
        let tail = try read(tailStart, tailLen)
        var eocd = -1
        var i = tailLen - 22
        while i >= 0 {
            if tail[i] == 0x50, tail[i + 1] == 0x4b, tail[i + 2] == 0x05, tail[i + 3] == 0x06 { eocd = i; break }
            i -= 1
        }
        guard eocd >= 0 else { throw ZipError.notZip }
        var count = UInt64(Self.u16(tail, eocd + 10))
        var cdSize = UInt64(Self.u32(tail, eocd + 12))
        cdOffset = UInt64(Self.u32(tail, eocd + 16))
        let eocdPos = tailStart + UInt64(eocd)
        // zip64: a locator right before the end record points at the zip64 end record.
        if eocdPos >= 20 {
            let loc = try read(eocdPos - 20, 20)
            if Self.u32(loc, 0) == 0x07064b50 {
                let rec = try read(Self.u64(loc, 8), 56)
                guard Self.u32(rec, 0) == 0x06064b50 else { throw ZipError.notZip }
                count = Self.u64(rec, 32)
                cdSize = Self.u64(rec, 40)
                cdOffset = Self.u64(rec, 48)
            }
        }
        guard cdOffset <= fileSize, cdSize <= fileSize - cdOffset, count < 10_000_000, count <= cdSize / 46 else { throw ZipError.truncated }
        let cd = try read(cdOffset, Int(cdSize))
        var p = 0
        var out: [ZipEntry] = []
        out.reserveCapacity(Int(count))
        for _ in 0..<count {
            guard p + 46 <= cd.count, Self.u32(cd, p) == 0x02014b50 else { throw ZipError.truncated }
            let method = Self.u16(cd, p + 10)
            let crc = Self.u32(cd, p + 16)
            var csize = UInt64(Self.u32(cd, p + 20))
            var usize = UInt64(Self.u32(cd, p + 24))
            let nameLen = Int(Self.u16(cd, p + 28)), extraLen = Int(Self.u16(cd, p + 30)), commentLen = Int(Self.u16(cd, p + 32))
            var offset = UInt64(Self.u32(cd, p + 42))
            guard p + 46 + nameLen + extraLen + commentLen <= cd.count else { throw ZipError.truncated }
            let nameData = cd.subdata(in: (p + 46)..<(p + 46 + nameLen))
            let name = String(data: nameData, encoding: .utf8) ?? String(decoding: nameData, as: UTF8.self)
            // zip64 extra field: the 64-bit values, in this order, for the fields that hold 0xFFFFFFFF.
            var e = p + 46 + nameLen
            let extraEnd = e + extraLen
            while e + 4 <= extraEnd {
                let id = Self.u16(cd, e), len = Int(Self.u16(cd, e + 2))
                guard e + 4 + len <= extraEnd else { break }
                if id == 0x0001 {
                    var q = e + 4
                    if usize == 0xFFFF_FFFF, q + 8 <= e + 4 + len { usize = Self.u64(cd, q); q += 8 }
                    if csize == 0xFFFF_FFFF, q + 8 <= e + 4 + len { csize = Self.u64(cd, q); q += 8 }
                    if offset == 0xFFFF_FFFF, q + 8 <= e + 4 + len { offset = Self.u64(cd, q); q += 8 }
                }
                e += 4 + len
            }
            out.append(ZipEntry(name: name, method: method, crc: crc, compressedSize: csize, size: usize, headerOffset: offset))
            p += 46 + nameLen + extraLen + commentLen
        }
        entries = out
    }

    /// Writes one entry to `dest` (replaced), checking its size and CRC-32. A failure leaves no file behind.
    /// Returns the file's SHA-256 (hex), computed on the way, so the extension needn't read the file again when it
    /// hands it to macOS (LocalEdits' content hash).
    @discardableResult
    func extract(_ e: ZipEntry, to dest: URL) throws -> String {
        guard !e.isDirectory else { return "" }
        guard e.method == 0 || e.method == 8 else { throw ZipError.unsupported("method \(e.method)") }
        let lh = try read(e.headerOffset, 30)
        guard Self.u32(lh, 0) == 0x04034b50 else { throw ZipError.truncated }
        let start = e.headerOffset + 30 + UInt64(Self.u16(lh, 26)) + UInt64(Self.u16(lh, 28))
        guard start <= cdOffset, e.compressedSize <= cdOffset - start else { throw ZipError.truncated }
        if e.method == 0, e.compressedSize != e.size { throw ZipError.size(e.name) }
        let fm = FileManager.default
        try? fm.removeItem(at: dest)
        guard fm.createFile(atPath: dest.path, contents: nil) else { throw CocoaError(.fileWriteUnknown) }
        var ok = false
        defer { if !ok { try? fm.removeItem(at: dest) } }
        let out = try FileHandle(forWritingTo: dest)
        defer { try? out.close() }
        var crc = CRC32()
        var sha = SHA256()
        var written: UInt64 = 0
        func sink(_ d: Data) throws {
            crc.update(d)
            sha.update(data: d)
            written += UInt64(d.count)
            if written > e.size { throw ZipError.size(e.name) }
            try out.write(contentsOf: d)
        }
        let inflater = e.method == 8 ? try OutputFilter(.decompress, using: .zlib) { d in if let d { try sink(d) } } : nil
        try fh.seek(toOffset: start)
        var left = e.compressedSize
        while left > 0 {
            let n = Int(min(left, 1 << 20))
            // Each piece FileHandle reads is an autoreleased object. This runs in one long block on a dispatch queue,
            // whose pool drains only when the block ends: without a pool here every piece of the archive stayed in
            // memory until the whole archive was unpacked (the extension grew to the size of the zip, up to 2 GB).
            try autoreleasepool {
                guard let chunk = try fh.read(upToCount: n), chunk.count == n else { throw ZipError.truncated }
                if let inflater { try inflater.write(chunk) } else { try sink(chunk) }
            }
            left -= UInt64(n)
        }
        try inflater?.finalize()
        guard written == e.size else { throw ZipError.size(e.name) }
        guard crc.value == e.crc else { throw ZipError.crc(e.name) }
        ok = true
        return sha.finalize().map { String(format: "%02x", $0) }.joined()
    }

    /// A small entry in memory (missing_files.json), at most 4 MB.
    func data(_ e: ZipEntry) throws -> Data {
        guard e.size <= 4 << 20 else { throw ZipError.report }
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("zipentry-" + UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: tmp) }
        try extract(e, to: tmp)
        return try Data(contentsOf: tmp)
    }
}

/// CRC-32 (IEEE), as zip uses it.
struct CRC32 {
    private static let table: [UInt32] = (0..<256).map { i -> UInt32 in
        var c = UInt32(i)
        for _ in 0..<8 { c = c & 1 != 0 ? 0xEDB8_8320 ^ (c >> 1) : c >> 1 }
        return c
    }
    private var c: UInt32 = 0xFFFF_FFFF
    var value: UInt32 { c ^ 0xFFFF_FFFF }

    mutating func update(_ d: Data) {
        var c = self.c
        Self.table.withUnsafeBufferPointer { t in
            d.withUnsafeBytes { (b: UnsafeRawBufferPointer) in
                for byte in b { c = t[Int((c ^ UInt32(byte)) & 0xFF)] ^ (c >> 8) }
            }
        }
        self.c = c
    }
}

// MARK: - From the archive to the staging cache

enum FolderZip {
    /// At least this many files not on the Mac before a folder is fetched as one zip.
    static let minFiles = 20
    /// Largest zip, in bytes (the folder's size on the server). Bigger folders are split into their sub-folders.
    static let maxBytes: Int64 = 2_000_000_000
    /// A folder whose server size is this much more than the files we want (blocked items such as node_modules or
    /// .git, or files already on the Mac) is split too, so those bytes aren't downloaded for nothing.
    static let maxExtra: Int64 = 64_000_000
    /// Free space left on the disk after the zip and its unpacked copy.
    static let diskReserve: Int64 = 2_000_000_000
    /// URL budget for the names in `?files=` (Apache and PHP limits are around 8 KB).
    static let maxQuery = 6000

    /// The deepest folder that holds all of `paths` ("" = none below the sync root).
    static func commonFolder(_ paths: [String]) -> String {
        guard var common = paths.first?.split(separator: "/").map(String.init) else { return "" }
        for p in paths.dropFirst() {
            let parts = p.split(separator: "/").map(String.init)
            var n = 0
            while n < common.count, n < parts.count, common[n] == parts[n] { n += 1 }
            common.removeLast(common.count - n)
            if common.isEmpty { break }
        }
        return common.joined(separator: "/")
    }

    /// Path names compare in NFC: the server keeps names as they were sent, zip readers and Finder may differ.
    static func norm(_ s: String) -> String { s.precomposedStringWithCanonicalMapping }

    /// Free space for new files on the volume of `url` (what the system would free up for important data included).
    static func freeSpace(at url: URL) -> Int64? {
        let v = try? url.resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey, .volumeAvailableCapacityKey])
        if let n = v?.volumeAvailableCapacityForImportantUsage, n > 0 { return n }
        return v?.volumeAvailableCapacity.map(Int64.init)
    }

    /// Room for the zip, its unpacked files and the reserve.
    static func enoughSpace(for bytes: Int64, free: Int64?) -> Bool {
        guard let free else { return false }
        return free >= 2 * bytes + diskReserve
    }

    /// Free space left after one file's download. Without it a file bigger than the free space was downloaded in full
    /// (GBs written, the disk full for every other app) and failed at the end.
    static let fileReserve: Int64 = 200_000_000

    /// Room for one file of `bytes` (true when the free space is unknown: the download is not stopped for that).
    static func roomForFile(_ bytes: Int64, free: Int64?) -> Bool {
        guard let free else { return true }
        return free >= max(0, bytes) + fileReserve
    }

    /// What extraction made of an archive.
    struct Extracted {
        var files: [String: String] = [:]   // file name in the cache dir (the item id) -> path inside the job folder
        var hashes: [String: String] = [:]  // file name in the cache dir -> SHA-256 (hex) of its content
        var skippedBlocked = 0               // block list (node_modules, .git, …): never placed
        var skippedOther = 0                 // not wanted, a different size than listed, or reported incomplete
        var reported: Set<String> = []      // paths in missing_files.json
    }

    /// Unpacks the wanted files of `zip` into `dir`, each under its file name from `want`.
    /// - `prefix`: the archive's top folder ("<folder name>/") for a whole-folder zip, "" with a `files` filter.
    /// - `blocked(path)`: the block list, by path inside the job folder (callers join the folder's own path).
    /// - `want(path, size)`: the cache file name for that file, or nil to leave it out.
    /// A damaged archive throws; files the server reported incomplete (missing_files.json) are left out.
    static func extract(zip: URL, into dir: URL, prefix: String, requested: Set<String> = [],
                        blocked: (String) -> Bool, want: (String, Int64) -> String?) throws -> Extracted {
        let r = try ZipReader(url: zip)
        var out = Extracted()
        let pre = norm(prefix)
        // The server's list of files it could not add (or added cut short), named relative to the archive's top.
        // With a `files` filter it may be "missing_files (1).json" when a requested file has the plain name.
        for e in r.entries where !e.isDirectory && !e.name.contains("/") && e.name.hasPrefix("missing_files")
            && e.name.hasSuffix(".json") && (pre.isEmpty ? !requested.contains(norm(e.name)) : true) {
            guard let obj = try? JSONSerialization.jsonObject(with: try r.data(e)) as? [String: Any] else { throw ZipError.report }
            for k in obj.keys {
                let n = norm(k)
                out.reported.insert(pre.isEmpty ? n : (n.hasPrefix(pre) ? String(n.dropFirst(pre.count)) : n))
            }
        }
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        var ambiguous = Set<String>()
        for e in r.entries where !e.isDirectory {
            var name = norm(e.name)
            if !pre.isEmpty {
                guard name.hasPrefix(pre) else { continue }          // the report, or nothing of ours
                name.removeFirst(pre.count)
            } else if e.name.hasPrefix("missing_files"), e.name.hasSuffix(".json"), !requested.contains(name) {
                continue
            }
            let parts = name.split(separator: "/", omittingEmptySubsequences: false)
            if name.isEmpty || parts.contains(where: { $0.isEmpty || $0 == "." || $0 == ".." }) { out.skippedOther += 1; continue }
            if blocked(name) { out.skippedBlocked += 1; continue }
            guard !out.reported.contains(name), e.size <= UInt64(Int64.max),
                  let file = want(name, Int64(e.size)), !file.contains("/"), !file.isEmpty,
                  file != ".", file != "..", file != "manifest.json", file != ".archive.zip" else { out.skippedOther += 1; continue }
            // Two entries whose names are the same in NFC (é composed and decomposed on the server) want the same
            // cache file; with equal sizes either could be the one listed. Neither is placed: per-file downloads.
            if ambiguous.contains(file) { out.skippedOther += 1; continue }
            if out.files[file] != nil {
                try? FileManager.default.removeItem(at: dir.appendingPathComponent(file))
                out.files[file] = nil; out.hashes[file] = nil
                ambiguous.insert(file)
                out.skippedOther += 2
                continue
            }
            out.hashes[file] = try autoreleasepool { try r.extract(e, to: dir.appendingPathComponent(file)) }
            out.files[file] = name
        }
        return out
    }
}

// MARK: - Which folders to zip

/// Splits a folder into zip jobs: whole folders up to FolderZip.maxBytes, bigger ones by their sub-folders, plus the
/// loose files of a split folder by name (`?files=`). Folders with fewer than `minFiles` wanted files stay per-file.
enum ZipPlanner {
    struct Node {
        var id: String
        var parent: String
        var name: String
        var isDir: Bool
        var size: Int64            // folders: the server's size of everything below (oc:size), blocked items included
        var want: Bool             // files: to fetch (not on the Mac, not blocked, not already in the cache)
        var blocked: Bool
    }

    struct Job: Equatable {
        var folderID: String
        var files: [String]?       // names of the folder's own files; nil = the whole folder
        var ids: [String]          // wanted file ids in this zip
        var bytes: Int64           // expected zip size
    }

    static func plan(top: String, nodes: [Node], minFiles: Int = FolderZip.minFiles, maxBytes: Int64 = FolderZip.maxBytes,
                     maxExtra: Int64 = FolderZip.maxExtra, maxQuery: Int = FolderZip.maxQuery) -> [Job] {
        var kids: [String: [Node]] = [:]
        var byID: [String: Node] = [:]
        for n in nodes { kids[n.parent, default: []].append(n); byID[n.id] = n }
        // Wanted files and their bytes below each folder (blocked sub-trees count as nothing wanted).
        var wanted: [String: (ids: [String], bytes: Int64, known: Int64)] = [:]
        func sum(_ id: String) -> (ids: [String], bytes: Int64, known: Int64) {
            if let s = wanted[id] { return s }
            var s: (ids: [String], bytes: Int64, known: Int64) = ([], 0, 0)
            for c in kids[id] ?? [] where !c.blocked {
                if c.isDir {
                    let t = sum(c.id); s.ids += t.ids; s.bytes += t.bytes
                } else if c.want {
                    s.ids.append(c.id); s.bytes += c.size
                }
            }
            wanted[id] = s
            return s
        }
        var jobs: [Job] = []
        func walk(_ id: String, depth: Int) {
            let s = sum(id)
            guard s.ids.count >= minFiles, depth < 64 else { return }
            let size = max(byID[id]?.size ?? 0, s.bytes)
            if size <= maxBytes && size - s.bytes <= max(maxExtra, size / 4) {
                jobs.append(Job(folderID: id, files: nil, ids: s.ids, bytes: size))
                return
            }
            for c in kids[id] ?? [] where c.isDir && !c.blocked { walk(c.id, depth: depth + 1) }
            // The folder's own files, by name, in zips of at most maxBytes and maxQuery characters of names.
            let loose = (kids[id] ?? []).filter { !$0.isDir && !$0.blocked && $0.want }.sorted { $0.name < $1.name }
            guard loose.count >= minFiles else { return }
            var batch: [Node] = [], bytes: Int64 = 0, chars = 0
            func flush() {
                if batch.count >= minFiles {
                    jobs.append(Job(folderID: id, files: batch.map(\.name), ids: batch.map(\.id), bytes: bytes))
                }
                batch = []; bytes = 0; chars = 0
            }
            for f in loose {
                let c = f.name.utf8.count * 3 + 3          // worst case after percent-encoding
                if !batch.isEmpty && (bytes + f.size > maxBytes || chars + c > maxQuery) { flush() }
                if f.size > maxBytes { continue }           // one huge file: per-file
                batch.append(f); bytes += f.size; chars += c
            }
            flush()
        }
        walk(top, depth: 0)
        return jobs
    }
}

// MARK: - Staging cache

/// Files unpacked from folder zips, waiting for macOS to ask for them (fetchContents). In the app group container,
/// never in the user-visible folder. One directory per zip ("batch"): `<id>.partial` while it is filled, then `<id>`
/// with a manifest. Each file is named by its item id and handed over (moved) at most once.
///
/// A file is served only if it still is what the system asks for: same item id, same path, same size, same ETag and
/// modification time as recorded when the zip was made (from the listing the extension already has). Anything else
/// is deleted and the caller downloads the file on its own.
///
/// Cleanup: a file leaves the cache when macOS takes it (moved) or when it doesn't match any more (deleted); a batch
/// folder goes with its last file. Files of items that got onto the Mac some other way are swept (`sweep`, the app
/// does it every minute). Batches expire after `maxAge` (an hour), batches of "Always Keep on This Mac" folders after
/// `pinnedMaxAge`: macOS takes those a few at a time, and the app asks it for them (DownloadPump). Partial batches
/// (a process that died while unpacking) go at the next start.
final class ZipCache {
    static var shared = ZipCache(root: Config.container.appendingPathComponent("ZipCache", isDirectory: true))
    static let maxAge: TimeInterval = 3600
    static let pinnedMaxAge: TimeInterval = 24 * 3600
    /// An unfinished batch ("<id>.partial") is left alone this long. Its folder is made before the zip downloads, and
    /// a 2 GB zip over a slow link takes more than the hour a finished batch lives: the app's sweep removed the
    /// folder under the download, which then failed at the end and was fetched again per file.
    static let partialMaxAge: TimeInterval = 6 * 3600

    struct Entry: Codable, Equatable {
        var rel: String          // path from the sync root
        var size: Int64
        var etag: String
        var mtime: Double
        var hash: String? = nil  // SHA-256 of the content (hex), computed while unpacking (4.5.2)
    }

    struct Manifest: Codable {
        var created: Double
        var folder: String
        var entries: [String: Entry]     // item id -> what it was when zipped
        var pinned: Bool? = nil          // for an "Always Keep on This Mac" folder (4.5.2): kept longer

        var maxAge: TimeInterval { pinned == true ? ZipCache.pinnedMaxAge : ZipCache.maxAge }
        func expired(now: Double) -> Bool { now - created > maxAge || created > now + 300 }
    }

    let root: URL
    private let lock = NSLock()
    private var index: [String: (batch: String, entry: Entry)] = [:]
    private var remaining: [String: Int] = [:]
    private var manifests: [String: Manifest] = [:]
    private var loaded = false

    init(root: URL) { self.root = root }

    /// Same item as when it was zipped: path, size, ETag and modification time.
    static func matches(_ e: Entry, _ r: ItemRecord, rel: String) -> Bool {
        !r.isDir && FolderZip.norm(e.rel) == FolderZip.norm(rel) && e.size == r.size && !e.etag.isEmpty
            && e.etag == r.etag && abs(e.mtime - r.mtime) < 1
    }

    private func loadIfNeeded() {
        guard !loaded else { return }
        loaded = true
        let fm = FileManager.default
        for dir in (try? fm.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)) ?? [] where dir.pathExtension.isEmpty {
            let b = dir.lastPathComponent
            guard let m = Self.manifest(dir) else { continue }
            add(b, m)
        }
    }

    private static func manifest(_ dir: URL) -> Manifest? {
        guard let d = try? Data(contentsOf: dir.appendingPathComponent("manifest.json")) else { return nil }
        return try? JSONDecoder().decode(Manifest.self, from: d)
    }

    private func add(_ b: String, _ m: Manifest) {
        manifests[b] = m
        var n = 0
        for (id, e) in m.entries where FileManager.default.fileExists(atPath: fileURL(b, id).path) {
            index[id] = (b, e)
            n += 1
        }
        remaining[b] = n
    }

    func fileURL(_ batch: String, _ id: String) -> URL { root.appendingPathComponent(batch).appendingPathComponent(id) }

    /// A new, empty batch directory to unpack into. Commit or discard it.
    func newBatch() throws -> URL {
        let dir = root.appendingPathComponent(UUID().uuidString + ".partial", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// Makes an unpacked batch available. `entries` only for files that are in the directory.
    func commit(_ partial: URL, folder: String, entries: [String: Entry], pinned: Bool = false,
                now: Double = Date().timeIntervalSince1970) throws {
        let m = Manifest(created: now, folder: folder, entries: entries, pinned: pinned ? true : nil)
        try JSONEncoder().encode(m).write(to: partial.appendingPathComponent("manifest.json"), options: .atomic)
        let b = partial.deletingPathExtension().lastPathComponent
        // The move and the index entry under one lock: `purge` (also under it) never sees the new folder before the
        // index knows it, which it would take for junk without a manifest and delete with the whole zip's files.
        try lock.withLock {
            loadIfNeeded()
            try FileManager.default.moveItem(at: partial, to: root.appendingPathComponent(b, isDirectory: true))
            add(b, m)
            if remaining[b] == 0 { drop(b) }
        }
    }

    func discard(_ partial: URL) { try? FileManager.default.removeItem(at: partial) }

    /// The cached entry for an item, if any.
    func entry(_ id: String) -> Entry? { lock.withLock { loadIfNeeded(); return index[id]?.entry } }

    /// Item ids waiting in the cache.
    var ids: [String] { lock.withLock { loadIfNeeded(); return Array(index.keys) } }

    /// Moves the cached copy of `r` to `dest` if it matches; returns true then. A cached copy that doesn't match is
    /// deleted. Either way the item is no longer in the cache.
    func take(_ r: ItemRecord, rel: String, to dest: URL) -> Bool { takeEntry(r, rel: rel, to: dest) != nil }

    /// `take`, returning what the cache knew of the file (its content hash) when it was handed over.
    /// The hit path is a dictionary lookup, one stat and one rename.
    func takeEntry(_ r: ItemRecord, rel: String, to dest: URL) -> Entry? {
        lock.withLock {
            loadIfNeeded()
            guard let (b, e) = index[r.id] else { return nil }
            index[r.id] = nil
            let src = fileURL(b, r.id)
            var moved = false
            defer {
                if !moved { try? FileManager.default.removeItem(at: src) }
                remaining[b] = max(0, (remaining[b] ?? 1) - 1)
                if remaining[b] == 0 { drop(b) }
            }
            let onDisk = ((try? FileManager.default.attributesOfItem(atPath: src.path))?[.size] as? NSNumber)?.int64Value
            guard Self.matches(e, r, rel: rel), onDisk == e.size else { return nil }
            let fm = FileManager.default
            do { try fm.moveItem(at: src, to: dest); moved = true } catch {
                try? fm.removeItem(at: dest)
                do { try fm.moveItem(at: src, to: dest); moved = true } catch {
                    do { try fm.copyItem(at: src, to: dest) } catch { return nil }
                }
            }
            return e
        }
    }

    /// Deletes the cached copies of these items (on the Mac already, or not wanted any more). Returns how many.
    @discardableResult
    func remove(_ ids: [String]) -> Int {
        lock.withLock {
            loadIfNeeded()
            var n = 0
            for id in ids {
                guard let (b, _) = index[id] else { continue }
                index[id] = nil
                try? FileManager.default.removeItem(at: fileURL(b, id))
                remaining[b] = max(0, (remaining[b] ?? 1) - 1)
                if remaining[b] == 0 { drop(b) }
                n += 1
            }
            return n
        }
    }

    private func drop(_ b: String) {
        try? FileManager.default.removeItem(at: root.appendingPathComponent(b, isDirectory: true))
        remaining[b] = nil
        manifests[b] = nil
        index = index.filter { $0.value.batch != b }
    }

    /// Removes expired batches, emptied ones (also emptied by another process: the app's sweep) and, with
    /// `partials`, unfinished ones (a process that stopped while unpacking: call at start, before any batch of this
    /// process exists). `all` empties the cache.
    @discardableResult
    func purge(now: Double = Date().timeIntervalSince1970, partials: Bool = false, all: Bool = false) -> Int {
        lock.withLock {
            loadIfNeeded()
            var n = 0
            let fm = FileManager.default
            for dir in (try? fm.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)) ?? [] {
                let b = dir.lastPathComponent
                if dir.pathExtension == "partial" {
                    let made = ((try? fm.attributesOfItem(atPath: dir.path))?[.creationDate] as? Date)?.timeIntervalSince1970 ?? 0
                    if partials || all || now - made > Self.partialMaxAge { try? fm.removeItem(at: dir); n += 1 }
                    continue
                }
                let old = manifests[b].map { $0.expired(now: now) } ?? true          // no manifest: junk
                let empty = !old && !Self.holdsFiles(dir)
                if all || old || empty || remaining[b] == 0 { drop(b); try? fm.removeItem(at: dir); n += 1 }
            }
            return n
        }
    }

    /// Bytes in the cache now.
    var bytes: Int64 {
        let fm = FileManager.default
        guard let e = fm.enumerator(at: root, includingPropertiesForKeys: [.fileSizeKey]) else { return 0 }
        var n: Int64 = 0
        for case let u as URL in e { n += Int64((try? u.resourceValues(forKeys: [.fileSizeKey]))?.fileSize ?? 0) }
        return n
    }

    // MARK: Looking from outside (the app, the CLI): the directory and its manifests only, no index

    private static func holdsFiles(_ dir: URL) -> Bool {
        ((try? FileManager.default.contentsOfDirectory(atPath: dir.path)) ?? []).contains { $0 != "manifest.json" }
    }

    struct Batch {
        var name: String
        var folder: String
        var created: Double
        var pinned: Bool
        var expired: Bool
        var partial: Bool
        var files: [String: Int64]       // item id -> bytes, for the files still in the batch
        var bytes: Int64 { files.values.reduce(0, +) }
    }

    /// What is in the cache: one entry per batch folder (partial ones included, with what they hold so far).
    static func scan(root: URL, now: Double = Date().timeIntervalSince1970) -> [Batch] {
        let fm = FileManager.default
        var out: [Batch] = []
        for dir in (try? fm.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)) ?? [] {
            let partial = dir.pathExtension == "partial"
            let m = partial ? nil : manifest(dir)
            var files: [String: Int64] = [:]
            for u in (try? fm.contentsOfDirectory(at: dir, includingPropertiesForKeys: [.fileSizeKey])) ?? []
            where u.lastPathComponent != "manifest.json" {
                files[u.lastPathComponent] = Int64((try? u.resourceValues(forKeys: [.fileSizeKey]))?.fileSize ?? 0)
            }
            let made = m?.created
                ?? ((try? fm.attributesOfItem(atPath: dir.path))?[.creationDate] as? Date)?.timeIntervalSince1970 ?? 0
            out.append(Batch(name: dir.lastPathComponent, folder: m?.folder ?? "", created: made, pinned: m?.pinned == true,
                             expired: partial ? now - made > partialMaxAge : (m?.expired(now: now) ?? true), partial: partial,
                             files: files))
        }
        return out.sorted { $0.created < $1.created }
    }

    /// Ids of the files waiting in the cache (not expired), for the app's download pump and the menu.
    static func waitingIDs(root: URL, now: Double = Date().timeIntervalSince1970) -> Set<String> {
        var ids = Set<String>()
        for b in scan(root: root, now: now) where !b.partial && !b.expired { ids.formUnion(b.files.keys) }
        return ids
    }

    /// Cleanup from the app: deletes cached files nobody will ask for (`unwanted(id, pinned batch)`: on the Mac
    /// already, gone from the server, for a pinned batch also no longer to keep), expired batches, and batch folders
    /// left without files. Never touches a partial batch younger than `partialMaxAge` (the extension is filling it). The
    /// extension's own index copes: a file that is gone is simply not served.
    @discardableResult
    static func sweep(root: URL, unwanted: (String, Bool) -> Bool,
                      now: Double = Date().timeIntervalSince1970) -> (files: Int, batches: Int) {
        let fm = FileManager.default
        var files = 0, batches = 0
        for b in scan(root: root, now: now) {
            let dir = root.appendingPathComponent(b.name, isDirectory: true)
            if b.expired { try? fm.removeItem(at: dir); batches += 1; files += b.files.count; continue }
            if b.partial { continue }
            var left = b.files.count
            for id in b.files.keys where unwanted(id, b.pinned) {
                if (try? fm.removeItem(at: dir.appendingPathComponent(id))) != nil { files += 1; left -= 1 }
            }
            if left == 0 { try? fm.removeItem(at: dir); batches += 1 }
        }
        return (files, batches)
    }
}

// MARK: - The request

extension WebDAV {
    /// GET a server folder as one zip into `dest` (whole folder, or only the named files of it). Holds one
    /// TransferGate slot. Returns the HTTP answer.
    func downloadZip(_ folder: String, files: [String]? = nil, to dest: URL, progress: Progress?,
                     password: String? = nil) async throws -> HTTPURLResponse {
        var c = URLComponents(url: url(folder), resolvingAgainstBaseURL: false)!
        if let files {
            let json = String(data: try JSONSerialization.data(withJSONObject: files, options: [.withoutEscapingSlashes]), encoding: .utf8) ?? "[]"
            c.percentEncodedQuery = "files=" + (json.addingPercentEncoding(withAllowedCharacters: Self.unreserved) ?? "")
        }
        guard let u = c.url else { throw DAVError.badResponse }
        // 2 minutes without a byte: the server writes the first byte only after it opened the first file.
        let req = try makeRequest("GET", u, headers: ["Accept": "application/zip"], password: password, timeout: 120)
        return try await TransferGate.shared.run(big: false, progress: progress) {
            try await withCheckedThrowingContinuation { (cont: CheckedContinuation<HTTPURLResponse, Error>) in
                let task = session.downloadTask(with: req) { tmp, resp, err in
                    if let err { cont.resume(throwing: Self.noted(Self.mapAny(err))); return }
                    guard let h = resp as? HTTPURLResponse else { cont.resume(throwing: DAVError.badResponse); return }
                    do {
                        Self.saw(req, h)
                        Self.monitor?(.http(h.statusCode))
                        try Self.check(h.statusCode, [200])
                        let type = h.value(forHTTPHeaderField: "Content-Type") ?? ""
                        guard type.lowercased().contains("zip"), let tmp else { throw DAVError.badResponse }
                        try? FileManager.default.removeItem(at: dest)
                        try FileManager.default.moveItem(at: tmp, to: dest)
                        cont.resume(returning: h)
                    } catch { cont.resume(throwing: error) }
                }
                if let progress {
                    // A streamed zip has no Content-Length, so the task's own progress stays at 0: count the bytes.
                    let timer = DispatchSource.makeTimerSource(queue: .global(qos: .utility))
                    timer.schedule(deadline: .now() + 0.5, repeating: 0.5)
                    timer.setEventHandler { [weak task] in
                        guard let task else { timer.cancel(); return }
                        if task.state == .completed { timer.cancel(); return }
                        progress.completedUnitCount = min(task.countOfBytesReceived, max(progress.totalUnitCount - 1, 0))
                    }
                    timer.resume()
                    let previous = progress.cancellationHandler
                    progress.cancellationHandler = { [weak task] in task?.cancel(); previous?() }
                    if progress.isCancelled { task.cancel() }
                }
                task.resume()
            }
        }
    }
}
