# Tests

Every test in the repository: what it covers, how to run it, and which workflow runs it. All tests use made-up data.
None of them needs the real server, an account, or the installed app, except the ones marked "manual".

## Mac (`mac.yml`, runner `macos-26`)

| Test | Code | Run | Covers |
|---|---|---|---|
| Updater unit tests | `App/UpdateTests.swift`, `tools/update-tests/main.swift` | `swiftc -swift-version 5 -o /tmp/update-tests App/UpdateCore.swift App/ReleaseSource.swift App/UpdateTests.swift tools/update-tests/main.swift && /tmp/update-tests` | version compare, file names, the signed manifest, busy and snooze rules, the release on GitHub (draft, prerelease, missing files, ETag, 404, limit of requests), and the requests against a stand-in (redirect, no login sent, cut download) |
| Harness (`tools/meter-tests`) | `App/MeterTests.swift` (menu counts, store, sync rules, frozen clean-up, account rules), `App/ZipTests.swift` (folder zips), `App/NetworkTests.swift` (WebDAV parsing and errors, no request for another account's work), `App/LiveTests.swift` (Live Docs: a doc against a stand-in server and page, the list's paging, app pages that can no longer save, a window of the account before), `App/UploadTests.swift` ("Upload to Cloud" against a stand-in server and a made-up drive, each call marked with its account), `App/AccountTests.swift` (a sign-in saved offline), `App/WindowTests.swift` (the new windows: messages of the page, its state, block list changes, place of the panel) | the `swiftc` line of the step "Menu progress and folder-zip unit tests" in `.github/workflows/mac.yml` | each line prints `ok` or `FAIL`; the exit code is the number of failures |
| Live editor page | `tools/live-page-test/main.swift` | `swiftc -swift-version 5 -o /tmp/live-page-test tools/live-page-test/main.swift && /tmp/live-page-test "$PWD/App/Resources"` | the bundled editor page in a web view without a window: an editable page takes typing, a read-only page does not |
| Window page | `tools/window-page-test/main.swift` | the step "Window page test" in `mac.yml` | the shared page (`windows/ui`) in a web view without a window, with the app's own address, policy, messages and state: it starts, draws, sends a command, runs no code from names and reaches no network |
| Windows of both apps | `tools/window-checks/check.mjs` | `node tools/window-checks/check.mjs` | manual, not in CI: the shared page in a headless Edge or Chrome with a stand-in for each app's bridge: every state, button and hidden control, hostile names, sizes, names for screen readers, contrast |
| Updater helper | steps in `mac.yml` | CI only (needs the signing identity) | the built DMG installs over a copy of its app; unsigned, changed, ad hoc signed and wrong-version images are refused |
| Live editor merge | `tools/live-editor/test/merge.test.mjs` | `npm test` in `tools/live-editor` | manual, not in CI |
| `--live-test`, `--live-app-e2e`, `--test …`, `--zip-test` | `App/CLI.swift` | from the app binary | **manual, against the real server** in its test folder; never run by CI |
| `mac-updater-e2e.yml` | workflow | manual dispatch | installs the app into `/Applications` on the runner and updates it through the helper |

The harness needs no Xcode: the Command Line Tools compile it. The app and the extension themselves build only with
Xcode (CI).

## Windows (`windows.yml`, runner `windows-latest`)

| Test | Code | Run | Covers |
|---|---|---|---|
| Unit tests | `#[cfg(test)]` in `windows/src/*.rs` | `cargo test --locked` | names, the removal plan (`names.rs`), the census rules (`census.rs`), the queue of name changes (`queue.rs`: order, waits, a failed change holds back only related ones), the store, the block list, WebDAV parsing (`dav.rs`, `propfind.rs`), update rules, the requests to GitHub against a stand-in (`github.rs`). `names`, `census`, `queue`, `store`, `blocklist`, `propfind`, `update` and `github` also run on a Mac or Linux host |
| Stand-in server | `windows/src/fake.rs` | part of `cargo test --locked` on Windows | the WebDAV client against an in-memory Nextcloud stand-in on 127.0.0.1 (ETags, file ids, `If-Match`, 409, 412, chunked upload) |
| Engine on this PC | `windows/src/engine_tests.rs` | `cargo test --locked engine::on_this_pc::engine_on_this_pc -- --ignored --exact --nocapture --test-threads=1` | registers a sync root of its own under `windows\target`, connects the real engine to the stand-in server, and does what a user does through a second process: list, open, new, edit, rename, move, Recycle Bin, move out, restore, save by replace, letter case; server-side deletes and renames; a server change to a file that is open here (applied at the next check); a refused delete (500: waits; 403: the item comes back), with later changes going through meanwhile; a refused rename (403, and a name another device took: undone here); "delete, then write anew" over a file another device changed (conflict copy); a file moved over another file (Replace), also over one the server changed; a rename here, and a move to another folder, during a delete on another device; renames, deletes and edits made while the engine is stopped; a lost database (with empty folders made here at that moment); a re-made root folder; a stopped engine. Ends itself after 15 minutes |
| Silent install and update | step in `windows.yml` | CI only | the installer with `/S` and `/S /RELAUNCH` |

## Linux (`linux.yml`, runner `ubuntu-24.04`)

| Test | Code | Run | Covers |
|---|---|---|---|
| Unit tests | `#[cfg(test)]` in `linux/src/*.rs` | `cargo test --locked --lib --bins` | plan, scan rules (`hides`), WebDAV parsing, state, trash, block list, update rules, the requests to GitHub and the notice against a stand-in (`github.rs`, `update_notice.rs`) |
| Engine tests | `linux/tests/listing.rs`, `linux/tests/kept.rs` | `cargo test --locked --test listing --test kept` | the engine against a WebDAV stub on 127.0.0.1: a folder that is not listed (at the top, and two levels down over several passes), a 502/504 on one item, never-synced items in a folder the server deleted, an answer that lists nothing |
| Integration | `linux/tests/webdav.rs`, `linux/tests/wsgidav.yaml` | start `wsgidav` on 127.0.0.1:8765, then `CLOUDSYNC_TEST_DAV=http://127.0.0.1:8765 CLOUDSYNC_TEST_USER=alice CLOUDSYNC_TEST_PASS=s3cret cargo test --locked --test webdav -- --test-threads=1` | whole passes against a real WebDAV server on this machine (skipped without the variables) |
| Smoke test | step in `linux.yml` | CI only | the static release binary: login, two passes, status |

## What no test covers

- The Mac File Provider extension inside macOS (`fileproviderd`), Finder, the menu, the sign-in dialog, the Keychain;
  the new windows as windows (place under the icon, focus, closing, the old ones taking over).
- Live windows as windows (WebKit): their rules are tested as plain values.
- Windows Explorer itself, other drives and network drives, an emptied Recycle Bin, a long time offline, a real
  Nextcloud server.
- A real Nextcloud server for any client in CI (only stand-ins and `wsgidav`).
- Notarization and Gatekeeper on a clean Mac.
