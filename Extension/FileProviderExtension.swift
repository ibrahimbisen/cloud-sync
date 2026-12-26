import FileProvider
import AppKit

/// Entry point loaded by the system (NSExtensionPrincipalClass).
final class FileProviderExtension: NSObject, NSFileProviderReplicatedExtension, NSFileProviderCustomAction {
    let domain: NSFileProviderDomain
    let engine = SyncEngine.shared

    required init(domain: NSFileProviderDomain) {
        self.domain = domain
        super.init()
        engine.domain = domain
        engine.startRelayWatch()
        // The database can't be opened: every call answers with an error until it can; nothing runs meanwhile.
        guard engine.storeError() == nil else { return }
        engine.reopenIfNeeded()
        engine.materialized.schedule()
        _ = engine.zip              // clears what an earlier process left in the folder-zip cache
    }

    func invalidate() {}

    /// What is downloaded changed: refresh the Finder badges.
    func materializedItemsDidChange(completionHandler: @escaping () -> Void) {
        guard engine.storeError() == nil else { completionHandler(); return }
        engine.materialized.schedule()
        completionHandler()
    }

    // MARK: - Items

    func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
              completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        if let e = engine.storeError() { completionHandler(nil, e); return Progress() }
        let p = Progress(totalUnitCount: 1)
        Task {
            do {
                let r = try await engine.record(identifier.rawValue)
                completionHandler(Item(r), nil)
            } catch {
                completionHandler(nil, engine.fpError(error, identifier.rawValue))
            }
            p.completedUnitCount = 1
        }
        return p
    }

    func fetchContents(for itemIdentifier: NSFileProviderItemIdentifier, version requestedVersion: NSFileProviderItemVersion?,
                       request: NSFileProviderRequest,
                       completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        if let e = engine.storeError() { completionHandler(nil, nil, e); return Progress() }
        let id = itemIdentifier.rawValue
        let rec = engine.store.item(id)
        let p = Progress(totalUnitCount: max(rec?.size ?? 1, 1))
        let once = Once()
        p.cancellationHandler = { once { completionHandler(nil, nil, FPErr.cancelled()) } }
        let key = "download:\(id)"
        engine.transfers.begin(key, kind: "download", name: rec?.name ?? id, total: rec?.size ?? 0, progress: p)
        Task {
            do {
                if let (url, r) = await engine.fetchFromZip(id, progress: p) {
                    engine.transfers.skipBytes(key)
                    p.completedUnitCount = p.totalUnitCount
                    let handed = once { completionHandler(url, Item(r), nil) }
                    engine.transfers.end(key, error: nil)
                    if handed { engine.handedOver(id) }
                    return
                }
                let (url, r) = try await engine.fetch(id, progress: p)
                engine.transfers.end(key, error: nil)
                if once({ completionHandler(url, Item(r), nil) }) { engine.handedOver(id) }
            } catch {
                let e = engine.fpError(error, id)
                engine.transfers.end(key, error: e)
                once { completionHandler(nil, nil, e) }
            }
        }
        return p
    }

    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields, contents url: URL?,
                    options: NSFileProviderCreateItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        if let e = engine.storeError() { completionHandler(nil, [], false, e); return Progress() }
        // Block list: keep it on disk, never send it.
        if engine.isExcluded(itemTemplate) {
            completionHandler(nil, [], false, FPErr.excluded())
            return Progress()
        }
        let size = url.map { engine.fileInfo($0).0 } ?? 0
        let p = Progress(totalUnitCount: max(size, 1))
        let once = Once()
        p.cancellationHandler = { once { completionHandler(nil, [], false, FPErr.cancelled()) } }
        let key = "create:\(itemTemplate.itemIdentifier.rawValue)"
        engine.transfers.begin(key, kind: url != nil ? "upload" : "change", name: itemTemplate.filename,
                               total: size, progress: url != nil ? p : nil)
        Task {
            do {
                let (r, pending, fetch) = try await engine.create(itemTemplate, fields: fields, contents: url, options: options, progress: p)
                engine.transfers.end(key, error: nil)
                once { completionHandler(r.map(Item.init), pending, fetch, nil) }
            } catch {
                let e = engine.uploadError(error, itemTemplate.parentItemIdentifier.rawValue)
                if Transfers.isExcluded(e) { engine.transfers.drop(key) } else { engine.transfers.end(key, error: e) }
                once { completionHandler(nil, [], false, e) }
            }
        }
        return p
    }

    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion,
                    changedFields: NSFileProviderItemFields, contents newContents: URL?,
                    options: NSFileProviderModifyItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        if let e = engine.storeError() { completionHandler(nil, [], false, e); return Progress() }
        let id = item.itemIdentifier.rawValue
        // Only local-only fields (tags, last used date, …) or a date touch: nothing to send.
        let relevant = changedFields.subtracting(SyncEngine.unsupportedFields).subtracting(.contentModificationDate)
        if relevant.isEmpty, let r = engine.store.item(id) {
            completionHandler(Item(r), changedFields.intersection(SyncEngine.unsupportedFields), false, nil)
            return Progress()
        }
        let uploading = changedFields.contains(.contents) && newContents != nil
        let size = newContents.map { engine.fileInfo($0).0 } ?? 0
        let p = Progress(totalUnitCount: max(size, 1))
        let once = Once()
        p.cancellationHandler = { once { completionHandler(nil, [], false, FPErr.cancelled()) } }
        let key = "modify:\(id)"
        engine.transfers.begin(key, kind: uploading ? "upload" : "change", name: item.filename,
                               total: size, progress: uploading ? p : nil)
        Task {
            do {
                let (r, pending, fetch) = try await engine.modify(item, base: version, fields: changedFields,
                                                                  contents: newContents, options: options, progress: p)
                engine.transfers.end(key, error: nil)
                once { completionHandler(r.map(Item.init), pending, fetch, nil) }
            } catch {
                let e = engine.uploadError(error, id)
                // Blocked: the change stays on this Mac (SyncEngine.modify). Not a failed transfer.
                if Transfers.isExcluded(e) { engine.transfers.drop(key) } else { engine.transfers.end(key, error: e) }
                once { completionHandler(nil, [], false, e) }
            }
        }
        return p
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
                    options: NSFileProviderDeleteItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (Error?) -> Void) -> Progress {
        if let e = engine.storeError() { completionHandler(e); return Progress() }
        let id = identifier.rawValue
        let known: ItemRecord?
        do { known = try engine.lookup(id) } catch { completionHandler(error); return Progress() }   // not "done": asked again
        guard let rec = known else {
            completionHandler(nil)          // unknown here (e.g. an excluded local item): nothing to delete
            return Progress()
        }
        // Block list: never deleted on the server (forgotten here, the server copy stays). A path that can't be
        // read is an error, not "not blocked".
        do {
            if let rel = try engine.path(of: id), try engine.forgetIfBlocked(rec, rel: rel) {
                completionHandler(nil)
                return Progress()
            }
        } catch { completionHandler(error); return Progress() }
        let p = Progress(totalUnitCount: 1)
        let once = Once()
        p.cancellationHandler = { once { completionHandler(FPErr.cancelled()) } }
        let key = "delete:\(id)"
        engine.transfers.begin(key, kind: "change", name: rec.name, total: 0, progress: nil)
        Task {
            do {
                try await engine.delete(id, options: options, base: version)
                engine.transfers.end(key, error: nil)
                once { completionHandler(nil) }
            } catch {
                let e = engine.fpError(error, id)
                engine.transfers.end(key, error: e)
                once { completionHandler(e) }
            }
            p.completedUnitCount = 1
        }
        return p
    }

    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier,
                    request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        if let e = engine.storeError() { throw e }
        if containerItemIdentifier == .workingSet { return WorkingSetEnumerator(engine: engine) }
        if containerItemIdentifier == .trashContainer {
            throw NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError)
        }
        return FolderEnumerator(container: containerItemIdentifier.rawValue, engine: engine)
    }

    // MARK: - Custom actions (Info.plist NSExtensionFileProviderActions)

    func performAction(identifier actionIdentifier: NSFileProviderExtensionActionIdentifier,
                       onItemsWithIdentifiers itemIdentifiers: [NSFileProviderItemIdentifier],
                       completionHandler: @escaping (Error?) -> Void) -> Progress {
        if let e = engine.storeError() { completionHandler(e); return Progress() }
        let p = Progress(totalUnitCount: 1)
        let ids = itemIdentifiers.map(\.rawValue)
        switch actionIdentifier.rawValue {
        case "com.ibrahimbisen.cloudsync.action.pin":
            // Not done when the database can't be written: Finder shows the error instead of a silent nothing.
            do { try engine.setKeep(ids, pinned: true) } catch { completionHandler(error); break }
            log.info("always keep on this Mac: \(ids.count) item(s)")
            engine.zip.pinned(ids)          // big folders come as zips
            if let m = engine.manager {
                m.signalEnumerator(for: .workingSet) { _ in completionHandler(nil) }
            } else {
                completionHandler(nil)
            }
        case "com.ibrahimbisen.cloudsync.action.keepFor":
            // The menu bar app asks for the number of days, then pins with an end date.
            let names = ids.map { engine.store.item($0)?.name ?? $0 }
            Config.defaults.set(["ids": ids, "names": names], forKey: Config.Key.keepRequest)
            if NSRunningApplication.runningApplications(withBundleIdentifier: "com.ibrahimbisen.cloudsync").isEmpty {
                NSWorkspace.shared.open(URL(string: "cloudsync://keep")!)   // launches the app
            } else {
                Notify.post(Notify.keep)
            }
            completionHandler(nil)
        case "com.ibrahimbisen.cloudsync.action.cloudonly":
            do { try engine.setKeep(ids, pinned: false) } catch { completionHandler(error); break }
            log.info("keep only in cloud: \(ids.count) item(s)")
            engine.evict(ids)
            completionHandler(nil)
        case "com.ibrahimbisen.cloudsync.action.openInBrowser":
            guard let id = ids.first, let url = engine.webURL(id) else { completionHandler(nil); break }
            log.info("open in browser \(url.absoluteString, privacy: .public)")
            if NSRunningApplication.runningApplications(withBundleIdentifier: "com.ibrahimbisen.cloudsync").isEmpty {
                NSWorkspace.shared.open(url)                  // menu bar app not running: open it here
            } else {
                Config.defaults.set(url.absoluteString, forKey: Config.Key.openURL)
                Notify.post(Notify.openURL)                   // the menu bar app opens it
            }
            completionHandler(nil)
        case "com.ibrahimbisen.cloudsync.action.share":
            guard let id = ids.first, id != Store.rootID, let r = engine.store.item(id),
                  let rel = engine.store.relPath(of: id) else { completionHandler(nil); break }
            // The menu bar app shows the share window.
            Config.defaults.set(["id": id, "path": engine.full(rel), "name": r.name, "dir": r.isDir ? "1" : "0"],
                                forKey: Config.Key.shareRequest)
            if NSRunningApplication.runningApplications(withBundleIdentifier: "com.ibrahimbisen.cloudsync").isEmpty {
                NSWorkspace.shared.open(URL(string: "cloudsync://share")!)   // launches the app
            } else {
                Notify.post(Notify.share)
            }
            completionHandler(nil)
        case "com.ibrahimbisen.cloudsync.action.makeLive", "com.ibrahimbisen.cloudsync.action.openLive":
            guard let id = ids.first, id != Store.rootID, let r = engine.store.item(id), !r.isDir,
                  let rel = engine.store.relPath(of: id) else { completionHandler(nil); break }
            // The menu bar app opens the Live Doc editor (converting first for "Make Live Doc").
            let mode = actionIdentifier.rawValue.hasSuffix("makeLive") ? "convert" : "open"
            Config.defaults.set(["path": engine.full(rel), "mode": mode], forKey: Config.Key.liveRequest)
            if NSRunningApplication.runningApplications(withBundleIdentifier: "com.ibrahimbisen.cloudsync").isEmpty {
                NSWorkspace.shared.open(URL(string: "cloudsync://live")!)   // launches the app
            } else {
                Notify.post(Notify.live)
            }
            completionHandler(nil)
        default:
            completionHandler(NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError))
        }
        p.completedUnitCount = 1
        return p
    }
}
