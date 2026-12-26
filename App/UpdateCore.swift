import Foundation
import CryptoKit

// Update logic without UI or network, shared by the app (Updater.swift, ReleaseSource.swift), the helper (Updater/) and the unit tests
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

extension SemVer {
    /// The key of Info.plist with the whole version ("4.6.0-rc.1"). CFBundleShortVersionString can't have a suffix: with
    /// that one alone a test version called itself 4.6.0, and the finished 4.6.0 was not newer.
    static let fullVersionKey = "CloudSyncVersion"

    /// The version of an app, from its Info.plist: the whole one, if it is there and belongs to the short one.
    init?(info: [String: Any]) {
        guard let short = (info["CFBundleShortVersionString"] as? String).flatMap({ SemVer($0) }) else { return nil }
        let full = (info[Self.fullVersionKey] as? String).flatMap { SemVer($0) }
        self = full.flatMap { $0.sameNumbers(short) ? $0 : nil } ?? short
    }

    func sameNumbers(_ o: SemVer) -> Bool { major == o.major && minor == o.minor && patch == o.patch }
}

/// A file of a GitHub Release: CloudSync-<version>-<platform suffix>.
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

    /// A manifest is a few hundred bytes. A bigger file of that name is refused before it is downloaded (Updater checks
    /// the size in the release): it is read into memory whole.
    static let maxBytes = 1_000_000

    /// Checks the signature with `keys` and decodes the payload. `expectVersion`: the version the file name says.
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

// MARK: - The release on GitHub

/// Why there is no usable release now. All of these end the check; the next check asks again.
enum ReleaseProblem: Error, Equatable, CustomStringConvertible {
    case notPublished                                    // 404: the repository is private, or it has no release yet
    case notFinal(String)                                // a draft or a test version (never GitHub's "latest release"; checked all the same)
    case incomplete(version: String, missing: String)    // newer, but a file that is needed is not there (not uploaded yet)
    case rateLimited(until: Double)                      // GitHub takes no more requests from this network until then
    case offline(String)                                 // no connection, or no answer
    case cut(name: String, got: Int64, want: Int64)      // the download ended before the end of the file
    case http(Int)
    case malformed(String)                               // the answer is not what GitHub sends

    var description: String {
        switch self {
        case .notPublished: return "No release of Cloud Sync is public on GitHub at the moment."
        case .notFinal(let t): return "The newest release on GitHub (\(t)) is not a finished version."
        case .incomplete(let v, let m): return "Cloud Sync \(v) is on GitHub, but a file of it is not there yet (\(m))."
        case .rateLimited(let t):
            return "GitHub takes no more requests from this network until "
                + DateFormatter.localizedString(from: Date(timeIntervalSince1970: t), dateStyle: .none, timeStyle: .short) + "."
        case .offline(let e): return "GitHub could not be reached (\(e)). Check the internet connection."
        case .cut(let n, let got, let want): return "The download of \(n) ended early, at \(got) of \(want) bytes."
        case .http(let c): return "GitHub answered with an error (HTTP \(c))."
        case .malformed(let s): return "The answer from GitHub could not be read (\(s))."
        }
    }
}

/// A release as `GET /repos/<repository>/releases/latest` gives it.
struct GitHubRelease: Equatable {
    /// The public repository with the releases. It is read without any login.
    static let repository = "ibrahimbisen/cloud-sync"
    static let latestURL = URL(string: "https://api.github.com/repos/\(repository)/releases/latest")!

    struct Asset: Equatable { let name: String; let size: Int64 }
    let tag: String              // "v4.6.0"
    let version: SemVer
    let versionText: String      // "4.6.0", as in the file names
    let assets: [Asset]          // only files that are uploaded to the end

    /// The URLs in the answer are not used: `downloadURL` makes them from the tag and the file name.
    static func parse(_ data: Data) throws -> GitHubRelease {
        guard let o = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { throw ReleaseProblem.malformed("not JSON") }
        guard let tag = o["tag_name"] as? String else { throw ReleaseProblem.malformed("no tag") }
        let text = tag.hasPrefix("v") ? String(tag.dropFirst()) : tag
        // The rule of the file names decides what a version may look like.
        guard let version = UpdateFile.parse(manifestName(text))?.version else { throw ReleaseProblem.malformed("the tag is not a version") }
        guard let draft = o["draft"] as? Bool, let pre = o["prerelease"] as? Bool else { throw ReleaseProblem.malformed("no release state") }
        guard !draft, !pre, version.pre.isEmpty else { throw ReleaseProblem.notFinal(tag) }
        guard let list = o["assets"] as? [[String: Any]] else { throw ReleaseProblem.malformed("no files") }
        let assets: [Asset] = list.compactMap { a in
            guard a["state"] as? String == "uploaded",       // else its upload still runs, or broke off
                  let n = a["name"] as? String, let s = (a["size"] as? NSNumber)?.int64Value, s >= 0 else { return nil }
            return Asset(name: n, size: s)
        }
        return GitHubRelease(tag: tag, version: version, versionText: text, assets: assets)
    }

    static func manifestName(_ versionText: String) -> String { "CloudSync-\(versionText)-manifest.json" }
    func asset(_ name: String) -> Asset? { assets.first { $0.name == name } }
    /// Tag and name hold only letters, digits, "." , "-" and "_" (`parse`, `offer`).
    func downloadURL(_ name: String) -> URL { URL(string: "https://github.com/\(Self.repository)/releases/download/\(tag)/\(name)")! }

    /// The file for this platform, as the list `UpdatePolicy.decide` takes: empty when the release is not newer than
    /// `current`. A newer release without that file or without the manifest is `incomplete`.
    func offer(_ kind: UpdateFile.Kind, current: SemVer) throws -> [String] {
        guard version > current, let suffix = UpdateFile.suffixes.first(where: { $0.1 == kind })?.0 else { return [] }
        let file = "CloudSync-\(versionText)\(suffix)"
        for name in [file, Self.manifestName(versionText)] where asset(name) == nil {
            throw ReleaseProblem.incomplete(version: versionText, missing: name)
        }
        return [file]
    }
}

/// What is kept between two checks: the last release with its ETag, and how long GitHub wants no request.
/// Without a login GitHub takes 60 requests an hour from one address, and an answer "not changed" (304) counts too.
struct ReleaseCheck {
    /// An automatic check uses an answer that is younger than this again.
    static let answerGood: TimeInterval = 25 * 60
    private(set) var etag: String?
    private var release: GitHubRelease?
    private var asked = 0.0, blockedUntil = 0.0

    /// Before a request: the release that is known already, or nil = ask GitHub.
    func known(now: Double, manual: Bool) throws -> GitHubRelease? {
        // Two hours: a clock that was set back must not stop the checks for longer.
        if blockedUntil > now, blockedUntil - now <= 2 * 3600 { throw ReleaseProblem.rateLimited(until: blockedUntil) }
        return !manual && now >= asked && now - asked < Self.answerGood ? release : nil
    }

    /// The answer to the request.
    mutating func answer(status: Int, header: (String) -> String?, body: Data, now: Double) throws -> GitHubRelease {
        switch status {
        case 200:
            // First forgotten: an answer that can't be used must not come back as "not changed".
            etag = nil; release = nil
            let r = try GitHubRelease.parse(body)
            etag = header("ETag"); release = r; asked = now
            return r
        case 304:
            asked = now
            guard let release else { throw ReleaseProblem.malformed("not changed, but nothing is known") }
            return release
        case 404:
            etag = nil; release = nil
            throw ReleaseProblem.notPublished
        case 403, 429:
            guard let until = Self.pause(status: status, header: header, now: now) else { throw ReleaseProblem.http(status) }
            blockedUntil = until
            throw ReleaseProblem.rateLimited(until: until)
        default:
            throw ReleaseProblem.http(status)
        }
    }

    /// Until when GitHub wants no request (nil: a 403 for another reason): `Retry-After`, or the time the hourly count
    /// starts again. At least a minute, at most an hour (the count runs for an hour; a wrong clock here makes no more).
    private static func pause(status: Int, header: (String) -> String?, now: Double) -> Double? {
        func number(_ n: String) -> Double? { header(n).flatMap { Int64($0.trimmingCharacters(in: .whitespaces)) }.map(Double.init) }
        let until: Double
        if let s = number("Retry-After") { until = now + s }
        else if number("X-RateLimit-Remaining") == 0 { until = number("X-RateLimit-Reset") ?? now }
        else if status == 429 { until = now }
        else { return nil }
        return min(max(until, now + 60), now + 3600)
    }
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

    /// Something moves right now that an install would interrupt: "Upload to Cloud", bytes on their way, an item being
    /// worked on (`ops`: the states in the store), uploads in the last minute, Live Docs changes that are not saved, a
    /// sign-in. Items that wait for their next try don't count, nor pinned files still to come: one file the server refuses kept every
    /// update away for as long as it was there.
    static func busy(uploadToCloud: Bool, speed: Double, ops: [String], uploadsBusyAt: Double, unsavedWork: Bool, signingIn: Bool,
                     now: Double) -> Bool {
        uploadToCloud || speed > 0 || unsavedWork || signingIn || ops.contains("active") || abs(now - uploadsBusyAt) < 60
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

    /// The update that has to wait for transfers to end, after a check that ended with `decision`; nil = none, also not
    /// one that an earlier check left waiting (its release may have been taken back since). `busy` is asked again here:
    /// transfers may have begun while the disk image was downloaded. A manual check does not wait.
    static func waiting(after decision: Decision, manual: Bool, busy: Bool) -> UpdateFile? {
        switch decision {
        case .waitUntilIdle(let f): return f
        case .install(let f): return busy && !manual ? f : nil
        case .upToDate, .snoozed: return nil
        }
    }

    /// The install of `version` was started before the app quit: the running app is that version (or a later one).
    static func arrived(_ version: String, current: SemVer) -> Bool { SemVer(version).map { current >= $0 } ?? false }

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
