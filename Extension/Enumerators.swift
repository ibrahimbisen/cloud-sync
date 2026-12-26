import FileProvider

private func report(_ items: [ItemRecord], batch: Int = 500, _ send: ([NSFileProviderItem]) -> Void) {
    chunks(items, batch) { send($0.map { Item($0) as NSFileProviderItem }) }
}

private func chunks<T>(_ items: [T], _ size: Int, _ f: (ArraySlice<T>) -> Void) {
    let n = max(1, size)
    var i = 0
    while i < items.count {
        let end = min(i + n, items.count)
        f(items[i..<end])
        i = end
    }
}

/// Changes per enumerateChanges answer. FileProvider counts every item of one answer together.
private let changePageSize = 200

/// One page of changes; more pages follow with moreComing (the system asks again right away).
private func sendPage(from cursor: (seq: Int64, id: String?), parent: String?, engine: SyncEngine,
                     to observer: NSFileProviderChangeObserver) {
    let upTo = engine.store.currentSeq
    let size = max(1, min(observer.suggestedBatchSize ?? changePageSize, changePageSize))
    guard let p = try? engine.store.changesPage(afterSeq: cursor.seq, afterID: cursor.id, upTo: upTo, parent: parent, limit: size) else {
        // The database could not be read: an error (macOS asks again from the same anchor), never "no changes".
        observer.finishEnumeratingWithError(FPErr.storeUnavailable("the changes could not be read"))
        return
    }
    reportChanges(p.updated, p.deleted, to: observer)
    if p.more, let last = p.last {
        observer.finishEnumeratingChanges(upTo: engine.anchor(last.seq, id: last.id), moreComing: true)
    } else {
        observer.finishEnumeratingChanges(upTo: engine.anchor(upTo), moreComing: false)
    }
    engine.store.markShown(p.updated)        // macOS has them now (see ItemRecord.unseen)
}

/// Sends updates and deletions in batches the system accepts. One didDeleteItems call with thousands of ids
/// (e.g. after a big folder with .git moved or vanished) trips FileProvider's __FILEPROVIDER_OBSERVER_TOO_MANY_ITEMS__
/// assertion: the extension aborts, restarts, polls, sends the same list and aborts again, so sync looks stuck.
private func reportChanges(_ upd: [ItemRecord], _ del: [String], to observer: NSFileProviderChangeObserver) {
    let size = min(observer.suggestedBatchSize ?? 200, 500)
    report(upd, batch: size) { observer.didUpdate($0) }
    chunks(del, size) { observer.didDeleteItems(withIdentifiers: $0.map { NSFileProviderItemIdentifier($0) }) }
}

/// Lists one folder (fresh from the server when Finder opens it).
final class FolderEnumerator: NSObject, NSFileProviderEnumerator {
    let container: String
    let engine: SyncEngine

    init(container: String, engine: SyncEngine) {
        self.container = container
        self.engine = engine
    }

    func invalidate() {}

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        Task {
            do {
                if let r = engine.store.item(container), !r.isDir {   // single-document subscription
                    observer.didEnumerate([Item(r)])
                    observer.finishEnumerating(upTo: nil)
                    engine.store.markShown([r])
                    return
                }
                // Offline file names: the saved list is current (folder ETag unchanged), show it instantly.
                if Config.offlineNames, let f = engine.store.item(container), f.isDir,
                   let listed = f.listedEtag, listed == f.etag, !f.etag.isEmpty {
                    let recs = try engine.shown(container)
                    report(recs) { observer.didEnumerate($0) }
                    observer.finishEnumerating(upTo: nil)
                    engine.store.markShown(recs)
                    return
                }
                let recs = try await engine.listFolder(container)
                report(recs) { observer.didEnumerate($0) }
                observer.finishEnumerating(upTo: nil)
                engine.store.markShown(recs)
            } catch {
                observer.finishEnumeratingWithError(engine.fpError(error, container))
            }
        }
    }

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        engine.reopenIfNeeded()
        guard let cursor = engine.parseCursor(anchor) else {
            observer.finishEnumeratingWithError(NSFileProviderError(.syncAnchorExpired))
            return
        }
        sendPage(from: cursor, parent: container, engine: engine, to: observer)
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        engine.reopenIfNeeded()
        completionHandler(engine.anchor(engine.store.currentSeq))
    }
}

/// Everything the Mac knows about. Changes are found by polling the server (signalled by the app every ~60 s).
final class WorkingSetEnumerator: NSObject, NSFileProviderEnumerator {
    let engine: SyncEngine
    private let pageSize = 1000

    init(engine: SyncEngine) { self.engine = engine }

    func invalidate() {}

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        let initial = page == NSFileProviderPage.initialPageSortedByName as NSFileProviderPage
            || page == NSFileProviderPage.initialPageSortedByDate as NSFileProviderPage
        do {
            let p = try engine.store.itemsPage(token: initial ? nil : page.rawValue, limit: pageSize)
            report(p.items, batch: min(observer.suggestedPageSize ?? 500, 500)) { observer.didEnumerate($0) }
            observer.finishEnumerating(upTo: p.next.map { NSFileProviderPage(rawValue: $0) })
            engine.store.markShown(p.items)
        } catch {
            // The database could not be read: an error (macOS asks again), never a short list that looks complete.
            observer.finishEnumeratingWithError(FPErr.storeUnavailable(String(describing: error)))
        }
    }

    /// Starts the server check (SyncEngine.pollSoon) and answers with what the database holds: at once while files
    /// transfer, else when the check is through or after `pollWait` seconds, whichever is first. A check still
    /// running then goes on, and this enumerator is signalled again, which keeps the extension alive for it.
    ///
    /// Before 4.5.4 the answer waited for the whole check. macOS holds a lock for as long as this call runs
    /// ("fetchEventStream") and every folder it wants to list waits behind it. With a slow server the check took
    /// 10-40 minutes (2026-12-12: 45 to 500 folder listings waiting, the check failing on a timeout in the end,
    /// "last poll" hours old). Now the listings get their turn every `pollWait` seconds at the latest.
    static let pollWait = 12.0

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        engine.reopenIfNeeded()
        guard let first = engine.parseCursor(anchor) else {
            observer.finishEnumeratingWithError(NSFileProviderError(.syncAnchorExpired))
            return
        }
        if first.id != nil {                                 // mid-page: just the next page, no new check
            sendPage(from: first, parent: nil, engine: engine, to: observer)
            return
        }
        engine.store.noteTaken(first.seq)                    // macOS has everything up to here
        engine.pollSoon()
        Task {
            let unfinished = await engine.waitForPoll(upTo: Self.pollWait)
            guard let cursor = engine.parseCursor(anchor) else {
                observer.finishEnumeratingWithError(NSFileProviderError(.syncAnchorExpired))
                return
            }
            sendPage(from: cursor, parent: nil, engine: engine, to: observer)
            if unfinished { engine.signalWorkingSet() }
        }
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        engine.reopenIfNeeded()
        completionHandler(engine.anchor(engine.store.currentSeq))
    }
}
