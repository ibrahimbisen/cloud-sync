import Foundation

/// Limits how many file transfers (downloads + uploads) run at once in this process.
///
/// The limit is `Config.maxTransfers` (1…20), read again for every transfer, so a change in Preferences or
/// with `--parallel N` applies to the next transfer without a restart.
///
/// Protections:
/// - Large uploads (chunked, 16 MB in memory each) are capped at `bigCap`, so 20 of them can't use ~320 MB.
/// - Server overload (HTTP 429/502/503/504, timeouts, dropped connections): the limit is halved, then, after 10 s
///   without new trouble, grows back by one every 5 s. A home Nextcloud has few PHP workers; 20 PUTs at once can
///   use them all. (Before 4.5.3 it grew by one a second: back at 20 in half a minute, and the server choked again.)
/// - After an outage (`restrict`): starts again with a few transfers and grows the same way.
/// - A waiting transfer that is cancelled leaves the queue and never takes a slot; a slot is always given back.
final class TransferGate: @unchecked Sendable {
    static let shared = TransferGate()
    static let range = 1...20
    static let defaultLimit = 20
    static let bigCap = 3

    private let lock = NSLock()
    private var running = 0
    private var runningBig = 0
    private var ceiling = TransferGate.range.upperBound   // lowered by overload, grows back
    private var lastTrouble = 0.0

    /// The limit in force right now (the setting, lowered while the server is overloaded).
    var effectiveLimit: Int { lock.withLock { min(Config.maxTransfers, ceiling) } }
    var active: Int { lock.withLock { running } }

    /// Runs `op` holding a slot. Waits while all slots are taken. Throws DAVError.cancelled if cancelled while waiting.
    func run<T>(big: Bool, progress: Progress?, _ op: () async throws -> T) async throws -> T {
        while !tryAcquire(big: big) {
            if Task.isCancelled || progress?.isCancelled == true { throw DAVError.cancelled }
            try? await Task.sleep(nanoseconds: 150_000_000)
        }
        defer { release(big: big) }
        if Task.isCancelled || progress?.isCancelled == true { throw DAVError.cancelled }
        do {
            let r = try await op()
            succeeded()
            return r
        } catch {
            if Self.isOverload(error) { overloaded() }
            throw error
        }
    }

    private func tryAcquire(big: Bool) -> Bool {
        lock.withLock {
            let limit = min(Config.maxTransfers, ceiling)
            guard running < limit, !big || runningBig < Self.bigCap else { return false }
            running += 1
            if big { runningBig += 1 }
            return true
        }
    }

    private func release(big: Bool) {
        lock.withLock {
            running = max(0, running - 1)
            if big { runningBig = max(0, runningBig - 1) }
        }
    }

    private func overloaded() {
        lock.withLock {
            let now = Date().timeIntervalSince1970
            // One halving per burst: many transfers fail together when the server chokes.
            if now - lastTrouble > 2 { ceiling = max(1, min(ceiling, Config.maxTransfers) / 2) }
            lastTrouble = now
        }
    }

    /// Lowers the limit to `n` now (it grows back with success): the server just came back, parked work is released.
    func restrict(to n: Int) {
        lock.withLock {
            ceiling = max(1, min(ceiling, n))
            lastTrouble = Date().timeIntervalSince1970
        }
    }

    private func succeeded() {
        lock.withLock {
            let now = Date().timeIntervalSince1970
            if ceiling < Self.range.upperBound, now - lastTrouble > 10 {
                ceiling += 1
                lastTrouble = now - 5      // next step up after at least 5 s more of success
            }
        }
    }

    /// The server is overloaded (it refused or did not answer in time), as opposed to offline or a real error.
    static func isOverload(_ e: Error) -> Bool {
        guard let d = e as? DAVError else { return false }
        switch d {
        case .busy: return true
        case .http(let c): return c == 429
        default: return false
        }
    }
}

/// The slow start after server trouble (Extension/ServerHealth.swift): `startRate` new requests a second, doubling
/// every `rampDoubling` s, no limit from `freeRate` on. Here, without the server, so tools/meter-tests can run it.
enum SlowStart {
    static let startRate = 2.0, rampDoubling = 10.0, freeRate = 40.0

    static let maxHold = 30.0, maxAsked = 120.0

    /// Seconds without new work after trouble: 2, 4, 8, 16, 30 (`level` 1 to 5), or as long as the server asked for
    /// (`Retry-After`), at most 2 minutes. Before, only the request that got the Retry-After kept to it.
    static func hold(level: Int, asked: Double) -> Double { max(min(maxHold, pow(2, Double(level))), min(asked, maxAsked)) }

    /// Seconds after `rampFrom` at which the rate reaches `freeRate` (about 43 s).
    static var freeAfter: Double { rampDoubling * log2(freeRate / startRate) }

    /// A caller's turn at `now`: how long it waits and the next free slot (nil: the ramp is over, no limit). Each slot
    /// is `1 / rate` after the one before, at the rate of that slot's own time (before 4.5.13: of the time the caller
    /// asked, so a burst of 500 at the start went at 2 a second, 250 s for the last one, though there is no limit
    /// after 43 s). No wait goes past the time the ramp ends.
    static func turn(now: Double, rampFrom: Double, nextSlot: Double) -> (wait: Double, nextSlot: Double)? {
        let freeAt = rampFrom + freeAfter
        if now >= freeAt { return nil }
        let slot = max(nextSlot, now)
        if slot >= freeAt { return (freeAt - now, slot) }
        let rate = startRate * pow(2, (slot - rampFrom) / rampDoubling)
        return (slot - now, slot + 1 / rate)
    }
}
