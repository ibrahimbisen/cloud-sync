import Foundation
import CryptoKit

/// Unit tests of UpdateCore.swift and ReleaseSource.swift, no server needed (FakeGitHub below answers). Run with
/// `CloudSync --update-unit-test`, or without Xcode:
///   swiftc -o /tmp/ut App/UpdateCore.swift App/ReleaseSource.swift App/UpdateTests.swift tools/update-tests/main.swift && /tmp/ut
enum UpdateTests {
    // A throwaway test key (not the release key): this manifest was signed with openssl, like release.yml does.
    static let testKey = "HucC0FpMrMi7DsVOZNRpCPEdCTAQLMtssxgf4ObMSoM="
    static let otherKey = "0ZwC3l1bQhfSJy+7+322hyw26BbKCBKEU71cwHTL1ZY="
    static let testManifest = #"{"format": 1, "key": "test", "payload": "eyJ0eXBlIjoiY2xvdWRzeW5jLXJlbGVhc2UtbWFuaWZlc3QiLCJ2ZXJzaW9uIjoiOS45LjkiLCJmaWxlcyI6W3sibmFtZSI6IkNsb3VkU3luYy05LjkuOS1tYWMuZG1nIiwic2l6ZSI6NSwic2hhMjU2IjoiMmNmMjRkYmE1ZmIwYTMwZTI2ZTgzYjJhYzViOWUyOWUxYjE2MWU1YzFmYTc0MjVlNzMwNDMzNjI5MzhiOTgyNCJ9LHsibmFtZSI6IkNsb3VkU3luYy05LjkuOS13aW5kb3dzLXNldHVwLmV4ZSIsInNpemUiOjUsInNoYTI1NiI6IjJjZjI0ZGJhNWZiMGEzMGUyNmU4M2IyYWM1YjllMjllMWIxNjFlNWMxZmE3NDI1ZTczMDQzMzYyOTM4Yjk4MjQifSx7Im5hbWUiOiJDbG91ZFN5bmMtOS45LjktbGludXgteDg2XzY0LnRhci5neiIsInNpemUiOjUsInNoYTI1NiI6IjJjZjI0ZGJhNWZiMGEzMGUyNmU4M2IyYWM1YjllMjllMWIxNjFlNWMxZmE3NDI1ZTczMDQzMzYyOTM4Yjk4MjQifV19", "signature": "2strubRKn5q0SvwDyZsQQZTZ8XTBU5fswSoMUeUc2TpDYksMGP05W5A8IpOhsU92oCBhbzCG4EGPvP7FHffCBQ=="}"#

    static func run() -> Int32 {
        var failed = 0, passed = 0
        func check(_ ok: Bool, _ what: String, line: Int = #line) {
            if ok { passed += 1 } else { failed += 1; print("FAIL (line \(line)): \(what)") }
        }
        func v(_ s: String) -> SemVer { SemVer(s)! }

        // Version compare
        check(v("4.5.0") > v("4.4.8"), "4.5.0 > 4.4.8")
        check(v("4.10.0") > v("4.9.9"), "numeric, not text: 4.10.0 > 4.9.9")
        check(v("4.4.10") > v("4.4.9"), "4.4.10 > 4.4.9")
        check(v("5.0.0") > v("4.99.99"), "major wins")
        check(v("4.5") == v("4.5.0"), "4.5 = 4.5.0")
        check(v("v4.5.0") == v("4.5.0"), "leading v")
        check(v("4.5.0+build7") == v("4.5.0"), "build metadata ignored")
        check(v("4.5.0-beta") < v("4.5.0"), "prerelease before release")
        check(v("4.5.0-beta") > v("4.4.9"), "prerelease after older release")
        check(v("1.0.0-alpha") < v("1.0.0-alpha.1"), "semver: alpha < alpha.1")
        check(v("1.0.0-alpha.1") < v("1.0.0-alpha.beta"), "semver: numeric < alphanumeric")
        check(v("1.0.0-beta.2") < v("1.0.0-beta.11"), "semver: beta.2 < beta.11")
        check(v("1.0.0-rc.1") < v("1.0.0"), "semver: rc.1 < release")
        check(!(v("4.5.0") < v("4.5.0")), "not less than itself")
        for bad in ["", "4", "4.5.x", "4..5", "4.5.0.1", "4.5.0-", "4.5.0-be ta", "-1.0.0", "4.5.0-a..b", "１.2.3"] {
            check(SemVer(bad) == nil, "rejects '\(bad)'")
        }

        // File names
        let mac = UpdateFile.parse("CloudSync-4.5.0-mac.dmg")
        check(mac?.kind == .mac && mac?.versionText == "4.5.0", "mac dmg")
        check(UpdateFile.parse("CloudSync-4.5.0-windows-setup.exe")?.kind == .windows, "windows exe")
        check(UpdateFile.parse("CloudSync-4.5.0-linux-x86_64.tar.gz")?.kind == .linux, "linux tarball")
        check(UpdateFile.parse("CloudSync-4.5.0-manifest.json")?.kind == .manifest, "manifest")
        check(UpdateFile.parse("CloudSync-4.6.0-beta.2-mac.dmg")?.versionText == "4.6.0-beta.2", "prerelease in a name")
        for bad in ["Cloud Sync 4.4.8.dmg", "CloudSync-4.5.0-mac.dmg.part", ".CloudSync-4.5.0-mac.dmg.part", "CloudSync--mac.dmg",
                    "CloudSync-latest-mac.dmg", "CloudSync-4.5.0-mac (conflict 2026-12-04).dmg", "CloudSync-v4.5.0-mac.dmg",
                    "CloudSync-4.5.0 copy-mac.dmg", "CloudSync-Setup-1.0.0.exe", "cloudsync-4.5.0-mac.dmg", "CloudSync-4.5.0-mac.DMG"] {
            check(UpdateFile.parse(bad) == nil, "ignores '\(bad)'")
        }

        // Manifest signature
        let good = Data(testManifest.utf8)
        do {
            let m = try ReleaseManifest.verify(good, keys: [testKey], expectVersion: "9.9.9")
            check(m.version == "9.9.9" && m.files.count == 3, "good manifest decodes")
            check(m.file("CloudSync-9.9.9-windows-setup.exe")?.sha256 == "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
                  "manifest hash of the exe")
            check(m.file("CloudSync-9.9.9-mac.dmg")?.size == 5, "manifest size")
        } catch { check(false, "good manifest: \(error)") }
        check((try? ReleaseManifest.verify(good, keys: [otherKey, testKey])) != nil, "any trusted key may match")
        check(failure(good, keys: [otherKey]) == .badSignature, "wrong key refused")
        check(failure(good, keys: ReleaseManifest.trustedKeys) == .badSignature, "test manifest not valid for the release key")
        check(failure(good, keys: [testKey], expect: "9.9.8") == .wrongVersion("9.9.9"), "manifest for another version refused")
        // Tampered payload: one byte of the signed JSON changed (version 9.9.9 -> 9.9.8), signature kept.
        if var o = try? JSONSerialization.jsonObject(with: good) as? [String: Any], let p = Data(base64Encoded: o["payload"] as! String) {
            let changed = String(decoding: p, as: UTF8.self).replacingOccurrences(of: "\"9.9.9\"", with: "\"9.9.8\"")
            o["payload"] = Data(changed.utf8).base64EncodedString()
            check(failure(try! JSONSerialization.data(withJSONObject: o), keys: [testKey]) == .badSignature, "tampered payload refused")
            var s = Data(base64Encoded: o["signature"] as! String)!
            s[10] ^= 1
            o["payload"] = p.base64EncodedString(); o["signature"] = s.base64EncodedString()
            check(failure(try! JSONSerialization.data(withJSONObject: o), keys: [testKey]) == .badSignature, "tampered signature refused")
        } else { check(false, "test manifest decodes as JSON") }
        check(failure(Data("{}".utf8), keys: [testKey]).map { if case .malformed = $0 { return true }; return false } == true, "empty JSON")
        check(failure(Data("not json".utf8), keys: [testKey]) != nil, "garbage refused")
        // A manifest signed now with a fresh key (CryptoKit) verifies with that key only.
        let fresh = Curve25519.Signing.PrivateKey()
        let payload = Data(#"{"type":"cloudsync-release-manifest","version":"1.2.3","files":[]}"#.utf8)
        if let sig = try? fresh.signature(for: payload) {
            let doc = try! JSONSerialization.data(withJSONObject: ["format": 1, "payload": payload.base64EncodedString(),
                                                                   "signature": sig.base64EncodedString()])
            check((try? ReleaseManifest.verify(doc, keys: [fresh.publicKey.rawRepresentation.base64EncodedString()]))?.version == "1.2.3",
                  "fresh key signature")
            check(failure(doc, keys: [testKey]) == .badSignature, "fresh signature, other key")
        }
        let wrongType = Data(#"{"type":"something-else","version":"1.2.3","files":[]}"#.utf8)
        if let sig = try? fresh.signature(for: wrongType) {
            let doc = try! JSONSerialization.data(withJSONObject: ["format": 1, "payload": wrongType.base64EncodedString(),
                                                                   "signature": sig.base64EncodedString()])
            check(failure(doc, keys: [fresh.publicKey.rawRepresentation.base64EncodedString()]) == .malformed("payload"),
                  "signed, but not a release manifest")
        }
        check(ReleaseManifest.trustedKeys.allSatisfy { k in
            Data(base64Encoded: k).flatMap { try? Curve25519.Signing.PublicKey(rawRepresentation: $0) } != nil
        }, "release key is a valid ed25519 public key")

        // Busy / snooze / which version
        let names = ["CloudSync-4.4.9-mac.dmg", "CloudSync-4.5.0-mac.dmg", "CloudSync-4.6.0-windows-setup.exe",
                     "CloudSync-4.5.0-manifest.json", "Cloud Sync 9.9.9.dmg", "Older CloudSync Versions"]
        let now = 1_000_000.0
        func decide(_ cur: String, snoozed: [String: Double] = [:], busy: Bool = false, manual: Bool = false,
                    at t: Double = now, _ list: [String] = names) -> UpdatePolicy.Decision {
            UpdatePolicy.decide(names: list, kind: .mac, current: v(cur), snoozed: snoozed, now: t, busy: busy, manual: manual)
        }
        let f450 = UpdateFile.parse("CloudSync-4.5.0-mac.dmg")!
        check(decide("4.4.8") == .install(f450), "newest mac file wins, other platforms ignored")
        check(decide("4.5.0") == .upToDate, "same version: nothing")
        check(decide("4.6.0") == .upToDate, "older files: nothing (no downgrade)")
        check(decide("4.4.8", busy: true) == .waitUntilIdle(f450), "busy: wait")
        check(decide("4.4.8", busy: true, manual: true) == .install(f450), "manual check installs even while busy")
        let s = UpdatePolicy.snooze([:], version: "4.5.0", now: now)
        check(s["4.5.0"] == now + 24 * 3600, "hold after an install try = 24 hours")
        check(decide("4.4.8", snoozed: s) == .snoozed(f450, until: now + 24 * 3600), "a version tried in the last 24 hours is not tried again")
        check(decide("4.4.8", snoozed: s, busy: true) == .snoozed(f450, until: now + 24 * 3600), "snoozed and busy: still snoozed")
        check(decide("4.4.8", snoozed: s, at: now + 24 * 3600 + 1) == .install(f450), "tries again after 24 hours")
        check(decide("4.4.8", snoozed: s, manual: true) == .install(f450), "manual check ignores the 24 hour hold")
        let f460 = UpdateFile.parse("CloudSync-4.6.0-mac.dmg")!
        check(decide("4.4.8", snoozed: s, names + ["CloudSync-4.6.0-mac.dmg"]) == .install(f460), "a newer version is installed despite the hold on an older one")
        let s2 = UpdatePolicy.snooze(s, version: "4.6.0", now: now + 25 * 3600)
        check(s2["4.5.0"] == nil && s2["4.6.0"] != nil, "expired snoozes are dropped")
        check(decide("4.4.8", [] ) == .upToDate, "empty folder")
        check(decide("4.4.8", manual: true, [] ) == .upToDate, "manual check, empty folder: nothing")
        check(decide("4.4.8") == .install(f450) && decide("4.4.8", busy: false, manual: false) == .install(f450),
              "automatic check, idle: install at once (no question)")
        check(decide("4.4.8", snoozed: ["4.4.9": now + 100]) == .install(f450), "a hold on another version does not matter")
        check(decide("4.5.0", manual: true) == .upToDate, "manual check, same version: nothing")
        // After a started install the hold stops an install loop (install, relaunch on the old app, install, ...)
        let held = UpdatePolicy.snooze([:], version: "4.5.0", now: now)
        check(decide("4.4.8", snoozed: held, at: now + 60) == .snoozed(f450, until: now + 24 * 3600), "after a try: no second automatic try within 24 h")

        // What counts as busy: only what moves now
        func busyNow(_ ops: [String] = [], cloud: Bool = false, speed: Double = 0, uploads: Double = 0, unsaved: Bool = false, signing: Bool = false) -> Bool {
            UpdatePolicy.busy(uploadToCloud: cloud, speed: speed, ops: ops, uploadsBusyAt: uploads, unsavedWork: unsaved, signingIn: signing, now: now)
        }
        check(!busyNow() && !busyNow(["waiting", "waiting"]), "files that only wait for their next try do not hold an update back")
        check(busyNow(["waiting", "active"]) && busyNow(cloud: true) && busyNow(speed: 1) && busyNow(unsaved: true), "busy: an active item, Upload to Cloud, bytes, unsaved work")
        check(busyNow(uploads: now - 59) && !busyNow(uploads: now - 61), "busy: uploads in the last minute")
        check(busyNow(signing: true), "busy: someone is signing in (signed out alone is not)")

        // The version of an app: CFBundleShortVersionString can't have the suffix of a test version
        func bundle(_ short: String?, _ full: String?) -> String {
            var i: [String: Any] = [:]
            i["CFBundleShortVersionString"] = short
            i[SemVer.fullVersionKey] = full
            return SemVer(info: i)?.description ?? "none"
        }
        check(bundle("4.6.0", "4.6.0-rc.1") == "4.6.0-rc.1" && bundle("4.6.0", "4.6.0") == "4.6.0", "the whole version counts")
        check(bundle("4.6.0", nil) == "4.6.0" && bundle("4.6.0", "$(X)") == "4.6.0" && bundle("4.6.0", "4.7.0-rc") == "4.6.0" && bundle(nil, "4.6.0") == "none",
              "without a usable whole version the short one counts")
        check(UpdatePolicy.newest(["CloudSync-4.6.0-mac.dmg"], kind: .mac, current: v(bundle("4.6.0", "4.6.0-rc.1")))?.versionText == "4.6.0"
              && UpdatePolicy.newest(["CloudSync-4.6.0-rc.1-mac.dmg"], kind: .mac, current: v("4.6.0")) == nil, "a tester is offered the finished version, nobody the test version after it")
        check(UpdatePolicy.arrived("4.6.0-rc.1", current: v("4.6.0-rc.1")) && UpdatePolicy.arrived("4.6.0", current: v("4.6.0"))
              && !UpdatePolicy.arrived("4.6.0", current: v("4.6.0-rc.1")) && !UpdatePolicy.arrived("x", current: v("4.6.0")), "after an update: the new version runs, or not")

        // What waits for transfers to end, after a check
        func waiting(_ d: UpdatePolicy.Decision, manual: Bool = false, busy: Bool = false) -> UpdateFile? {
            UpdatePolicy.waiting(after: d, manual: manual, busy: busy)
        }
        check(waiting(.install(f450), busy: true) == f450, "transfers began during the download: the install waits")
        check(waiting(.install(f450)) == nil && waiting(.install(f450), manual: true, busy: true) == nil, "idle, or a manual check: installs now")
        check(waiting(.waitUntilIdle(f450)) == f450 && waiting(.waitUntilIdle(f450), busy: true) == f450, "busy at the check: waits")
        check(waiting(.upToDate, busy: true) == nil && waiting(.snoozed(f450, until: now + 1), busy: true) == nil,
              "a release that was taken back does not wait any more")

        // After an update: fileproviderd is restarted only when the extension never answered
        func health(_ w: Double, _ synced: Bool?, answered: Bool = false, before: Bool = false) -> UpdatePolicy.Health {
            UpdatePolicy.health(waited: w, synced: synced, extensionAnswered: answered, restartedBefore: before)
        }
        check(health(20, true) == .synced && health(300, true, answered: true) == .synced, "a finished check: synced")
        check(health(220, false) == .wait, "under 4 minutes: wait")
        check(health(240, false) == .restartFileService, "4 minutes, extension never answered: restart")
        if case .leave = health(240, false, answered: true) {} else { check(false, "checks run but fail: no restart") }
        if case .leave = health(600, false, before: true) {} else { check(false, "restarted once already: no second restart") }
        check(health(240, nil) == .wait && health(1800, nil) == .giveUp, "offline: wait, then give up")

        // The release on GitHub
        func json(_ tag: String, draft: Bool = false, pre: Bool = false, _ assets: [(String, Int, String)]) -> Data {
            try! JSONSerialization.data(withJSONObject: ["tag_name": tag, "draft": draft, "prerelease": pre, "assets": assets.map {
                ["name": $0.0, "size": $0.1, "state": $0.2, "browser_download_url": "https://example.org/x"] as [String: Any]
            }] as [String: Any])
        }
        func problem<T>(_ f: () throws -> T) -> ReleaseProblem? {
            do { _ = try f(); return nil } catch { return error as? ReleaseProblem }
        }
        func malformed(_ p: ReleaseProblem?) -> Bool { if case .malformed? = p { return true }; return false }
        let dmg = ("CloudSync-9.9.9-mac.dmg", 5, "uploaded"), man = ("CloudSync-9.9.9-manifest.json", 800, "uploaded")
        let full = json("v9.9.9", [dmg, ("CloudSync-9.9.9-windows-setup.exe", 6, "uploaded"), man, ("SHA256SUMS", 300, "uploaded")])
        let rel = try! GitHubRelease.parse(full)
        check(rel.tag == "v9.9.9" && rel.versionText == "9.9.9" && rel.assets.count == 4 && rel.asset(man.0)?.size == 800, "release decodes")
        check(rel.downloadURL(dmg.0).absoluteString == "https://github.com/ibrahimbisen/cloud-sync/releases/download/v9.9.9/CloudSync-9.9.9-mac.dmg",
              "download URL made from the tag and the name, not taken from the answer")
        check(problem { try GitHubRelease.parse(json("v9.9.9", draft: true, [dmg, man])) } == .notFinal("v9.9.9"), "draft refused")
        check(problem { try GitHubRelease.parse(json("v9.9.9", pre: true, [dmg, man])) } == .notFinal("v9.9.9"), "prerelease refused")
        check(problem { try GitHubRelease.parse(json("v9.9.9-beta", [])) } == .notFinal("v9.9.9-beta"), "test version refused")
        for tag in ["latest", "", "v", "vv1.2.3", "v1.2.3/../../x", "v1.2.3+b", " v1.2.3", "v1.2.3?x=1"] {
            check(malformed(problem { try GitHubRelease.parse(json(tag, [dmg, man])) }), "tag '\(tag)' refused")
        }
        for bad in ["", "<html>", "[]", "{}", #"{"tag_name":"v1.2.3","assets":[]}"#, #"{"tag_name":"v1.2.3","draft":false,"prerelease":false}"#] {
            check(malformed(problem { try GitHubRelease.parse(Data(bad.utf8)) }), "answer '\(bad)' refused")
        }
        check((try? rel.offer(.mac, current: v("4.5.18"))) == [dmg.0], "newer release: the disk image")
        check((try? rel.offer(.mac, current: v("9.9.9"))) == [] && (try? rel.offer(.mac, current: v("10.0.0"))) == [], "same or older release: nothing")
        check(decide("4.5.18", (try? rel.offer(.mac, current: v("4.5.18"))) ?? []) == .install(UpdateFile.parse(dmg.0)!), "a newer release is installed")
        func missing(_ a: [(String, Int, String)], _ cur: String = "4.5.18") -> ReleaseProblem? {
            problem { try GitHubRelease.parse(json("v9.9.9", a)).offer(.mac, current: v(cur)) }
        }
        check(missing([dmg]) == .incomplete(version: "9.9.9", missing: man.0), "no manifest yet")
        check(missing([man]) == .incomplete(version: "9.9.9", missing: dmg.0), "no disk image yet")
        check(missing([(dmg.0, 5, "starter"), man]) == .incomplete(version: "9.9.9", missing: dmg.0), "an upload that still runs does not count")
        check(missing([("CloudSync-9.9.8-mac.dmg", 5, "uploaded"), man]) == .incomplete(version: "9.9.9", missing: dmg.0), "a file of another version is not taken")
        check(missing([], "9.9.9") == nil, "files of an installed version do not matter")

        // GitHub's answers: ETag, 304, 404, the limit of requests
        let noHeader: (String) -> String? = { _ in nil }
        let withETag: (String) -> String? = { $0 == "ETag" ? "W/\"abc\"" : nil }
        var rc = ReleaseCheck()
        func known(_ t: Double, manual: Bool = false) -> GitHubRelease? { (try? rc.known(now: t, manual: manual)) ?? nil }
        check(known(1000) == nil, "nothing known: ask")
        check((try? rc.answer(status: 200, header: withETag, body: full, now: 1000)) == rel && rc.etag == "W/\"abc\"", "200: release and ETag kept")
        check(known(1120) == rel && known(1120, manual: true) == nil && known(2800) == nil && known(900) == nil,
              "an automatic check soon after uses it again; a manual one, the next one, or one after the clock was set back asks")
        check((try? rc.answer(status: 304, header: noHeader, body: Data(), now: 2800)) == rel && known(2900) == rel, "304: the release from before")
        check(problem { try rc.answer(status: 502, header: noHeader, body: Data(), now: 5000) } == .http(502)
              && (try? rc.answer(status: 304, header: noHeader, body: Data(), now: 5000)) == rel, "a server error keeps what is known")
        check(problem { try rc.answer(status: 404, header: noHeader, body: Data(), now: 7000) } == .notPublished && rc.etag == nil && known(7000) == nil,
              "404 (private, or no release): forgotten")
        check(malformed(problem { try rc.answer(status: 304, header: noHeader, body: Data(), now: 7000) }), "304 with nothing known")
        _ = try? rc.answer(status: 200, header: withETag, body: full, now: 8000)
        check(malformed(problem { try rc.answer(status: 200, header: withETag, body: Data("<html>".utf8), now: 8100) }) && rc.etag == nil && known(8100) == nil,
              "an answer that can't be used leaves no ETag")
        func limit(_ status: Int, _ h: [String: String]) -> (ReleaseCheck, ReleaseProblem?) {
            var c = ReleaseCheck()
            return (c, problem { try c.answer(status: status, header: { h[$0] }, body: Data(), now: now) })
        }
        check(limit(403, ["X-RateLimit-Remaining": "0", "X-RateLimit-Reset": "1001500"]).1 == .rateLimited(until: now + 1500), "403, count used up: until the reset")
        check(limit(429, ["Retry-After": "120"]).1 == .rateLimited(until: now + 120), "429 with Retry-After")
        check(limit(429, [:]).1 == .rateLimited(until: now + 60) && limit(429, ["Retry-After": "0"]).1 == .rateLimited(until: now + 60), "at least a minute")
        check(limit(403, ["Retry-After": "999999"]).1 == .rateLimited(until: now + 3600), "at most an hour")
        check(limit(403, ["X-RateLimit-Remaining": "0", "X-RateLimit-Reset": "5"]).1 == .rateLimited(until: now + 60), "the clock here is ahead")
        check(limit(403, ["X-RateLimit-Remaining": "12"]).1 == .http(403), "403 for another reason")
        var blocked = ReleaseCheck()
        _ = try? blocked.answer(status: 429, header: { $0 == "Retry-After" ? "1500" : nil }, body: Data(), now: now)
        check(problem { try blocked.known(now: now + 1499, manual: true) } == .rateLimited(until: now + 1500), "no request before that, a manual one neither")
        check(problem { try blocked.known(now: now + 1500, manual: false) } == nil && problem { try blocked.known(now: now - 10_000, manual: false) } == nil,
              "after that it asks; a clock set back by hours does not block it")

        // The requests themselves, against a stand-in
        func wait<T>(_ f: @escaping () async throws -> T) -> Result<T, Error> {
            let sem = DispatchSemaphore(value: 0)
            var out: Result<T, Error>!
            Task.detached { do { out = .success(try await f()) } catch { out = .failure(error) }; sem.signal() }
            sem.wait()
            return out
        }
        func why<T>(_ r: Result<T, Error>) -> ReleaseProblem? { if case .failure(let e) = r { return e as? ReleaseProblem }; return nil }
        let api = GitHubRelease.latestURL.absoluteString, file = rel.downloadURL(dmg.0).absoluteString
        let storage = "https://release-assets.example.org/asset?sig=1"
        let src = ReleaseSource(protocolClasses: [FakeGitHub.self])
        FakeGitHub.reset([:])
        check(why(wait { try await src.latest(manual: false, now: 1000) }) == .notPublished, "source: 404")
        FakeGitHub.reset([api: .init(status: 200, headers: ["ETag": "W/\"abc\""], body: full)])
        check((try? wait { try await src.latest(manual: false, now: 5000) }.get()) == rel, "source: the release")
        check((try? wait { try await src.latest(manual: false, now: 5100) }.get()) == rel && FakeGitHub.requests.count == 1, "source: asked once")
        FakeGitHub.reset([api: .init(status: 304)])
        check((try? wait { try await src.latest(manual: false, now: 9000) }.get()) == rel
              && FakeGitHub.requests.first?.value(forHTTPHeaderField: "If-None-Match") == "W/\"abc\"", "source: asks with the ETag, 304")
        func fetch(_ size: Int64 = 5) -> (Data, Result<Void, Error>) {
            var d = Data()
            let r = wait { try await src.download(dmg.0, of: rel, size: size) { d.append($0) } }
            return (d, r)
        }
        FakeGitHub.reset([file: .init(status: 302, redirect: storage), storage: .init(status: 200, body: Data("hello".utf8))])
        let (got, res) = fetch()
        check(got == Data("hello".utf8) && (try? res.get()) != nil && FakeGitHub.requests.count == 2, "source: a download goes on to the host GitHub names")
        check(FakeGitHub.requests.allSatisfy { $0.value(forHTTPHeaderField: "Authorization") == nil && $0.value(forHTTPHeaderField: "Cookie") == nil },
              "source: no login is sent")
        FakeGitHub.reset([file: .init(status: 302, redirect: "http://release-assets.example.org/asset")])
        check(why(fetch().1) == .http(302) && FakeGitHub.requests.count == 1, "source: not to http")
        FakeGitHub.reset([file: .init(status: 200, body: Data("he".utf8), breaks: true)])
        check(why(fetch().1) == .cut(name: dmg.0, got: 2, want: 5), "source: a download that breaks off")
        FakeGitHub.reset([file: .init(status: 200, body: Data("hel".utf8))])
        check(why(fetch().1) == .cut(name: dmg.0, got: 3, want: 5), "source: a download that is too short")
        FakeGitHub.reset([file: .init(status: 200, body: Data("hello there".utf8))])
        let (long, longRes) = fetch()
        check(long.count <= 5 && (try? longRes.get()) == nil, "source: longer than the manifest says: refused")
        FakeGitHub.reset([:])
        check(why(fetch().1) == .incomplete(version: "9.9.9", missing: dmg.0), "source: the file is gone")
        FakeGitHub.reset([api: .init(status: 0)])
        if case .offline? = why(wait { try await src.latest(manual: true, now: 10_000) }) {} else { check(false, "source: offline") }
        var login = URLRequest(url: URL(string: "https://example.org/a")!)
        login.setValue("Basic x", forHTTPHeaderField: "Authorization")
        check(ReleaseSource.follow(login)?.value(forHTTPHeaderField: "Authorization") == nil && ReleaseSource.follow(login) != nil, "a login never follows a redirect")
        check(ReleaseSource.follow(URLRequest(url: URL(string: "https://user:pw@example.org/a")!)) == nil, "a redirect with a login in it is not followed")

        print("update unit tests: \(passed) passed, \(failed) failed")
        return failed == 0 ? 0 : 1
    }

    private static func failure(_ d: Data, keys: [String], expect: String? = nil) -> ReleaseManifest.Failure? {
        do { _ = try ReleaseManifest.verify(d, keys: keys, expectVersion: expect); return nil }
        catch let f as ReleaseManifest.Failure { return f } catch { return .malformed("\(error)") }
    }
}

/// A stand-in for GitHub: answers the requests of a `ReleaseSource(protocolClasses:)` without a network.
final class FakeGitHub: URLProtocol {
    struct Reply {
        var status: Int                          // 0 = no connection
        var headers: [String: String] = [:]
        var body = Data()
        var redirect: String?
        var breaks = false                       // the connection is lost after the body
    }
    private static let lock = NSLock()
    private static var replies: [String: Reply] = [:]
    private static var asked: [URLRequest] = []
    static var requests: [URLRequest] { lock.withLock { asked } }
    static func reset(_ r: [String: Reply]) { lock.withLock { replies = r; asked = [] } }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}
    override func startLoading() {
        let url = request.url!
        let r = Self.lock.withLock { Self.asked.append(request); return Self.replies[url.absoluteString] ?? Reply(status: 404) }
        guard r.status != 0 else { client?.urlProtocol(self, didFailWithError: URLError(.notConnectedToInternet)); return }
        let h = HTTPURLResponse(url: url, statusCode: r.status, httpVersion: "HTTP/1.1",
                                headerFields: r.headers.merging(["Content-Type": "application/json"]) { a, _ in a })!
        if let to = r.redirect { client?.urlProtocol(self, wasRedirectedTo: URLRequest(url: URL(string: to)!), redirectResponse: h) }
        client?.urlProtocol(self, didReceive: h, cacheStoragePolicy: .notAllowed)
        if !r.body.isEmpty { client?.urlProtocol(self, didLoad: r.body) }
        guard r.breaks else { client?.urlProtocolDidFinishLoading(self); return }
        Thread.sleep(forTimeInterval: 0.3)       // the system drops a body that has not arrived when the error comes
        client?.urlProtocol(self, didFailWithError: URLError(.networkConnectionLost))
    }
}
