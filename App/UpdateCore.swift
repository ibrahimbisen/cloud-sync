import Foundation
import CryptoKit

// Update logic without UI or network, shared by the app (Updater.swift), the helper (Updater/) and the unit tests
// (UpdateTests.swift). The same rules are in windows/src/update.rs and linux/src/update.rs.

/// A version number with semver 2.0 precedence: 4.5.0 < 4.5.1 < 4.10.0, 4.5.0-beta < 4.5.0.
/// "4.5" means 4.5.0. Build metadata ("+abc") is ignored.
struct SemVer: Comparable, Hashable, CustomStringConvertible {
    let major: Int, minor: Int, patch: Int
    let pre: [String]          // prerelease identifiers; empty = a release

    init?(_ text: String) {
        var s = text.trimmingCharacters(in: .whitespaces)
        if s.hasPrefix("v") || s.hasPrefix("V") { s.removeFirst() }
        if let plus = s.firstIndex(of: "+") { s = String(s[..<plus]) }
        var core = s, preText: String?
        if let dash = s.firstIndex(of: "-") { core = String(s[..<dash]); preText = String(s[s.index(after: dash)...]) }
        let nums = core.split(separator: ".", omittingEmptySubsequences: false)
        guard (2...3).contains(nums.count) else { return nil }
        var n: [Int] = []
        for p in nums {
            guard !p.isEmpty, p.count <= 9, p.allSatisfy({ $0.isASCII && $0.isNumber }), let v = Int(p) else { return nil }
            n.append(v)
        }
        major = n[0]; minor = n[1]; patch = n.count > 2 ? n[2] : 0
        if let preText {
            let ids = preText.split(separator: ".", omittingEmptySubsequences: false).map(String.init)
            let ok = CharacterSet(charactersIn: "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-")
            guard !ids.isEmpty, ids.allSatisfy({ !$0.isEmpty && $0.unicodeScalars.allSatisfy(ok.contains) }) else { return nil }
            pre = ids
        } else {
            pre = []
        }
    }

    var description: String { "\(major).\(minor).\(patch)" + (pre.isEmpty ? "" : "-" + pre.joined(separator: ".")) }

    static func < (a: SemVer, b: SemVer) -> Bool {
        if a.major != b.major { return a.major < b.major }
        if a.minor != b.minor { return a.minor < b.minor }
        if a.patch != b.patch { return a.patch < b.patch }
        if a.pre.isEmpty || b.pre.isEmpty { return !a.pre.isEmpty && b.pre.isEmpty }   // a prerelease comes before its release
        for (x, y) in zip(a.pre, b.pre) where x != y {
            let xn = x.allSatisfy(\.isNumber) ? Int(x) : nil, yn = y.allSatisfy(\.isNumber) ? Int(y) : nil
            switch (xn, yn) {
            case let (i?, j?): return i < j
            case (_?, nil): return true            // numeric identifiers come before alphanumeric ones
            case (nil, _?): return false
            default: return x < y                  // ASCII order
            }
        }
        return a.pre.count < b.pre.count
    }

    static func == (a: SemVer, b: SemVer) -> Bool {
        a.major == b.major && a.minor == b.minor && a.patch == b.patch && a.pre == b.pre
    }
    func hash(into h: inout Hasher) { h.combine(major); h.combine(minor); h.combine(patch); h.combine(pre) }
}

/// A release file as the fetcher puts it into the update folder: CloudSync-<version>-<platform suffix>.
struct UpdateFile: Equatable {
    enum Kind: String { case mac, windows, linux, manifest }
    let name: String
    let version: SemVer
    let versionText: String      // as written in the name
    let kind: Kind

    static let suffixes: [(String, Kind)] = [("-mac.dmg", .mac), ("-windows-setup.exe", .windows),
                                             ("-linux-x86_64.tar.gz", .linux), ("-manifest.json", .manifest)]

    /// nil for anything that is not exactly such a name (other files, "Cloud Sync 4.4.8.dmg", conflict copies, …).
    static func parse(_ name: String) -> UpdateFile? {
        guard name.hasPrefix("CloudSync-"), !name.contains("/") else { return nil }
        for (suffix, kind) in suffixes where name.hasSuffix(suffix) {
            let v = String(name.dropFirst("CloudSync-".count).dropLast(suffix.count))
            let ok = CharacterSet(charactersIn: "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz.-")
            guard !v.isEmpty, v.unicodeScalars.allSatisfy(ok.contains), let sv = SemVer(v), !v.hasPrefix("v") else { return nil }
            return UpdateFile(name: name, version: sv, versionText: v, kind: kind)
        }
        return nil
    }

    static func == (a: UpdateFile, b: UpdateFile) -> Bool { a.name == b.name }
}

/// The signed list of a release's files (CloudSync-<version>-manifest.json), made by release.yml.
/// File format: {"format":1,"key":"…","payload":"<base64 JSON>","signature":"<base64 ed25519 signature of the payload bytes>"}
/// Payload: {"type":"cloudsync-release-manifest","version":"4.5.0","files":[{"name":…,"size":…,"sha256":…}]}
struct ReleaseManifest: Equatable {
    struct File: Equatable { let name: String; let size: Int64; let sha256: String }
    let version: String
    let files: [File]

    /// Public keys whose signatures are trusted (raw 32-byte ed25519, base64). The private key is the GitHub secret
    /// UPDATE_SIGNING_KEY. Also in windows/src/update.rs, linux/src/update.rs and tools/update-signing-public.pem.
    static let trustedKeys = ["aT3SDNghZ3XLWyYyKXKQ2OVEOFsNMX9Zn/H8gMo39/0="]

    enum Failure: Error, Equatable, CustomStringConvertible {
        case malformed(String), badSignature, wrongVersion(String)
        var description: String {
            switch self {
            case .malformed(let s): return "manifest is malformed (\(s))"
            case .badSignature: return "manifest signature is not valid for any trusted key"
            case .wrongVersion(let v): return "manifest is for version \(v)"
            }
        }
    }

    /// Checks the signature with `keys` and decodes the payload. `expectVersion`: the version the file name says.
    /// A manifest is a few hundred bytes. A bigger file of that name is refused before it is downloaded (Updater checks
    /// the listed size): it was read into memory whole, whatever its size.
    static let maxBytes = 1_000_000

    static func verify(_ data: Data, keys: [String] = trustedKeys, expectVersion: String? = nil) throws -> ReleaseManifest {
        guard data.count < maxBytes,
              let outer = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { throw Failure.malformed("not JSON") }
        guard (outer["format"] as? Int) == 1 else { throw Failure.malformed("unknown format") }
        guard let p64 = outer["payload"] as? String, let payload = Data(base64Encoded: p64),
              let s64 = outer["signature"] as? String, let sig = Data(base64Encoded: s64), sig.count == 64 else {
            throw Failure.malformed("payload or signature missing")
        }
        let trusted = keys.contains { k in
            guard let raw = Data(base64Encoded: k), let key = try? Curve25519.Signing.PublicKey(rawRepresentation: raw) else { return false }
            return key.isValidSignature(sig, for: payload)
        }
        guard trusted else { throw Failure.badSignature }
        // Only a payload with a valid signature is parsed.
        guard let p = try? JSONSerialization.jsonObject(with: payload) as? [String: Any],
              p["type"] as? String == "cloudsync-release-manifest",
              let version = p["version"] as? String, SemVer(version) != nil,
              let list = p["files"] as? [[String: Any]] else { throw Failure.malformed("payload") }
        var files: [File] = []
        for f in list {
            guard let name = f["name"] as? String, let size = (f["size"] as? NSNumber)?.int64Value,
                  let sha = (f["sha256"] as? String)?.lowercased(), sha.count == 64,
                  sha.allSatisfy({ $0.isHexDigit }) else { throw Failure.malformed("file entry") }
            files.append(File(name: name, size: size, sha256: sha))
        }
        if let expectVersion, expectVersion != version { throw Failure.wrongVersion(version) }
        return ReleaseManifest(version: version, files: files)
    }

    func file(_ name: String) -> File? { files.first { $0.name == name } }
}

/// When to install: the newest file for this platform that is newer than the running version. No question is asked.
/// A version whose install was started in the last 24 hours (`snoozed`: it failed, or the app did not change) is not
/// tried again by itself, and an automatic install waits while files transfer. A manual check ignores both.
enum UpdatePolicy {
    static let checkInterval: TimeInterval = 30 * 60
    static let snoozeTime: TimeInterval = 24 * 3600
    static let busyRetry: TimeInterval = 2 * 60

    enum Decision: Equatable {
        case upToDate
        case snoozed(UpdateFile, until: Double)
        case waitUntilIdle(UpdateFile)
        case install(UpdateFile)
    }

    /// The newest file of `kind` in `names` that is newer than `current`.
    static func newest(_ names: [String], kind: UpdateFile.Kind, current: SemVer) -> UpdateFile? {
        names.compactMap(UpdateFile.parse).filter { $0.kind == kind && $0.version > current }.max { $0.version < $1.version }
    }

    static func decide(names: [String], kind: UpdateFile.Kind, current: SemVer, snoozed: [String: Double],
                       now: Double, busy: Bool, manual: Bool) -> Decision {
        guard let f = newest(names, kind: kind, current: current) else { return .upToDate }
        if manual { return .install(f) }
        if let until = snoozed[f.versionText], until > now { return .snoozed(f, until: until) }
        return busy ? .waitUntilIdle(f) : .install(f)
    }

    /// After an update: how long the new extension may take to finish a server check before anything is done.
    static let healthWait: TimeInterval = 240, healthGiveUp: TimeInterval = 1800

    enum Health: Equatable {
        case synced                 // a check finished: all good
        case wait                   // look again later
        case restartFileService     // the extension never answered: restart fileproviderd (once per update)
        case leave(String)          // not restarting; the reason is logged
        case giveUp                 // offline the whole time: nothing to judge
    }

    /// `synced`: a server check finished since launch (true), none did while the server was reachable (false), or
    /// can't tell (nil: offline). `extensionAnswered`: the new extension process ran (opened its database or began a
    /// check) since launch. Restarting fileproviderd while the extension imports has damaged things before, so it is
    /// done only when the extension never answered at all, not when its checks run but fail (server errors).
    static func health(waited: TimeInterval, synced: Bool?, extensionAnswered: Bool, restartedBefore: Bool) -> Health {
        switch synced {
        case true?: return .synced
        case false? where waited >= healthWait:
            if extensionAnswered {
                return .leave("the extension runs but no server check finished in \(Int(waited)) s (server errors?): "
                              + "not restarting fileproviderd")
            }
            if restartedBefore {
                return .leave("extension still not answering after the restart; leaving it (try Sync Now, or restart the Mac)")
            }
            return .restartFileService
        default:
            return waited >= healthGiveUp ? .giveUp : .wait
        }
    }

    /// Install of `version` started: no automatic try again for 24 hours (stops an install loop). Expired entries are dropped.
    static func snooze(_ map: [String: Double], version: String, now: Double) -> [String: Double] {
        var m = map.filter { $0.value > now }
        m[version] = now + snoozeTime
        return m
    }
}

/// Code signing rules for the update (checked by the app before asking, and again by the helper before installing).
enum UpdateSigning {
    static let team = "PBF542K4U3"
    static let appID = "com.ibrahimbisen.cloudsync"
    static let extensionID = "com.ibrahimbisen.cloudsync.FileProvider"
    static let helperID = "com.ibrahimbisen.cloudsync.updater"        // code signing identifier of the helper
    static let helperService = helperID                                   // XPC service name (Contents/XPCServices)
    /// Developer ID Application certificate of the team (Apple's documented Developer ID requirement).
    static let developerID = "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists"
        + " and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"\(team)\""
    static func requirement(identifier: String) -> String { "identifier \"\(identifier)\" and " + developerID }
    /// The DMG is signed by the team too (its identifier is its file name, so only the certificate is required).
    static let dmgRequirement = developerID
}

/// Hex SHA-256 of a file, read in 1 MB pieces.
func sha256Hex(of url: URL) throws -> String {
    let h = try FileHandle(forReadingFrom: url)
    defer { try? h.close() }
    var hasher = SHA256()
    // One pool per piece: without it every piece read stays in memory until the caller's own pool drains.
    while try autoreleasepool(invoking: {
        guard let d = try h.read(upToCount: 1 << 20), !d.isEmpty else { return false }
        hasher.update(data: d)
        return true
    }) {}
    return hasher.finalize().map { String(format: "%02x", $0) }.joined()
}
