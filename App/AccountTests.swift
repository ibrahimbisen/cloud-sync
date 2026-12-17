import Foundation

/// Tests of the check of a sign-in saved offline (App/AccountConfirm.swift). The app's settings, the password and
/// the server are plain values: no network, no Keychain, no defaults. Run by tools/meter-tests.
enum AccountTests {
    /// The app's settings and the server.
    final class World {
        var mark: String?
        var user = "", id = ""
        var password: String? = "pw"
        var corrected: [String] = []
        var others: [String] = []
        var answered = 0                                    // answers that reached the main thread
        private let lock = NSLock()
        private var _answers: [Result<String, Error>] = []  // what the server says, one per question; none left: no answer
        private var _asked: [String] = []
        private var _hold: DispatchSemaphore?

        var asked: [String] { lock.lock(); defer { lock.unlock() }; return _asked }
        func serverSays(_ a: Result<String, Error>...) { lock.lock(); _answers += a; lock.unlock() }
        /// The server takes its time: it answers when `release` is called.
        func hold() { lock.lock(); _hold = DispatchSemaphore(value: 0); lock.unlock() }
        func release() { lock.lock(); let h = _hold; _hold = nil; lock.unlock(); h?.signal() }

        private func whoami(_ user: String) throws -> String {
            lock.lock()
            _asked.append(user)
            let h = _hold
            let a = _answers.isEmpty ? nil : _answers.removeFirst()
            lock.unlock()
            h?.wait()
            guard let a else { throw DAVError.unreachable("offline") }
            return try a.get()
        }

        lazy var confirm = AccountConfirm(.init(
            mark: { self.mark }, setMark: { self.mark = $0 },
            user: { self.user }, userID: { self.id }, password: { self.password },
            whoami: { user, _ in try self.whoami(user) },
            onMain: { work in DispatchQueue.main.async { work(); self.answered += 1 } },
            correct: { self.id = $0; self.corrected.append($0) },
            otherAccount: { user, id, _ in self.others.append("\(user) is \(id)") }))

        /// Lets the main thread work until `n` answers came in (at most 5 s). When they are in already, for a
        /// moment: a question that must not be asked would be asked in it.
        func settle(_ n: Int) {
            let moment = Date(timeIntervalSinceNow: 0.1), end = Date(timeIntervalSinceNow: 5)
            while answered < n ? Date() < end : Date() < moment {
                RunLoop.main.run(mode: .default, before: Date(timeIntervalSinceNow: 0.005))
            }
        }
    }

    static func run() -> Int32 {
        var bad: Int32 = 0
        func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
        func world(user: String, id: String) -> World { let w = World(); w.user = user; w.id = id; return w }

        // 1. Nothing was saved offline: the server is not asked.
        var w = world(user: "ann", id: "ann")
        w.confirm.check(); w.settle(0)
        ok(w.asked.isEmpty, "sign-in check: nothing marked, nothing asked")

        // 2. A first sign-in without the server, with an e-mail address: the ID is only a guess.
        w = world(user: "ann@x.org", id: "ann@x.org")
        w.confirm.savedOffline(first: true)
        ok(w.mark == "guess", "sign-in check: a first sign-in saved offline is marked as a guess")
        w.confirm.check(); w.settle(1)
        w.confirm.check(); w.settle(2)
        ok(w.asked == ["ann@x.org", "ann@x.org"] && w.mark == "guess" && w.corrected.isEmpty && w.id == "ann@x.org",
           "sign-in check: no answer yet: asked again the next time, nothing changed")
        w.serverSays(.success("ann"))
        w.confirm.check(); w.settle(3)
        ok(w.id == "ann" && w.corrected == ["ann"] && w.mark == nil && w.others.isEmpty,
           "sign-in check: the server's ID takes the place of the guessed one")
        w.confirm.check(); w.settle(3)
        ok(w.asked.count == 3, "sign-in check: once it is known, the server is not asked again")

        // 3. The same login as before, signed in again without the server: the ID from before was kept.
        w = world(user: "ann@x.org", id: "ann")
        w.confirm.savedOffline(first: false)
        w.serverSays(.success("ann"))
        w.confirm.check(); w.settle(1)
        ok(w.mark == nil && w.corrected.isEmpty && w.others.isEmpty && w.id == "ann", "sign-in check: a kept ID the server confirms changes nothing")
        w = world(user: "ann@x.org", id: "Ann")
        w.confirm.savedOffline(first: false)
        w.serverSays(.success("ann"))
        w.confirm.check(); w.settle(1)
        ok(w.corrected == ["ann"] && w.others.isEmpty, "sign-in check: another letter case is the same account, put right")
        w = world(user: "ann@x.org", id: "ann")
        w.confirm.savedOffline(first: false)
        w.serverSays(.success("bob"))
        w.confirm.check(); w.settle(1)
        ok(w.others == ["ann@x.org is bob"] && w.corrected.isEmpty && w.mark == nil && w.id == "ann",
           "sign-in check: a kept ID that is another account goes the way of a sign-in to that account")

        // 4. The server refuses the login: not asked each minute (Nextcloud slows down every device at this address).
        for (refusal, name) in [(DAVError.unauthorized, "401"), (DAVError.forbidden, "403")] {
            w = world(user: "ann", id: "ann")
            w.confirm.savedOffline(first: true)
            w.serverSays(.failure(refusal), .success("ann2"))
            w.confirm.check(); w.settle(1)
            w.confirm.check(); w.confirm.check(); w.settle(1)
            ok(w.asked.count == 1 && w.mark == "guess" && w.corrected.isEmpty, "sign-in check: a refused login (\(name)) is asked once, not each minute")
            w.confirm.savedOffline(first: false)            // the user signs in again
            w.confirm.check(); w.settle(2)
            ok(w.asked.count == 2 && w.mark == nil, "sign-in check: after a new sign-in the server is asked again (\(name))")
        }

        // 5. No password to ask with: nothing is asked.
        w = world(user: "ann", id: "ann")
        w.confirm.savedOffline(first: true)
        w.password = nil
        w.confirm.check(); w.settle(0)
        ok(w.asked.isEmpty && w.mark == "guess", "sign-in check: without a saved password nothing is asked")

        // 6. One question at a time, and an answer that comes after a new sign-in is dropped.
        w = world(user: "ann@x.org", id: "ann@x.org")
        w.confirm.savedOffline(first: true)
        w.serverSays(.success("ann"))
        w.hold()
        w.confirm.check(); w.confirm.check(); w.confirm.check(); w.settle(0)
        ok(w.asked.count == 1, "sign-in check: one question at a time")
        w.user = "bob"; w.id = "bob"                        // another sign-in came in meanwhile
        w.release(); w.settle(1)
        ok(w.id == "bob" && w.corrected.isEmpty && w.others.isEmpty && w.mark == "guess",
           "sign-in check: an answer for the login from before changes nothing")
        return bad
    }
}
