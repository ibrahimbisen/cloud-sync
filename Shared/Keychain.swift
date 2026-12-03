import Foundation
import Security

/// The app password lives in the login keychain. Its access list trusts exactly two programs:
/// the Cloud Sync app and its File Provider extension (matched by code signature, so it
/// survives rebuilds). It is never written to a file or a log.
enum Keychain {
    private static var baseQuery: [String: Any] {
        [kSecClass as String: kSecClassGenericPassword,
         kSecAttrService as String: Config.keychainService,
         kSecAttrAccount as String: Config.user]
    }

    /// Account name of a stored password. Installs from before the sign-in window kept the login
    /// name only here. Read once per process; reading attributes needs no access approval.
    static let legacyAccount: String? = {
        let q: [String: Any] = [kSecClass as String: kSecClassGenericPassword,
                                kSecAttrService as String: Config.keychainService,
                                kSecReturnAttributes as String: true,
                                kSecMatchLimit as String: kSecMatchLimitOne]
        var out: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess,
              let a = out as? [String: Any], let acct = a[kSecAttrAccount as String] as? String, !acct.isEmpty else { return nil }
        return acct
    }()

    private static let lock = NSLock()
    private static var cached: String?
    private static var missingAt: Date?

    static func password(useCache: Bool = true) -> String? {
        lock.lock(); defer { lock.unlock() }
        if useCache, let cached { return cached }
        // Do not hit the keychain more than every 10 s while no password is stored.
        if useCache, let m = missingAt, Date().timeIntervalSince(m) < 10 { return nil }
        var q = baseQuery
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var out: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess,
              let data = out as? Data, let pw = String(data: data, encoding: .utf8), !pw.isEmpty else {
            missingAt = Date()
            return nil
        }
        cached = pw
        missingAt = nil
        return pw
    }

    static func clearCache() {
        lock.lock(); cached = nil; missingAt = nil; lock.unlock()
    }

    /// App only: stores the password, trusted by the app and the embedded extension.
    @discardableResult
    static func setPassword(_ pw: String) -> OSStatus {
        SecItemDelete(baseQuery as CFDictionary)
        var q = baseQuery
        q[kSecValueData as String] = Data(pw.utf8)
        q[kSecAttrLabel as String] = "Cloud Sync (Nextcloud app password)"
        if let access = makeAccess() { q[kSecAttrAccess as String] = access }
        let status = SecItemAdd(q as CFDictionary, nil)
        clearCache()
        return status
    }

    static func delete() {
        SecItemDelete(baseQuery as CFDictionary)
        clearCache()
    }

    private static func makeAccess() -> SecAccess? {
        var apps: [SecTrustedApplication] = []
        var me: SecTrustedApplication?
        if SecTrustedApplicationCreateFromPath(nil, &me) == errSecSuccess, let me { apps.append(me) }
        if let plugins = Bundle.main.builtInPlugInsURL {
            let ext = plugins.appendingPathComponent(Config.extensionName).path
            var app: SecTrustedApplication?
            if SecTrustedApplicationCreateFromPath(ext, &app) == errSecSuccess, let app { apps.append(app) }
        }
        var access: SecAccess?
        guard SecAccessCreate("Cloud Sync" as CFString, apps as CFArray, &access) == errSecSuccess else { return nil }
        return access
    }
}
