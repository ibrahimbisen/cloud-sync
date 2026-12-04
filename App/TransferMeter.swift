import AppKit

// MARK: - Overall transfer progress (menu): "12 of 48 files done"

/// Counts one direction (uploads or downloads) from the first file until nothing has moved for a few seconds.
///
/// Finished files come from the extension's counter. The system queues files itself and hands the extension at most
/// 20 at once, so the grand total comes from the system's global progress; without it, from the files seen so far.
/// "Always Keep on This Mac" folders are the exception: the system starts their downloads only a few at a time, so
/// its total covers a sliver of them. With a `backlog` (files in pinned folders not on disk yet) the batch counts
/// its own finished files against everything still to come.
struct TransferMeter {
    struct Side: Equatable {
        var done = 0, active = 0, total = 0
        var progress = 0.0               // finished files plus the finished part of the running ones
    }

    static let quietTime = 5.0           // the finished bar stays this long
    static let stallTime = 120.0         // files still to come but nothing moving: the bar waits this long, then goes
    private var base: Int?               // counter when this batch began
    private var idle: Int?               // counter when last seen idle
    private var quietSince: Double?
    private var counting = false         // this batch saw a backlog: done = own counter, total = done + what's left

    /// nil = nothing to show. `system`: files finished / in all, nil when the system has nothing running.
    /// `backlog`: files still to come in pinned folders, the running ones included (0 = none or unknown).
    mutating func update(counter: Int, active: Int, partial: Double, waiting: Int,
                         system: (done: Int, total: Int)?, backlog: Int = 0, now: Double) -> Side? {
        if active > 0 || system != nil {
            if base == nil { base = min(idle ?? counter, counter) }
            quietSince = nil
        } else if base == nil {
            idle = counter
            return nil
        } else {
            let since = quietSince ?? now
            quietSince = since
            // Pauses between the system's download rounds keep the batch (and its count) going.
            if now - since >= (backlog > 0 ? Self.stallTime : Self.quietTime) {
                base = nil; idle = counter; quietSince = nil; counting = false
                return nil
            }
        }
        if backlog > 0 { counting = true }
        let own = max(0, counter - (base ?? counter))
        var s = Side()
        s.active = active
        if counting {
            // The system's numbers restart with each of its rounds: count from the extension's counter instead.
            let systemLeft = system.map { max(0, $0.total - $0.done) } ?? 0
            s.done = own
            s.total = own + max(backlog, systemLeft, active + waiting)
        } else if quietSince != nil {                            // just finished: what really moved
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
    var floor = 0.0                      // the work done doesn't move back while transfers go on (holding(_:))

    var isEmpty: Bool { up == nil && down == nil }
    private var sides: [TransferMeter.Side] { [up, down].compactMap { $0 } }
    var done: Int { sides.reduce(0) { $0 + $1.done } }
    var total: Int { sides.reduce(0) { $0 + $1.total } }
    /// The bar. Full only when every file is done.
    var fraction: Double {
        guard total > 0 else { return 0 }
        let f = max(floor, sides.reduce(0) { $0 + $1.progress } / Double(total))
        return done >= total ? min(1, f) : min(0.99, f)
    }
    /// 100 % only when every file is done.
    var percent: Int { done >= total ? 100 : min(99, Int(fraction * 100)) }
    var title: String { "\(Self.n(done)) of \(Self.n(total)) file\(total == 1 ? "" : "s") done" }

    /// This summary with its bar not behind `previous` (the menu's last one) in work done: the files the previous bar
    /// showed as done still count, as a share of the new total. So the bar doesn't slip back while the total stays
    /// (the system's rounds restart, a running file's part drops), but when new files join a running batch (a folder
    /// just pinned, the backlog recounted) it follows done / total down instead of keeping the old percent
    /// (89 uploads at 88 %, then 13,346 pinned downloads joined: "189 of 13,549 files done 88%").
    /// A finished or hidden previous bar starts over.
    func holding(_ previous: TransferSummary?) -> TransferSummary {
        var t = self
        if !isEmpty, let p = previous, !p.isEmpty, p.done < p.total, total > 0 {
            t.floor = p.fraction * min(1, Double(p.total) / Double(total))
        }
        return t
    }

    static func n(_ v: Int) -> String { v.formatted(.number.grouping(.automatic)) }

    var lines: [String] { lines(short: false) }

    /// `short`: without "downloaded" / "uploaded", for big numbers that don't fit the menu's width.
    func lines(short: Bool) -> [String] {
        func line(_ arrow: String, _ verb: String, _ s: TransferMeter.Side?) -> String? {
            guard let s else { return nil }
            let left = s.total - s.done - s.active
            return "\(arrow) \(Self.n(s.done)) of \(Self.n(s.total))\(short ? "" : " " + verb)"
                + (s.active > 0 ? " · \(Self.n(s.active)) now" : "") + (left > 0 ? " · \(Self.n(left)) to go" : "")
        }
        return [line("↓", "downloaded", down), line("↑", "uploaded", up)].compactMap { $0 }
    }
}

/// Files left to download in "Always Keep on This Mac" folders (Store.pinnedBacklog), counted on a background queue
/// with its own database connection and cached: the count walks every pinned folder, too much for every second.
/// It is skipped while the database's change sequence stands still (downloads marked on disk, pins and server changes
/// all move it), so an idle Mac doesn't count at all.
final class PinnedBacklog {
    private let open: () -> Store?
    private let queue = DispatchQueue(label: "com.ibrahimbisen.cloudsync.backlog", qos: .utility)
    private let lock = NSLock()
    private var store: Store?                 // `queue` only
    private var seqAt: Int64?                 // `queue` only: change sequence of the last count
    private var count: Int?
    private var counterAt = 0                 // finished-download counter when `count` was taken
    private var countedAt = 0.0
    private var running = false
    private(set) var lastDuration = 0.0       // seconds the last real count took (--progress)

    init(open: @escaping () -> Store? = { try? Store() }) { self.open = open }

    /// Last count minus the files finished since (the database marks a download as on disk a little later), so the
    /// total stays put between counts. nil until the first count is in.
    func value(counter: Int) -> Int? {
        lock.lock(); defer { lock.unlock() }
        return count.map { max(0, $0 - max(0, counter - counterAt)) }
    }

    /// Counts again in the background when the last count is older than `maxAge` seconds and the database changed.
    func refresh(maxAge: Double, now: Double = Date().timeIntervalSince1970) {
        lock.lock()
        guard !running, now - countedAt >= maxAge else { lock.unlock(); return }
        running = true
        lock.unlock()
        queue.async { self.work(force: false) }
    }

    /// Pins changed: the next refresh counts again.
    func recount() {
        lock.lock(); countedAt = 0; lock.unlock()
        queue.async { self.seqAt = nil }
    }

    /// Counts now and waits for it (CLI, tests). Not from `queue`.
    func countNow() { queue.sync { work(force: true) } }

    /// Waits for a background count to finish (tests).
    func wait() { queue.sync {} }

    private func work(force: Bool) {
        let start = Date()
        var counter = 0, n: Int?
        if store == nil || store?.isReplaced == true { store = open() }
        if let s = store {
            let seq = s.currentSeq
            if force || seq != seqAt {
                counter = s.fileCounters().down
                n = s.pinnedBacklog()
                if n != nil { seqAt = seq }
            }
        }
        lock.lock()
        if let n { count = n; counterAt = counter; lastDuration = Date().timeIntervalSince(start) }
        countedAt = Date().timeIntervalSince1970
        running = false
        lock.unlock()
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
        for (c, (t, short)) in zip(captions, zip(s.lines, s.lines(short: true))) {
            c.stringValue = t
            if c.fittingSize.width > c.frame.width { c.stringValue = short }
        }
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
