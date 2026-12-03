import Foundation

/// Limits how many file transfers (downloads + uploads) run at once in this process.
///
/// The limit is `Config.maxTransfers` (1…20), read again for every transfer, so a change in Preferences or
/// with `--parallel N` applies to the next transfer without a restart.
///
/// Protections:
/// - Large uploads (chunked, 16 MB in memory each) are capped at `bigCap`, so 20 of them can't use ~320 MB.
/// - Server overload (HTTP 429/502/503/504, timeouts): the limit is halved, then grows back by one every
///   10 s without new trouble. A home Nextcloud has few PHP workers; 20 PUTs at once can use them all.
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

    private func succeeded() {
        lock.withLock {
            let now = Date().timeIntervalSince1970
            if ceiling < Self.range.upperBound, now - lastTrouble > 10 {
                ceiling += 1
                lastTrouble = now - 9      // next step up after at least 1 s more of success
            }
        }
    }

    /// The server is overloaded (it refused or did not answer in time), as opposed to offline or a real error.
    static func isOverload(_ e: Error) -> Bool {
        guard let d = e as? DAVError else { return false }
        switch d {
        case .busy: return true
        case .unreachable(let s): return s == "timed out"        // only lowers the limit; still reported offline
        case .http(let c): return c == 429
        default: return false
        }
    }
}
