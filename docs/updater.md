# Updates: from a git tag to a new app on the Mac

Three stages, each with its own connections:

1. **CI** builds and publishes a GitHub Release (GitHub Actions, secrets).
2. **App updater** (`App/Updater.swift`, in every Mac app) asks GitHub for the latest release of the public repository
   `ibrahimbisen/cloud-sync`, without a login, downloads and checks the DMG, and installs it at once (since 4.5.16
   without a question).
3. **Helper** (`Updater/main.swift`, XPC service, not sandboxed) checks again, swaps the app and relaunches it.

GitHub Releases are the only source. Up to 4.5.18 the apps looked in a folder on the Nextcloud server instead; how
such an app gets to a newer version is in [RELEASING.md](../RELEASING.md#apps-up-to-4518). Windows and Linux clients use the
same releases (see [windows.md](windows.md), [linux.md](linux.md)).

## 1. CI and release (`.github/workflows/`)

| Workflow | Trigger | Runner | Does | Secrets |
|---|---|---|---|---|
| `mac.yml` | push to `main`, manual, `workflow_call` | `macos-26` | import cert into a temp keychain, `./build.sh --dmg` (xcodegen, xcodebuild, swiftc helper, codesign), tests, uploads artifact | `MACOS_CERT_P12_BASE64`, `MACOS_CERT_PASSWORD`, `MACOS_SIGN_IDENTITY` (`mac.yml:58-84`) |
| `windows.yml` | push to `main`, manual, call | `windows-latest` | `cargo test`, `cargo build --release`, installer | none |
| `linux.yml` | push to `main`, manual, call | `ubuntu-24.04` | `cargo test`, release build, tarball | none |
| `release.yml` | tag `v*`, manual with version | ubuntu | runs the three above, signs `CloudSync-<v>-manifest.json` with ed25519 (`openssl pkeyutl`, verified against `tools/update-signing-public.pem`), `SHA256SUMS`; the release is a draft until every file is uploaded and its name and size are checked, then it is published; `-` in the version = prerelease, and only the highest version is marked "latest" | `UPDATE_SIGNING_KEY`, `GITHUB_TOKEN` |
| `mac-updater-e2e.yml` | manual | `macos-26` | installs a built DMG through the real XPC helper (end-to-end test) | signing secrets |

Release assets: `CloudSync-<v>-mac.dmg`, `CloudSync-<v>-windows-setup.exe`, `CloudSync-<v>-linux.<ext>`,
`CloudSync-<v>-manifest.json`, `SHA256SUMS`.

`build.sh` (local and CI): `xcodegen generate`, `xcodebuild … CODE_SIGNING_ALLOWED=NO`, helper with `xcrun swiftc`
per architecture + `lipo` into `Contents/XPCServices/CloudSyncUpdater.xpc`, `codesign --options runtime` helper →
appex → app with identity `CLOUDSYNC_IDENTITY` (default the Developer ID hash in `build.sh:9`), `codesign --verify
--deep --strict`, `lsregister -u` of build copies. `--dmg`: `hdiutil create` (4 tries, 5 s apart). `--install`: quit
app (`osascript`), `pkill -x CloudSync`, `pkill -x CloudSyncFileProvider`, replace `/Applications/CloudSync.app`,
`open`. The build number is a timestamp so macOS always loads the new extension.

## 2. App updater (`App/Updater.swift`, `App/ReleaseSource.swift`)

### Schedule
- `Updater.shared.start()` at launch (`AppDelegate.swift:103`, `Updater.swift:51-57`): `finishPreviousUpdate()`,
  first check **30 s** after launch, then every **30 min** (`UpdatePolicy.checkInterval`, `App/UpdateCore.swift:147`).
- Manual: menu "Check for Updates…" (installs at once too, also while files transfer, ignoring the 24 h hold) (`AppDelegate.swift:112, 752`), CLI `--update-check`.
- Skipped if a check or an install is already running. Neither kind needs a signed-in account; a sign-in in
  progress makes the app busy (below).

### Requests to GitHub
`ReleaseSource` has its own `URLSession` (no password, token, cookie or cache). Nothing of the Nextcloud account goes to
GitHub, and the redirect rule of the Nextcloud requests (`RedirectGuard`: the same server only) is not changed.

1. `GET https://api.github.com/repos/ibrahimbisen/cloud-sync/releases/latest` with `If-None-Match` (the ETag of the last
   answer, in memory). Only `tag_name`, `draft`, `prerelease` and the name, size and state of the files are read
   (`GitHubRelease.parse`). Download URLs are made from the tag and the file name, not taken from the answer.
2. `GitHubRelease.offer`: not newer than the running version → up to date. Newer → `CloudSync-<v>-mac.dmg` and
   `CloudSync-<v>-manifest.json` must both be there with state `uploaded`.
3. GET the manifest (**required**; 1 MB or more is refused before it is downloaded: `ReleaseManifest.maxBytes`),
   ed25519 check against the built-in key (`ReleaseManifest.trustedKeys`, `UpdateCore.swift`), version must match, must
   list the DMG.
4. GET the DMG into `<group>/Updates/.<name>.part`, never more bytes than the manifest says, then rename to
   `<group>/Updates/<name>` (skipped if a file of the right size is already there). Other files in `Updates/` are
   deleted first. GitHub redirects a download to another host (`release-assets.githubusercontent.com`); for these
   requests any `https` host is followed, `http` is not.
5. Size + SHA-256 against the manifest, then `SecStaticCodeCheckValidityWithErrors(kSecCSStrictValidate)`
   with requirement `UpdateSigning.dmgRequirement` = `anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists
   and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "PBF542K4U3"`
   (Developer ID of the team; the helper checks the same again before installing) (`Updater.swift:182-194`,
   `UpdateCore.swift:187-191`). Failure deletes the DMG.

### When there is no answer
Each of these ends the check, is logged in `update.log`, and is tried again at the next check (30 min). Only a manual
check shows it (`ReleaseProblem`, `UpdateCore.swift`; `Problem`, `update.rs`).

| What | Result |
|---|---|
| 404: the repository is private, or has no release | "No release of Cloud Sync is public on GitHub at the moment." |
| 403/429 with `Retry-After` or `X-RateLimit-Remaining: 0` | no request until the time GitHub gives (1 to 60 min), a manual check neither; the message says until when |
| Offline, timeout, TLS error | "GitHub could not be reached (…)" |
| Draft, prerelease, or a version with `-` | not offered |
| The DMG or the manifest is missing or still being uploaded | "… a file of it is not there yet" |
| Cut download | the part is deleted; "The download … ended early" |
| Other HTTP error, unreadable answer | named in the message |

GitHub takes 60 requests an hour from one address without a login. An answer `304` counts too (measured), so the ETag
saves data, not requests. One app makes 2 an hour; downloads do not count.

### Deciding (no question, no setting: always automatic)
- `UpdatePolicy.decide` returns `.install` for the newest newer DMG. There is no alert and no auto-install on/off
  setting; the old "Update now? / Later" alert is gone.
- Busy (uploader running, speed > 0, ops active, unsaved Live Docs, a sign-in that someone is typing or the server is asked about, or the extension stamped `uploadsBusyAt` in the last 60 s: `UpdatePolicy.busy`; not ops that only wait for their next try, nor pinned files still to come) → `.waitUntilIdle`:
  re-test every **2 min** (`busyRetry`) and install once idle, because quitting pauses transfers. Manual checks ignore this,
  but no install starts while "Upload to Cloud" runs or a Live Docs window has unsaved changes.
  Busy is asked again after the download (`UpdatePolicy.waiting`), and every check that gets an answer replaces what an
  earlier one left waiting: a release that was taken back is not installed later.
- Once-per-version hold: when an install starts, the version goes into defaults `updateSnoozed {version: until}` for
  **24 h**. If the install fails or the app is still old after the relaunch, the automatic checks do not start it
  again within 24 h (stops an install-relaunch loop). A manual check ignores the hold.
- Every automatic install is logged in `update.log`: "automatic install of X (running Y): installing now, no question
  asked". A failed automatic install is logged only; after a manual check an alert shows the error.

### Install
- `NSXPCConnection(serviceName: "com.ibrahimbisen.cloudsync.updater")` with code-signing requirement
  `identifier "com.ibrahimbisen.cloudsync.updater" and <Developer ID>` (`Updater.swift:271-277`).
- `Updater.install(_:dmg:manual:)` writes defaults `updatePending {version, from, at}` + `synchronize()`, sends `install(dmg: FileHandle, version:)`
  (the DMG is passed as an open file handle; the sandboxed app cannot give the helper a path). Every outcome (the reply, the XPC error handler, a 10 minute watchdog `Updater.installTimeout`) is handled once, on the main thread, and
  clears `installing`, so a helper that never answers cannot block later checks. On `(true, "")` the app
  terminates (Live Doc windows flush first, ≤ 3 s) (`:288-305`).

### After the relaunch
- `finishPreviousUpdate` (`:308-321`): pending version reached → log, delete `Updates/`, `watchHealth`; not reached →
  alert pointing at `~/Library/Logs/CloudSync Updater.log`.
- `watchHealth` (`:326-353`): every **20 s**; if the extension has not completed a check since launch
  (`lastPoll > launchedAt`) within **240 s** while the server is reachable (or the domain reports an error), ask the
  helper once per version (`updateHealthChecked`) to `restartFileService` (kills `fileproviderd`, restarts the app).
  Gives up after 1800 s without a verdict.

### Logs
`<group container>/update.log` (deleted when > 500 KB, `Updater.swift:38-47`) + `NSLog`.

## 3. Helper (`Updater/main.swift`)

Built from `Updater/main.swift`, `App/UpdateCore.swift`, `App/UpdaterProtocol.swift` (`build.sh:24-41`). Bundle id
`com.ibrahimbisen.cloudsync.updater`, `XPCService ServiceType Application`, not sandboxed (`Updater/Info.plist`).
Log: `~/Library/Logs/CloudSync Updater.log` (rotated to `.old` above 1 MB, `main.swift:25-40`) + stderr.

### XPC protocol
`UpdaterHelperProtocol` (`App/UpdaterProtocol.swift:7-21`):

| Call | Helper side | Effect |
|---|---|---|
| `ping(reply:)` | `main.swift:295-297` | `"CloudSyncUpdater 2, app <path of caller>"` (used by CLI `--update-helper`) |
| `install(dmg:version:reply:)` | `main.swift:299-341` | one install at a time; target = the **calling process's** app bundle (`proc_pidpath`, `:229-236`) |
| `restartFileService(reply:)` | `main.swift:343-349` | spawns the finisher with `--restart-fileproviderd` |

Listener: `NSXPCListener.service()`, accepts a connection only with requirement
`identifier "com.ibrahimbisen.cloudsync" and <Developer ID>` (`main.swift:352-361`). launchd starts it on demand and
stops it when idle or when the app quits.

### Install steps (`Installer`, `main.swift:108-209`)
1. Installed app at the target must pass `Check.app` (team signature, appex present and signed with
   `com.ibrahimbisen.cloudsync.FileProvider`, bundle id) (`:70-79, 121-124`).
2. Remove leftover `.CloudSync-update-*` folders next to the app (`:202-208`).
3. Copy the DMG from the file handle into `$TMPDIR/CloudSyncUpdate-<UUID>/update.dmg` (≤ 1 GiB) (`:131-145`),
   strip quarantine, verify the DMG signature (`:146-148`).
4. `hdiutil attach -nobrowse -readonly -noautoopen -mountpoint …` (`:152`); `ditto` `CloudSync.app` into
   `<app folder>/.CloudSync-update-<8 hex>/CloudSync.app`; `lsregister -u` the mounted copy; detach (force if needed).
5. `Check.app(staged)`; its version (`SemVer(info:)`: Info.plist `CloudSyncVersion`, which has the suffix of a test version, else `CFBundleShortVersionString`) must be the requested one (an app without the key: the same `major.minor.patch`) and be ≥ installed (`:165-169`);
   **remove quarantine from the staged app** (Developer ID signed, not notarized) (`:170`).
6. Swap: `renamex_np(staged, target, RENAME_SWAP)`; fallback two `rename`s with rollback (`:175-193`);
   `lsregister -u` old copy, `lsregister -f` target.
7. Spawn the detached finisher (`posix_spawn`, new session, stdio → /dev/null, `:248-264`):
   `--after-exit <pid> --open <app> --stop-extension --remove <staging>`; reply `(true, "")`.

### Finisher (`afterExit`, `main.swift:267-283`)
Wait ≤ 90 s for the app's PID to exit, then `SIGTERM` and ≤ 15 s more (gives up without reopening);
`pkill -U <uid> -x CloudSyncFileProvider`; delete the staging folder (old app); optionally `killall fileproviderd` +
3 s; `open <app>`.

### Command line (tests, CI)
`--verify-app <app>`, `--install-dmg <dmg> --target <app> --version <v>`, `--after-exit …` (`main.swift:14-19,
365-389`). From the app: CLI `--update-helper` pings it, `--update-install` runs a real install (see [cli.md](cli.md)).

## Flow
See [flows.md](flows.md#updater) for the sequence diagram.
