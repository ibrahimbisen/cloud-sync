import Foundation

/// What the extension knows about the server right now: reachable, busy or gone. Paces new work accordingly.
///
/// Before 4.5.3 one slow status.php (4 s) made every request of the next 8 s fail as "server unreachable" without
/// trying, and so did every HTTP 502/503 and timeout. macOS then parks ALL uploads; 5 s after the next answer they
/// were all released at once onto a server that was only overloaded, which failed them again (2026-12-12: 16,186
/// failures in 4 minutes, 13,359 files retried 10–12 times, ~54 uploads an hour).
///
/// Now:
/// - "Unreachable" needs `connectStrikes` requests in a row that could not connect (no network, refused, name not
///   found), or `anyStrikes` in a row without any answer (timeouts count: a server that is switched off also only
///   times out). Strikes are at least `strikeGap` apart (20 requests failing together are one), and any HTTP answer,
///   a 502 included, clears them: a server that answers is not unreachable.
/// - Trouble (HTTP 429/502/503/504 and the like, a timeout, a dropped connection) holds new work for 2, 4, 8, 16, 30 s
///   (or as long as the server's Retry-After says), then lets it in a few at a time (SlowStart,
///   Shared/TransferGate.swift): 2 a second, doubling every 10 s, free again at 40 a second.
///   TransferGate halves the parallel transfers on its own. The item that hit the trouble gets a retryable error of
///   its own (SyncEngine.fpError), not the global one.
/// - Back after "unreachable": the same slow start (`recovered`), so the parked work comes in gradually.
final class ServerHealth: @unchecked Sendable {
    enum State { case ok, busy, offline }

    static let okAge = 30.0              // an answer this fresh needs no status check
    static let probeTimeout = 8.0
    static let offlineProbeGap = 5.0     // while unreachable: one status check per this many seconds
    static let strikeGap = 4.0
    static let connectStrikes = 3, anyStrikes = 5

    private let lock = NSLock()
    private var connect = 0, silent = 0, lastStrike = 0.0
    private var offline = false
    private var lastAnswer = 0.0
    private var lastProbe = 0.0
    private var probe: Task<State, Never>?
    private var level = 0                // trouble rounds in a row
    private var holdUntil = 0.0          // no new work before this
    private var rampFrom = 0.0           // slow start since then (0 = no limit)
    private var nextSlot = 0.0

    /// Called (outside the lock) when the state flips, and for every request that could not connect.
    var onOffline: (() -> Void)?
    var onBack: (() -> Void)?
    var onNoConnect: (() -> Void)?

    private static var now: Double { Date().timeIntervalSince1970 }

    var isOffline: Bool { lock.withLock { offline } }

    /// For the log: "level 2, hold 3.5 s".
    var summary: String {
        lock.withLock {
            let now = Self.now
            return "strikes \(connect)+\(silent), level \(level), hold \(String(format: "%.1f", max(0, holdUntil - now))) s"
                + (rampFrom > 0 ? ", slow start" : "")
        }
    }

    // MARK: - What happened

    /// The server (or the proxy in front of it) answered with this HTTP status.
    func answered(_ status: Int) {
        let back: Bool = lock.withLock {
            connect = 0; silent = 0
            lastAnswer = Self.now
            defer { offline = false }
            return offline
        }
        if WebDAV.meansTrouble(status) { trouble() }
        if back {
            recovered()
            onBack?()
        }
    }

    /// A request got no answer. `connect`: no connection could be made at all.
    func noAnswer(connect noConnect: Bool) {
        let gone: Bool = lock.withLock {
            let now = Self.now
            if now - lastStrike >= Self.strikeGap {
                if noConnect { connect += 1 } else { silent += 1 }
                lastStrike = now
            }
            guard !offline, connect >= Self.connectStrikes || connect + silent >= Self.anyStrikes else { return false }
            offline = true
            return true
        }
        trouble()
        if noConnect { onNoConnect?() }
        if gone { onOffline?() }
    }

    /// Requests go another way now (the app's relay): what failed before says nothing about it.
    func forgive() {
        lock.withLock { connect = 0; silent = 0; offline = false; lastProbe = 0; lastAnswer = 0 }
    }

    /// The server is back after "unreachable": let the parked work in slowly.
    func recovered() {
        lock.withLock {
            let now = Self.now
            level = 0
            holdUntil = min(holdUntil, now)
            rampFrom = now
            nextSlot = max(nextSlot, now)
        }
        TransferGate.shared.restrict(to: 2)
    }

    /// One round of trouble: a hold (longer each round), then a slow start. Failures of requests already on their way
    /// when the hold began belong to the same round.
    private func trouble() {
        let hold: Double? = lock.withLock {
            let now = Self.now
            let asked = WebDAV.askedPause.withLock { $0 } - now
            guard now >= holdUntil else {
                let until = now + min(asked, SlowStart.maxAsked)
                if until > holdUntil { holdUntil = until; rampFrom = until; nextSlot = until }
                return nil
            }
            level = max(0, level - Int(min(100, (now - holdUntil) / 30)))      // calm for a while: shorter holds again
            level = min(level + 1, 5)
            let hold = SlowStart.hold(level: level, asked: asked)
            holdUntil = now + hold
            rampFrom = holdUntil
            nextSlot = holdUntil
            return hold
        }
        if let hold { log.notice("server busy or slow: new work waits \(Int(hold)) s, then starts a few at a time") }
    }

    // MARK: - Before a request

    /// Waits until new work may start: the end of a hold, then a turn in the slow start. Returns at once while the
    /// server is fine.
    func admit() async {
        for _ in 0..<50 {
            let (wait, held): (Double, Bool) = lock.withLock {
                let now = Self.now
                if now < holdUntil { return (holdUntil - now + Double.random(in: 0...0.3), true) }
                guard rampFrom > 0 else { return (0, false) }
                guard let t = SlowStart.turn(now: now, rampFrom: rampFrom, nextSlot: nextSlot) else {
                    rampFrom = 0
                    return (0, false)
                }
                nextSlot = t.nextSlot
                return (t.wait, false)
            }
            if wait <= 0 { return }
            try? await Task.sleep(nanoseconds: UInt64(wait * 1_000_000_000))
            if !held, lock.withLock({ Self.now >= holdUntil }) { return }
        }
    }

    /// The state, asking status.php only if there is doubt: no answer of any kind for `okAge`, strikes open, or
    /// "unreachable" (then at most every `offlineProbeGap`). Requests arriving together share one check.
    func check() async -> State {
        let (known, running): (State?, Task<State, Never>?) = lock.withLock {
            let now = Self.now
            if !offline, connect + silent == 0, now - lastAnswer < Self.okAge { return (.ok, nil) }
            if let probe { return (nil, probe) }
            if now - lastProbe < (offline ? Self.offlineProbeGap : Self.strikeGap) { return (offline ? .offline : .busy, nil) }
            lastProbe = now
            let t = Task { await self.runProbe() }
            probe = t
            return (nil, t)
        }
        if let known { return known }
        return await running?.value ?? .busy
    }

    private func runProbe() async -> State {
        let r = await WebDAV.probeStatus(timeout: Self.probeTimeout)
        var state = State.busy
        switch r {
        case .ok: answered(200); state = .ok
        case .busy: answered(503)
        case .noAnswer(let c): noAnswer(connect: c)
        }
        return lock.withLock {
            probe = nil
            return offline ? .offline : state
        }
    }
}

/// Are uploads going on? Then the big background downloads hold back (a folder zip waits up to
/// ZipPrefetch.uploadsFirst for a pause, the app's download pump asks for a few files instead of 40): the home
/// server is slow at both together, and new files that exist only on this Mac matter more. Hold back, not stop:
/// 4.5.3 stopped them for as long as uploads went on, which on a Mac that keeps saving files is always.
///
/// "Going on": at least `inFlightBusy` uploads or changes in the extension right now, or `startsBusy` started in the
/// last `window` seconds. The app's pump reads the time of the last "yes" from the shared defaults.
final class UploadLoad: @unchecked Sendable {
    static let inFlightBusy = 5, startsBusy = 10, window = 120.0

    private let lock = NSLock()
    private var inFlight = Set<String>()
    private var starts: [Double] = []
    private var stampedAt = 0.0

    func began(_ key: String) {
        lock.withLock {
            inFlight.insert(key)
            starts.append(Date().timeIntervalSince1970)
            if starts.count > 200 { starts.removeFirst(starts.count - 200) }
        }
        _ = busy
    }

    func ended(_ key: String) {
        lock.withLock { _ = inFlight.remove(key) }
        _ = busy
    }

    var busy: Bool {
        let now = Date().timeIntervalSince1970
        let (yes, stamp): (Bool, Bool) = lock.withLock {
            starts.removeAll { now - $0 > Self.window }
            let yes = inFlight.count >= Self.inFlightBusy || starts.count >= Self.startsBusy
            let stamp = yes && now - stampedAt > 10
            if stamp { stampedAt = now }
            return (yes, stamp)
        }
        if stamp { Config.defaults.set(now, forKey: Config.Key.uploadsBusyAt) }
        return yes
    }
}
