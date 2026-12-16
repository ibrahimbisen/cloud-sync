import Foundation
import CryptoKit

/// Unit tests of UpdateCore.swift, no server needed. Run with `CloudSync --update-unit-test`, or without Xcode:
///   swiftc -o /tmp/ut App/UpdateCore.swift App/UpdateTests.swift tools/update-tests/main.swift && /tmp/ut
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

        print("update unit tests: \(passed) passed, \(failed) failed")
        return failed == 0 ? 0 : 1
    }

    private static func failure(_ d: Data, keys: [String], expect: String? = nil) -> ReleaseManifest.Failure? {
        do { _ = try ReleaseManifest.verify(d, keys: keys, expectVersion: expect); return nil }
        catch let f as ReleaseManifest.Failure { return f } catch { return .malformed("\(error)") }
    }
}
