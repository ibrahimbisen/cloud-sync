import AppKit

// MARK: - Overall transfer progress (menu): "12 of 48 files done"

/// Counts one direction (uploads or downloads) from the first file until nothing has moved for a few seconds.
///
/// Finished files come from the extension's counter. The system queues files itself and hands the extension at most
/// 20 at once, so the grand total comes from the system's global progress; without it, from the files seen so far.
///
/// "Always Keep on This Mac" folders are counted from the database instead (`pinned`): the files in those folders on
/// the Mac (the green check) and those still to come. macOS starts their downloads a few at a time, pauses for minutes
/// between rounds and may stop for long, so its own numbers say little. While any pinned file is missing the bar
/// stays, moving or not: "N of M files done" is the files that arrived since the batch began out of those plus the
/// ones still missing. A file moves from "to come" to "done" in one step, so M stays put while files arrive; it grows
/// only when files join (a folder pinned, new files on the server) and shrinks only when they leave (unpinned,
/// deleted). 100 % only when none is missing. (4.5.1 dropped the bar 2 minutes after macOS paused, and the menu said
/// "Up to date" with 13,186 files still in the cloud.)
struct TransferMeter {
    struct Side: Equatable {
        var done = 0, active = 0, total = 0
        var progress = 0.0               // finished files plus the finished part of the running ones
        var ready = 0                    // pinned: files unpacked in the zip cache, waiting for macOS to take them
        var stalled = false              // pinned: files missing and macOS isn't downloading any right now
        var left: Int { max(0, total - done) }
    }

    /// Files in "Always Keep on This Mac" folders (Store.pinnedCounts).
    struct Pinned: Equatable {
        var onMac = 0, left = 0
    }

    static let quietTime = 5.0           // the finished bar stays this long
    static let stallTime = 15.0          // pinned files missing and nothing moved this long: "waiting for macOS"
    private var base: Int?               // counter when this batch began
    private var idle: Int?               // counter when last seen idle
    private var quietSince: Double?
    private var pinStart: Int?           // pinned files on the Mac when this pinned batch began
    private var pinDoneAt: Double?       // every pinned file arrived: the full bar shows for quietTime
    private var pinMovedAt: Double?      // pinned batch: last time something downloaded or arrived
    private var pinLastOnMac: Int?
    private var sysBase: Int?            // counter when the system's current round began (minus what it had done)
    private var sysLast: (done: Int, total: Int)?

    /// nil = nothing to show. `system`: files finished / in all, nil when the system has nothing running.
    /// `pinned`: files in pinned folders (nil = not counted yet). `ready`: of the missing ones, files in the zip cache.
    mutating func update(counter: Int, active: Int, partial: Double, waiting: Int,
                         system: (done: Int, total: Int)?, pinned: Pinned? = nil, ready: Int = 0, now: Double) -> Side? {
        // Where the system's round began, in the extension's counter. A round that starts over (its done or its total
        // goes down) begins again here.
        if let system {
            if sysBase == nil || sysLast.map({ system.done < $0.done || system.total < $0.total }) == true {
                sysBase = counter - system.done
            }
            sysLast = system
        } else {
            sysBase = nil; sysLast = nil
        }
        if let p = pinned, p.left > 0 || pinStart != nil {
            return pinnedSide(p, counter: counter, active: active, partial: partial, system: system, ready: ready, now: now)
        }
        if active > 0 || system != nil {
            if base == nil { base = min(idle ?? counter, counter) }
            quietSince = nil
        } else if base == nil {
            idle = counter
            return nil
        } else {
            let since = quietSince ?? now
            quietSince = since
            if now - since >= Self.quietTime {
                base = nil; idle = counter; quietSince = nil
                return nil
            }
        }
        let own = max(0, counter - (base ?? counter))
        var s = Side()
        s.active = active
        if quietSince != nil {                                   // just finished: what really moved
            guard own > 0 else { return nil }
            s.done = own
            s.total = own + waiting
        } else if let system {
            // The system knows how many files are still to go (its total minus its done; it follows that down too:
            // after an app update it lists files it only needs to check). Its "done" is not the batch's, though: it
            // starts over whenever the system rebuilds its progress, so after hours of uploads the menu said
            // "1 of 15,869 uploaded" (2026-12-12). Done is what the extension finished since the batch began, if more.
            // The system hears of a finished file seconds after the extension counted it: files the extension finished
            // in this round are no longer to go, even if the system still lists them (15 uploads showed as
            // "15 of 22 uploaded", 2026-12-15).
            let roundDone = min(system.total, max(system.done, counter - (sysBase ?? counter)))
            s.done = max(own, system.done)
            s.total = s.done + max(system.total - roundDone, active)
        } else {
            s.done = own
            s.total = own + active + waiting
        }
        s.progress = min(Double(s.total), Double(s.done) + min(partial, Double(active)))
        guard s.total > 0 else { return nil }
        return s
    }

    private mutating func pinnedSide(_ p: Pinned, counter: Int, active: Int, partial: Double,
                                     system: (done: Int, total: Int)?, ready: Int, now: Double) -> Side? {
        // The counter-based batch ends here: its files are counted with the pinned ones.
        base = nil; idle = counter; quietSince = nil
        var s = Side()
        if p.left > 0 {
            pinDoneAt = nil
            let start = min(pinStart ?? p.onMac, p.onMac)       // files left the pinned set (unpinned): count from there
            pinStart = start
            s.done = p.onMac - start
            s.total = s.done + p.left
            s.active = active
            s.ready = min(ready, p.left)
            // Moving = a file arrived or the extension is downloading one. Not macOS's own progress: it stands
            // there for as long as files are asked for (the pump asks all the time), also while nothing downloads
            // for hours, and the menu said "Downloading 122,614 files" with the extension not even running.
            if active > 0 || pinLastOnMac.map({ p.onMac > $0 }) == true { pinMovedAt = now }
            pinLastOnMac = p.onMac
            s.stalled = active == 0 && now - (pinMovedAt ?? -.infinity) >= Self.stallTime
            s.progress = min(Double(s.total), Double(s.done) + min(partial, Double(min(active, p.left))))
            return s
        }
        // None missing: the full bar for a moment, then nothing.
        let start = pinStart ?? p.onMac
        let since = pinDoneAt ?? now
        pinDoneAt = since
        if now - since >= Self.quietTime || p.onMac <= start {
            pinStart = nil; pinDoneAt = nil; pinMovedAt = nil; pinLastOnMac = nil
            return nil
        }
        s.done = p.onMac - start
        s.total = s.done
        s.progress = Double(s.total)
        return s
    }
}

// MARK: - Menu-bar icon

/// Which symbol the menu bar shows. Up, down or both only while files really move: macOS's own progress (it runs on
/// for up to 2 s after the last byte), files that wait and pinned files still to come never make an arrow.
///
/// Until 4.5.18 every busy state was one symbol (a round arrow), and a small file showed it for about as long as it
/// moved: 0.6 to 2 s. Now a transfer that was only seen for a moment, or only by the bytes it left in the counter
/// (a download under a second has no row in the database, `Transfers.rowDelay`), stays for `hold` seconds.
struct ActivityIcon {
    static let plain = "icloud", working = "arrow.clockwise.icloud"
    static let up = "icloud.and.arrow.up", down = "icloud.and.arrow.down", both = "arrow.up.arrow.down"
    static let hold = 3.0                // a transfer shows at least this long
    static let silence = 30.0            // a running transfer without a byte for this long doesn't show as moving

    /// The symbol for the menu's state (`base`) and the directions that show. Error, offline and sign-in stay.
    static func symbol(base: String, up: Bool, down: Bool) -> String {
        guard base == plain || base == working else { return base }
        switch (up, down) {
        case (true, true): return both
        case (true, false): return self.up
        case (false, true): return self.down
        case (false, false): return base
        }
    }

    /// What VoiceOver says for a symbol.
    static func label(_ symbol: String) -> String {
        switch symbol {
        case up: return "Cloud Sync, uploading"
        case down: return "Cloud Sync, downloading"
        case both: return "Cloud Sync, uploading and downloading"
        default: return "Cloud Sync"
        }
    }

    /// One direction, over time.
    struct Side {
        private var bytes: Int64?                // at the last look
        private var bytesAt = -Double.infinity   // the last time they grew
        private var startedAt: Double?           // when the transfers running now were first seen
        private var until = -Double.infinity

        /// Whether the direction shows now. `rowAt`: when a running transfer last began or moved (nil = none runs).
        /// `bytes`: a counter that only grows while data moves (nil = not readable now).
        mutating func update(rowAt: Double?, bytes new: Int64?, now: Double) -> Bool {
            var moved = false
            if let new {
                if let old = bytes, new > old { moved = true; bytesAt = now }
                bytes = new                      // the first look, or a counter that started over: only a new start
            }
            let running = rowAt.map { now - max($0, bytesAt) <= ActivityIcon.silence } ?? false
            if running, startedAt == nil { startedAt = now }
            // Only bytes hold the icon (an "upload" that turned out unchanged sends none), and from the transfer's
            // start: after a long one it goes at once.
            if moved { until = max(until, (startedAt ?? now) + ActivityIcon.hold) }
            if !running { startedAt = nil }
            if until - now > ActivityIcon.hold { until = now }       // the clock was set back
            return running || now < until
        }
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
    /// 100 % only when every file is done. Never out of line with the counts next to it: at least done / total, and
    /// short of the next file's share (running files and a held bar move it only within the file under way). The bar
    /// alone said "0 of 761 files done 1%" after uploads finished and the backlog joined.
    var percent: Int {
        guard total > 0 else { return 0 }
        if done >= total { return 100 }
        let low = done * 100 / total                              // floor(done / total)
        let high = max(low, ((done + 1) * 100 + total - 1) / total - 1)   // below (done + 1) / total
        return min(99, max(low, min(high, Int(fraction * 100))))
    }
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

/// Files in "Always Keep on This Mac" folders, on the Mac and still to come (Store.pinnedCounts), counted on a
/// background queue with its own database connection and cached: the count walks every pinned folder, too much for
/// every second. It is skipped while the database's change sequence stands still (files marked on the Mac, pins and
/// server changes all move it), so an idle Mac doesn't count at all. The extension marks a file on the Mac as soon as
/// it hands it to macOS (SyncEngine.handedOver), so the count is the truth, without guessing from counters.
final class PinnedBacklog {
    private let open: () -> Store?
    private let queue = DispatchQueue(label: "com.ibrahimbisen.cloudsync.backlog", qos: .utility)
    private let lock = NSLock()
    private var store: Store?                 // `queue` only
    private var seqAt: Int64?                 // `queue` only: change sequence of the last count
    private var count: TransferMeter.Pinned?
    private var countedAt = 0.0
    private var running = false
    private(set) var lastDuration = 0.0       // seconds the last real count took (--progress)

    init(open: @escaping () -> Store? = { try? Store() }) { self.open = open }

    /// The last count. nil until the first count is in.
    var value: TransferMeter.Pinned? { lock.withLock { count } }

    /// Files still to come in pinned folders (0 until counted).
    var left: Int { value?.left ?? 0 }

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
        var n: (onMac: Int, left: Int)?
        if store == nil || store?.isReplaced == true { store = open() }
        if let s = store {
            let seq = s.currentSeq
            if force || seq != seqAt {
                n = s.pinnedCounts()
                if n != nil { seqAt = seq }
            }
        }
        lock.lock()
        if let n { count = TransferMeter.Pinned(onMac: n.onMac, left: n.left); lastDuration = Date().timeIntervalSince(start) }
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
