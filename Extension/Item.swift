import FileProvider
import UniformTypeIdentifiers

/// A server file or folder as seen by the File Provider system.
final class Item: NSObject, NSFileProviderItem, NSFileProviderItemDecorating {
    let r: ItemRecord

    init(_ r: ItemRecord) { self.r = r }

    /// Download state shown as a badge in Finder.
    private lazy var badge: SyncEngine.Badge? = SyncEngine.shared.badge(for: r)

    var decorations: [NSFileProviderItemDecorationIdentifier]? {
        badge.map { [NSFileProviderItemDecorationIdentifier("com.ibrahimbisen.cloudsync.decoration." + $0.rawValue)] }
    }

    var itemIdentifier: NSFileProviderItemIdentifier { NSFileProviderItemIdentifier(r.id) }

    var parentItemIdentifier: NSFileProviderItemIdentifier { NSFileProviderItemIdentifier(r.parent ?? Store.rootID) }

    var filename: String { r.name.isEmpty ? Config.domainName : r.name }

    var contentType: UTType {
        let ext = (r.name as NSString).pathExtension
        if r.isDir {
            if !ext.isEmpty, let t = UTType(filenameExtension: ext), t.conforms(to: .package) { return t }
            return .folder
        }
        if ext.isEmpty { return .data }
        return UTType(filenameExtension: ext) ?? .data
    }

    var documentSize: NSNumber? { r.isDir ? nil : NSNumber(value: r.size) }

    var contentModificationDate: Date? { r.mtime > 0 ? Date(timeIntervalSince1970: r.mtime) : nil }

    var capabilities: NSFileProviderItemCapabilities {
        if r.id == Store.rootID { return [.allowsReading, .allowsAddingSubItems] }
        let p = r.perms
        let all = p.isEmpty
        var c: NSFileProviderItemCapabilities = [.allowsReading]
        if r.isDir {
            if all || p.contains("C") || p.contains("K") { c.insert(.allowsAddingSubItems) }
        } else if all || p.contains("W") {
            c.insert(.allowsWriting)
        }
        if all || p.contains("D") { c.insert(.allowsDeleting) }
        if all || p.contains("N") { c.insert(.allowsRenaming) }
        if all || p.contains("V") { c.insert(.allowsReparenting) }
        return c
    }

    /// Content version = server ETag (files only); metadata version = name, parent, mtime, permissions, pin.
    var itemVersion: NSFileProviderItemVersion {
        let content = r.isDir ? Data("dir".utf8) : Data(r.etag.utf8)
        let meta = Data("\(r.name)|\(r.parent ?? "")|\(Int64(r.mtime))|\(r.perms)|\(r.pinned ? 1 : 0)\(r.lazy ? 1 : 0)|\(badge?.rawValue ?? "")".utf8)
        return NSFileProviderItemVersion(contentVersion: content, metadataVersion: meta)
    }

    /// Used by the Info.plist action rules.
    var userInfo: [AnyHashable: Any]? {
        let pinned = SyncEngine.shared.store.isEffectivelyPinned(r)
        return ["pinned": pinned, "onMac": pinned || (badge != nil && badge != .cloud)]
    }

    var contentPolicy: NSFileProviderContentPolicy {
        if r.id == Store.rootID { return .downloadLazily }
        if r.pinned { return .downloadEagerlyAndKeepDownloaded }
        if r.lazy { return .downloadLazily }
        return .inherited
    }
}
