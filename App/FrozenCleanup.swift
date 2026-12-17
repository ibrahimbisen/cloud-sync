import Foundation
import Darwin

/// Block-listed ("frozen") items that are gone from this Mac.
///
/// Since 4.4.6 a frozen item keeps its record whatever the server does, and a local delete only makes the extension
/// forget the items macOS reports to it one by one. A frozen folder deleted as a whole (on the Mac and on the server)
/// left its records behind: 38,026 never-downloaded files under a deleted `_wk` stayed in the menu's "to go" count.
/// The sandboxed extension can't look at the files on this Mac; the app can (the domain's folder, security scoped).
///
/// Each run:
///  - a frozen item gone from this Mac and from the server is forgotten with everything below it, once it was seen
///    gone in two runs at least `minAge` apart (a rename on the Mac has reached the extension by then). Its top is
///    reported deleted (Store.forgetSubtree, reportTop): it is gone from this Mac, so macOS deletes nothing there,
///    and only that way does macOS finish its own deletion of the folder. 4.4.8 reported nothing: macOS kept the
///    folder on its side, its files sat in the pending set as "uploading" (512 "items waiting", 2026-12-04) and the
///    deletion never completed;
///  - the same for "ghosts" 4.4.8 left behind: items macOS still lists as pending that the database no longer knows
///    (no record, no tombstone), whose parent it knows, gone from this Mac and from the server;
///  - a frozen item gone from this Mac but still on the server (or not checked) stays as it is (4.4.6: the block list
///    never deletes, here or there); it is only left out of the pinned backlog (frozen_gone);
///  - "skipped by block list" entries for local items no longer here, or for server items in folders the Mac no
///    longer knows, are dropped.
/// It never deletes or downloads a file. A folder macOS hasn't filled in yet (dataless) isn't looked into: what is in
/// it counts as present.
final class FrozenCleanup {
    let minAge: Double
    private var firstGone: [String: Double] = [:]     // id → first run that saw it gone here and on the server

    init(minAge: Double = 60) { self.minAge = minAge }

    /// At most this many items are asked about on the server in one run (one request each).
    static let perRun = 500
    private var cursor = 0                            // where the next run goes on among the items not seen gone yet

    /// The items to ask the server about in this run. Until 4.5.18 these were the first 500 of the list, in every
    /// run: when those were still on the server (such items stay in the list for good), no item behind them was
    /// ever looked at, and its records stayed in the menu's "to go" count. Now: first the ones seen gone once (they
    /// wait for their second look), then the others in turn, each run going on where the last one stopped.
    func pick(_ all: [(id: String, path: String)]) -> [(id: String, path: String)] {
        guard all.count > Self.perRun else { return all }
        var out = Array(all.filter { firstGone[$0.id] != nil }.prefix(Self.perRun))
        let rest = all.filter { firstGone[$0.id] == nil }
        let room = min(Self.perRun - out.count, rest.count)
        if room > 0 {
            let start = cursor % rest.count
            for i in 0..<room { out.append(rest[(start + i) % rest.count]) }
            cursor = (start + room) % rest.count
        }
        return out
    }

    struct Scan {
        var frozen = 0                                  // frozen records
        var goneTops: [(id: String, path: String)] = [] // gone from this Mac, nothing above them gone
        var staleSkipped: [String] = []                 // "skipped" paths that no longer exist
        var ghosts: [(id: String, parent: String, path: String)] = []   // see ghosts(_:store:tree:)
    }

    /// An item of macOS's pending set (NSFileProviderManager.enumeratorForPendingItems).
    struct PendingItem { let id: String; let parent: String; let name: String }

    struct Report: CustomStringConvertible {
        var frozen = 0, goneHere = 0, onServer = 0, unchecked = 0, waiting = 0
        var forgotten: [String] = [], forgottenRecords = 0, skippedRemoved = 0
        var ghosts = 0, ghostsReported: [String] = []
        var dryRun = false
        var changed: Bool { !forgotten.isEmpty || skippedRemoved > 0 || !ghostsReported.isEmpty }
        var description: String {
            "frozen records \(frozen) · gone from this Mac \(goneHere) (still on server \(onServer), not checked \(unchecked), "
                + "gone from both, waiting \(waiting)) · \(dryRun ? "would forget" : "forgot") \(forgotten.count) "
                + "(\(forgottenRecords) records) · stale skipped entries \(dryRun ? "found" : "removed") \(skippedRemoved)"
                + " · forgotten items macOS still holds \(ghosts), \(dryRun ? "would report" : "reported") deleted "
                + "\(ghostsReported.count)"
        }
    }

    /// Pending items the database doesn't know (no record, no tombstone) under a folder it knows, gone from this
    /// Mac: tops of subtrees forgotten without a tombstone. Only our own ids (server file ids are numbers), so an
    /// item macOS hasn't sent us yet is never one. Their children need nothing: they go with them.
    func ghosts(_ pending: [PendingItem], store: Store, tree: LocalTree) -> [(id: String, parent: String, path: String)] {
        var out: [(id: String, parent: String, path: String)] = []
        var seen = Set<String>()
        for p in pending where p.id != Store.rootID && Int64(p.id) != nil && !p.name.isEmpty && seen.insert(p.id).inserted {
            guard store.item(p.id) == nil, store.tombstoneTime(p.id) == nil,
                  store.item(p.parent)?.isDir == true, let parentRel = store.relPath(of: p.parent) else { continue }
            let rel = joinPath(parentRel, p.name.precomposedStringWithCanonicalMapping)
            if tree.state(rel) == .gone { out.append((p.id, p.parent, rel)) }
        }
        return out
    }

    // MARK: - What is on this Mac

    /// Looks at the files under the domain's folder. Lists a folder only once macOS filled it in (not dataless), so
    /// looking never makes the system enumerate or download anything. Names compare case- and normalization-blind
    /// (APFS default): when in doubt, present.
    final class LocalTree {
        enum State { case present, gone, unknown }
        private static let dataless: UInt32 = 0x4000_0000     // SF_DATALESS
        let root: URL
        private var listings: [String: Set<String>?] = [:]

        init(root: URL) { self.root = root }

        private static func key(_ name: String) -> String { name.precomposedStringWithCanonicalMapping.lowercased() }

        private func names(_ dir: String) -> Set<String>? {
            if let cached = listings[dir] { return cached }
            let url = dir.isEmpty ? root : root.appendingPathComponent(dir, isDirectory: true)
            var st = stat()
            var out: Set<String>?
            if lstat(url.path, &st) == 0, st.st_mode & S_IFMT == S_IFDIR, st.st_flags & Self.dataless == 0,
               let list = try? FileManager.default.contentsOfDirectory(atPath: url.path) {
                out = Set(list.map(Self.key))
            }
            listings[dir] = out
            return out
        }

        private var states: [String: State] = ["": .present]

        func state(_ rel: String) -> State {
            if let known = states[rel] { return known }
            let parent = parentPath(rel)
            var st = state(parent)
            if st == .present {
                let name = rel.lastIndex(of: "/").map { String(rel[rel.index(after: $0)...]) } ?? rel
                st = names(parent).map { $0.contains(Self.key(name)) ? .present : .gone } ?? .unknown
            }
            states[rel] = st
            return st
        }
    }

    // MARK: - Steps (separate so --meter-test can run them without a server)

    func scan(store: Store, tree: LocalTree, blocklist: Blocklist, pending: [PendingItem] = []) -> Scan {
        var s = Scan()
        s.ghosts = ghosts(pending, store: store, tree: tree)
        var gone = Set<String>()
        var dirBlocked: [String: Bool] = ["": false]     // folders seen so far (the walk lists parents first)
        for e in store.subtree(of: Store.rootID) where !e.path.isEmpty {
            let parent = parentPath(e.path)
            let blocked = dirBlocked[parent].map { blocklist.isBlocked(e.path, isDirectory: e.isDir, parentBlocked: $0) }
                ?? blocklist.isBlocked(e.path, isDirectory: e.isDir)
            if e.isDir { dirBlocked[e.path] = blocked }
            guard blocked else { continue }
            s.frozen += 1
            if tree.state(e.path) == .gone {
                gone.insert(e.path)
                s.goneTops.append((e.id, e.path))
            }
        }
        s.goneTops.removeAll { gone.contains(parentPath($0.path)) }
        for k in store.skipped() {
            let stale = k.origin == "local" ? tree.state(k.path) == .gone : store.id(forRel: k.parent) == nil
            if stale { s.staleSkipped.append(k.path) }
        }
        return s
    }

    /// `serverHas`: per gone top or ghost (by id), true = still on the server, false = not found; missing = not checked.
    func apply(_ scan: Scan, store: Store, serverHas: [String: Bool], now: Double, dryRun: Bool = false) -> Report {
        var r = Report()
        r.frozen = scan.frozen; r.goneHere = scan.goneTops.count; r.dryRun = dryRun
        var keep: [String] = []
        var seen: [String: Double] = [:]
        for t in scan.goneTops {
            switch serverHas[t.id] {
            case true?: r.onServer += 1; keep.append(t.id); continue
            // Not asked in this run (its turn comes, see `pick`) or no answer: the first look is not forgotten.
            case nil: r.unchecked += 1; keep.append(t.id); seen[t.id] = firstGone[t.id]; continue
            case false?: break
            }
            let first = firstGone[t.id] ?? now
            // Still the same item at the same place (the extension may have moved or forgotten it meanwhile).
            guard now - first >= minAge, store.relPath(of: t.id) == t.path else {
                seen[t.id] = first; keep.append(t.id); r.waiting += 1; continue
            }
            let n = dryRun ? store.subtree(of: t.id).count : store.forgetSubtree(t.id, reportTop: true)
            // Nothing forgotten (the database could not be written): not reported as forgotten, and looked at again.
            guard n > 0 else { seen[t.id] = first; keep.append(t.id); r.waiting += 1; continue }
            r.forgotten.append(t.path)
            r.forgottenRecords += n
        }
        // Ghosts: the same rules (gone from the server too, seen gone in two runs), then a tombstone each.
        r.ghosts = scan.ghosts.count
        for g in scan.ghosts {
            guard let has = serverHas[g.id] else { seen[g.id] = firstGone[g.id]; continue }
            guard !has else { continue }
            let first = firstGone[g.id] ?? now
            guard now - first >= minAge else { seen[g.id] = first; continue }
            if dryRun || store.reportGhostDeleted(g.id, parent: g.parent) { r.ghostsReported.append(g.path) }
        }
        firstGone = seen
        r.skippedRemoved = scan.staleSkipped.count
        if !dryRun {
            store.setFrozenGone(keep)
            for p in scan.staleSkipped { store.removeSkipped(path: p) }
        }
        return r
    }

    /// One run: the files on this Mac under `root` (security-scoped access already started), the server for what is
    /// gone here, then the database.
    func run(store: Store, root: URL, blocklist: Blocklist = BlocklistStore.shared.current, pending: [PendingItem] = [],
             dryRun: Bool = false, now: Double = Date().timeIntervalSince1970) async -> Report {
        let scan = self.scan(store: store, tree: LocalTree(root: root), blocklist: blocklist, pending: pending)
        var server: [String: Bool] = [:]
        // A "not found" counts only while the server itself answers (same rule as SyncEngine.notFound).
        let check = scan.goneTops.map { (id: $0.id, path: $0.path) } + scan.ghosts.map { (id: $0.id, path: $0.path) }
        if !check.isEmpty, await WebDAV.serverStatus() {
            let base = Config.remoteRoot
            for (id, path) in pick(check) {
                do { _ = try await WebDAV.shared.stat(base + "/" + path); server[id] = true }
                catch DAVError.notFound { server[id] = false }
                catch {}
            }
        }
        return apply(scan, store: store, serverHas: server, now: now, dryRun: dryRun)
    }
}
