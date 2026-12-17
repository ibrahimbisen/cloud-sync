import Foundation

/// The check of a sign-in that was saved while the server gave no answer.
///
/// Such a sign-in has only the typed login name (or the ID from before) as its user ID, and until 4.5.17 nothing
/// asked the server again: with a login name that is not the ID (an e-mail address, other letter case) every request
/// went to a folder that does not exist, for good, with no word why. The app calls `check` when the server is
/// reachable again and each minute until the server said who the login is.
///
/// All calls, and the two callbacks, are on the main thread; only the question to the server runs elsewhere.
final class AccountConfirm {
    /// What the check needs of the app. The app gives its settings, the Keychain and the server; the tests give
    /// plain values.
    struct Env {
        /// "guess": the stored ID is the typed login name (a first sign-in). "kept": the ID from before. nil: there
        /// is nothing to check.
        var mark: () -> String?
        var setMark: (String?) -> Void
        var user: () -> String
        var userID: () -> String
        var password: () -> String?
        /// Asks the server who the login is. `DAVError.unauthorized` / `.forbidden`: the server refuses the login.
        var whoami: (_ user: String, _ password: String) async throws -> String
        var onMain: (@escaping () -> Void) -> Void
        /// The stored ID was only a guess and the server has another: put it right.
        var correct: (_ id: String) -> Void
        /// The login is another account than the stored one: to be handled like a sign-in to it.
        var otherAccount: (_ user: String, _ id: String, _ password: String) -> Void
    }

    private let env: Env
    private var asking = false
    private var refusedFor: String?      // the login the server refused (see `check`)

    init(_ env: Env) { self.env = env }

    /// A sign-in was saved without an answer of the server. `first`: no account was signed in before, so the stored
    /// ID is the typed login name.
    func savedOffline(first: Bool) {
        env.setMark(first ? "guess" : "kept")
        refusedFor = nil
    }

    /// A sign-in the server answered: its ID is the server's, nothing is left to check.
    func savedOnline() {
        env.setMark(nil)
        refusedFor = nil
    }

    func check() {
        guard !asking, let how = env.mark() else { return }
        let user = env.user(), stored = env.userID()
        guard !user.isEmpty, refusedFor != user, let pw = env.password() else { return }
        asking = true
        let env = self.env
        Task.detached {
            let answer: (id: String?, refused: Bool)
            do { answer = (try await env.whoami(user, pw), false) }
            catch DAVError.unauthorized { answer = (nil, true) }
            catch DAVError.forbidden { answer = (nil, true) }
            catch { answer = (nil, false) }
            env.onMain {
                self.asking = false
                // The server refuses this login. Not asked again until the next sign-in or start of the app: a failed
                // login each minute makes Nextcloud slow down every device at this address (its brute-force guard).
                if answer.refused { self.refusedFor = user }
                // No answer (still offline, or refused), or a new sign-in came in between.
                guard let id = answer.id, env.user() == user, env.userID() == stored, env.mark() != nil else { return }
                env.setMark(nil)
                switch AccountChange.confirm(storedID: stored, guessed: how == "guess", serverID: id) {
                case .confirmed: break
                case .correct(let id): env.correct(id)
                case .otherAccount(let id): env.otherAccount(user, id, pw)
                }
            }
        }
    }
}
