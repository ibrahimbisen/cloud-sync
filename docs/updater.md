# Updates: from a git tag to a new app on the Mac

Four stages, each with its own connections:

1. **CI** builds and publishes a GitHub Release (GitHub Actions, secrets).
2. **Fetcher** (`tools/fetch-release.sh`, a LaunchAgent on one Mac) copies the release files into the Cloud Sync
   folder `Applications/Cloud Sync Application`, so the File Provider uploads them to the Nextcloud server.
3. **App updater** (`App/Updater.swift`, in every Mac app) lists that server folder over WebDAV, downloads and checks
   the DMG, and installs it at once (since 4.5.16 without a question).
4. **Helper** (`Updater/main.swift`, XPC service, not sandboxed) checks again, swaps the app and relaunches it.

The Mac app never contacts GitHub. Windows and Linux clients read the same server folder (see
[windows.md](windows.md), [linux.md](linux.md)).

## 1. CI and release (`.github/workflows/`)

| Workflow | Trigger | Runner | Does | Secrets |
|---|---|---|---|---|
| `mac.yml` | push to `main`, manual, `workflow_call` | `macos-26` | import cert into a temp keychain, `./build.sh --dmg` (xcodegen, xcodebuild, swiftc helper, codesign), tests, uploads artifact | `MACOS_CERT_P12_BASE64`, `MACOS_CERT_PASSWORD`, `MACOS_SIGN_IDENTITY` (`mac.yml:58-84`) |
| `windows.yml` | push to `main`, manual, call | `windows-latest` | `cargo test`, `cargo build --release`, installer | none |
| `linux.yml` | push to `main`, manual, call | `ubuntu-24.04` | `cargo test`, release build, tarball | none |
| `release.yml` | tag `v*`, manual with version | ubuntu | runs the three above, signs `CloudSync-<v>-manifest.json` with ed25519 (`openssl pkeyutl`, verified against `tools/update-signing-public.pem`), `SHA256SUMS`, `gh release create/upload --clobber`; `-` in the version = prerelease (`release.yml:58-122`) | `UPDATE_SIGNING_KEY`, `GITHUB_TOKEN` |
| `mac-updater-e2e.yml` | manual | `xcode-27` | installs a built DMG through the real XPC helper (end-to-end test) | signing secrets |

Release assets: `CloudSync-<v>-mac.dmg`, `CloudSync-<v>-windows-setup.exe`, `CloudSync-<v>-linux.<ext>`,
`CloudSync-<v>-manifest.json`, `SHA256SUMS`.

`build.sh` (local and CI): `xcodegen generate`, `xcodebuild … CODE_SIGNING_ALLOWED=NO`, helper with `xcrun swiftc`
per architecture + `lipo` into `Contents/XPCServices/CloudSyncUpdater.xpc`, `codesign --options runtime` helper →
appex → app with identity `CLOUDSYNC_IDENTITY` (default the Developer ID hash in `build.sh:9`), `codesign --verify
--deep --strict`, `lsregister -u` of build copies. `--dmg`: `hdiutil create` (4 tries, 5 s apart). `--install`: quit
app (`osascript`), `pkill -x CloudSync`, `pkill -x CloudSyncFileProvider`, replace `/Applications/CloudSync.app`,
`open`. The build number is a timestamp so macOS always loads the new extension.

## 2. Release fetcher (`tools/fetch-release.sh`, `tools/install-fetcher.sh`)

| Item | Value |
|---|---|
| LaunchAgent | `~/Library/LaunchAgents/com.ibrahimbisen.cloudsync.fetcher.plist`: `StartInterval 600`, `RunAtLoad`, background, low-priority IO, stderr → the log (`install-fetcher.sh:33-50`) |
| Installed copy / config | `~/Library/Application Support/CloudSyncFetcher/fetch-release.sh`, `…/config` (shell syntax, **sourced** every run: `fetch-release.sh:61`) |
| Repo | `ibrahimbisen/cloud-sync` (private), via `gh` with its own sign-in (`fetch-release.sh:26`) |
| GitHub calls | `gh release view [--json tagName]` or `gh release list --limit 1` (prereleases), `gh release view <tag> --json assets`, `gh release download <tag> -p 'CloudSync-*' -p SHA256SUMS` (`:118-168`) |
| Destination | `~/Library/CloudStorage/CloudSync-CloudSync/Applications/Cloud Sync Application` (`:27`), i.e. **through the File Provider** to the server |
| Checks | every file must be in `SHA256SUMS` and match (`shasum -a 256 -c`) before anything is copied (`:169-176`) |
| Copy | the signed manifest first, then the other files (so the manifest is in the folder before the disk image); `cp -X` to `.<name>.part`, then `mv -f` |
| Old versions | `OLD_DIRS` `.`, `Older CloudSync Versions`, `Windows`; `OLD_GLOBS` (`:39-52`); deleted only with `DELETE_OLD=1` (default 0: log only); `PROTECT` `Dev Files`, `.claude`; refuses symlinks, `..`, paths outside DEST (`:201-219`) |
| Lock | `~/Library/Caches/CloudSyncFetcher/lock` (mkdir lock, stale after 60 min) (`:98-109`) |
| Log | `~/Library/Logs/CloudSyncFetcher.log`, trimmed to the last 500 lines above 256 KB (`:85-89`) |
| Work dir | `~/Library/Caches/CloudSyncFetcher/dl.XXXXXX` (deleted on exit) |
| Skips | DEST not mounted, gh offline (retry next run), release older than what DEST has |

## 3. App updater (`App/Updater.swift`)

### Schedule
- `Updater.shared.start()` at launch (`AppDelegate.swift:103`, `Updater.swift:51-57`): `finishPreviousUpdate()`,
  first check **30 s** after launch, then every **30 min** (`UpdatePolicy.checkInterval`, `App/UpdateCore.swift:147`).
- Manual: menu "Check for Updates…" (installs at once too, also while files transfer, ignoring the 24 h hold) (`AppDelegate.swift:112, 752`), CLI `--update-check`.
- Skipped if a check or question is already running, or no user/password (`Updater.swift:60-65`).

### Server requests
1. `PROPFIND Depth 1` of `Updater.folder` = `/Applications/Cloud Sync Application` (defaults `updateFolder`
   overrides) (`Updater.swift:90`).
2. `UpdatePolicy.decide` picks the newest `CloudSync-<v>-mac.dmg` newer than the running version
   (`UpdateFile.parse`, `UpdateCore.swift:63-85`; `decide` `:163`); up to **5 candidates** are tried, a refused file
   falls back to the next older one (`Updater.swift:101-124`).
3. `CloudSync-<v>-manifest.json` is **required** (no manifest → the DMG is refused): GET into
   `<group>/Updates/.manifest-<UUID>`, ed25519 check against the built-in key (`ReleaseManifest.trustedKeys`,
   `UpdateCore.swift`), version must match, must list the DMG. A manifest file of 1 MB or more is refused before it is
   downloaded (`ReleaseManifest.maxBytes`; Windows and Linux: `MAX_MANIFEST_BYTES`).
4. GET the DMG into `<group>/Updates/.<name>.part`, rename to `<group>/Updates/<name>` (skipped if a file of the same
   size is already there). Other files in `Updates/` are deleted first (`:133-164`).
5. Size + SHA-256 against the manifest (if any), then `SecStaticCodeCheckValidityWithErrors(kSecCSStrictValidate)`
   with requirement `UpdateSigning.dmgRequirement` = `anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists
   and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "PBF542K4U3"`
   (Developer ID of the team; the helper checks the same again before installing) (`Updater.swift:182-194`,
   `UpdateCore.swift:187-191`). Failure deletes the DMG.

### Deciding (no question, no setting: always automatic)
- `UpdatePolicy.decide` returns `.install` for the newest newer DMG. There is no alert and no auto-install on/off
  setting; the old "Update now? / Later" alert is gone.
- Busy (uploader running, transfers, speed > 0, ops active/waiting, or the extension stamped `uploadsBusyAt` in the last 60 s: `AppDelegate.busyForUpdate`) → `.waitUntilIdle`:
  re-test every **2 min** (`busyRetry`) and install once idle, because quitting pauses transfers. Manual checks ignore this.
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

## 4. Helper (`Updater/main.swift`)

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
5. `Check.app(staged)`; version must equal the requested `major.minor.patch` and be ≥ installed (`:165-169`);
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
