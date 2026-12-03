import AppKit

// MARK: - Overall transfer progress (menu): "12 of 48 files done"

/// Counts one direction (uploads or downloads) from the first file until nothing has moved for a few seconds.
///
/// Finished files come from the extension's counter. The system queues files itself and hands the extension at most
/// 20 at once, so the grand total comes from the system's global progress; without it, from the files seen so far.
struct TransferMeter {
    struct Side: Equatable {
        var done = 0, active = 0, total = 0
        var progress = 0.0               // finished files plus the finished part of the running ones
    }

    static let quietTime = 5.0           // the finished bar stays this long
    private var base: Int?               // counter when this batch began
    private var idle: Int?               // counter when last seen idle
    private var quietSince: Double?

    /// nil = nothing to show. `system`: files finished / in all, nil when the system has nothing running.
    mutating func update(counter: Int, active: Int, partial: Double, waiting: Int,
                         system: (done: Int, total: Int)?, now: Double) -> Side? {
        if active > 0 || system != nil {
            if base == nil { base = min(idle ?? counter, counter) }
            quietSince = nil
        } else if base == nil {
            idle = counter
            return nil
        } else {
            let since = quietSince ?? now
            quietSince = since
            if now - since >= Self.quietTime { base = nil; idle = counter; quietSince = nil; return nil }
        }
        let own = max(0, counter - (base ?? counter))
        var s = Side()
        s.active = active
        if quietSince != nil {                                   // just finished: what really moved
            guard own > 0 else { return nil }
            s.done = own
            s.total = own + waiting
        } else if let system {
            // Follows the system's total down too: after an app update it lists files it only needs to check.
            s.done = system.done
            s.total = max(system.total, s.done + active)
        } else {
            s.done = own
            s.total = own + active + waiting
        }
        s.progress = min(Double(s.total), Double(s.done) + min(partial, Double(active)))
        guard s.total > 0 else { return nil }
        return s
    }
}

/// Both directions together, as the menu shows them.
struct TransferSummary: Equatable {
    var up: TransferMeter.Side?
    var down: TransferMeter.Side?

    var isEmpty: Bool { up == nil && down == nil }
    private var sides: [TransferMeter.Side] { [up, down].compactMap { $0 } }
    var done: Int { sides.reduce(0) { $0 + $1.done } }
    var total: Int { sides.reduce(0) { $0 + $1.total } }
    var fraction: Double { total > 0 ? sides.reduce(0) { $0 + $1.progress } / Double(total) : 0 }
    /// 100 % only when every file is done.
    var percent: Int { done >= total ? 100 : min(99, Int(fraction * 100)) }
    var title: String { "\(done) of \(total) file\(total == 1 ? "" : "s") done" }

    var lines: [String] {
        func line(_ arrow: String, _ verb: String, _ s: TransferMeter.Side?) -> String? {
            guard let s else { return nil }
            let left = s.total - s.done - s.active
            return "\(arrow) \(s.done) of \(s.total) \(verb)" + (s.active > 0 ? " · \(s.active) now" : "")
                + (left > 0 ? " · \(left) to go" : "")
        }
        return [line("↓", "downloaded", down), line("↑", "uploaded", up)].compactMap { $0 }
    }
}

/// Menu row: overall count and percent, a green bar, one line per direction.
final class OverallRow: NSView {
    private let title = NSTextField(labelWithString: "")
    private let percent = NSTextField(labelWithString: "")
    private let bar: GreenBar
    private var captions: [NSTextField] = []

    static func height(lines: Int) -> CGFloat { 44 + CGFloat(lines) * 16 }

    init(lines: Int) {
        let w: CGFloat = 320, h = Self.height(lines: lines)
        bar = GreenBar(frame: NSRect(x: 14, y: h - 36, width: w - 28, height: 8))
        super.init(frame: NSRect(x: 0, y: 0, width: w, height: h))
        title.font = .monospacedDigitSystemFont(ofSize: 13, weight: .semibold)
        title.lineBreakMode = .byTruncatingTail
        title.frame = NSRect(x: 14, y: h - 22, width: 230, height: 17)
        percent.font = .monospacedDigitSystemFont(ofSize: 13, weight: .semibold)
        percent.alignment = .right
        percent.frame = NSRect(x: w - 74, y: h - 22, width: 60, height: 17)
        [title, percent, bar].forEach(addSubview)
        for i in 0..<lines {
            let c = NSTextField(labelWithString: "")
            c.font = .monospacedDigitSystemFont(ofSize: 11, weight: .regular)
            c.textColor = .secondaryLabelColor
            c.lineBreakMode = .byTruncatingTail
            c.frame = NSRect(x: 14, y: h - 56 - CGFloat(i) * 16, width: w - 28, height: 15)
            captions.append(c)
            addSubview(c)
        }
    }

    required init?(coder: NSCoder) { fatalError() }

    func update(_ s: TransferSummary) {
        title.stringValue = s.title
        percent.stringValue = "\(s.percent)%"
        bar.fraction = s.fraction
        for (c, t) in zip(captions, s.lines) { c.stringValue = t }
        setAccessibilityLabel(([s.title] + s.lines).joined(separator: ", "))
    }
}

/// NSProgressIndicator turns gray in menus, so the bar is drawn here.
private final class GreenBar: NSView {
    var fraction = 0.0 { didSet { if fraction != oldValue { needsDisplay = true } } }

    override func draw(_ dirtyRect: NSRect) {
        let r = bounds.height / 2
        NSColor.quaternaryLabelColor.setFill()
        NSBezierPath(roundedRect: bounds, xRadius: r, yRadius: r).fill()
        let f = max(0, min(1, fraction))
        guard f > 0 else { return }
        var b = bounds
        b.size.width = max(bounds.height, bounds.width * f)
        NSColor.systemGreen.setFill()
        NSBezierPath(roundedRect: b, xRadius: r, yRadius: r).fill()
    }
}

/// "Show files" / "Hide files": opens and closes the per-file list without closing the menu.
final class DisclosureRow: NSView {
    private let label = NSTextField(labelWithString: "")
    private let arrow = NSImageView(frame: NSRect(x: 14, y: 5, width: 12, height: 14))
    private let run: () -> Void
    private var hover = false { didSet { needsDisplay = true; colors() } }

    init(run: @escaping () -> Void) {
        self.run = run
        super.init(frame: NSRect(x: 0, y: 0, width: 320, height: 24))
        label.font = .systemFont(ofSize: 12)
        label.frame = NSRect(x: 32, y: 4, width: 270, height: 16)
        [arrow, label].forEach(addSubview)
        colors()
    }

    required init?(coder: NSCoder) { fatalError() }

    func update(open: Bool, count: Int) {
        label.stringValue = open ? "Hide files" : "Show files (\(count))"
        arrow.image = NSImage(systemSymbolName: open ? "chevron.down" : "chevron.right", accessibilityDescription: nil)?
            .withSymbolConfiguration(.init(pointSize: 10, weight: .semibold))
        setAccessibilityRole(.button)
        setAccessibilityLabel(label.stringValue)
    }

    override func accessibilityPerformPress() -> Bool { run(); return true }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: bounds, options: [.mouseEnteredAndExited, .activeAlways], owner: self))
    }

    override func draw(_ dirtyRect: NSRect) {
        guard hover else { return }
        NSColor.selectedContentBackgroundColor.setFill()
        NSBezierPath(roundedRect: bounds.insetBy(dx: 5, dy: 0), xRadius: 6, yRadius: 6).fill()
    }

    override func mouseEntered(with event: NSEvent) { hover = true }
    override func mouseExited(with event: NSEvent) { hover = false }
    override func mouseUp(with event: NSEvent) { run() }

    private func colors() {
        label.textColor = hover ? .white : .secondaryLabelColor
        arrow.contentTintColor = hover ? .white : .secondaryLabelColor
    }
}
