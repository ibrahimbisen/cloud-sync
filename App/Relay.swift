import Foundation
import Network

/// Loopback HTTPS relay for the File Provider extension.
///
/// macOS can block the extension from the local network (Local Network privacy) while allowing this app,
/// and the server only exists on the home network. The extension then sends its requests through this
/// relay as an HTTP CONNECT proxy on 127.0.0.1 (loopback is exempt). TLS stays end to end.
/// Only CONNECT to the Cloud Sync server on port 443 is accepted.
final class Relay {
    static let shared = Relay()
    private let queue = DispatchQueue(label: "com.ibrahimbisen.cloudsync.relay")
    private var listener: NWListener?
    private var tunnels: [ObjectIdentifier: Tunnel] = [:]

    func start() {
        queue.async { self.listen() }
    }

    /// Clears the published port (app quitting).
    func stop() {
        Config.defaults.set(0, forKey: Config.Key.relayPort)
        Config.defaults.set(0, forKey: Config.Key.relayPID)
        Notify.post(Notify.relay)
    }

    private func listen() {
        let params = NWParameters.tcp
        params.requiredLocalEndpoint = .hostPort(host: .ipv4(.loopback), port: .any)
        params.acceptLocalOnly = true
        guard let l = try? NWListener(using: params) else { retryLater(); return }
        l.stateUpdateHandler = { [weak self, weak l] state in
            guard let self else { return }
            switch state {
            case .ready:
                guard let port = l?.port?.rawValue else { return }
                Config.defaults.set(Int(port), forKey: Config.Key.relayPort)
                Config.defaults.set(Int(getpid()), forKey: Config.Key.relayPID)
                Notify.post(Notify.relay)
            case .failed:
                l?.cancel()
                self.stop()
                self.retryLater()
            default: break
            }
        }
        l.newConnectionHandler = { [weak self] c in self?.accept(c) }
        listener = l
        l.start(queue: queue)
    }

    private func retryLater() {
        queue.asyncAfter(deadline: .now() + 5) { self.listen() }
    }

    private func accept(_ client: NWConnection) {
        let t = Tunnel(client: client, queue: queue)
        let key = ObjectIdentifier(t)
        tunnels[key] = t
        t.onClose = { [weak self] in self?.tunnels[key] = nil }
        t.start()
    }
}

/// One CONNECT tunnel: client (extension) <-> server.
private final class Tunnel {
    private let client: NWConnection
    private var server: NWConnection?
    private let queue: DispatchQueue
    private var header = Data()
    private var closed = false
    private var established = false          // the client has its "200": from here on the bytes are its TLS stream
    private var halfClosed = 0
    var onClose: (() -> Void)?

    init(client: NWConnection, queue: DispatchQueue) {
        self.client = client
        self.queue = queue
    }

    func start() {
        client.stateUpdateHandler = { [weak self] s in
            if case .failed = s { self?.close() }
            if case .cancelled = s { self?.close() }
        }
        client.start(queue: queue)
        readHeader()
    }

    private func readHeader() {
        client.receive(minimumIncompleteLength: 1, maximumLength: 8192) { [weak self] data, _, done, err in
            guard let self else { return }
            if let data { self.header.append(data) }
            if err != nil || self.header.count > 8192 { self.close(); return }
            guard let end = self.header.range(of: Data("\r\n\r\n".utf8)) else {
                if done { self.close() } else { self.readHeader() }
                return
            }
            let head = String(decoding: self.header[..<end.lowerBound], as: UTF8.self)
            let rest = self.header[end.upperBound...]
            self.connect(head, early: Data(rest))
        }
    }

    private func connect(_ head: String, early: Data) {
        let line = head.split(separator: "\r\n", maxSplits: 1).first.map(String.init) ?? ""
        let parts = line.split(separator: " ")
        let allowed = "\(Config.host):443".lowercased()
        guard parts.count == 3, parts[0] == "CONNECT", parts[1].lowercased() == allowed else {
            reply("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n") { self.close() }
            return
        }
        // The name doesn't resolve on this network (router DNS rebinding protection): go to the home address.
        // The client's TLS still verifies the certificate for the real name. The lookup (getaddrinfo, cached 20 s)
        // can block for seconds, so it runs off the relay's queue: other tunnels keep moving meanwhile.
        DispatchQueue.global(qos: .userInitiated).async {
            let fails = ServerAddress.lookupFails
            self.queue.async {
                guard !self.closed else { return }
                self.open(fails ? NWEndpoint.Host(ServerAddress.fallback) : NWEndpoint.Host(Config.host), early: early)
            }
        }
    }

    private func open(_ target: NWEndpoint.Host, early: Data) {
        let s = NWConnection(host: target, port: 443, using: .tcp)
        server = s
        s.stateUpdateHandler = { [weak self] st in
            guard let self, !self.closed else { return }
            switch st {
            case .ready:
                self.established = true
                self.reply("HTTP/1.1 200 Connection Established\r\n\r\n") {
                    if !early.isEmpty { s.send(content: early, completion: .contentProcessed { _ in }) }
                    self.pump(from: self.client, to: s)
                    self.pump(from: s, to: self.client)
                }
            case .waiting, .failed:
                // Later the connection is cut: an HTTP answer in the middle of the TLS stream reads as a broken server.
                if self.established { self.close(); return }
                self.reply("HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n") { self.close() }
            default: break
            }
        }
        s.start(queue: queue)
    }

    private func reply(_ text: String, then: @escaping () -> Void) {
        client.send(content: Data(text.utf8), completion: .contentProcessed { _ in then() })
    }

    private func pump(from a: NWConnection, to b: NWConnection) {
        a.receive(minimumIncompleteLength: 1, maximumLength: 256 * 1024) { [weak self] data, _, done, err in
            guard let self, !self.closed else { return }
            if err != nil { self.close(); return }
            let finish = {
                if done {
                    b.send(content: nil, contentContext: .finalMessage, isComplete: true, completion: .idempotent)
                    self.halfClosed += 1
                    if self.halfClosed == 2 { self.close() }
                } else {
                    self.pump(from: a, to: b)
                }
            }
            if let data, !data.isEmpty {
                b.send(content: data, completion: .contentProcessed { e in
                    if e != nil { self.close() } else { finish() }
                })
            } else {
                finish()
            }
        }
    }

    private func close() {
        guard !closed else { return }
        closed = true
        client.cancel()
        server?.cancel()
        onClose?()
    }
}
