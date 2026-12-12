import Foundation
import Network

/// Watches the network (NWPathMonitor) and asks status.php whether the server is reachable.
/// Online: re-checks every 60 s. Offline: backs off 5 s, 10 s, 20 s, 40 s, 60 s. Two failed checks in a row = offline.
final class Reachability {
    private(set) var isReachable: Bool?
    var onChange: ((Bool) -> Void)?
    private let monitor = NWPathMonitor()
    private var timer: Timer?
    private var failures = 0

    func start() {
        monitor.pathUpdateHandler = { [weak self] _ in
            ServerAddress.forget()           // new network: the cached name lookup belongs to the old one
            DispatchQueue.main.async { self?.check() }
        }
        monitor.start(queue: DispatchQueue.global(qos: .utility))
        check()
    }

    /// Calls back on the main queue.
    func check(_ done: ((Bool) -> Void)? = nil) {
        Task.detached {
            WebDAV.routeAroundBrokenDNS()
            if ServerAddress.lookupFails { await ServerAddress.refreshFromPublicDNS() }
            let ok = await WebDAV.serverStatus(timeout: 8)
            DispatchQueue.main.async {
                self.update(ok)
                done?(ok)
            }
        }
    }

    private func update(_ ok: Bool) {
        failures = ok ? 0 : failures + 1
        // One slow answer from a busy server is not "offline": while online, a failed check counts only when the
        // next one (5 s later) fails too.
        if ok || failures >= 2 || isReachable != true {
            ReachCache.set(ok)
            let changed = isReachable != ok
            isReachable = ok
            if changed { onChange?(ok) }
        }
        let delay = ok ? 60 : min(60, 5 * pow(2, Double(min(max(failures - 1, 0), 4))))
        timer?.invalidate()
        timer = Timer.scheduledTimer(withTimeInterval: delay, repeats: false) { [weak self] _ in self?.check() }
    }
}
