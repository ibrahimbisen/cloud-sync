import Foundation
import Compression
import CryptoKit

/// Checks for folder zips (Shared/FolderZip.swift, Extension/ZipPrefetch.swift).
///   --zip-unit-test                       no server: zip reading, block list, cache matching and cleanup, planning
///   --zip-test <server folder> [--per-file]   read-only: the folder as one zip vs its listing (and vs per-file GETs)
enum ZipTests {
    // MARK: - No server

    static func unit() -> Int32 {
        var bad = 0
        func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
        let fm = FileManager.default
        let dir = fm.temporaryDirectory.appendingPathComponent("cloudsync-zip-\(UUID().uuidString)")
        try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: dir) }

        // Archives shaped like Nextcloud's: "<folder>/…", stored, data descriptors, zip64; one deflated entry.
        let big = Data((0..<300_000).map { UInt8(truncatingIfNeeded: $0 &* 7) })
        let files: [(String, Data, Bool)] = [
            ("Proj/README.md", Data("hello\n".utf8), false),
            ("Proj/src/main.c", Data("int main(){}\n".utf8), false),
            ("Proj/src/big.bin", big, true),
            ("Proj/src/Ünïcode ñame.txt", Data("ü".utf8), false),
            ("Proj/empty.txt", Data(), false),
            ("Proj/node_modules/x/index.js", Data("x".utf8), false),
            ("Proj/.git/HEAD", Data("ref".utf8), false),
            ("Proj/src/.DS_Store", Data("d".utf8), false),
            ("Proj/src/trace.log", Data("l".utf8), false),
            ("Proj/src/gone.c", Data("cut".utf8), false),
        ]
        let report = Data(#"{"Proj/src/gone.c": "Read 3 out of 10 bytes"}"#.utf8)
        let bl = Blocklist(patterns: Blocklist.defaults)
        for zip64 in [false, true] {
            let url = dir.appendingPathComponent("t\(zip64 ? 64 : 32).zip")
            var w = TestZip(zip64: zip64)
            w.dir("Proj/"); w.dir("Proj/src/")
            for (n, d, deflate) in files { w.file(n, d, deflate: deflate) }
            w.file("missing_files.json", report)
            try? w.finish().write(to: url)
            let out = dir.appendingPathComponent("out\(zip64 ? 64 : 32)")
            var asked: [String: Int64] = [:]
            do {
                let ex = try FolderZip.extract(zip: url, into: out, prefix: "Proj/", blocked: { bl.isBlocked("Code/Proj/" + $0, isDirectory: false) },
                                               want: { p, size in asked[p] = size; return "id-" + String(p.hashValue & 0xFFFFFF) })
                let got = Set(ex.files.values)
                ok(got == ["README.md", "src/main.c", "src/big.bin", "src/Ünïcode ñame.txt", "empty.txt"],
                   "zip\(zip64 ? "64" : "32"): wanted files unpacked: \(got.sorted())")
                ok(ex.skippedBlocked == 4 && asked["node_modules/x/index.js"] == nil && asked[".git/HEAD"] == nil,
                   "block list: node_modules, .git, .DS_Store, *.log never placed (\(ex.skippedBlocked))")
                ok(ex.reported == ["src/gone.c"] && asked["src/gone.c"] == nil, "missing_files.json: reported file left out")
                let bigFile = ex.files.first { $0.value == "src/big.bin" }.map { out.appendingPathComponent($0.key) }
                ok(bigFile.flatMap { try? Data(contentsOf: $0) } == big && asked["src/big.bin"] == Int64(big.count),
                   "deflated entry: same bytes, size \(asked["src/big.bin"] ?? -1)")
            } catch { ok(false, "extract: \(error)") }
        }
        // Filtered zip (?files=): bare names; a requested file called missing_files.json is a file, not the report.
        do {
            let url = dir.appendingPathComponent("files.zip")
            var w = TestZip(zip64: true)
            w.file("a.txt", Data("a".utf8)); w.file("missing_files.json", Data("{}".utf8))
            w.file("missing_files (1).json", Data(#"{"b.txt": "gone"}"#.utf8))
            try w.finish().write(to: url)
            let ex = try FolderZip.extract(zip: url, into: dir.appendingPathComponent("outf"), prefix: "",
                                           requested: ["a.txt", "b.txt", "missing_files.json"], blocked: { _ in false },
                                           want: { p, _ in p.replacingOccurrences(of: " ", with: "_") })
            ok(Set(ex.files.values) == ["a.txt", "missing_files.json"] && ex.reported == ["b.txt"],
               "names filter: \(ex.files.values.sorted()), reported \(ex.reported.sorted())")
        } catch { ok(false, "filtered zip: \(error)") }
        // Two entries that are one name in NFC (composed and decomposed é): neither is placed, whatever their sizes.
        do {
            let url = dir.appendingPathComponent("nfc.zip")
            var w = TestZip(zip64: true)
            w.file("P/caf\u{e9}.txt", Data("one".utf8)); w.file("P/cafe\u{301}.txt", Data("two".utf8)); w.file("P/other.txt", Data("ok".utf8))
            try w.finish().write(to: url)
            let o = dir.appendingPathComponent("o-nfc")
            let ex = try FolderZip.extract(zip: url, into: o, prefix: "P/", blocked: { _ in false },
                                           want: { p, _ in p == "other.txt" ? "id-o" : "id-c" })
            ok(ex.files == ["id-o": "other.txt"] && !fm.fileExists(atPath: o.appendingPathComponent("id-c").path),
               "two entries with one NFC name: not placed (\(ex.files))")
            // A cache name that could escape or clash with the batch's own files is never used.
            let ey = try FolderZip.extract(zip: url, into: dir.appendingPathComponent("o-bad"), prefix: "P/", blocked: { _ in false },
                                           want: { p, _ in p == "other.txt" ? "manifest.json" : ".." })
            ok(ey.files.isEmpty, "reserved cache names are refused")
        } catch { ok(false, "duplicate names: \(error)") }
        // Broken archives: a flipped byte (CRC), a cut-off download, not a zip at all. No file is left behind.
        do {
            var w = TestZip(zip64: true)
            w.file("P/a.txt", Data(repeating: 65, count: 1000))
            var d = w.finish()
            let good = dir.appendingPathComponent("good.zip"); try d.write(to: good)
            let pos = d.range(of: Data(repeating: 65, count: 1000))!.lowerBound + 10
            d[pos] = 66
            let flipped = dir.appendingPathComponent("flip.zip"); try d.write(to: flipped)
            let cut = dir.appendingPathComponent("cut.zip"); try d.prefix(d.count - 30).write(to: cut)
            let junk = dir.appendingPathComponent("junk.zip"); try Data("<html>login</html>".utf8).write(to: junk)
            for (u, what) in [(flipped, "checksum"), (cut, "cut short"), (junk, "not a zip")] {
                let o = dir.appendingPathComponent("o-" + u.lastPathComponent)
                var threw = false
                do { _ = try FolderZip.extract(zip: u, into: o, prefix: "P/", blocked: { _ in false }, want: { _, _ in "f" }) }
                catch { threw = true }
                ok(threw && !fm.fileExists(atPath: o.appendingPathComponent("f").path), "broken zip (\(what)) throws, no file left")
            }
            let o = dir.appendingPathComponent("o-good")
            let ex = try FolderZip.extract(zip: good, into: o, prefix: "P/", blocked: { _ in false }, want: { _, _ in "f" })
            ok(ex.files == ["f": "a.txt"], "the same archive unbroken unpacks")
        } catch { ok(false, "broken zips: \(error)") }

        // Memory: unpacking runs in one block on a dispatch queue (ZipPrefetch). The archive must pass through in
        // pieces, not pile up until the block ends: the extension once grew to the size of the zip (1.88 GB).
        do {
            let url = dir.appendingPathComponent("mem.zip")
            var w = TestZip(zip64: true)
            let piece = Data(repeating: 7, count: 8 << 20)
            for i in 0..<6 { w.file("P/f\(i).bin", piece) }
            w.file("P/deflated.bin", Data(repeating: 9, count: 16 << 20), deflate: true)
            try w.finish().write(to: url)
            let done = DispatchSemaphore(value: 0)
            var grew: Int64 = -1, count = 0
            DispatchQueue.global(qos: .utility).async {
                let before = Self.footprint()
                let ex = try? FolderZip.extract(zip: url, into: dir.appendingPathComponent("o-mem"), prefix: "P/",
                                                blocked: { _ in false }, want: { p, _ in p })
                grew = Self.footprint() - before          // measured inside the block, as the extension lives it
                count = ex?.files.count ?? 0
                done.signal()
            }
            done.wait()
            ok(count == 7 && grew >= 0 && grew < 16 << 20, "a 64 MB archive unpacks in pieces: memory grew \(grew >> 20) MB (limit 16)")
        } catch { ok(false, "memory test: \(error)") }

        // Staging cache: serve only the same item (path, size, ETag, mtime); hand over once; clean up.
        do {
            let cache = ZipCache(root: dir.appendingPathComponent("cache"))
            func rec(_ id: String, size: Int64 = 5, etag: String = "e1", mtime: Double = 1000) -> ItemRecord {
                ItemRecord(id: id, parent: "p", name: id, isDir: false, etag: etag, size: size, mtime: mtime, perms: "",
                           listedEtag: nil, pinned: false, missing: false, seq: 1, touched: 0)
            }
            let b = try cache.newBatch()
            var entries: [String: ZipCache.Entry] = [:]
            for id in ["1", "2", "3", "4", "5", "6"] {
                try Data("hello".utf8).write(to: b.appendingPathComponent(id))
                entries[id] = .init(rel: id == "6" ? "Code/Projé/6.txt" : "Code/Proj/\(id).txt", size: 5, etag: "e1", mtime: 1000)
            }
            try cache.commit(b, folder: "Code/Proj", entries: entries, now: Date().timeIntervalSince1970)
            let out = dir.appendingPathComponent("served")
            try fm.createDirectory(at: out, withIntermediateDirectories: true)
            let d1 = out.appendingPathComponent("a")
            ok(cache.take(rec("1"), rel: "Code/Proj/1.txt", to: d1) && (try? Data(contentsOf: d1)) == Data("hello".utf8),
               "same item: served")
            ok(!fm.fileExists(atPath: cache.fileURL(b.deletingPathExtension().lastPathComponent, "1").path)
               && !cache.take(rec("1"), rel: "Code/Proj/1.txt", to: out.appendingPathComponent("a2")),
               "handed over once: gone from the cache")
            ok(!cache.take(rec("2", etag: "e2"), rel: "Code/Proj/2.txt", to: out.appendingPathComponent("b")), "other ETag: not served")
            ok(!cache.take(rec("3", size: 6), rel: "Code/Proj/3.txt", to: out.appendingPathComponent("c")), "other size: not served")
            ok(!cache.take(rec("4"), rel: "Code/Moved/4.txt", to: out.appendingPathComponent("d")), "other path: not served")
            ok(!cache.take(rec("5", mtime: 2000), rel: "Code/Proj/5.txt", to: out.appendingPathComponent("e")), "other mtime: not served")
            ok(cache.entry("2") == nil && cache.entry("5") == nil && ["b", "c", "d", "e"].allSatisfy {
                !fm.fileExists(atPath: out.appendingPathComponent($0).path) }, "a mismatch deletes the cached copy")
            ok(ZipCache.matches(entries["6"]!, rec("6"), rel: "Code/Projé/6.txt".decomposedStringWithCanonicalMapping),
               "paths compare in NFC")
            ok(cache.take(rec("6"), rel: "Code/Projé/6.txt", to: out.appendingPathComponent("f"))
               && !fm.fileExists(atPath: b.deletingPathExtension().path), "last file out: the batch directory goes")
            // Expiry, unfinished batches, a new process.
            let b2 = try cache.newBatch()
            try Data("x".utf8).write(to: b2.appendingPathComponent("7"))
            try cache.commit(b2, folder: "X", entries: ["7": .init(rel: "X/7", size: 1, etag: "e", mtime: 0)])
            let partial = try cache.newBatch()
            try Data("x".utf8).write(to: partial.appendingPathComponent("8"))
            ok(cache.purge() == 0 && cache.entry("7") != nil && fm.fileExists(atPath: partial.path), "fresh batches stay")
            let reopened = ZipCache(root: cache.root)
            ok(reopened.entry("7") != nil, "a new process finds a finished batch")
            ok(reopened.purge(partials: true) == 1 && !fm.fileExists(atPath: partial.path), "an unfinished batch goes at start")
            ok(reopened.purge(now: Date().timeIntervalSince1970 + ZipCache.maxAge + 1) == 1 && reopened.entry("7") == nil
               && (try? fm.contentsOfDirectory(atPath: cache.root.path))?.isEmpty == true, "after an hour everything goes")
            let b3 = try cache.newBatch()
            try Data("x".utf8).write(to: b3.appendingPathComponent("9"))
            try cache.commit(b3, folder: "X", entries: ["9": .init(rel: "X/9", size: 1, etag: "e", mtime: 0)])
            ok(cache.purge(all: true) == 1 && cache.entry("9") == nil, "clear all")

            // 4.5.2: content hash taken while unpacking, handed over with the file (no second read).
            var w = TestZip(zip64: true)
            let body = Data(repeating: 65, count: 1000)
            w.file("P/a.txt", body)
            let hz = dir.appendingPathComponent("hash.zip"); try w.finish().write(to: hz)
            let hb = try cache.newBatch()
            let hx = try FolderZip.extract(zip: hz, into: hb, prefix: "P/", blocked: { _ in false }, want: { _, _ in "h1" })
            let want = SHA256.hash(data: body).map { String(format: "%02x", $0) }.joined()
            ok(hx.hashes["h1"] == want, "unpacking hashes each file (SHA-256)")
            try cache.commit(hb, folder: "P", entries: ["h1": .init(rel: "P/a.txt", size: 1000, etag: "e", mtime: 0, hash: hx.hashes["h1"])],
                             pinned: true)
            let got = cache.takeEntry(ItemRecord(id: "h1", parent: "p", name: "a.txt", isDir: false, etag: "e", size: 1000, mtime: 0,
                                                 perms: "", listedEtag: nil, pinned: false, missing: false, seq: 1, touched: 0),
                                      rel: "P/a.txt", to: out.appendingPathComponent("h"))
            ok(got?.hash == want && (try? Data(contentsOf: out.appendingPathComponent("h"))) == body, "the hash comes with the file")

            // Pinned batches live 24 hours, others an hour; the scan and the sweep look from outside (the app).
            let root2 = dir.appendingPathComponent("cache2")
            let c2 = ZipCache(root: root2)
            let now = Date().timeIntervalSince1970
            func batch(_ ids: [String], pinned: Bool, at t: Double) throws -> String {
                let p = try c2.newBatch()
                var e: [String: ZipCache.Entry] = [:]
                for id in ids { try Data("x".utf8).write(to: p.appendingPathComponent(id)); e[id] = .init(rel: "X/\(id)", size: 1, etag: "e", mtime: 0) }
                try c2.commit(p, folder: "X", entries: e, pinned: pinned, now: t)
                return p.deletingPathExtension().lastPathComponent
            }
            let pb = try batch(["a1", "a2", "a3"], pinned: true, at: now)
            let nb = try batch(["b1", "b2"], pinned: false, at: now)
            _ = try batch(["c1"], pinned: true, at: now - ZipCache.pinnedMaxAge - 10)
            let part = try c2.newBatch(); try Data("x".utf8).write(to: part.appendingPathComponent("d1"))
            var sc = ZipCache.scan(root: root2, now: now)
            ok(sc.count == 4 && sc.filter(\.pinned).count == 2 && sc.filter(\.expired).count == 1 && sc.filter(\.partial).count == 1
               && sc.reduce(0) { $0 + $1.files.count } == 7 && sc.reduce(Int64(0)) { $0 + $1.bytes } == 7,
               "scan: 4 batches (2 pinned, 1 expired, 1 partial), 7 files")
            ok(ZipCache.waitingIDs(root: root2, now: now) == ["a1", "a2", "a3", "b1", "b2"], "waiting ids: not expired, not partial")
            ok(c2.purge(now: now + ZipCache.maxAge + 60) == 2 && c2.entry("a1") != nil && c2.entry("b1") == nil
               && fm.fileExists(atPath: part.path), "after an hour: the pinned batch stays; the other and the expired go; a partial one stays (a slow zip)")
            ok(ZipCache.scan(root: root2, now: now + ZipCache.maxAge + 60).filter(\.partial).allSatisfy { !$0.expired }
               && ZipCache.scan(root: root2, now: now + ZipCache.partialMaxAge + 60).filter(\.partial).allSatisfy(\.expired)
               && c2.purge(now: now + ZipCache.partialMaxAge + 60) == 1 && !fm.fileExists(atPath: part.path),
               "a partial batch is stale only after \(Int(ZipCache.partialMaxAge / 3600)) hours")
            _ = try batch(["b1", "b2"], pinned: false, at: now)
            let part2 = try c2.newBatch(); try Data("x".utf8).write(to: part2.appendingPathComponent("d1"))
            let sw = ZipCache.sweep(root: root2, unwanted: { id, pinned in pinned ? id == "a2" : true }, now: now)
            sc = ZipCache.scan(root: root2, now: now)
            ok(sw.files == 3 && Set(sc.flatMap { $0.files.keys }) == ["a1", "a3", "d1"] && sc.count == 2,
               "sweep: files nobody asks for go, an emptied batch folder goes, the partial one stays (\(sw))")
            let c3 = ZipCache(root: root2)
            ok(c3.take(ItemRecord(id: "a2", parent: "p", name: "a2", isDir: false, etag: "e", size: 1, mtime: 0, perms: "",
                                  listedEtag: nil, pinned: false, missing: false, seq: 1, touched: 0),
                       rel: "X/a2", to: out.appendingPathComponent("a2")) == false, "a swept file is not served")
            ok(c3.remove(["a1", "a3"]) == 2 && !fm.fileExists(atPath: root2.appendingPathComponent(pb).path)
               && !fm.fileExists(atPath: root2.appendingPathComponent(nb).path), "remove: last file out, the batch goes")
            ok(c3.purge(now: now + 3 * 24 * 3600, partials: true) >= 1 && ZipCache.scan(root: root2).isEmpty, "all gone in the end")

            // The app's download pump on a scratch database: what is missing, what the cache holds, the sweep.
            if let st = try? Store(url: dir.appendingPathComponent("pump.sqlite")) {
                func put(_ id: String, _ parent: String, dir: Bool = false, pinned: Bool = false, mat: Bool = false) {
                    st.upsert(ItemRecord(id: id, parent: parent, name: id, isDir: dir, etag: "e", size: 1, mtime: 0, perms: "",
                                         listedEtag: nil, pinned: pinned, missing: false, seq: 1, touched: 0, materialized: mat))
                }
                put("K", Store.rootID, dir: true, pinned: true, mat: true)
                for i in 0..<5 { put("k\(i)", "K", mat: i < 2) }                 // k0, k1 on the Mac; k2…k4 missing
                put("U", Store.rootID, dir: true); put("u1", "U")
                let root3 = dir.appendingPathComponent("cache3")
                let c4 = ZipCache(root: root3)
                let p4 = try c4.newBatch()
                var e4: [String: ZipCache.Entry] = [:]
                for id in ["k1", "k2", "k3", "gone"] {
                    try Data("x".utf8).write(to: p4.appendingPathComponent(id)); e4[id] = .init(rel: "K/\(id)", size: 1, etag: "e", mtime: 0)
                }
                try c4.commit(p4, folder: "K", entries: e4, pinned: true)
                let pump = DownloadPump(open: { st }, cacheRoot: root3)
                var rep = pump.round(nil)
                ok(rep.missing == 3 && rep.cached == 2 && pump.ready == 2, "pump: 3 missing, 2 of them in the cache (\(rep))")
                ok(rep.swept.files == 2 && Set(ZipCache.waitingIDs(root: root3)) == ["k2", "k3"] && pump.cacheLeft == 2,
                   "pump sweep: the file already on the Mac and the one gone from the server leave the cache")
                st.setMaterialized(["k2", "k3", "k4"], true)
                rep = pump.round(nil)
                ok(rep.missing == 0 && pump.cacheLeft == 0 && ZipCache.scan(root: root3).isEmpty,
                   "all on the Mac: the cache for the pinned folder is empty at once (\(rep))")
                st.setMaterialized(["k2"], false)
                pump.freeSpace = { DownloadPump.minFree - 1 }
                rep = pump.round(nil)
                ok(rep.lowDisk && rep.missing == 1 && rep.asked == 0, "pump: disk nearly full, nothing is asked for (\(rep))")
                pump.freeSpace = { DownloadPump.minFree }
                rep = pump.round(nil)
                ok(!rep.lowDisk && rep.missing == 1, "pump: enough disk space again")
                // Finished downloads written as a batch (Transfers.writeBatch): the counter and the history take several at once.
                let files0 = st.fileCounters().down
                try? st.db.tx {
                    for i in 0..<3 { st.addHistory(kind: "download", name: "f\(i)", error: nil, at: 5000 + Double(i)) }
                    st.addFinishedFile(download: true, count: 3)
                }
                ok(st.fileCounters().down == files0 + 3 && st.history(limit: 3).map(\.name) == ["f2", "f1", "f0"],
                   "a batch of finished downloads: 3 counted, 3 in the history, in order")
                // The end of a temporary keep: the row stays until the eviction is done.
                try? st.setKeep(["tk"], pinned: true, until: 1)
                try? st.setKeep(["tk"], pinned: false, keepRows: true)
                ok(st.expiredKeeps() == ["tk"], "temporary keep ended: the row stays while the eviction runs")
                st.forgetKeeps(["tk"])
                ok(st.expiredKeeps().isEmpty, "temporary keep: the row goes when the eviction is done")
                try? st.setKeep(["tk"], pinned: true, until: Date().timeIntervalSince1970 + 3600)
                st.forgetKeeps(["tk"])
                ok(st.expiredKeeps().isEmpty && (try? st.db.rows("SELECT id FROM keeps"))?.count == 1, "a running keep is never forgotten")
            } else { ok(false, "pump: scratch database") }
        } catch { ok(false, "cache: \(error)") }

        // Free space: the zip and its unpacked copy, plus a reserve.
        ok(FolderZip.enoughSpace(for: 1_000_000_000, free: 4_000_000_000) && !FolderZip.enoughSpace(for: 1_000_000_000, free: 3_900_000_000)
           && !FolderZip.enoughSpace(for: 1, free: nil), "disk space check")
        ok(FolderZip.roomForFile(1_000_000_000, free: 1_200_000_000) && !FolderZip.roomForFile(1_000_000_000, free: 1_199_999_999)
           && FolderZip.roomForFile(5, free: nil), "disk space check for one file")

        // Planning.
        typealias N = ZipPlanner.Node
        func f(_ id: String, _ p: String, size: Int64 = 1000, want: Bool = true, blocked: Bool = false) -> N {
            N(id: id, parent: p, name: id, isDir: false, size: size, want: want, blocked: blocked)
        }
        func d(_ id: String, _ p: String, size: Int64, blocked: Bool = false) -> N {
            N(id: id, parent: p, name: id, isDir: true, size: size, want: false, blocked: blocked)
        }
        var nodes = [d("T", "", size: 25_000)] + (0..<25).map { f("t\($0)", "T") }
        ok(ZipPlanner.plan(top: "T", nodes: nodes).map(\.folderID) == ["T"], "25 missing files: one zip")
        nodes = [d("T", "", size: 25_000)] + (0..<25).map { f("t\($0)", "T", want: $0 >= 6) }
        ok(ZipPlanner.plan(top: "T", nodes: nodes).isEmpty, "19 missing (6 on the Mac): per-file")
        nodes = [d("T", "", size: 30_000 + 500_000_000), d("nm", "T", size: 500_000_000, blocked: true)]
            + (0..<30).map { f("t\($0)", "T") } + (0..<10).map { f("n\($0)", "nm") }
        var jobs = ZipPlanner.plan(top: "T", nodes: nodes)
        ok(jobs.count == 1 && jobs[0].files?.count == 30 && !jobs[0].ids.contains("n0"),
           "a big node_modules inside: the other files by name, node_modules not fetched")
        nodes = [d("T", "", size: 20_000 + 1_000_000), d("g", "T", size: 1_000_000, blocked: true)]
            + (0..<20).map { f("t\($0)", "T") } + [f("g1", "g")]
        jobs = ZipPlanner.plan(top: "T", nodes: nodes)
        ok(jobs.count == 1 && jobs[0].files == nil && jobs[0].ids.count == 20, "a small .git inside: whole folder, its files left out on unpacking")
        nodes = [d("T", "", size: 3_000_000_000), d("A", "T", size: 1_500_000_000), d("B", "T", size: 1_500_000_000)]
            + (0..<30).map { f("a\($0)", "A", size: 50_000_000) } + (0..<30).map { f("b\($0)", "B", size: 50_000_000) }
            + (0..<5).map { f("t\($0)", "T") }
        jobs = ZipPlanner.plan(top: "T", nodes: nodes)
        ok(Set(jobs.map(\.folderID)) == ["A", "B"] && jobs.allSatisfy { $0.files == nil && $0.bytes <= FolderZip.maxBytes },
           "over 2 GB: split into its sub-folders (\(jobs.map(\.folderID)))")
        nodes = [d("T", "", size: 3_000_000_000)] + (0..<60).map { f("t\($0)", "T", size: 50_000_000) }
        jobs = ZipPlanner.plan(top: "T", nodes: nodes)
        ok(jobs.count == 2 && jobs.allSatisfy { $0.bytes <= FolderZip.maxBytes && ($0.files?.count ?? 0) >= 20 }
           && Set(jobs.flatMap(\.ids)).count == 60, "loose files over 2 GB: by name, in zips of at most 2 GB")
        ok(FolderZip.commonFolder(["a/b/c", "a/b", "a/b/d/e"]) == "a/b" && FolderZip.commonFolder(["a/b", "c"]).isEmpty,
           "deepest common folder of a burst")

        print(bad == 0 ? "all passed" : "\(bad) failed")
        return bad == 0 ? 0 : 1
    }

    // MARK: - Server (read-only)

    /// This process's memory in use, as Activity Monitor counts it (phys_footprint).
    static func footprint() -> Int64 {
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<integer_t>.size)
        let kr = withUnsafeMutablePointer(to: &info) { p in
            p.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count) }
        }
        return kr == KERN_SUCCESS ? Int64(info.phys_footprint) : -1
    }

    private static func size(_ u: URL) -> Int64? {
        ((try? FileManager.default.attributesOfItem(atPath: u.path))?[.size] as? NSNumber)?.int64Value
    }

    /// Downloads `folder` as one zip into a temporary directory, unpacks it and compares the files and sizes with a
    /// listing of the folder. `perFile`: also downloads every file on its own (as the extension would, up to the
    /// "files at once" setting in parallel), compares the bytes and the time. Changes nothing on the server.
    static func server(folder raw: String, perFile: Bool, blocklist: Blocklist) async -> Int32 {
        let folder = Config.normalizeRoot(raw)
        guard !folder.isEmpty else { print("usage: --zip-test <server folder> (not /)"); return 1 }
        let dav = WebDAV.shared
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("cloudsync-ziptest-\(UUID().uuidString)")
        defer { try? fm.removeItem(at: tmp) }
        do {
            try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
            // The listing: Depth infinity if the server allows it, else folder by folder.
            var t0 = Date()
            var listing: [String: DAVEntry] = [:]          // path inside the folder (NFC) -> entry
            var how = "Depth: infinity"
            do {
                for e in try await dav.propfind(folder, depth: -1) where !e.isDirectory && e.path.hasPrefix(folder + "/") {
                    listing[FolderZip.norm(String(e.path.dropFirst(folder.count + 1)))] = e
                }
            } catch {
                how = "Depth 1 per folder (infinity: \(error))"
                listing = [:]
                var todo = [folder]
                while let dirPath = todo.popLast() {
                    for e in try await dav.propfind(dirPath, depth: 1) where e.path != dirPath && e.path.hasPrefix(folder + "/") {
                        if e.isDirectory { todo.append(e.path) } else { listing[FolderZip.norm(String(e.path.dropFirst(folder.count + 1)))] = e }
                    }
                }
            }
            let listSecs = Date().timeIntervalSince(t0)
            let root = Config.remoteRoot
            let relBase = folder.hasPrefix(root + "/") ? String(folder.dropFirst(root.count + 1)) : String(folder.dropFirst())
            let blocked = { (p: String) in blocklist.isBlocked(joinPath(relBase, p), isDirectory: false) }
            let wanted = listing.filter { !blocked($0.key) }
            print("listing (\(how)): \(listing.count) files, \(listing.count - wanted.count) blocked, in \(String(format: "%.2f", listSecs)) s")

            let before = try await dav.stat(folder)
            let zip = tmp.appendingPathComponent("folder.zip")
            t0 = Date()
            let h = try await dav.downloadZip(folder, to: zip, progress: nil)
            let zipSecs = Date().timeIntervalSince(t0)
            let zipBytes = size(zip) ?? 0
            let after = try await dav.stat(folder)
            print("zip: HTTP \(h.statusCode) \(h.value(forHTTPHeaderField: "Content-Type") ?? "?"), \(zipBytes) bytes in "
                  + "\(String(format: "%.2f", zipSecs)) s (\(String(format: "%.1f", Double(zipBytes) / max(zipSecs, 0.001) / 1e6)) MB/s, "
                  + "\(String(format: "%.0f", Double(wanted.count) / max(zipSecs, 0.001))) files/s)")
            if before.etag != after.etag { print("note: the folder changed on the server while it downloaded") }
            let ids = Dictionary(uniqueKeysWithValues: wanted.map { ($0.key, $0.value.fileID) })
            t0 = Date()
            let out = tmp.appendingPathComponent("files")
            let ex = try FolderZip.extract(zip: zip, into: out, prefix: before.name + "/", blocked: blocked,
                                           want: { p, size in wanted[p].flatMap { $0.size == size ? ids[p] : nil } })
            try? fm.removeItem(at: zip)
            print("unpacked \(ex.files.count) files in \(String(format: "%.2f", Date().timeIntervalSince(t0))) s; "
                  + "\(ex.skippedBlocked) blocked left out, \(ex.skippedOther) other left out, \(ex.reported.count) reported incomplete; zip deleted: \(!fm.fileExists(atPath: zip.path))")
            let got = Set(ex.files.values)
            let missing = Set(wanted.keys).subtracting(got)
            var bad = 0
            for p in missing.sorted().prefix(20) { print("  not in the zip (or other size): \(p) \(wanted[p]?.size ?? -1)"); bad += 1 }
            for (file, p) in ex.files {
                if size(out.appendingPathComponent(file)) != wanted[p]?.size { print("  size differs: \(p)"); bad += 1 }
            }
            print(missing.isEmpty && bad == 0 ? "ok   every listed file (\(wanted.count)) is in the zip with its size"
                                              : "FAIL \(missing.count) missing, \(bad) problems")
            if perFile {
                let one = tmp.appendingPathComponent("one")
                try fm.createDirectory(at: one, withIntermediateDirectories: true)
                t0 = Date()
                let items = Array(wanted)
                var differ = 0
                await withTaskGroup(of: Bool.self) { g in
                    for (p, e) in items {
                        g.addTask {
                            let dest = one.appendingPathComponent(e.fileID)
                            guard (try? await dav.download(e.path, to: dest, progress: nil)) != nil else { return false }
                            let a = try? Data(contentsOf: dest), b = ids[p].flatMap { try? Data(contentsOf: out.appendingPathComponent($0)) }
                            try? fm.removeItem(at: dest)
                            return a != nil && a == b
                        }
                    }
                    for await same in g where !same { differ += 1 }
                }
                let secs = Date().timeIntervalSince(t0)
                print("per-file: \(items.count) GETs (\(Config.maxTransfers) at once) in \(String(format: "%.2f", secs)) s "
                      + "(\(String(format: "%.1f", Double(items.count) / max(secs, 0.001))) files/s); zip was "
                      + "\(String(format: "%.1f", secs / max(zipSecs, 0.001)))x faster")
                print(differ == 0 ? "ok   per-file bytes equal the zip's" : "FAIL \(differ) files differ or failed")
                if differ > 0 { bad += differ }
            }
            return missing.isEmpty && bad == 0 ? 0 : 1
        } catch {
            print("error: \(error)")
            return 1
        }
    }
}

/// Writes small zip archives the way Nextcloud's ZipStreamer does (data descriptors, optional zip64), for the tests.
struct TestZip {
    let zip64: Bool
    private var body = Data(), central = Data(), count = 0

    init(zip64: Bool) { self.zip64 = zip64 }

    private static func le<T: FixedWidthInteger>(_ v: T) -> Data { withUnsafeBytes(of: v.littleEndian) { Data($0) } }

    mutating func dir(_ name: String) { add(name, Data(), deflate: false) }
    mutating func file(_ name: String, _ data: Data, deflate: Bool = false) { add(name, data, deflate: deflate) }

    private mutating func add(_ name: String, _ data: Data, deflate: Bool) {
        let n = Data(name.utf8)
        var crc = CRC32(); crc.update(data)
        var stored = data
        if deflate {
            var out = Data()
            let f = try! OutputFilter(.compress, using: .zlib) { if let d = $0 { out.append(d) } }
            try! f.write(data); try! f.finalize()
            stored = out
        }
        let offset = UInt64(body.count)
        let method: UInt16 = deflate ? 8 : 0
        let flags: UInt16 = 0x0008 | 0x0800                 // data descriptor, UTF-8 names
        var local = Self.le(UInt32(0x04034b50)) + Self.le(UInt16(zip64 ? 45 : 20)) + Self.le(flags) + Self.le(method)
        local += Self.le(UInt32(0)) + Self.le(UInt32(0))     // time, date; crc
        local += Self.le(UInt32(zip64 ? 0xFFFF_FFFF : 0)) + Self.le(UInt32(zip64 ? 0xFFFF_FFFF : 0))
        let lextra = zip64 ? Self.le(UInt16(1)) + Self.le(UInt16(16)) + Self.le(UInt64(0)) + Self.le(UInt64(0)) : Data()
        local += Self.le(UInt16(n.count)) + Self.le(UInt16(lextra.count)) + n + lextra
        body += local + stored
        body += Self.le(UInt32(0x08074b50)) + Self.le(crc.value)
        body += zip64 ? Self.le(UInt64(stored.count)) + Self.le(UInt64(data.count)) : Self.le(UInt32(stored.count)) + Self.le(UInt32(data.count))
        let cextra = zip64 ? Self.le(UInt16(1)) + Self.le(UInt16(24)) + Self.le(UInt64(data.count)) + Self.le(UInt64(stored.count)) + Self.le(offset) : Data()
        var c = Self.le(UInt32(0x02014b50)) + Self.le(UInt16(0x031e)) + Self.le(UInt16(zip64 ? 45 : 20)) + Self.le(flags) + Self.le(method)
        c += Self.le(UInt32(0)) + Self.le(crc.value)
        c += zip64 ? Self.le(UInt32(0xFFFF_FFFF)) + Self.le(UInt32(0xFFFF_FFFF)) : Self.le(UInt32(stored.count)) + Self.le(UInt32(data.count))
        c += Self.le(UInt16(n.count)) + Self.le(UInt16(cextra.count)) + Self.le(UInt16(0)) + Self.le(UInt16(0)) + Self.le(UInt16(0))
        c += Self.le(UInt32(0)) + Self.le(UInt32(zip64 ? 0xFFFF_FFFF : UInt32(offset))) + n + cextra
        central += c
        count += 1
    }

    func finish() -> Data {
        var d = body
        let cdOffset = UInt64(d.count)
        d += central
        if zip64 {
            let eocd64 = UInt64(d.count)
            d += Self.le(UInt32(0x06064b50)) + Self.le(UInt64(44)) + Self.le(UInt16(45)) + Self.le(UInt16(45))
            d += Self.le(UInt32(0)) + Self.le(UInt32(0)) + Self.le(UInt64(count)) + Self.le(UInt64(count))
            d += Self.le(UInt64(central.count)) + Self.le(cdOffset)
            d += Self.le(UInt32(0x07064b50)) + Self.le(UInt32(0)) + Self.le(eocd64) + Self.le(UInt32(1))
        }
        d += Self.le(UInt32(0x06054b50)) + Self.le(UInt16(0)) + Self.le(UInt16(0))
        d += Self.le(UInt16(zip64 ? 0xFFFF : UInt16(count))) + Self.le(UInt16(zip64 ? 0xFFFF : UInt16(count)))
        d += Self.le(UInt32(zip64 ? 0xFFFF_FFFF : UInt32(central.count))) + Self.le(UInt32(zip64 ? 0xFFFF_FFFF : UInt32(cdOffset)))
        d += Self.le(UInt16(0))
        return d
    }
}
