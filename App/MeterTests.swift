import Foundation
import FileProvider

/// `--meter-test`: the menu's overall progress (TransferMeter, TransferSummary), the pinned counts it reads
/// (Store.pinnedCounts, PinnedBacklog) and the block-list cleanup (FrozenCleanup) on a scratch database. No server.
enum MeterTests {
    /// The menu-bar icon (ActivityIcon): which symbol, and for how long. Times as measured on a Mac (2026-12-17).
    private static func icon(_ ok: (Bool, String) -> Void) {
        typealias I = ActivityIcon
        ok(I.symbol(base: I.plain, up: true, down: false) == I.up && I.symbol(base: I.plain, up: false, down: true) == I.down
           && I.symbol(base: I.working, up: true, down: true) == I.both, "icon: up, down and both have their own symbol")
        ok(Set([I.plain, I.working, I.up, I.down, I.both]).count == 5, "icon: no two states look the same")
        ok(I.symbol(base: I.plain, up: false, down: false) == I.plain && I.symbol(base: I.working, up: false, down: false) == I.working,
           "icon: without a transfer the menu's state stays")
        ok(["exclamationmark.icloud", "icloud.slash"].allSatisfy { I.symbol(base: $0, up: true, down: true) == $0 },
           "icon: error, sign-in and offline come before transfers")

        /// Looks at (time, row, bytes); returns the times at which the arrow showed.
        func shown(_ looks: [(Double, Double?, Int64?)]) -> [Double] {
            var s = I.Side()
            return looks.filter { s.update(rowAt: $0.1, bytes: $0.2, now: $0.0) }.map(\.0)
        }
        let big: Int64 = 13_000_000_000
        ok(shown([(0, nil, big), (3, nil, big), (6, nil, big)]).isEmpty, "icon: what was sent before the app began is no transfer")
        ok(shown([(0, nil, big), (5.9, 5.6, big), (6.5, nil, big + 20_000), (7.5, nil, big + 20_000), (8.5, nil, big + 20_000),
                  (9.5, nil, big + 20_000)]) == [5.9, 6.5, 7.5, 8.5], "icon: an upload of 0.6 s shows for 3 s, then the plain cloud")
        ok(shown([(0, nil, big), (3, nil, big + 1), (4, nil, big + 1), (5, nil, big + 1), (6, nil, big + 1), (7, nil, big + 1)]) == [3, 4, 5],
           "icon: a download under a second (no row, only its bytes) shows for 3 s")
        ok(shown([(0, nil, 5), (1, 1, 5), (2, 2, 50), (6, 6, 500), (11, 11, 900), (11.3, nil, 999), (12.3, nil, 999)]) == [1, 2, 6, 11],
           "icon: after a long transfer the arrow goes at once")
        ok(shown([(0, nil, 5), (1, 0.9, 5), (1.4, nil, 5), (2.4, nil, 5)]) == [1],
           "icon: an upload that sent nothing (file unchanged) is not held")
        ok(shown([(0, nil, 5), (2, nil, 6), (4, nil, 7), (6, nil, 8), (8, nil, 8), (9, nil, 8)]) == [2, 4, 6, 8],
           "icon: short downloads one after the other don't make it blink")
        // The extension was stopped in the middle: its row stays until it starts again.
        ok(shown([(0, nil, 5), (10, 9, 5), (39, 9, 5), (40, 9, 5), (100, 9, 5)]) == [10, 39], "icon: a row without a byte for 30 s is not a transfer")
        ok(shown([(0, nil, 5), (40, 9, 5), (41, 9, 6), (60, 9, 6), (72, 9, 6)]) == [41, 60], "icon: bytes bring it back")
        ok(shown([(0, nil, big), (1, nil, nil), (2, nil, big), (3, nil, 0), (4, nil, 0)]).isEmpty,
           "icon: counters that can't be read, or start over, are no transfer")
        ok(shown([(1000, nil, 5), (1001, nil, 6), (101, nil, 6), (102, nil, 6)]) == [1001], "icon: a clock set back doesn't hold it")
    }

    static func run() -> Int32 {
        var bad = 0
        func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
        var m = TransferMeter()
        ok(m.update(counter: 100, active: 0, partial: 0, waiting: 0, system: nil, now: 0) == nil, "idle shows nothing")
        var r = m.update(counter: 102, active: 3, partial: 1.5, waiting: 0, system: nil, now: 1)
        ok(r?.done == 2 && r?.total == 5 && r?.progress == 3.5, "counts from the last idle counter")
        r = m.update(counter: 104, active: 3, partial: 0, waiting: 0, system: (1, 400), now: 2)
        ok(r?.done == 4 && r?.total == 403, "the system's files to go, on top of the files the extension finished")
        r = m.update(counter: 110, active: 2, partial: 0, waiting: 1, system: (10, 60), now: 3)
        ok(r?.done == 10 && r?.total == 60, "follows the system's total down")
        r = m.update(counter: 159, active: 1, partial: 1, waiting: 0, system: (59, 60), now: 4)
        ok(r?.done == 59 && r?.active == 1 && r?.total == 60, "a running file is not done")
        r = m.update(counter: 160, active: 0, partial: 0, waiting: 0, system: nil, now: 5)
        ok(r?.done == 60 && r?.total == 60 && r?.progress == 60, "finished bar is full")
        ok(m.update(counter: 160, active: 0, partial: 0, waiting: 0, system: nil, now: 8) != nil, "full bar stays a moment")
        ok(m.update(counter: 160, active: 0, partial: 0, waiting: 0, system: nil, now: 11) == nil, "then goes away")
        r = m.update(counter: 160, active: 1, partial: 0, waiting: 0, system: nil, now: 20)
        ok(r?.done == 0 && r?.total == 1, "the next batch starts at zero")
        // Hours of uploads, and the system's own count started over at 1 (the menu said "1 of 15,869 uploaded").
        var u = TransferMeter()
        _ = u.update(counter: 700, active: 20, partial: 0, waiting: 0, system: (0, 21_000), now: 0)
        r = u.update(counter: 5_852, active: 20, partial: 0, waiting: 0, system: (1, 15_869), now: 1)
        var us = TransferSummary(); us.up = r
        ok(r?.done == 5_152 && r?.total == 21_020 && us.lines == ["↑ 5,152 of 21,020 uploaded · 20 now · 15,848 to go"],
           "the system's count restarted: " + (us.lines.first ?? "-"))
        // The extension counts a finished upload before the system does: 15 files went "1 of 16", "8 of 21",
        // "15 of 22 uploaded" (2026-12-15, --progress). The total stays 15.
        var lag = TransferMeter()
        _ = lag.update(counter: 40, active: 0, partial: 0, waiting: 0, system: nil, now: 0)
        var lagTotals: [Int] = []
        for (c, a, sd) in [(40, 15, 0), (41, 14, 0), (42, 13, 1), (48, 7, 2), (55, 0, 8), (55, 0, 15)] {
            lagTotals.append(lag.update(counter: c, active: a, partial: 0, waiting: 0, system: (sd, 15), now: 1)?.total ?? -1)
        }
        ok(lagTotals == [15, 15, 15, 15, 15, 15], "finished files the system hasn't counted yet are not counted twice: \(lagTotals)")
        // The file id in a PUT's answer (OC-FileId: the id padded to 8 digits + the instance id).
        ok(WebDAV.fileID(header: "00531962ocab12cd34ef") == "531962" && WebDAV.fileID(header: "123456789oc9zk1") == "123456789"
           && WebDAV.fileID(header: "531962") == "" && WebDAV.fileID(header: "ocab12") == "" && WebDAV.fileID(header: nil) == ""
           && WebDAV.fileID(header: "00000000ocab") == "", "OC-FileId reads as the numeric id, or not at all")
        icon(ok)
        var t = TransferSummary(); t.up = .init(done: 199, active: 1, total: 200, progress: 199.99)
        ok(t.percent == 99, "no 100 % before the last file is done")

        // "Always Keep on This Mac": counted from the database (files on the Mac / still to come), not from the
        // system's rounds. 4.5.1 dropped the bar 2 minutes after macOS paused and said "Up to date".
        typealias P = TransferMeter.Pinned
        var p = TransferMeter()
        r = p.update(counter: 5000, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 520, left: 13_186),
                     ready: 13_122, now: 0)
        ok(r?.done == 0 && r?.total == 13_186 && r?.ready == 13_122, "missing pinned files start the bar on their own")
        ok(r?.stalled == true, "nothing moving: macOS isn't downloading")
        r = p.update(counter: 5000, active: 6, partial: 0, waiting: 0, system: (0, 6), pinned: P(onMac: 520, left: 13_186), now: 1)
        ok(r?.done == 0 && r?.active == 6 && r?.total == 13_186 && r?.stalled == false, "the total is what is missing, not the system's 6")
        r = p.update(counter: 5812, active: 6, partial: 3, waiting: 0, system: (798, 804), pinned: P(onMac: 1332, left: 12_374), now: 2)
        var d = TransferSummary(); d.down = r
        ok(r?.done == 812 && r?.total == 13_186 && d.percent == 6, "812 on the Mac of 13,186: \(d.percent) %")
        ok(d.lines == ["↓ 812 of 13,186 downloaded · 6 now · 12,368 to go"] && d.title == "812 of 13,186 files done",
           "line: " + (d.lines.first ?? "-"))
        // The extension counted 900 handed over but the database has 1,400 on the Mac: the database wins.
        r = p.update(counter: 5900, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 1420, left: 12_286), now: 3)
        d.down = r
        ok(r?.done == 900 && r?.total == 13_186 && d.percent < 100 && r?.stalled == false, "a pause between rounds isn't 100 %")
        r = p.update(counter: 5900, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 1420, left: 12_286), now: 10)
        ok(r?.stalled == false, "7 s without a file: still downloading")
        r = p.update(counter: 5900, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 1420, left: 12_286), now: 300)
        ok(r != nil && r?.stalled == true && r?.total == 13_186, "5 minutes without a file: the bar stays, waiting for macOS")
        ok(p.update(counter: 5900, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 1420, left: 12_286), now: 4000)?.total
           == 13_186, "an hour later too: never gone while files are missing")
        r = p.update(counter: 6000, active: 4, partial: 0, waiting: 0, system: (2, 30), pinned: P(onMac: 1520, left: 12_186), now: 4001)
        ok(r?.done == 1000 && r?.total == 13_186, "the next round keeps counting (the system's restart at 2 of 30 doesn't)")
        var totals: [Int] = []
        for k in 0..<50 {                       // files arrive in steps of any size: M never moves
            let on = 1520 + k * 233
            totals.append(p.update(counter: 6000 + k, active: k % 3, partial: 0, waiting: 0, system: nil,
                                   pinned: P(onMac: on, left: 13_706 - on), now: 4002 + Double(k))?.total ?? -1)
        }
        ok(Set(totals) == [13_186], "M stays at 13,186 while files arrive (\(Set(totals).sorted()))")
        r = p.update(counter: 9000, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 13_700, left: 6), now: 4100)
        d.down = r
        ok(r?.done == 13_180 && r?.total == 13_186 && d.percent == 99, "the last files: 99 %")
        // A folder pinned on the way: M grows by its files, nothing counted twice.
        var g = TransferMeter()
        _ = g.update(counter: 0, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 100, left: 900), now: 0)
        r = g.update(counter: 0, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 300, left: 1700), now: 1)
        ok(r?.done == 200 && r?.total == 1900, "a folder joins: 200 of 1,900")
        r = g.update(counter: 0, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 50, left: 600), now: 2)
        ok(r?.done == 0 && r?.total == 600, "a folder unpinned: counts from what is left")
        r = p.update(counter: 9006, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 13_706, left: 0), now: 4101)
        d.down = r
        ok(r?.done == 13_186 && r?.total == 13_186 && d.percent == 100 && d.fraction == 1, "all on the Mac: full bar")
        ok(p.update(counter: 9006, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 13_706, left: 0), now: 4104) != nil,
           "stays a moment")
        ok(p.update(counter: 9006, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 13_706, left: 0), now: 4107) == nil,
           "then goes away")
        r = p.update(counter: 9006, active: 1, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 13_706, left: 0), now: 4200)
        ok(r?.done == 0 && r?.total == 1, "a file opened later: its own batch, counted by the extension")
        var q = TransferMeter()
        _ = q.update(counter: 0, active: 2, partial: 0, waiting: 0, system: (0, 2), now: 0)
        ok(q.update(counter: 2, active: 0, partial: 0, waiting: 0, system: nil, now: 1) != nil
           && q.update(counter: 2, active: 0, partial: 0, waiting: 0, system: nil, now: 7) == nil,
           "without pinned files the bar goes 5 s after the last file")
        ok(q.update(counter: 2, active: 0, partial: 0, waiting: 0, system: nil, pinned: P(onMac: 10, left: 0), now: 8) == nil,
           "pinned folders complete: nothing to show")

        // The work done doesn't move back; the percent follows done / total when files join.
        var a = TransferSummary(); a.down = .init(done: 500, active: 2, total: 1000, progress: 501)
        var dip = TransferSummary(); dip.down = .init(done: 495, active: 2, total: 1000, progress: 496)
        ok(dip.holding(a).fraction == a.fraction, "same total: the bar holds at \(Int(a.fraction * 100)) %")
        // A folder pinned mid-way adds files.
        var b = TransferSummary(); b.down = .init(done: 510, active: 2, total: 5000, progress: 511)
        let held = b.holding(a)
        ok(held.fraction * 5000 >= a.fraction * 1000 && held.done == 510 && held.total == 5000 && held.percent == 10,
           "files joined: 510 of 5,000 is \(held.percent) %, not \(Int(a.fraction * 100)) %")
        // 89 uploads near the end, then the pinned backlog joins (the menu showed "189 of 13,549 files done 88%").
        var ups = TransferSummary(); ups.up = .init(done: 78, active: 1, total: 89, progress: 78.5)
        var both = ups; both.down = .init(done: 111, active: 3, total: 13_460, progress: 111)
        let joined = both.holding(ups.holding(TransferSummary()))
        ok(ups.percent == 88 && joined.title == "189 of 13,549 files done" && joined.percent == 1,
           "\(joined.title) \(joined.percent) % (was \(ups.percent) %)")
        ok(joined.holding(joined).fraction == joined.fraction, "and holds there")
        // Uploads finished, the backlog joined: the held bar said 1 % next to "0 of 761 files done".
        var upsDone = TransferSummary(); upsDone.up = .init(done: 9, active: 0, total: 10, progress: 9.9)
        var backlog = TransferSummary(); backlog.down = .init(done: 0, active: 4, total: 761, progress: 3.5)
        let after = backlog.holding(upsDone)
        ok(after.title == "0 of 761 files done" && after.percent == 0, "\(after.title) \(after.percent) %")
        var one = TransferSummary(); one.up = .init(done: 0, active: 1, total: 1, progress: 0.42)
        ok(one.percent == 42, "one big file: its own progress (\(one.percent) %)")
        var some = TransferSummary(); some.down = .init(done: 3, active: 2, total: 10, progress: 4.6)
        ok(some.percent == 39, "3 of 10 with a file running: 30-39 % (\(some.percent) %)")
        ok(TransferSummary().percent == 0, "nothing: 0 %")
        var full = TransferSummary(); full.down = .init(done: 10, active: 0, total: 10, progress: 10)
        ok(b.holding(full).fraction < 0.2, "a finished bar starts over")
        var tail = TransferSummary(); tail.down = .init(done: 999, active: 1, total: 1000, progress: 999.9)
        var more = TransferSummary(); more.down = .init(done: 999, active: 1, total: 1001, progress: 999.9)
        let m2 = more.holding(tail.holding(TransferSummary()))
        ok(m2.fraction < 1 && m2.percent == 99, "never full before done")
        ok(d.lines(short: true) == ["↓ 13,186 of 13,186"], "short line: " + (d.lines(short: true).first ?? "-"))
        ok(b.holding(nil).fraction == b.fraction && TransferSummary().holding(a).isEmpty, "no previous / nothing: as is")

        // Store.pinnedBacklog and PinnedBacklog on a scratch database.
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cloudsync-meter-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        if let s = try? Store(url: dir.appendingPathComponent("t.sqlite")) {
            func put(_ id: String, _ parent: String, dir: Bool = false, pinned: Bool = false, lazy: Bool = false,
                     mat: Bool = false, missing: Bool = false) {
                s.upsert(ItemRecord(id: id, parent: parent, name: id, isDir: dir, etag: "e", size: 1, mtime: 0, perms: "",
                                    listedEtag: nil, pinned: pinned, missing: missing, seq: 1, touched: 0,
                                    materialized: mat, lazy: lazy))
            }
            let root = Store.rootID
            put("P", root, dir: true, pinned: true, mat: true)            // pinned folder
            put("p1", "P"); put("p2", "P"); put("p3", "P", mat: true)     // 2 to go, 1 on disk
            put("S", "P", dir: true, mat: true)                           // sub-folder: inherits
            put("s1", "S"); put("s2", "S", missing: true)                 // 1 to go, 1 gone from the server
            put("L", "P", dir: true, lazy: true)                          // "Keep Only in Cloud" inside: not counted
            put("l1", "L")
            put("LP", "L", dir: true, pinned: true)                       // pinned again below that: counted
            put("lp1", "LP")
            put("N", "P", dir: true, pinned: true)                        // pinned inside pinned: counted once
            put("n1", "N")
            put("U", root, dir: true); put("u1", "U")                     // not pinned
            put("F", "U", pinned: true)                                   // a pinned file on its own
            ok(s.pinnedBacklog() == 6, "pinned backlog \(s.pinnedBacklog().map(String.init) ?? "nil") (want 6)")
            ok(s.pinnedCounts().map { [$0.onMac, $0.left] } == [1, 6], "pinned counts: 1 on the Mac, 6 to come")
            ok(Set(s.pinnedMissing(limit: 100) ?? []) == ["p1", "p2", "s1", "lp1", "n1", "F"]
               && s.pinnedMissing(limit: 2)?.count == 2, "pinned missing ids")
            let pb = PinnedBacklog(open: { s })
            ok(pb.value == nil && pb.left == 0, "unknown before the first count")
            pb.countNow()
            ok(pb.value == TransferMeter.Pinned(onMac: 1, left: 6), "counted")
            s.setMaterialized(["p1", "p2"], true)
            pb.refresh(maxAge: 0); pb.wait()
            ok(pb.value?.left == 6, "database unchanged (no new change sequence): no count")
            _ = s.nextSeq()
            pb.refresh(maxAge: 0); pb.wait()
            ok(pb.value == TransferMeter.Pinned(onMac: 3, left: 4), "database changed: counted again")
            s.setMaterialized(["s1"], true)
            pb.recount(); pb.refresh(maxAge: 60); pb.wait()
            ok(pb.value == TransferMeter.Pinned(onMac: 4, left: 3), "a pin from the app counts again at once")
            s.setMaterialized(["p1", "p2", "s1"], false)

            // 4.4.8: block-listed ("frozen") items gone from this Mac (FrozenCleanup), on a scratch folder.
            let fm = FileManager.default, local = dir.appendingPathComponent("local")
            for d in ["Code/repo/.git/objects", "Code/repo/src"] {
                try? fm.createDirectory(at: local.appendingPathComponent(d), withIntermediateDirectories: true)
            }
            let onDisk = ["Code/repo/.git/HEAD", "Code/repo/src/main.c", "Code/repo/src/debug.log"]
            for f in onDisk { fm.createFile(atPath: local.appendingPathComponent(f).path, contents: Data("x".utf8)) }
            func node(_ id: String, _ parent: String, _ name: String, dir: Bool = false, pinned: Bool = false, mat: Bool = false) {
                s.upsert(ItemRecord(id: id, parent: parent, name: name, isDir: dir, etag: "e", size: 1, mtime: 0, perms: "",
                                    listedEtag: nil, pinned: pinned, missing: false, seq: 1, touched: 0, materialized: mat))
            }
            let base = s.pinnedBacklog() ?? -1
            if s.item(root) == nil { node(root, "", "CloudSync", dir: true, mat: true) }
            node("C", root, "Code", dir: true, pinned: true, mat: true)
            node("R", "C", "repo", dir: true, mat: true)
            node("G", "R", ".git", dir: true, mat: true)                  // frozen, on this Mac
            node("gH", "G", "HEAD", mat: true); node("gO", "G", "objects", dir: true, mat: true)
            node("gW", "G", "worktrees", dir: true, mat: true)           // frozen, gone here, still on the server
            node("gW1", "gW", "gitdir")
            node("W", "C", "_wk", dir: true, mat: true)                   // frozen, gone here and from the server
            node("W1", "W", "a", dir: true, mat: true); node("W2", "W1", "b"); node("W3", "W", "c")
            node("D", "R", "src", dir: true, mat: true)
            node("D1", "D", "main.c", mat: true)
            node("D2", "D", "gone.c")                                     // not blocked: never touched here
            s.addSkipped(path: "Code/_wk/x.log", parent: "Code/_wk", origin: "local")       // gone: stale
            s.addSkipped(path: "Code/repo/src/debug.log", parent: "Code/repo/src", origin: "local")
            s.addSkipped(path: "Gone/.git", parent: "Gone", origin: "server")               // folder unknown: stale
            s.addSkipped(path: "Code/repo/.DS_Store", parent: "Code/repo", origin: "server")
            let bl = Blocklist(patterns: [".git", "Code/_wk", "*.log"])
            let wide = Blocklist(patterns: [".git", "Code/_wk", "*.log", "out/", "/Top/**/dist", "~$*"])
            let sample = ["Code", "Code/_wk", "Code/_wk/a/b.txt", "Code/repo/.git/HEAD", "x/y.log", "x/out", "x/out/z",
                          "Top/a/b/dist", "Top/dist", "Other/dist", "a/~$doc.docx", "Code/_wkx", "code/_WK/q"]
            ok(sample.allSatisfy { p in [false, true].allSatisfy { d in
                wide.isBlocked(p, isDirectory: d, parentBlocked: wide.isBlocked(parentPath(p), isDirectory: true))
                    == wide.isBlocked(p, isDirectory: d) } }, "block list check from the parent's answer: same results")
            ok(s.pinnedBacklog() == base + 4, "stale frozen records counted before (\(s.pinnedBacklog() ?? -1), want \(base + 4))")
            let fc = FrozenCleanup(minAge: 60)
            var scan = fc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl)
            ok(Set(scan.goneTops.map(\.id)) == ["W", "gW"] && scan.frozen == 9,
               "gone from this Mac: \(scan.goneTops.map(\.path)) of \(scan.frozen) frozen")
            let server = ["W": false, "gW": true]
            var rep = fc.apply(scan, store: s, serverHas: server, now: 1000)
            ok(rep.forgotten.isEmpty && rep.waiting == 1 && rep.onServer == 1 && s.item("W2") != nil,
               "first run forgets nothing yet (\(rep))")
            ok(s.pinnedBacklog() == base + 1, "frozen items gone here left out of the backlog (\(s.pinnedBacklog() ?? -1))")
            ok(rep.skippedRemoved == 2 && Set(s.skipped().map(\.path)) == ["Code/repo/src/debug.log", "Code/repo/.DS_Store"],
               "stale skipped entries removed: \(s.skipped().map(\.path))")
            scan = fc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl)
            let seqBefore = s.currentSeq
            rep = fc.apply(scan, store: s, serverHas: server, now: 1061)
            ok(rep.forgotten == ["Code/_wk"] && rep.forgottenRecords == 4
               && ["W", "W1", "W2", "W3"].allSatisfy { s.item($0) == nil }
               && s.tombstoneTime("W") != nil && ["W1", "W2", "W3"].allSatisfy { s.tombstoneTime($0) == nil },
               "gone here and on the server: forgotten, only the top reported deleted (\(rep))")
            ok(s.changes(since: seqBefore, upTo: s.currentSeq, parent: nil).deleted == ["W"],
               "the working set reports the one deletion")
            ok(["C", "R", "G", "gH", "gO", "gW", "gW1", "D", "D1", "D2"].allSatisfy { s.item($0) != nil }
               && s.frozenGoneIDs() == ["gW"], "everything else kept (still on the server: kept, frozen)")
            ok(s.pinnedBacklog() == base + 1 && s.currentSeq > seqBefore && s.item("C")?.seq == s.currentSeq,
               "backlog \(s.pinnedBacklog() ?? -1), folders above re-reported")
            ok(onDisk.allSatisfy { fm.fileExists(atPath: local.appendingPathComponent($0).path) }, "no file touched")
            rep = fc.apply(fc.scan(store: s, tree: FrozenCleanup.LocalTree(root: dir.appendingPathComponent("nope")),
                                   blocklist: bl), store: s, serverHas: [:], now: 2000)
            ok(rep.goneHere == 0 && s.item("gW") != nil && s.skippedCount() == 2, "folder not readable: nothing gone")

            // Forgotten by 4.4.8 without a tombstone, still in macOS's pending set ("ghosts").
            let pend: [FrozenCleanup.PendingItem] = [
                .init(id: "777", parent: "C", name: "_old"),          // ghost top: unknown, parent known, gone here
                .init(id: "778", parent: "777", name: "f.txt"),       // below it: goes with it
                .init(id: "779", parent: "C", name: "repo"),          // unknown but on this Mac: not touched
                .init(id: "W", parent: "C", name: "_wk"),             // not a server id
                .init(id: "1", parent: "R", name: "src")]             // known (D is "src"; id differs): on disk
            let gc = FrozenCleanup(minAge: 60)
            var gs = gc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl, pending: pend)
            ok(gs.ghosts.map(\.id) == ["777"] && gs.ghosts.first?.path == "Code/_old", "ghosts: \(gs.ghosts.map(\.path))")
            ok(gc.apply(gs, store: s, serverHas: [:], now: 3000).ghostsReported.isEmpty
               && gc.apply(gs, store: s, serverHas: ["777": true], now: 3100).ghostsReported.isEmpty,
               "not checked or still on the server: nothing reported")
            rep = gc.apply(gs, store: s, serverHas: ["777": false], now: 3200)
            ok(rep.ghostsReported.isEmpty && s.tombstoneTime("777") == nil, "gone from both: waits for a second run")
            let seqGhost = s.currentSeq
            gs = gc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl, pending: pend)
            rep = gc.apply(gs, store: s, serverHas: ["777": false], now: 3261)
            ok(rep.ghostsReported == ["Code/_old"] && s.tombstoneTime("777") != nil && s.tombstoneTime("778") == nil
               && s.changes(since: seqGhost, upTo: s.currentSeq, parent: nil).deleted == ["777"],
               "then reported deleted, once (\(rep))")
            ok(gc.scan(store: s, tree: FrozenCleanup.LocalTree(root: local), blocklist: bl, pending: pend).ghosts.isEmpty,
               "a reported ghost is not one again")
            ok(onDisk.allSatisfy { fm.fileExists(atPath: local.appendingPathComponent($0).path) }, "still no file touched")

            // More items gone from this Mac than one run asks the server about. Until 4.5.18 every run asked about
            // the first 500: an item behind them was never looked at.
            let many = (0..<1200).map { (id: "i\($0)", path: "p/\($0)") }
            let pc = FrozenCleanup(minAge: 60)
            let run1 = pc.pick(many), run2 = pc.pick(many), run3 = pc.pick(many)
            ok(run1.count == FrozenCleanup.perRun && run2.count == FrozenCleanup.perRun && run3.count == FrozenCleanup.perRun,
               "more gone items than one run checks: \(FrozenCleanup.perRun) per run")
            ok(Set((run1 + run2 + run3).map(\.id)).count == 1200, "…and three runs have asked about every one of the 1200")
            ok(pc.pick(Array(many.prefix(500))).count == 500 && pc.pick([]).isEmpty, "up to \(FrozenCleanup.perRun) items: all of them, every run")
            // An item seen gone once is asked about again in the next run, whatever its place in the list, and its
            // first look is kept over a run that did not ask about it.
            func tops(_ r: Range<Int>) -> FrozenCleanup.Scan { var sc = FrozenCleanup.Scan(); sc.goneTops = r.map { (id: "i\($0)", path: "p/\($0)") }; return sc }
            let qc = FrozenCleanup(minAge: 60)
            _ = qc.apply(tops(0..<1200), store: s, serverHas: ["i900": false], now: 5000, dryRun: true)
            ok(qc.pick(many).first?.id == "i900", "an item seen gone once comes first in the next run")
            let r3 = qc.apply(tops(0..<1200), store: s, serverHas: [:], now: 5600, dryRun: true)
            ok(r3.unchecked == 1200 && qc.pick(many).first?.id == "i900", "a run that did not ask about it keeps its first look")
            // …so the second look counts from the first one: gone at 0, not asked at 30, gone at 61 = forgotten.
            if let z = try? Store(url: dir.appendingPathComponent("turns.sqlite")) {
                z.upsert(ItemRecord(id: "Z", parent: Store.rootID, name: "zz", isDir: true, etag: "e", size: 0, mtime: 0, perms: "",
                                    listedEtag: nil, pinned: false, missing: false, seq: 1, touched: 0))
                var one = FrozenCleanup.Scan(); one.goneTops = [(id: "Z", path: "zz")]
                let zc = FrozenCleanup(minAge: 60)
                let a = zc.apply(one, store: z, serverHas: ["Z": false], now: 0)
                let b = zc.apply(one, store: z, serverHas: [:], now: 30)
                let c = zc.apply(one, store: z, serverHas: ["Z": false], now: 61)
                ok(a.waiting == 1 && b.unchecked == 1 && c.forgotten == ["zz"] && z.item("Z") == nil,
                   "gone, not asked, gone again a minute after the first look: forgotten (\(c))")
            } else { ok(false, "turns database") }
        } else { ok(false, "scratch database") }
        return bad == 0 ? 0 : 1
    }
}

/// The extension's data-safety decisions (Store: If-Match for deletions, re-import by content, folder deletion after a
/// 412, missing items shown again) on a scratch database. No server.
enum SafetyTests {
    static func run() -> Int32 {
        var bad = 0
        func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }

        // 1. A deletion (and an edit) is sent with If-Match of the version the system has, not the newest ETag here.
        let first = NSFileProviderItemVersion.beforeFirstSyncComponent
        ok(Store.expectedETag(base: Data("old".utf8), recorded: "new") == "old", "delete: If-Match is the base version")
        ok(Store.expectedETag(base: first, recorded: "new") == "new", "before the first sync: the recorded ETag")
        ok(Store.expectedETag(base: Data(), recorded: "new") == "new", "no base ETag: the recorded ETag")

        // 2. Same size never means the same file: only equal content hashes do.
        ok(!Store.sameContent(local: "a", server: "b"), "same size, other bytes: not the same file")
        ok(!Store.sameContent(local: nil, server: "a") && !Store.sameContent(local: "a", server: nil)
           && !Store.sameContent(local: "", server: ""), "can't compare: not the same file (keep both)")
        ok(Store.sameContent(local: "a", server: "a"), "equal hashes: the same file")

        // 3. Re-import: a local copy of an older version is stale, never uploaded over the newer one.
        typealias H = Store.HashRecord
        let known = [H(etag: "v3", size: 5, hash: "h3", data: nil, onMac: true), H(etag: "v2", size: 5, hash: "h2", data: nil)]
        ok(Store.reimportMatch(localHash: "h3", serverETag: "v3", known: known) == .same, "re-import: the server's bytes")
        ok(Store.reimportMatch(localHash: "h2", serverETag: "v3", known: known) == .stale, "re-import: an older version is stale")
        ok(Store.reimportMatch(localHash: "hx", serverETag: "v3", known: known) == .edit,
           "re-import: new bytes, the server's version was on this Mac: an edit")
        // A download only handed to macOS (maybe dropped): the Mac's file may be an edit of v2, not of v3 (another
        // device's). Not an edit: both are kept.
        let handed = [H(etag: "v3", size: 5, hash: "h3", data: nil), H(etag: "v2", size: 5, hash: "h2", data: nil, onMac: true)]
        ok(Store.reimportMatch(localHash: "hx", serverETag: "v3", known: handed) == .unknown,
           "re-import: the server's version only handed over, never seen on the Mac: keep both")
        ok(Store.reimportMatch(localHash: "h3", serverETag: "v3", known: handed) == .same, "re-import: handed-over bytes still the same")
        ok(Store.reimportMatch(localHash: "hx", serverETag: "v4", known: known) == .unknown, "re-import: server version not on record")
        ok(Store.reimportMatch(localHash: "h3", serverETag: "v4", known: known) == .stale,
           "re-import: the newest known bytes, server moved on: stale")

        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cloudsync-safety-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        guard let s = try? Store(url: dir.appendingPathComponent("t.sqlite")) else { ok(false, "scratch database"); return 1 }
        func put(_ id: String, _ parent: String, dir: Bool = false, etag: String = "e", missing: Bool = false) {
            s.upsert(ItemRecord(id: id, parent: parent, name: id, isDir: dir, etag: etag, size: 1, mtime: 0, perms: "",
                                listedEtag: dir ? etag : nil, pinned: false, missing: missing, seq: 0, touched: 0))
        }
        func entry(_ id: String, dir: Bool = false, etag: String = "e") -> DAVEntry {
            DAVEntry(path: "/x/" + id, fileID: id, etag: etag, isDirectory: dir, size: 1, mtime: 0, permissions: "RGDNVW")
        }
        put("F", Store.rootID, dir: true); put("S", "F", dir: true); put("a", "F"); put("b", "S"); put("z", Store.rootID)

        // "Upload to Cloud" resuming: a file the server has is this one only with the same size and date.
        let d0 = Date(timeIntervalSince1970: 1_700_000_000.7)
        ok(Store.alreadyUploaded(serverSize: 5, serverMtime: 1_700_000_000, size: 5, mtime: d0), "upload: same size and second, skipped")
        ok(!Store.alreadyUploaded(serverSize: 5, serverMtime: 1_600_000_000, size: 5, mtime: d0),
           "upload: same size, another date (an edit that kept its size): not skipped, both kept")
        ok(!Store.alreadyUploaded(serverSize: 5, serverMtime: 1_700_000_000, size: 5, mtime: nil), "upload: no date: not skipped")
        ok(!Store.alreadyUploaded(serverSize: 6, serverMtime: 1_700_000_000, size: 5, mtime: d0), "upload: other size: not skipped")

        // A conflict copy an earlier try made (its answer was lost) is found by size and second: no "(conflict … 2)".
        ok(Store.alreadyUploaded(serverSize: 70_000_000, serverMtime: 1_700_000_000, size: 70_000_000, mtime: d0),
           "conflict copy already on the server: same size and second")
        // Statuses that are refused for good (not asked again as "waiting"), and the ones that are not.
        ok([400, 413, 414, 415, 422].allSatisfy(DAVError.refusesForGood), "refused for good: 400 413 414 415 422")
        ok(![401, 403, 404, 409, 412, 423, 429, 500, 502, 503, 504, 507].contains(where: DAVError.refusesForGood),
           "not refused for good: the others (retry or other rules)")

        // Names Nextcloud never stores (a PUT of x.part is taken and hidden; x.filepart and a backslash get 400).
        ok(Blocklist.serverRefuses("movie.mkv.part") && Blocklist.serverRefuses("X.FILEPART") && Blocklist.serverRefuses("a\\b.txt"),
           "server refuses: .part, .filepart (any case), backslash")
        ok(!Blocklist.serverRefuses("part") && !Blocklist.serverRefuses("partial.txt") && !Blocklist.serverRefuses("a b.txt.parts")
           && !Blocklist.serverRefuses("CON.txt") && !Blocklist.serverRefuses("x:y?z|w*.txt"), "server takes the other names")

        // Conflict names: the usual form, and a long name cut so the copy stays within 250 bytes.
        let day = Date(timeIntervalSince1970: 1_700_000_000)
        ok(conflictName("Report.pdf", date: day) == "Report (conflict 2023-11-14).pdf", "conflict name: usual form")
        ok(conflictName("Report", n: 2, date: day) == "Report (conflict 2023-11-14 2)", "conflict name: no extension, counter")
        let longName = String(repeating: "é", count: 120) + ".txt"       // 244 bytes: the copy would be 266
        let cut = conflictName(longName, n: 12, date: day)
        ok(cut.utf8.count <= 250 && cut.hasSuffix(" (conflict 2023-11-14 12).txt") && cut.hasPrefix("ééé"), "conflict name: long name cut to fit")
        // A ".tar.x" name keeps both parts at the end (4.5.17: "a.tar (conflict …).gz", no tar archive by its name).
        ok(conflictName("a.tar.gz", date: day) == "a (conflict 2023-11-14).tar.gz", "conflict name: a.tar.gz stays a .tar.gz")
        ok(conflictName("Backup.2026.TAR.zst", n: 2, date: day) == "Backup.2026 (conflict 2023-11-14 2).TAR.zst", "conflict name: .TAR.zst, other dots stay")
        ok(conflictName("notes.tar", date: day) == "notes (conflict 2023-11-14).tar" && conflictName("v1.2.pdf", date: day) == "v1.2 (conflict 2023-11-14).pdf",
           "conflict name: a plain .tar and other names with two dots as before")
        ok(conflictName(".tar.gz", date: day) == ".tar (conflict 2023-11-14).gz", "conflict name: \".tar.gz\" alone has the name \".tar\"")
        let longTar = String(repeating: "é", count: 120) + ".tar.gz"
        ok(conflictName(longTar, date: day).utf8.count <= 250 && conflictName(longTar, date: day).hasSuffix(" (conflict 2023-11-14).tar.gz"),
           "conflict name: a long .tar.gz is cut before the tag")

        // Names in URLs and in the chunked upload's `If` header: special characters stay one path segment.
        ok(WebDAV.encode("/a b/#?%+&;:é/x.txt") == "/a%20b/%23%3F%25%2B%26%3B%3A%C3%A9/x.txt", "url: special characters encoded")
        let dest = URL(string: "https://h/remote.php/dav/files/u" + WebDAV.encode("/d #1/Café %.bin"))!
        ok(WebDAV.ifHeader(destination: dest, etag: "abc") == "</remote.php/dav/files/u/d%20%231/Caf%C3%A9%20%25.bin> ([\"abc\"])",
           "If header: path percent-encoded like the request URL")

        // A transaction inside a transaction joins it (SQLite has no nested BEGIN: the inner writes were dropped).
        try? s.db.tx { s.setContentHash("a", etag: "t1", size: 1, hash: "ht1", data: nil, onMac: false) }
        ok(s.contentHashes("a").first?.hash == "ht1", "a content hash written inside a transaction is kept")
        _ = try? s.db.tx { () throws -> Void in
            s.setContentHash("a", etag: "t2", size: 1, hash: "ht2", data: nil, onMac: false)
            throw DBError.sql("rolled back")
        }
        ok(!s.contentHashes("a").contains { $0.etag == "t2" }, "the outer transaction's rollback takes the inner writes too")
        ok((try? s.db.tx { true }) == true, "a new transaction starts after that")

        // Whose database this is: written down once, with the root, and kept (the extension works for that account only).
        if let d = try? Store(url: dir.appendingPathComponent("account.sqlite")) {
            ok(d.account == nil && d.adoptAccount(current: "ann") == nil && d.account == nil, "account: a database without a root is nobody's yet")
            d.setAccount("")
            ok(d.account == nil, "account: an empty user ID is not written down")
            d.upsert(ItemRecord(id: Store.rootID, parent: "", name: "", isDir: true, etag: "e", size: 0, mtime: 0, perms: "",
                                listedEtag: nil, pinned: false, missing: false, seq: 0, touched: 0))
            ok(d.adoptAccount(current: "") == nil && d.account == nil, "account: nobody signed in: nothing is written down")
            ok(d.adoptAccount(current: "ann") == "ann" && d.account == "ann", "account: a database from before 4.5.18 (a root, no account) is the signed-in account's")
            ok(d.adoptAccount(current: "bob") == "ann" && d.account == "ann", "account: the written account is kept when another one signs in")
        } else { ok(false, "account: scratch database") }

        // 4. Folder deletion refused by the server (412): goes ahead only if everything below is known here.
        ok(s.knowsAll([entry("F", dir: true, etag: "new"), entry("S", dir: true, etag: "new"), entry("a"), entry("b")], below: "F"),
           "412 from this Mac's own changes inside: all known, delete")
        ok(!s.knowsAll([entry("F", dir: true), entry("a"), entry("c")], below: "F"), "a server file the Mac never saw: refuse")
        ok(!s.knowsAll([entry("F", dir: true), entry("a", etag: "other")], below: "F"), "a file changed on the server: refuse")
        ok(!s.knowsAll([entry("F", dir: true), entry("z")], below: "F"), "a known file moved in on the server: refuse")

        // 4b. The listing behind it must reach every level: Sabre answers Depth infinity with Depth 1 when infinity is
        // off, and a file another device added in a sub-folder was then never looked at.
        func at(_ path: String, _ id: String, dir: Bool = false, etag: String = "e") -> DAVEntry {
            DAVEntry(path: "/r/" + path, fileID: id, etag: etag, isDirectory: dir, size: 1, mtime: 0, permissions: "RGDNVW")
        }
        let server: [String: [DAVEntry]] = [          // Depth 1 answers, the folder itself first
            "/r/F": [at("F", "F", dir: true, etag: "new"), at("F/a", "a"), at("F/S", "S", dir: true, etag: "s2")],
            "/r/F/S": [at("F/S", "S", dir: true, etag: "s2"), at("F/S/b", "b"), at("F/S/c", "c")]]
        let depth1 = server["/r/F"]!
        let full = depth1 + server["/r/F/S"]!.dropFirst()
        ok(s.knowsAll(depth1, below: "F") && !Store.listingRecursed(depth1, folderID: "F"),
           "Depth 1 for infinity: looks all known, but is seen as not recursed")
        ok(Store.listingRecursed(full, folderID: "F"), "entries inside a sub-folder: recursed")
        ok(Store.listingRecursed([at("F", "F", dir: true), at("F/a", "a")], folderID: "F"), "no sub-folder: nothing to recurse")
        ok(!Store.listingRecursed([at("F/a", "a")], folderID: "F"), "the folder itself missing: not trusted")
        func walk(_ tree: [String: [DAVEntry]], max: Int = 2000) -> Result<[DAVEntry]?, Error> {
            let sem = DispatchSemaphore(value: 0)
            var out: Result<[DAVEntry]?, Error> = .success(nil)
            Task.detached {
                do {
                    out = .success(try await Store.listByLevels("/r/F", folderID: "F", maxFolders: max) { p in
                        guard let l = tree[p] else { throw DAVError.notFound }
                        return l
                    })
                } catch { out = .failure(error) }
                sem.signal()
            }
            sem.wait()
            return out
        }
        if case .success(let t?) = walk(server) {
            ok(Set(t.map(\.fileID)) == ["F", "a", "S", "b", "c"], "folder by folder: every level listed")
            ok(!s.knowsAll(t, below: "F"), "folder by folder: the new file in the sub-folder refuses the deletion")
        } else { ok(false, "folder by folder: listed") }
        var allKnown = server; allKnown["/r/F/S"]!.removeLast()
        if case .success(let t?) = walk(allKnown) { ok(s.knowsAll(t, below: "F"), "folder by folder: all known, delete") }
        else { ok(false, "folder by folder: all known listed") }
        var changed = server; changed["/r/F/S"]![0].etag = "s3"
        ok({ if case .success(nil) = walk(changed) { return true }; return false }(),
           "a sub-folder changed while walked (ETag differs from its parent's listing): refuse")
        var gone = server; gone["/r/F/S"] = nil
        ok({ if case .success(nil) = walk(gone) { return true }; return false }(), "a sub-folder 404 while walked: refuse")
        ok({ if case .success(nil) = walk(server, max: 1) { return true }; return false }(), "too many folders: refuse")
        ok({ if case .failure(DAVError.notFound) = walk([:]) { return true }; return false }(),
           "the folder itself 404: thrown (gone, the deletion is done)")

        // 4c. Folder deletions are checked here, never with If-Match (Sabre answers 412 to any If-Match on a folder).
        ok(s.unknownBelow([at("F", "F", dir: true, etag: "whatever")], folderID: "F") == nil,
           "an empty folder (just made on this Mac): nothing unknown, deleted at once")
        ok(s.unknownBelow(full, folderID: "F") == "/r/F/S/c", "the unknown item is named (for the log)")
        ok(s.unknownBelow([at("F", "F", dir: true), at("F/a", "a", etag: "v9")], folderID: "F") == "/r/F/a (changed on the server)",
           "a changed file is named as changed")
        s.upsert(ItemRecord(id: "U", parent: "F", name: "U", isDir: true, etag: "u", size: 0, mtime: 0, perms: "",
                            listedEtag: nil, pinned: false, missing: false, seq: 0, touched: 0))
        let withUnlisted = [at("F", "F", dir: true), at("F/a", "a"), at("F/U", "U", dir: true),
                            at("F/U/x", "x"), at("F/U/D", "D", dir: true), at("F/U/D/y", "y")]
        ok(s.unknownBelow(withUnlisted, folderID: "F") == "/r/F/U/x",
           "inside a sub-folder this Mac never listed: the server's items there refuse the deletion")
        ok(s.knowsAll([at("F", "F", dir: true), at("F/a", "a"), at("F/U", "U", dir: true)], below: "F"),
           "a sub-folder never listed, empty on the server: deleted")
        ok(s.dirtyFolders().filter { $0.id == "U" }.isEmpty && s.unlistedFolders(limit: 99).contains { $0.id == "U" },
           "a never-listed folder is not dirty before it is marked")
        ok(s.markUnlistedForListing(under: "F") == 1 && s.dirtyFolders().contains { $0.id == "U" }
           && !s.unlistedFolders(limit: 99).contains { $0.id == "U" } && s.markUnlistedForListing(under: "F") == 0,
           "a refused deletion marks the never-listed folders below for the next poll (once)")
        s.upsert(ItemRecord(id: "N", parent: Store.rootID, name: "N", isDir: true, etag: "n", size: 0, mtime: 0, perms: "",
                            listedEtag: nil, pinned: false, missing: false, seq: 0, touched: 0))
        ok(!s.knowsAll([at("N", "N", dir: true), at("N/q", "q")], below: "N"),
           "a folder never listed here, with items on the server: refused")
        ok(s.knowsAll([at("N", "N", dir: true)], below: "N"), "a folder never listed here, empty on the server: deleted")
        put("nk", "N")
        ok(s.knowsAll([at("N", "N", dir: true), at("N/nk", "nk")], below: "N"),
           "a folder never listed here holding only items known here (uploaded from this Mac): deleted")

        // 5. A missing item the server still has comes back with a new sequence number (and the server's ETag).
        put("m", "F", etag: "old", missing: true)
        let before = s.currentSeq
        try? s.restoreMissing("m", from: entry("m", etag: "newer"))
        let m = s.item("m")
        ok(m?.missing == false && m?.etag == "newer" && (m?.seq ?? 0) > before
           && s.changes(since: before, upTo: s.currentSeq, parent: nil).updated.map(\.id) == ["m"],
           "restored item is reported to macOS with what changed")

        // 6. Where a content hash comes from (re-import edits, above).
        s.setContentHash("h", etag: "v1", size: 1, hash: "x1", data: nil, onMac: true)       // uploaded by this Mac
        s.setContentHash("h", etag: "v2", size: 1, hash: "x2", data: nil, onMac: false)      // download handed over
        var hs = s.contentHashes("h")
        ok(hs.first { $0.etag == "v1" }?.onMac == true && hs.first { $0.etag == "v2" }?.onMac == false,
           "hash source: upload on the Mac, download only handed over")
        s.setContentHash("h", etag: "v1", size: 1, hash: "x1", data: nil, onMac: false)      // downloaded again
        ok(s.contentHashes("h").first { $0.etag == "v1" }?.onMac == true, "the same bytes downloaded again: still on the Mac")
        s.confirmOnMac(["h": "v2", "nothing": "v9"])
        hs = s.contentHashes("h")
        ok(hs.first { $0.etag == "v2" }?.onMac == true && hs.count == 2 && s.contentHashes("nothing").isEmpty,
           "macOS lists the version: confirmed (nothing made up for unknown ones)")
        s.setContentHash("h", etag: "v2", size: 1, hash: "other", data: nil, onMac: false)
        ok(s.contentHashes("h").first { $0.etag == "v2" }?.onMac == false, "other bytes for that version: not confirmed")

        // 7. A database from before the column: old rows read as not on the Mac (never an edit), nothing lost.
        let oldURL = dir.appendingPathComponent("old.sqlite")
        if let old = try? SQLite(url: oldURL) {
            try? old.exec("""
            CREATE TABLE hashes (id TEXT NOT NULL, etag TEXT NOT NULL, size INTEGER NOT NULL, hash TEXT NOT NULL,
              data TEXT, at REAL NOT NULL, PRIMARY KEY (id, etag));
            INSERT INTO hashes VALUES ('o', 'v1', 3, 'hh', NULL, 1);
            """)
        }
        if let s2 = try? Store(url: oldURL) {
            let o = s2.contentHashes("o")
            ok(o.count == 1 && o[0].hash == "hh" && !o[0].onMac, "old database: hash kept, source unknown (not on the Mac)")
            ok(Store.reimportMatch(localHash: "new", serverETag: "v1", known: o) == .unknown, "old database: a re-import keeps both")
            s2.confirmOnMac(["o": "v1"])
            ok(s2.contentHashes("o").first?.onMac == true, "old database: confirmed later")
        } else { ok(false, "old database opens") }

        // 8. The app's reads of kept files (PinnedReader) stop for a while only when macOS is slow.
        typealias R = PinnedReader
        ok(R.pauses(.failed("read: Operation timed out", timeout: true), took: 1), "pump read: a timeout pauses the reads")
        ok(R.pauses(.ok, took: R.slow + 1), "pump read: a slow read pauses the reads")
        ok(!R.pauses(.ok, took: R.slow + 100, size: 1_000_000_000) && R.pauses(.ok, took: R.slow + 300, size: 1_000_000_000),
           "pump read: a big file is given the time it needs (1 GB: 230 s), not only 30 s")
        ok(!R.pauses(.notThere, took: 0) && !R.pauses(.empty, took: 0) && !R.pauses(.failed("open: x", timeout: false), took: 1),
           "pump read: a file not in Finder yet, an empty file, another error of one file: no pause")
        let files = dir.appendingPathComponent("finder", isDirectory: true)
        try? FileManager.default.createDirectory(at: files, withIntermediateDirectories: true)
        try? Data("x".utf8).write(to: files.appendingPathComponent("one"))
        try? Data().write(to: files.appendingPathComponent("empty"))
        ok(R.readFirstByte(files.appendingPathComponent("one").path) == .ok, "pump read: a file on disk reads")
        ok(R.readFirstByte(files.appendingPathComponent("nope").path) == .notThere
           && R.readFirstByte(files.appendingPathComponent("one/below").path) == .notThere,
           "pump read: no such file (folder not listed by macOS yet): not there")
        func putFile(_ id: String, size: Int64) {
            s.upsert(ItemRecord(id: id, parent: Store.rootID, name: id, isDir: false, etag: "e", size: size, mtime: 0, perms: "",
                                listedEtag: nil, pinned: true, missing: false, seq: 0, touched: 0))
        }
        putFile("empty", size: 0); putFile("one", size: 1); putFile("gone", size: 5)
        let reader = PinnedReader()
        let fed = reader.feed(["empty", "one", "gone"], missing: ["empty", "one", "gone"], cached: ["empty"], store: s, root: files,
                              uploading: false, now: Date().timeIntervalSince1970)
        ok(fed.started == ["empty", "one", "gone"],
           "pump read: an empty file is opened too (macOS downloads it for a read, not when asked) (\(fed.started))")
        var waited = 0
        while reader.counts(reset: false).running > 0 && waited < 100 { usleep(20_000); waited += 1 }
        let c = reader.counts(reset: false)
        ok(c.done == 2 && c.failed == 0 && c.pausedFor == 0 && reader.takeNotThere() == ["gone"],
           "pump read: a file not there pauses nothing and its folder is asked for (\(c.done) done, \(c.failed) failed, paused \(c.pausedFor))")

        // 11. Chunked uploads: the final MOVE names the target's ETag in an If header (If-Match would apply to the chunks).
        let target = URL(string: "https://cloud.example/remote.php/dav/files/u/My%20Docs/big%20file.mov")!
        ok(WebDAV.ifHeader(destination: target, etag: "abc123") == "</remote.php/dav/files/u/My%20Docs/big%20file.mov> ([\"abc123\"])",
           "chunked upload: If header " + WebDAV.ifHeader(destination: target, etag: "abc123"))

        // 12. Without the App Group container the default database is not opened (an empty temporary one made a new
        // generation and expired macOS's anchors); a database at an explicit path is not affected.
        ok(Config.hasContainer || (try? Store()) == nil, "no App Group container: Store() fails instead of opening a temporary database")
        ok((try? Store(url: FileManager.default.temporaryDirectory.appendingPathComponent("cloudsync-t-\(UUID().uuidString).sqlite"))) != nil,
           "an explicit path still opens")

        // 12a. Two folders that are each other's parent (moved into each other on the server, seen in two listings)
        // must not hang the recursive queries (they ran for ever with the database lock held).
        do {
            let cdb = FileManager.default.temporaryDirectory.appendingPathComponent("cloudsync-cycle-\(UUID().uuidString).sqlite")
            defer { for e in ["", "-wal", "-shm"] { try? FileManager.default.removeItem(atPath: cdb.path + e) } }
            if let c = try? Store(url: cdb) {
                func cput(_ id: String, _ parent: String) {
                    c.upsert(ItemRecord(id: id, parent: parent, name: id, isDir: true, etag: "e", size: 0, mtime: 0, perms: "",
                                        listedEtag: "e", pinned: false, missing: false, seq: 1, touched: 0))
                }
                cput("X", "Y"); cput("Y", "X"); cput("K", "X")
                let t0 = Date()
                _ = c.folderStats("X"); _ = c.tree(of: "X"); _ = c.subtree(of: "X"); _ = c.staleFolders(under: "X")
                _ = c.markUnlistedForListing(under: "X"); _ = c.pinnedCounts(); _ = c.relPath(of: "K")
                ok(Date().timeIntervalSince(t0) < 10, "a parent cycle ends the recursive queries")
                ok(c.forgetSubtree("X") > 0 && c.item("K") == nil, "a parent cycle is forgotten whole")
            } else { ok(false, "cycle database") }
        }

        // 12b. A domain wipe never deletes the database: it is renamed (with -wal/-shm) and still opens; at most 5 backups stay.
        do {
            let fm = FileManager.default
            let wd = fm.temporaryDirectory.appendingPathComponent("cloudsync-wipe-\(UUID().uuidString)")
            try? fm.createDirectory(at: wd, withIntermediateDirectories: true)
            defer { try? fm.removeItem(at: wd) }
            let dbf = wd.appendingPathComponent("cloudsync.sqlite")
            let created: Bool = {
                guard let st = try? Store(url: dbf) else { return false }
                st.setMeta("marker", "kept")
                st.upsert(ItemRecord(id: "a", parent: Store.rootID, name: "a", isDir: false, etag: "e", size: 1, mtime: 0, perms: "",
                                     listedEtag: nil, pinned: false, missing: false, seq: 1, touched: 0, materialized: false, lazy: false))
                return true                       // closed on return, as when the extension has let go of it
            }()
            if created {
                ok(Store.wipe(dbURL: dbf, now: Date(timeIntervalSince1970: 1_700_000_000)), "wipe: renamed")
                let names = (try? fm.contentsOfDirectory(atPath: wd.path)) ?? []
                let bak = names.first { $0.hasPrefix("cloudsync.sqlite.bak-") && !$0.hasSuffix("-wal") && !$0.hasSuffix("-shm") }
                ok(!fm.fileExists(atPath: dbf.path) && bak != nil, "wipe: the database is gone from its place and kept as a backup: \(names)")
                if let bak, let old = try? Store(url: wd.appendingPathComponent(bak)) {
                    ok(old.meta("marker") == "kept", "wipe: the backup opens with its data")
                } else { ok(false, "wipe: the backup opens") }
                // The first backup has 1 item. Seven more wipes: the first of them with 50 items (the real one), the rest
                // with 2; every other launch leaves an empty database, which is deleted, not backed up.
                func seed(_ items: Int) {
                    guard let st = try? Store(url: dbf) else { return }
                    for k in 0..<items {
                        st.upsert(ItemRecord(id: "i\(k)", parent: Store.rootID, name: "i\(k)", isDir: false, etag: "e", size: 1, mtime: 0, perms: "",
                                             listedEtag: nil, pinned: false, missing: false, seq: 1, touched: 0, materialized: false, lazy: false))
                    }
                }
                for i in 1...7 {
                    seed(i == 1 ? 50 : 2)
                    _ = Store.wipe(dbURL: dbf, now: Date(timeIntervalSince1970: 1_700_000_100 + Double(i) * 10))
                    seed(0)
                    ok(Store.wipe(dbURL: dbf, now: Date(timeIntervalSince1970: 1_700_000_105 + Double(i) * 10)), "wipe: empty database")
                }
                let baks = ((try? fm.contentsOfDirectory(atPath: wd.path)) ?? []).filter { $0.contains(".bak-") && !$0.hasSuffix("-wal") && !$0.hasSuffix("-shm") }
                ok(!fm.fileExists(atPath: dbf.path), "wipe: an empty database is deleted, not backed up")
                let big = baks.contains { n in (try? Store(url: wd.appendingPathComponent(n))).map { $0.children(of: Store.rootID).count == 50 } ?? false }
                ok(big, "wipe: the backup with the most items is never pruned")
                ok(baks.count == 5, "wipe: five backups stay (\(baks.count))")
            } else { ok(false, "wipe: scratch database") }
            ok(Store.wipe(dbURL: wd.appendingPathComponent("none.sqlite")), "wipe: no database, nothing to do")
        }

        // 10. `CloudSync --delete`: never the top, a top-level folder, or . / ..
        ok(Config.deletablePath("/").path == nil && Config.deletablePath("").path == nil, "--delete: not /")
        ok(Config.deletablePath("/Photos").path == nil && Config.deletablePath("Photos/").path == nil, "--delete: not a top-level folder")
        ok(Config.deletablePath("/notes.txt").refused?.contains("top-level item") == true, "--delete: a top-level file is not called a folder")
        ok(Config.deletablePath("/a/../Photos").path == nil && Config.deletablePath("/a/./b").path == nil, "--delete: no . or ..")
        ok(Config.deletablePath("Photos//2024/").path == "/Photos/2024", "--delete: a deeper path, normalized")

        // 9. Slow start after server trouble: a burst all asking at the start is let in at the growing rate.
        var next = 0.0, waits: [Double] = []
        for _ in 0..<500 {
            guard let t = SlowStart.turn(now: 1000, rampFrom: 1000, nextSlot: next) else { break }
            waits.append(t.wait); next = t.nextSlot
        }
        ok(waits.count == 500 && abs(waits[1] - 0.5) < 1e-9 && zip(waits, waits.dropFirst()).allSatisfy { $0 <= $1 },
           "slow start: 2 a second at first, in order")
        ok((waits.last ?? 999) <= SlowStart.freeAfter + 1e-9 && SlowStart.freeAfter < 44,
           "slow start: a burst of 500 waits at most until the ramp ends (\(Int(waits.last ?? -1)) s, not 250 s)")
        let mid = SlowStart.turn(now: 1020, rampFrom: 1000, nextSlot: 0)
        ok(mid.map { $0.wait == 0 && abs($0.nextSlot - 1020.125) < 1e-9 } == true, "slow start: 8 a second after 20 s")
        ok(SlowStart.turn(now: 1000 + SlowStart.freeAfter, rampFrom: 1000, nextSlot: 1100) == nil, "slow start: over at 40 a second")

        // 10. Sign-in: no answer from the server must never look like another account (that wipes folder and database).
        func v(_ u: String, _ id: String, _ typed: String, _ server: String?) -> AccountChange.Verdict {
            AccountChange.resolve(oldUser: u, oldID: id, typed: typed, serverID: server)
        }
        ok(v("anna@example.com", "anna", "anna@example.com", nil) == .use(id: "anna"), "sign-in offline, same login: keeps the user ID")
        ok(v("anna@example.com", "anna", "Anna@Example.com", nil) == .use(id: "anna"), "sign-in offline, same login in other case: keeps the user ID")
        ok(v("anna@example.com", "anna", "bob", nil) == .refuse, "sign-in offline, another login: refused, nothing changed")
        ok(v("", "", "bob", nil) == .use(id: "bob"), "sign-in offline, first sign-in: the typed name")
        ok(v("anna@example.com", "anna", "anna@example.com", "anna") == .use(id: "anna"), "sign-in online: the server's ID")
        ok(!AccountChange.isSwitch(oldUser: "anna@example.com", oldID: "anna", newID: "ANNA"), "same account, other case: not a switch")
        ok(AccountChange.isSwitch(oldUser: "anna", oldID: "anna", newID: "bob"), "another ID: a switch")
        ok(!AccountChange.isSwitch(oldUser: "", oldID: "", newID: "bob"), "first sign-in: not a switch")
        // A sign-in saved offline is checked once the server answers: a guessed ID (the typed login name) is put
        // right; an ID the server gave before that is another one now is another account.
        ok(AccountChange.confirm(storedID: "anna", guessed: true, serverID: "anna") == .confirmed, "saved offline: the guess was right")
        ok(AccountChange.confirm(storedID: "anna@example.com", guessed: true, serverID: "anna") == .correct(id: "anna"),
           "saved offline with an e-mail login: the server's user ID replaces the guess")
        ok(AccountChange.confirm(storedID: "Anna", guessed: false, serverID: "anna") == .correct(id: "anna"), "saved offline: other letter case is put right, no switch")
        ok(AccountChange.confirm(storedID: "anna", guessed: false, serverID: "bob") == .otherAccount(id: "bob"), "saved offline, the kept ID is another account now: a switch")

        // 11. "Blocked Files…": a pattern for every name is refused, the usual ones are not.
        ok(["*", "**", "/*", "?*"].allSatisfy(Blocklist.blocksEverything), "block list: *, **, /*, ?* match everything")
        ok(!["node_modules", "*.mp4", "Projects/**/dist", ".Trash*", "~$*", "?"].contains(where: Blocklist.blocksEverything), "block list: usual patterns are fine")

        // 11a. Sharing: "Can edit" switches the edit bits only; a re-share right set in Nextcloud stays.
        ok(SharePermission.new(edit: false, isDir: true) == 1 && SharePermission.new(edit: true, isDir: false) == 3
           && SharePermission.new(edit: true, isDir: true) == 15, "share: new shares get 1, 3 or 15")
        ok(SharePermission.switched(edit: true, isDir: true, from: 17) == 31, "share: edit on keeps re-share (17 -> 31)")
        ok(SharePermission.switched(edit: false, isDir: true, from: 31) == 17, "share: edit off keeps re-share (31 -> 17)")
        ok(SharePermission.switched(edit: true, isDir: false, from: 17) == 19 && SharePermission.switched(edit: false, isDir: false, from: 19) == 17,
           "share: a file gets update only (17 <-> 19)")
        ok(SharePermission.switched(edit: true, isDir: true, from: 1) == 15 && SharePermission.switched(edit: false, isDir: true, from: 15) == 1,
           "share: plain shares as before (1 <-> 15)")
        // Errors shown to the user say what happened, not "DAVError error 3".
        ok((DAVError.forbidden as Error).localizedDescription == "Permission denied"
           && (DAVError.http(507) as Error).localizedDescription == "HTTP 507", "errors: localizedDescription is the readable text")

        // 11b. blocklist.txt: only a missing file means the defaults. A byte that is not UTF-8, or a byte order mark,
        // must not drop the user's own lines (their items were then uploaded, and the editor saved the defaults).
        do {
            let f = dir.appendingPathComponent("blocklist.txt")
            ok(Blocklist.read(f) == Blocklist.defaults, "block list file missing: the defaults")
            var mine = Data([0xEF, 0xBB, 0xBF]); mine.append(Data("private\n# Gr".utf8)); mine.append(Data([0xFC, 0xDF]))
            mine.append(Data("e\n  *.raw  \n\n".utf8))
            try mine.write(to: f)
            let got = Blocklist.read(f) ?? []
            ok(got.count == 3 && got.first == "private" && got.last == "*.raw", "block list with a byte order mark and a non-UTF-8 byte: the lines are read (\(got))")
            let b = Blocklist(patterns: got)
            ok(b.isBlocked("a/private/x.txt", isDirectory: false) && b.isBlocked("p.RAW", isDirectory: false)
               && !b.isBlocked("x/node_modules", isDirectory: true), "that list applies, not the defaults")
            ok(Blocklist.read(dir) == nil, "block list there but not readable (a folder): nil, not the defaults")
            // The same name in both Unicode forms: typed composed in the list, decomposed from a drive or a server.
            let u = Blocklist(patterns: ["Caf\u{e9}", "Projets/\u{e9}t\u{e9}/*.tmp2"])
            ok(u.isBlocked("x/Cafe\u{301}/menu.txt", isDirectory: false) && u.isBlocked("Projets/e\u{301}te\u{301}/a.tmp2", isDirectory: false)
               && u.isBlocked("Cafe\u{301}", isDirectory: true, parentBlocked: false), "block list: composed and decomposed names are the same name")
            ok(Blocklist(patterns: ["Cafe\u{301}"]).isBlocked("Caf\u{e9}", isDirectory: true), "block list: a decomposed pattern matches too")
        } catch { ok(false, "block list file: \(error)") }

        // 12. Server check gap and "Sync Now": a plain signal inside the gap is skipped, Sync Now is not.
        let t0 = 10_000.0
        ok(!PollGate.mayPoll(now: t0 + 5, last: t0, gap: 10, minGap: 10, more: false, force: false, asked: 0), "poll: 5 s after the last check: skipped")
        ok(PollGate.mayPoll(now: t0 + 11, last: t0, gap: 10, minGap: 10, more: false, force: false, asked: 0), "poll: after the gap: runs")
        ok(!PollGate.mayPoll(now: t0 + 30, last: t0, gap: 90, minGap: 10, more: false, force: false, asked: 0), "poll: uploads busy, 30 s: skipped")
        ok(PollGate.mayPoll(now: t0 + 30, last: t0, gap: 90, minGap: 10, more: false, force: false, asked: t0 + 29), "poll: Sync Now beats the 90 s gap")
        ok(!PollGate.mayPoll(now: t0 + 30, last: t0 + 29.5, gap: 90, minGap: 10, more: false, force: false, asked: t0 + 29), "poll: Sync Now already served by a later check")
        ok(!PollGate.mayPoll(now: t0 + 500, last: t0 + 450, gap: 90, minGap: 10, more: false, force: false, asked: t0 + 100), "poll: an old Sync Now (over 2 min) is no request")
        ok(PollGate.mayPoll(now: t0 + 1, last: t0, gap: 10, minGap: 10, more: true, force: false, asked: 0), "poll: more folders to list: goes on at once")
        ok(!PollGate.mayPoll(now: t0 + 1, last: t0, gap: 90, minGap: 10, more: true, force: false, asked: 0), "poll: more folders, but uploads busy: waits")
        ok(PollGate.mayPoll(now: t0 + 1, last: t0, gap: 90, minGap: 10, more: false, force: true, asked: 0), "poll: Sync Now during a check: one more at once")

        // 13. The working set's first listing pages by row, not by count: items that go away while macOS pages must
        // not hide others (with LIMIT/OFFSET the 3 deleted below made the next page skip 3 items for good).
        if let p = try? Store(url: dir.appendingPathComponent("page.sqlite")) {
            func add(_ id: String, missing: Bool = false) {
                p.upsert(ItemRecord(id: id, parent: Store.rootID, name: id, isDir: false, etag: "e", size: 1, mtime: 0, perms: "",
                                    listedEtag: nil, pinned: false, missing: missing, seq: 1, touched: 0))
            }
            p.upsert(ItemRecord(id: Store.rootID, parent: nil, name: "root", isDir: true, etag: "", size: 0, mtime: 0, perms: "",
                                listedEtag: nil, pinned: false, missing: false, seq: 0, touched: 0))
            for i in 0..<25 { add("i\(i)", missing: i == 17) }
            var seen: [String] = []
            var page = try? p.itemsPage(token: nil, limit: 10)
            seen += page?.items.map(\.id) ?? []
            for id in ["i1", "i4", "i8"] { p.deleteSubtree(id, tombstone: true, seq: p.nextSeq()) }
            add("late")                                             // arrives while macOS pages: on a later page
            var rounds = 0
            while let next = page?.next, rounds < 10 {
                page = try? p.itemsPage(token: next, limit: 10)
                seen += page?.items.map(\.id) ?? []
                rounds += 1
            }
            let want = Set((0..<25).filter { $0 != 17 }.map { "i\($0)" } + ["late"])
            ok(Set(seen) == want && seen.count == want.count,
               "working set pages: every item once though 3 were deleted in between (\(seen.count) of \(want.count), missing \(want.subtracting(seen).sorted()))")
            ok(!seen.contains(Store.rootID) && !seen.contains("i17"), "working set pages: no root, no missing item")
            // A page token from before the change (a count): goes on after that many of the items there are now.
            let old = try? p.itemsPage(token: Data("10".utf8), limit: 100)
            let all = (try? p.itemsPage(token: nil, limit: 100))?.items.map(\.id) ?? []
            ok(old?.items.map(\.id) == Array(all.dropFirst(10)) && old?.next == nil && all.count == 22, "working set pages: an old count token still works")
            ok((try? p.itemsPage(token: Data("9999".utf8), limit: 10))?.items.isEmpty == true, "working set pages: a count past the end: nothing left")
            // A database that cannot be read is an error, never an empty page that ends the listing.
            try? p.db.exec("DROP TABLE items")
            ok((try? p.itemsPage(token: nil, limit: 10)) == nil, "working set pages: a failed read throws")
        } else { ok(false, "paging database") }

        // 14. A folder deletion never takes along what a server check recorded but macOS was not handed yet.
        if let u = try? Store(url: dir.appendingPathComponent("unseen.sqlite")) {
            func ent(_ id: String, dir: Bool = false, etag: String = "e1") -> DAVEntry {
                DAVEntry(path: "/x/F/" + id, fileID: id, etag: etag, isDirectory: dir, size: 1, mtime: 0, permissions: "RGDNVW")
            }
            func rec(_ e: DAVEntry, parent: String, local: Bool) -> ItemRecord {
                let r = Store.record(for: e, parentID: parent, old: u.item(e.fileID), local: local, listed: nil, seq: u.nextSeq())
                u.upsert(r)
                return r
            }
            let folder = DAVEntry(path: "/x/F", fileID: "F", etag: "f1", isDirectory: true, size: 0, mtime: 0, permissions: "RGDNVCK")
            _ = rec(folder, parent: Store.rootID, local: true)
            let own = rec(ent("own"), parent: "F", local: true)                 // this Mac uploaded it
            ok(own.unseen == 0 && u.knowsAll([folder, ent("own")], below: "F"), "folder delete: this Mac's own new file goes with it")
            // Another device's file, recorded by a server check: known here, same ETag, but macOS has not got it.
            let theirs = rec(ent("theirs"), parent: "F", local: false)
            ok(theirs.unseen == theirs.seq && theirs.unseen != 0, "a new server item is marked unseen")
            let refusal = u.unknownBelow([folder, ent("own"), ent("theirs")], folderID: "F")
            ok(refusal?.contains("not shown on this Mac yet") == true, "folder delete: refused while macOS has not been handed the new file (\(refusal ?? "nil"))")
            // A later version came in before macOS asked: handing over the older record does not clear the mark.
            let newer = rec(ent("theirs", etag: "e2"), parent: "F", local: false)
            u.markShown([theirs])
            ok(u.item("theirs")?.unseen == newer.unseen && !u.knowsAll([folder, ent("theirs", etag: "e2")], below: "F"),
               "handing macOS an older record keeps the mark of the newer version")
            u.markShown([newer])
            ok(u.item("theirs")?.unseen == 0 && u.knowsAll([folder, ent("own"), ent("theirs", etag: "e2")], below: "F"),
               "folder delete: goes ahead once macOS was handed it")
            // A mark that was never cleared (the write failed, macOS dropped the answer) must not refuse for good:
            // the refusal gives the item a new change number, so the next answer to macOS carries it again.
            let stuck = rec(ent("stuck"), parent: "F", local: false)
            ok(u.resendUnseen(below: "F") == 1, "a refused deletion sends the unseen items to macOS again")
            let again = ((try? u.changesPage(afterSeq: stuck.seq, afterID: nil, upTo: u.currentSeq, parent: nil, limit: 10))?.updated ?? [])
            ok(again.map(\.id) == ["stuck"] && again.first?.unseen == again.first?.seq, "the unseen item is in the next changes page")
            u.markShown(again)
            ok(u.item("stuck")?.unseen == 0 && u.resendUnseen(below: "F") == 0, "and its mark is cleared by that page")
            // Paths below a folder (folder zips): the path column follows the record's columns, however many there are.
            ok(Set(u.tree(of: "F").map(\.rel)) == ["F/own", "F/theirs", "F/stuck"], "tree(of:): paths (\(u.tree(of: "F").map(\.rel).sorted()))")
            // A known file's new version from the server, and a folder whose ETag alone moved.
            let changed = rec(ent("own", etag: "e9"), parent: "F", local: false)
            ok(changed.unseen == changed.seq, "another device's new version of a known file is unseen")
            ok(rec(ent("own", etag: "e9"), parent: "F", local: false).unseen == changed.unseen, "the same version listed again keeps its mark")
            ok(rec(ent("own", etag: "e10"), parent: "F", local: true).unseen == 0, "this Mac's own edit clears it")
            let sub = rec(ent("S", dir: true, etag: "s1"), parent: "F", local: true)
            ok(rec(ent("S", dir: true, etag: "s2"), parent: "F", local: false).unseen == 0 && sub.unseen == 0, "a folder's ETag alone is no unseen change")
            _ = rec(DAVEntry(path: "/x/z", fileID: "z", etag: "e1", isDirectory: false, size: 1, mtime: 0, permissions: ""), parent: Store.rootID, local: true)
            ok(rec(ent("z"), parent: "F", local: false).unseen != 0, "an item another device moved into the folder is unseen")
            // An item that was missing and is back with other bytes.
            u.markShown([u.item("z")!]); u.markMissing("z")
            try? u.restoreMissing("z", from: ent("z", etag: "e7"))
            ok(u.item("z").map { $0.unseen == $0.seq && $0.unseen != 0 && !$0.missing } == true, "back from missing with a new version: unseen")
            u.markShown([u.item("z")!]); u.markMissing("z")
            try? u.restoreMissing("z", from: ent("z", etag: "e7"))
            ok(u.item("z")?.unseen == 0, "back from missing unchanged: not unseen")
            // What only this Mac knows survives a new record from the server: pinned, "Keep Only in Cloud", on disk.
            try? u.setKeep(["S"], pinned: false)
            var kept = u.item("S")!; kept.materialized = true; u.upsert(kept)
            let after = rec(ent("S", dir: true, etag: "s3"), parent: "F", local: true)
            ok(after.lazy && !after.pinned && after.materialized, "\"Keep Only in Cloud\" survives a rename or an edit of the item")
            try? u.setKeep(["S"], pinned: true)
            ok(rec(ent("S", dir: true, etag: "s4"), parent: "F", local: false).pinned, "\"Always Keep on This Mac\" survives too")
        } else { ok(false, "unseen database") }

        // 15. A database from an older version gains the new columns and keeps its rows.
        do {
            let url = dir.appendingPathComponent("schema-4.4.sqlite")
            do {
                let raw = try SQLite(url: url)
                try raw.exec("""
                    CREATE TABLE items (id TEXT PRIMARY KEY, parent TEXT, name TEXT NOT NULL, isdir INTEGER NOT NULL,
                      etag TEXT NOT NULL DEFAULT '', size INTEGER NOT NULL DEFAULT 0, mtime REAL NOT NULL DEFAULT 0,
                      perms TEXT NOT NULL DEFAULT '', listed_etag TEXT, pinned INTEGER NOT NULL DEFAULT 0,
                      missing INTEGER NOT NULL DEFAULT 0, seq INTEGER NOT NULL DEFAULT 0, touched REAL NOT NULL DEFAULT 0);
                    INSERT INTO items(id, parent, name, isdir, etag, pinned, seq) VALUES ('old1', 'root', 'kept.txt', 0, 'e5', 1, 7);
                    """)
            }
            let m = try Store(url: url)
            let r = m.item("old1")
            ok(r?.name == "kept.txt" && r?.etag == "e5" && r?.pinned == true && r?.seq == 7 && r?.unseen == 0 && r?.lazy == false,
               "an old database: rows kept, new columns at their defaults")
            var w = r!; w.cameFromServer(); m.upsert(w)
            ok(m.item("old1")?.unseen == 7, "an old database: the new column is written")
            ok((try? Store(url: url))?.item("old1")?.unseen == 7, "an old database: opened a second time, nothing lost")
        } catch { ok(false, "old database: \(error)") }

        // 16. A database that can't be read is not a database without the item. `item` answers nil for both (macOS
        // was told "no such item" and removed its copy); `itemChecked`, which the extension's answers use, throws.
        if let c = try? Store(url: dir.appendingPathComponent("unreadable.sqlite")) {
            c.upsert(ItemRecord(id: "A", parent: Store.rootID, name: "a.txt", isDir: false, etag: "e1", size: 1, mtime: 0,
                                perms: "", listedEtag: nil, pinned: false, missing: false, seq: 1, touched: 0))
            do {
                ok(try c.itemChecked("A")?.name == "a.txt", "a checked lookup finds the item")
                ok(try c.itemChecked("nope") == nil, "a checked lookup of an unknown item is nil, not an error")
            } catch { ok(false, "checked lookup: \(error)") }
            ok((try? c.childrenChecked(of: Store.rootID))?.map(\.id) == ["A"], "a checked folder content lists the item")
            try? c.db.exec("ALTER TABLE items RENAME TO items_away")     // stands in for a read that fails
            ok(c.item("A") == nil && c.children(of: Store.rootID).isEmpty, "the plain reads can't tell a failed read from nothing there")
            var threw = false
            do { _ = try c.itemChecked("A") } catch { threw = true }
            ok(threw, "a checked lookup throws when the database can't be read")
            threw = false
            do { _ = try c.changesPage(afterSeq: 0, afterID: nil, upTo: 9, parent: nil, limit: 10) } catch { threw = true }
            ok(threw, "a page of changes throws too: never \"no changes\" with the anchor moved on")
            threw = false
            do { _ = try c.childrenChecked(of: Store.rootID) } catch { threw = true }
            ok(threw, "a checked folder content throws too: never \"the folder is empty\"")
        } else { ok(false, "unreadable database") }

        // 17. A write that fails is not dropped where it decides something. The store's writes ignore errors
        // (`try?`); until 4.5.17 a transaction with one failed statement was committed with the rest.
        if let w = try? Store(url: dir.appendingPathComponent("writes.sqlite")) {
            func put(_ id: String, parent: String = Store.rootID, dir: Bool = false, missing: Bool = false) {
                w.upsert(ItemRecord(id: id, parent: parent, name: id, isDir: dir, etag: "e1", size: 1, mtime: 0, perms: "",
                                    listedEtag: nil, pinned: false, missing: missing, seq: 1, touched: 0))
            }
            func threw(_ f: () throws -> Void) -> Bool { do { try f(); return false } catch { return true } }
            /// A write to `table` fails from now on (stands in for a full disk or an I/O error); `heal` ends it.
            func fail(_ table: String, _ event: String) { try? w.db.exec("CREATE TRIGGER inject BEFORE \(event) ON \(table) BEGIN SELECT RAISE(ABORT, 'injected'); END") }
            func heal() { try? w.db.exec("DROP TRIGGER inject") }
            put("D", dir: true); put("f1", parent: "D"); put("f2", parent: "D"); put("gone", missing: true)
            _ = w.nextSeq(); _ = w.nextSeq()
            let seq0 = w.currentSeq
            // (a) A folder deleted from the database whose tombstones can't be written: macOS would never hear of
            // the deletion. The whole transaction is undone and the caller gets the error (the deletion is asked again).
            fail("tombstones", "INSERT")
            let t1 = threw { try w.db.tx { w.deleteSubtree("D", tombstone: true, seq: w.nextSeq()) } }
            ok(t1, "a transaction with a failed write throws, also when the write's own error was ignored")
            ok(w.item("D") != nil && w.item("f1") != nil && w.item("f2") != nil && w.currentSeq == seq0,
               "and nothing of it is kept: the items are still there, the change number is not used")
            // After the first failure nothing else of the transaction runs (SQLite may have ended it by itself).
            var ran = false
            _ = threw { try w.db.tx {
                w.deleteSubtree("f1", tombstone: true, seq: 99)
                ran = (try? w.db.rows("SELECT 1")) != nil
                w.setMeta("after_failure", "written")
            } }
            ok(!ran && w.meta("after_failure") == nil, "after a failed statement the transaction runs nothing more")
            heal()
            ok(!threw { try w.db.tx { w.deleteSubtree("D", tombstone: true, seq: w.nextSeq()) } }
               && w.item("D") == nil && w.item("f1") == nil && w.tombstoneTime("f2") != nil && w.currentSeq == seq0 + 1,
               "with the write working again the same deletion goes through, tombstones and all")
            // A transaction inside another joins it: the failure undoes both.
            put("n1")
            fail("tombstones", "INSERT")
            let t2 = threw { try w.db.tx { w.setMeta("outer", "1"); try? w.db.tx { w.deleteSubtree("n1", tombstone: true, seq: 7) } } }
            heal()
            ok(t2 && w.meta("outer") == nil && w.item("n1") != nil, "a failure in a joined transaction undoes the outer one too")
            // (b) An item still on the server that can't be marked so stays "missing", and the caller is told
            // (it must not go on and delete it as gone).
            let back = DAVEntry(path: "/x/gone", fileID: "gone", etag: "e2", isDirectory: false, size: 1, mtime: 0, permissions: "")
            fail("items", "UPDATE")
            ok(threw { try w.restoreMissing("gone", from: back) } && w.item("gone")?.missing == true,
               "an item that could not be restored from \"missing\" is reported, not dropped")
            // (c) Finder's "Always Keep on This Mac" that can't be written is an error, not a silent nothing.
            ok(threw { try w.setKeep(["n1"], pinned: true) } && w.item("n1")?.pinned == false, "a keep that could not be written throws")
            heal()
            ok(!threw { try w.restoreMissing("gone", from: back) } && w.item("gone")?.missing == false
               && !threw { try w.setKeep(["n1"], pinned: true) } && w.item("n1")?.pinned == true, "both work once the database can be written")
            // (d) Old tombstones and the floor that expires old anchors go together or not at all.
            try? w.db.run("INSERT OR REPLACE INTO tombstones(id, parent, seq, at) VALUES ('old', 'root', ?, 0)", [w.currentSeq])
            let floor0 = w.tombFloor
            fail("meta", "UPDATE")
            w.pruneTombstones()
            heal()
            ok(w.tombstoneTime("old") != nil && w.tombFloor == floor0, "old tombstones stay while the floor can't be written")
            w.pruneTombstones()
            ok(w.tombstoneTime("old") == nil && w.tombFloor == w.currentSeq, "and go with it when it can")
            // (e) The change number: a failed write leaves it as it is (never back to 1), a failed read fails the transaction.
            let seq1 = w.currentSeq
            fail("meta", "UPDATE")
            ok(w.nextSeq() == seq1 && w.currentSeq == seq1, "a change number that can't be written is not handed out")
            heal()
            ok(w.nextSeq() == seq1 + 1, "the next one follows the last one written")
            // (f) A path that can't be read is an error; a broken chain of folders is nil without one.
            put("orphan", parent: "nowhere")
            ok((try? w.relPathChecked(of: "n1")) == "n1" && (try? w.relPathChecked(of: "orphan")) == .some(nil)
               && !threw { _ = try w.relPathChecked(of: "orphan") }, "a checked path: found, and nil for a broken chain")
            try? w.db.exec("ALTER TABLE meta RENAME TO meta_away")
            ok(threw { try w.db.tx { put("x1"); _ = w.nextSeq() } }, "a change number that can't be read fails the transaction")
            try? w.db.exec("ALTER TABLE meta_away RENAME TO meta")
            ok(w.item("x1") == nil && w.currentSeq == seq1 + 1, "and the number is where it was")
            try? w.db.exec("ALTER TABLE items RENAME TO items_away")
            ok(w.relPath(of: "n1") == nil && threw { _ = try w.relPathChecked(of: "n1") }, "a checked path throws when the database can't be read")
        } else { ok(false, "writes database") }

        // 18. Nothing is replaced or deleted on the server without the version it was made from.
        ok(Store.knownETag(base: Data("v1".utf8), recorded: "v2", unseen: true) == "v1", "guard: the version macOS names")
        ok(Store.knownETag(base: first, recorded: "v2", unseen: false) == "v2", "guard: no base version: the one on record")
        ok(Store.knownETag(base: first, recorded: "v2", unseen: true) == nil && Store.knownETag(base: Data(), recorded: "v2", unseen: true) == nil,
           "guard: no base version, and the one on record is another device's not shown here yet: none")
        ok(Store.knownETag(base: Data(), recorded: "", unseen: false) == nil, "guard: no ETag at all: none (never a request without If-Match)")

        // 19. A rename goes out only for the very item: names can have been swapped on another device.
        ok(Store.movePlace("A", atOld: "A", atNew: "B") == .here, "move: the item is at its old path")
        ok(Store.movePlace("A", atOld: nil, atNew: "A") == .landed && Store.movePlace("A", atOld: "B", atNew: "A") == .landed,
           "move: an earlier try got through (also when the old name is taken again)")
        ok(Store.movePlace("A", atOld: "B", atNew: nil) == .elsewhere && Store.movePlace("A", atOld: nil, atNew: nil) == .elsewhere
           && Store.movePlace("A", atOld: "B", atNew: "C") == .elsewhere, "move: another item has the old name, or nothing: not moved")

        // 20. A listing or a last look at a folder counts only for that folder.
        let mine = at("F", "F", dir: true, etag: "t1")
        ok(Store.isListing(of: "F", me: mine) && !Store.isListing(of: "F", me: at("F", "G", dir: true)) && !Store.isListing(of: "F", me: nil),
           "listing: another folder with the same name is not this one")
        ok(Store.isListing(of: Store.rootID, me: at("", "77", dir: true)), "listing: the root is known by its place")
        func same(_ e: DAVEntry) -> Bool { Store.isUnchanged(e, id: mine.fileID, etag: mine.etag) }
        ok(same(mine), "folder delete: nothing changed since the look")
        ok(!same(at("F", "F", dir: true, etag: "t2")) && !same(at("F", "G", dir: true, etag: "t1")) && !same(at("F", "F", etag: "t1")), "folder delete: a change inside, another folder or a file: looked at again")
        let bl = Blocklist(patterns: ["node_modules", "/r/top"])
        ok(Store.blockedBelow([mine, at("F/a", "a"), at("F/node_modules", "n", dir: true)], folderID: "F", root: "", blocklist: bl) == "/r/F/node_modules",
           "folder delete: a blocked item in it is found")
        ok(Store.blockedBelow([mine, at("F/a", "a")], folderID: "F", root: "/r", blocklist: bl) == nil
           && Store.blockedBelow([mine, at("r/top", "t")], folderID: "F", root: "/r", blocklist: bl) == "/r/r/top",
           "folder delete: paths count from the sync root")
        let withJunk = [mine, at("F/.DS_Store", "d"), at("F/x/._a", "u"), at("F/node_modules", "n", dir: true), at("F/Thumbs.db", "t")]
        ok(Store.withoutJunk(withJunk).map(\.fileID) == ["F", "n"], "folder delete: .DS_Store and the like do not count, a blocked folder does")

        // An item the server names but can't describe (no file ID) is left out of listings; it must refuse a deletion.
        let xml = Data("""
            <d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
            <d:response><d:href>/p/r/F/</d:href><d:propstat><d:prop><oc:fileid>F</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
            <d:response><d:href>/p/r/F/broken</d:href><d:status>HTTP/1.1 403 Forbidden</d:status></d:response>
            </d:multistatus>
            """.utf8)
        ok((try? PropfindParser.parse(xml, prefix: "/p"))?.map(\.path) == ["/r/F"], "listing: an item without a file ID is left out")
        let unclear = (try? PropfindParser.parse(xml, prefix: "/p", keepUnclear: true)) ?? []
        ok(unclear.count == 2 && s.unknownBelow(unclear, folderID: "F") == "/r/F/broken", "folder delete: and refuses the deletion")

        // 21. A move out of a folder that the server has not taken holds back the folder's deletion.
        if let v = try? Store(url: dir.appendingPathComponent("moves.sqlite")) {
            func put(_ id: String, _ parent: String, dir: Bool = false) {
                v.upsert(ItemRecord(id: id, parent: parent, name: id, isDir: dir, etag: "e", size: 1, mtime: 0, perms: "",
                                    listedEtag: dir ? "e" : nil, pinned: false, missing: false, seq: 1, touched: 0))
            }
            v.upsert(ItemRecord(id: Store.rootID, parent: nil, name: "", isDir: true, etag: "e", size: 0, mtime: 0, perms: "",
                                listedEtag: "e", pinned: false, missing: false, seq: 0, touched: 0))
            put("F", Store.rootID, dir: true); put("S", "F", dir: true); put("a", "S"); put("G", Store.rootID, dir: true)
            func out(_ f: String) -> String? { ((try? v.movingOut(of: f)) ?? nil)?.id }
            try? v.noteMove("a", to: "G", now: 1000)
            ok(out("F") == "a" && out("S") == "a" && out("G") == nil, "moves: found from every folder it leaves")
            try? v.noteMove("a", to: Store.rootID, now: 5000)
            ok(((try? v.movingOut(of: "F")) ?? nil)?.at == 1000, "moves: the time is that of the first try, and an old note still counts")
            try? v.noteMove("a", to: "F", now: 5000)
            ok(out("F") == nil && out("S") == "a", "moves: a move inside the folder does not count for it")
            v.markMissing("a")
            let moved = try? v.recordMove("a", name: "b", parent: "G", last: v.item("a")!)
            ok(moved?.name == "b" && v.item("a")?.parent == "G" && v.item("a")?.missing == false && out("S") == nil,
               "moves: done: at its new place, not missing, no note")
            // A check deleted the folder while its MOVE was on the way: it is back, and is listed again.
            let last = v.item("S")!
            v.deleteSubtree("S", tombstone: true, seq: v.nextSeq())
            _ = try? v.recordMove("S", name: "S", parent: "G", last: last)
            ok(v.item("S")?.parent == "G" && v.tombstoneTime("S") == nil && v.dirtyFolders().contains { $0.id == "S" },
               "moves: a folder a check had taken for gone is back and listed again")
            ok(v.isInside("S", folderID: "G") && v.isInside("G", folderID: "G") && !v.isInside("G", folderID: "S"),
               "moves: a folder is not moved into itself")
            // Nothing at the path is not "deleted": the folder is listed again.
            ok(!v.dirtyFolders().contains { $0.id == "G" }, "relist: G is up to date")
            v.relistFolder(of: "S")
            ok(v.dirtyFolders().contains { $0.id == "G" }, "relist: and is listed at the next check")
            v.relistFolder(of: "G")
            ok(v.dirtyFolders().contains { $0.id == Store.rootID }, "relist: the root too")
            v.noteUnblocked("G"); v.noteUnblocked("G")
            ok(v.unblockedIDs() == ["G"], "taken off the block list: noted once")
            v.forgetSubtree("G")
            ok(v.item("G") == nil && v.item("S") == nil && v.tombstoneTime("G") == nil, "and forgotten without a deletion for macOS")
            v.clearUnblocked()
            ok(v.unblockedIDs().isEmpty, "until the next whole check")
        } else { ok(false, "moves database") }

        // 22. A block list that can't be read at the start of a process is the last one read, not the defaults.
        ok(Blocklist.atStart(read: nil, last: ["mine"]) == ["mine"] && Blocklist.atStart(read: ["now"], last: ["mine"]) == ["now"]
           && Blocklist.atStart(read: nil, last: nil) == Blocklist.defaults, "block list at the start")
        return bad == 0 ? 0 : 1
    }
}

/// The rules that the Mac and the Windows app agreed on (Shared/AgreedRules.swift), on scratch files only.
enum AgreeTests {
    /// `patterns`: tools/block-patterns.tsv, the table that the Windows app is tested with too.
    static func run(patterns: String?) -> Int32 {
        var bad: Int32 = 0
        func ok(_ cond: Bool, _ what: String) {
            print((cond ? "ok   " : "FAIL ") + what)
            if !cond { bad += 1 }
        }
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cloudsync-agree-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        guard let s = try? Store(url: dir.appendingPathComponent("t.sqlite")) else { ok(false, "scratch database"); return 1 }
        func put(_ id: String, _ parent: String, _ name: String? = nil, dir: Bool = false, missing: Bool = false, onMac: Bool = true) {
            s.upsert(ItemRecord(id: id, parent: parent, name: name ?? id, isDir: dir, etag: "e", size: 10, mtime: 1000, perms: "",
                                listedEtag: dir ? "e" : nil, pinned: false, missing: missing, seq: s.nextSeq(), touched: 0, materialized: onMac))
        }
        func at(_ path: String, _ id: String, dir: Bool = false, etag: String = "e", size: Int64 = 10, mtime: Double = 1000) -> DAVEntry {
            DAVEntry(path: "/" + path, fileID: id, etag: etag, isDirectory: dir, size: size, mtime: mtime, permissions: "RGDNVW")
        }
        s.upsert(ItemRecord(id: Store.rootID, parent: nil, name: "", isDir: true, etag: "e", size: 0, mtime: 0, perms: "",
                            listedEtag: "e", pinned: false, missing: false, seq: 0, touched: 0))

        // 1, 2. Renamed to a blocked name: the deletion that macOS sends then is not the user's.
        put("F", Store.rootID, dir: true); put("R", "F", "release", dir: true); put("r1", "R"); put("k", "F")
        ok((try? s.isLeft("R")) == false, "blocked rename: nothing noted, a deletion is the user's")
        ok((try? s.noteLeft("R")) == true && (try? s.noteLeft("R")) == false, "blocked rename: noted once, told once")
        ok((try? s.isLeft("R")) == true && (try? s.isLeft("r1")) == true && (try? s.isLeft("k")) == false && (try? s.isLeft("F")) == false,
           "blocked rename: the item and what is in it stay on the server, nothing else")
        let seq0 = s.currentSeq
        try? s.dropLeft("R")
        ok(s.item("R") == nil && s.item("r1") == nil && s.tombstoneTime("R") == nil && s.currentSeq == seq0,
           "blocked rename: forgotten without a deletion for macOS")
        ok(s.dirtyFolders().contains { $0.id == "F" } && (try? s.isLeft("R")) == false, "blocked rename: its folder is listed again, so the server's copy comes back")
        // The deletion comes again (its answer was lost), after a check recorded the server's copy with the same ID.
        var back = ItemRecord(id: "R", parent: "F", name: "release", isDir: true, etag: "e", size: 0, mtime: 0, perms: "", listedEtag: "e",
                              pinned: false, missing: false, seq: s.nextSeq(), touched: 0)
        back.cameFromServer()
        s.upsert(back); put("r1", "R")
        ok((try? s.isLeft("R")) == true && (try? s.isLeft("r1")) == true, "blocked rename: a deletion sent twice does not reach the server's copy")
        s.markShown([back])
        ok((try? s.isLeft("R")) == false && (try? s.isLeft("r1")) == false, "blocked rename: once macOS has that copy, a deletion is the user's again")
        ok((try? s.leftThere())?.isEmpty == true && (try? s.noteLeft("R")) == true && (try? s.leftThere()) == ["R"], "blocked rename: and it can be renamed so again")
        try? s.forgetLeft("R")
        put("C", "F", dir: true); put("c1", "C", onMac: false)
        ok(!s.isAllHere(s.item("C")!) && !s.isAllHere(s.item("c1")!) && s.isAllHere(s.item("k")!), "blocked rename: what is not all on this Mac is known")
        s.setMaterialized(["c1"], true)
        ok(s.isAllHere(s.item("C")!), "blocked rename: a folder with all of its files here")
        try? s.db.exec("ALTER TABLE left_there RENAME TO left_away")
        ok((try? s.isLeft("k")) == nil, "blocked rename: a database that can't be read is an error, never a deletion")
        try? s.db.exec("ALTER TABLE left_away RENAME TO left_there")

        // 3. The server lost much at once.
        func gone(_ n: Int, in folder: String = "") -> [Removal] { (0..<n).map { Removal(id: "g\($0)", path: joinPath(folder, "g\($0)"), top: true) } }
        func check(_ l: [Removal], known: Int = 2000, before: Int = 0, empty: Bool = false, emptied: [String] = [], waiting: Bool = false,
                   approved: String? = nil) -> RemovalCheck {
            RemovalCheck.decide(l, known: known, before: before, serverEmpty: empty, emptied: emptied, waiting: waiting, approved: approved)
        }
        func holds(_ c: RemovalCheck) -> Bool { if case .hold = c { return true }; return false }
        ok([0, 4999, 5000, 5010, 20000, 50000, 900000].map(RemovalCheck.limit) == [500, 500, 500, 501, 2000, 5000, 5000], "removals: the limit, as on Windows")
        ok(check(gone(500)) == .remove(counted: 500) && holds(check(gone(501))), "removals: more than the limit waits")
        ok(check(gone(100), before: 400) == .remove(counted: 100) && holds(check(gone(101), before: 400)), "removals: bit by bit counts together for a day")
        ok(holds(check(gone(1), empty: true)) && check([], empty: true) == .remove(counted: 0), "removals: an empty server always asks")
        ok(check(gone(501, in: "big"), known: 90000) == .remove(counted: 501) && holds(check(gone(501, in: "a/big"), known: 90000, emptied: ["a/big"])),
           "removals: a big folder that is empty now asks, however much is synced")
        ok(holds(check([Removal(id: "D", path: "D", isDir: true, top: true)] + gone(501, in: "D/x"), known: 90000)), "removals: and one that is gone")
        ok(holds(check(gone(1), waiting: true)), "removals: while a list waits, a single one waits with it")
        let list = gone(600), token = RemovalCheck.token(list)
        ok(RemovalCheck.token(list.reversed()) == token && RemovalCheck.token(gone(601)) != token, "removals: a list has one name, whatever its order")
        ok(check(list, waiting: true, approved: token) == .remove(counted: 0) && holds(check(gone(601), waiting: true, approved: token)),
           "removals: agreed to this very list, not to a longer one")
        put("D", Store.rootID, dir: true, missing: true); put("d1", "D"); put("d2", "D", missing: true); put("E", Store.rootID, dir: true); put("e1", "E", missing: true)
        let lost = s.removals(of: s.missingItems())
        ok(Set(lost.map(\.path)) == ["D", "D/d1", "D/d2", "E/e1"] && Set(lost.filter(\.top).map(\.id)) == ["D", "e1"], "removals: everything below counts, once")
        ok(s.emptied(by: lost) == ["E"], "removals: the folder that has nothing left")
        ok(!s.serverIsEmpty(Blocklist(patterns: [])) && s.serverIsEmpty(Blocklist(patterns: ["E", "F"])), "removals: only blocked items left here: the server was empty")
        ok((try? s.childrenChecked(of: "E"))?.isEmpty == true && s.heldRemovals() == nil, "removals: a missing item is not told to macOS")
        ok((try? s.hold(lost)) == true && (try? s.hold(lost)) == false, "removals: held once")
        let held = s.heldRemovals()
        ok(held?.count == 4 && held?.names == ["D", "D/d1", "D/d2", "E/e1"] && s.heldCount() == 4 && held?.token == RemovalCheck.token(lost), "removals: what the window shows")
        ok((try? s.childrenChecked(of: "E"))?.map(\.id) == ["e1"] && s.heldChildren(of: "E").map(\.id) == ["e1"]
           && (try? s.itemsPage(token: nil, limit: 100))?.items.contains { $0.id == "D" } == true, "removals: held items are still told to macOS")
        ok(s.evictable("D") == .nothing && s.evictable("d1") == .nothing && s.evictable("E") == .inside && s.evictable("C") == .all,
           "removals: what waits keeps its content on this Mac")
        ok(!s.approveRemovals(token: "old") && s.approvedRemovals == nil, "removals: an old list can't be agreed to")
        ok(s.approveRemovals(token: held?.token ?? "") && s.approvedRemovals == held?.token, "removals: this one can")
        ok((try? s.hold(Array(lost.dropLast()))) == true && s.approvedRemovals == nil, "removals: another list, and the user is asked again")
        s.releaseHeld()
        ok(!s.removalsWait && s.heldCount() == 0 && s.heldRemovals() == nil, "removals: over")
        try? s.noteRemovals(300, now: 1000); try? s.noteRemovals(0, now: 1500); try? s.noteRemovals(200, now: 2000)
        ok((try? s.removalsToday(now: 3000)) == 500 && (try? s.removalsToday(now: 1500 + RemovalCheck.day)) == 200, "removals: counted for a day")
        let hold = RemovalCheck.hold("x"), go = RemovalCheck.remove(counted: 1)
        ok(Store.fate(undecided: true, blocked: true, unblocked: true, counted: true, check: go) == .wait
           && Store.fate(undecided: false, blocked: true, unblocked: true, counted: true, check: go) == .unfreeze
           && Store.fate(undecided: false, blocked: false, unblocked: true, counted: false, check: hold) == .keepHere
           && Store.fate(undecided: false, blocked: false, unblocked: false, counted: true, check: hold) == .hold
           && Store.fate(undecided: false, blocked: false, unblocked: false, counted: false, check: go) == .wait
           && Store.fate(undecided: false, blocked: false, unblocked: false, counted: true, check: go) == .remove, "a missing item: what becomes of it")

        // 4. A file ID that names another file by now.
        put("x", "F", "old.txt")
        let x = s.item("x")!
        ok(!Store.isAnother(x, at("F/new.txt", "x")) && !Store.isAnother(x, at("F/old.txt", "x", size: 11, mtime: 2000))
           && !Store.isAnother(x, at("F/new.txt", "x", size: 11)) && !Store.isAnother(x, at("F/new.txt", "x", mtime: 2000)), "file ID: a rename or an edit is the same file")
        ok(Store.isAnother(x, at("F/new.txt", "x", size: 11, mtime: 2000)) && Store.isAnother(x, at("F/old.txt", "x", dir: true)),
           "file ID: another name, size and date, or a folder: another item")
        ok(!Store.isAnother(s.item("F")!, at("G", "F", dir: true, size: 99, mtime: 2000)), "file ID: a folder is known by its ID")
        s.noteReused("x")
        ok(s.item("x")?.missing == true && s.item("x")?.name == "old.txt" && !s.waitsForDeletion("x"), "file ID: the old item is missing, and keeps its record")
        let gone1 = s.nextSeq()
        s.deleteSubtree("x", tombstone: true, seq: gone1)
        s.noteTaken(gone1 - 1)
        ok(s.waitsForDeletion("x"), "file ID: the new item waits until macOS heard of the deletion")
        s.noteTaken(gone1); s.noteTaken(1)
        ok(!s.waitsForDeletion("x") && s.takenSeq == gone1, "file ID: then it is taken")

        // 5. The search for a file ID.
        let body = String(decoding: WebDAV.findBody(fileID: "123", userID: "a&b"), as: UTF8.self)
        ok(body.contains("<d:href>/files/a&amp;b</d:href>") && body.contains("<d:eq><d:prop><oc:fileid/></d:prop><d:literal>123</d:literal></d:eq>")
           && (try? PropfindParser.parse(Data(body.utf8)))?.isEmpty == true, "search: readable XML that asks for one file ID")

        let ds = Blocklist(patterns: ["dist"])
        ok(Store.place(in: ["/Shared/a.txt", "/Sync/dist/a.txt", "/Sync/b/a.txt"], root: "/Sync", blocklist: ds) == "b/a.txt"
           && Store.place(in: ["/Shared/a.txt", "/Sync2/a.txt"], root: "/Sync", blocklist: ds) == nil && Store.place(in: ["/a.txt"], root: "", blocklist: ds) == "a.txt",
           "search: of several places the one that is synced")

        // 6. Names that differ only in capitals.
        let there = [at("Photos", "p", dir: true), at("Notes.txt", "n"), at("\u{c9}t\u{e9}", "u", dir: true)]
        ok(Store.caseTwin(of: "photos", in: there)?.fileID == "p" && Store.caseTwin(of: "NOTES.TXT", in: there)?.fileID == "n"
           && Store.caseTwin(of: "e\u{301}te\u{301}", in: there)?.fileID == "u", "capitals: the twin is found, accents in either form")
        ok(Store.caseTwin(of: "Photos", in: there) == nil && Store.caseTwin(of: "photo", in: there) == nil
           && Store.caseTwin(of: "photos", in: there + [at("photos", "q", dir: true)]) == nil, "capitals: not when the very name is there")

        // 8. The same size and second is not the same content.
        let d = Date(timeIntervalSince1970: 1000.4), big = Int64(70_000_000)
        ok(!s.isOwnUpload("/v.bin", serverSize: big, serverMtime: 1000, size: big, mtime: d), "big file: size and second alone are not this Mac's upload")
        s.noteSent("/v.bin", size: big, mtime: d)
        ok(s.isOwnUpload("/v.bin", serverSize: big, serverMtime: 1000, size: big, mtime: d) && !s.isOwnUpload("/w.bin", serverSize: big, serverMtime: 1000, size: big, mtime: d)
           && !s.isOwnUpload("/v.bin", serverSize: big, serverMtime: 1001, size: big, mtime: d) && !s.isOwnUpload("/v.bin", serverSize: big, serverMtime: 1000, size: big, mtime: nil),
           "big file: one that this Mac sent there is")

        // 10. A folder with files that a system makes by itself.
        put("J", Store.rootID, dir: true); put("j1", "J")
        let junk = ["desktop.ini", "Thumbs.db", ".DS_Store", "Icon\r", "._j1"].enumerated().map { at("J/" + $1, "junk\($0)") }
        let base = [at("J", "J", dir: true, etag: "t"), at("J/j1", "j1")]
        let bl = Blocklist(patterns: Blocklist.defaults)
        func may(_ e: [DAVEntry], recursive: Bool = true) -> Store.FolderDeletion { s.mayDelete("J", entries: e, recursive: recursive, root: "", blocklist: bl) }
        ok(may(base + junk) == .go(etag: "t"), "folder delete: files that a system makes go with it")
        ok(may(base + [at("J/.git", "g", dir: true)]) == .blocked("/J/.git"), "folder delete: a blocked item is named")
        ok(may(base + [at("J/Why?.txt", "w")]) == .unseen("/J/Why?.txt"), "folder delete: an item not known here is named")
        ok(may(base + [at("J/._d", "dd", dir: true)]) != .go(etag: "t"), "folder delete: a folder is never one of them")
        ok(may([base[0]] + junk, recursive: false) == .go(etag: "t") && may(base, recursive: false) == .notEmpty && may([at("J", "other", dir: true)]) == .notThis,
           "folder delete: one level, and another folder of that name")

        // A move out of a folder that was given up does not hold the folder's deletion any more.
        ok(Store.moveAnswer(.inside, age: 5) == .drop && Store.moveAnswer(.outside, age: 5) == .wait
           && Store.moveAnswer(.unknown, age: 5) == .wait && Store.moveAnswer(.outside, age: Store.moveWait) == .refuse, "folder delete: a move that was undone")
        ok(Store.moveAnswer(.gone, age: 5) == .wait && Store.moveAnswer(.gone, age: Store.moveWait) == .refuseOnce
           && Store.moveAnswer(.unknown, age: Store.moveWait) == .refuseOnce && Store.moveAnswer(.outside, age: 9e9) == .refuse,
           "folder delete: in doubt it waits, is refused once, and never goes with an item that is elsewhere")
        // Folders that can't be listed.
        ok(Store.trouble(.notFound) == .gone && Store.trouble(.forbidden) == .refused && Store.trouble(.unauthorized) == .stop && Store.trouble(.unreachable("")) == .stop
           && Store.trouble(.busy("")) == .ask && Store.trouble(.locked) == .later && Store.trouble(.badResponse) == .later, "a folder that could not be listed")
        ok(Store.notThere(blocked: true, folderRefused: true) == .noSuchItem && Store.notThere(blocked: false, folderRefused: false) == .again
           && Store.notThere(blocked: false, folderRefused: true) == .cannotSync, "nothing at the path: asked again, but not for ever in a folder that answers 403")

        // 12, 13. The default list, and the patterns as on Windows.
        for n in [".git", "desktop.ini", "Thumbs.db", "chrome-profile", "x.log", "x.tmp", "._a.jpg", ".next", "~$a.docx"] {
            ok(bl.isBlocked("a/" + n, isDirectory: false), "default list: \(n)")
        }
        let rows = (patterns ?? "").split(separator: "\n").filter { !$0.hasPrefix("# ") }.map { $0.split(separator: "\t").map(String.init) }
        ok(rows.count > 40 && rows.allSatisfy { $0.count == 4 }, "pattern table read (\(rows.count) rows)")
        for r in rows where r.count == 4 {
            ok(Blocklist(patterns: [r[0]]).isBlocked(r[1], isDirectory: r[2] == "dir") == (r[3] == "yes"), "pattern \(r[0]) on \(r[1]) (\(r[2])): \(r[3])")
        }

        for (p, name, yes) in [("a[", "a[", true), ("a[]", "a[]", true), ("*[x", "1[x", true), ("[ab][c", "b[c", true), ("[ab][c", "bc", false),
                               ("*.[ch]", "x.c", true), ("[a\\]b", "[a]b", true), ("[a\\]b", "ab", false), ("/x/a[b", "x/a[b", true)] {
            ok(Blocklist(patterns: [p]).isBlocked(name, isDirectory: false) == yes, "a bracket that is not closed: \(p) on \(name): \(yes)")
        }

        // 14. A refused rename.
        ok(Store.refusesRename(.forbidden) && Store.refusesRename(.http(400)) && !Store.refusesRename(.locked) && !Store.refusesRename(.busy(""))
           && !Store.refusesRename(.preconditionFailed), "rename: refused for good, or only for now")
        s.addHistory(kind: "upload", name: "u", error: nil); s.addHistory(kind: "renameRefused", name: "n", error: "x"); s.addHistory(kind: "onlyHere", name: "o", error: "x", at: 1)
        ok(s.notices().map(\.name) == ["n"], "notices: the last day's, for the menu")
        return bad == 0 ? 0 : 1
    }
}
