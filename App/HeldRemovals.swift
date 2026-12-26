import AppKit

/// Asks what to do with the items that the server lost at once and that stay on this Mac until the user agrees
/// (RemovalCheck, Store.heldRemovals). A plain alert; the window has the same question ("heldRemovals",
/// "approveRemovals").
enum RemovalQuestion {
    static func menuTitle(_ n: Int) -> String { "Review \(TransferSummary.n(n)) Item\(n == 1 ? "" : "s") Removed Online…" }
    static func status(_ n: Int) -> String { "\(TransferSummary.n(n)) item\(n == 1 ? " is" : "s are") no longer online" }

    /// True when the user agreed and the next check removes them.
    static func ask(_ store: Store) -> Bool {
        guard let held = store.heldRemovals() else { return false }
        let n = held.count
        let alert = NSAlert()
        alert.messageText = "The server no longer has \(TransferSummary.n(n)) item\(n == 1 ? "" : "s")"
        alert.informativeText = "Much was removed online at once, or the server lost it. Nothing is removed from this Mac until you decide. "
            + "If you did not expect this, keep the items and check the server first."
        let text = NSTextView(frame: NSRect(x: 0, y: 0, width: 420, height: 160))
        text.string = held.names.joined(separator: "\n") + (n > held.names.count ? "\n… and \(TransferSummary.n(n - held.names.count)) more" : "")
        text.isEditable = false
        let scroll = NSScrollView(frame: text.frame)
        scroll.documentView = text
        scroll.hasVerticalScroller = true
        alert.accessoryView = scroll
        alert.addButton(withTitle: "Keep on This Mac")
        alert.addButton(withTitle: "Remove from This Mac")
        NSApp.activate(ignoringOtherApps: true)
        guard alert.runModal() == .alertSecondButtonReturn else { return false }
        if store.approveRemovals(token: held.token) { return true }
        let changed = NSAlert()
        changed.messageText = "The list has changed"
        changed.informativeText = "Nothing was removed. Please look at the list again."
        changed.runModal()
        return false
    }
}
