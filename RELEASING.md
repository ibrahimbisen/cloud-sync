# Releasing Cloud Sync

One version number for Mac, Windows and Linux. A release is made by pushing a tag `v<version>`.

```
git tag v4.4.9 && git push origin v4.4.9
```

Push the tag; don't let the workflow create it. GitHub refuses (HTTP 403) to let the workflow token
create a tag on a commit whose workflow files differ from `main`.

GitHub Actions (`.github/workflows/release.yml`) then builds all platforms from that commit and
publishes the GitHub Release `v4.4.9` with:

- `CloudSync-4.4.9-mac.dmg` (signed with Developer ID, team PBF542K4U3, not notarized)
- `CloudSync-4.4.9-windows-setup.exe`
- `CloudSync-4.4.9-linux-x86_64.tar.gz`
- `CloudSync-4.4.9-manifest.json` (version, size and SHA-256 of the three files, signed with ed25519; see below)
- `SHA256SUMS`

The version comes from the tag: CI sets the Mac `MARKETING_VERSION` and the Windows
`Cargo.toml` version from it, so you don't have to edit them first (do bump `MARKETING_VERSION` in
`project.yml` anyway so local `./build.sh` builds show the same number). A version with a suffix
(`v4.4.9-beta`) becomes a prerelease; the Mac bundle version then is `4.4.9`.

The release is a draft until every file is uploaded and checked; then it is published. The apps read the latest release
of the public repository, so from that moment they find it. Nothing has to be copied anywhere. A prerelease, and an older
version that is built again, is never marked "latest", so no app takes it.

If a build fails, fix it, then delete and re-push the tag (`git push --delete origin v4.4.9`,
`git tag -f v4.4.9`, `git push origin v4.4.9`), or rebuild an existing tag with
`gh workflow run release.yml --ref v4.4.9 -f version=4.4.9`: an existing release becomes a draft, gets its files replaced and is published again.

Every push to `main` also builds the Mac (`mac.yml`), Windows (`windows.yml`) and Linux apps; the
results are downloadable as workflow artifacts for 14 days.

## Signing secrets (repository → Settings → Secrets → Actions)

`MACOS_CERT_P12_BASE64`, `MACOS_CERT_PASSWORD` (Developer ID Application certificate + key),
`MACOS_SIGN_IDENTITY` (its SHA-1). The team id PBF542K4U3 is in mac.yml. No provisioning profile is needed.
The certificate expires 2031-04-08.

`UPDATE_SIGNING_KEY`: the ed25519 private key (PEM) that signs the release manifest. Its public key is
`tools/update-signing-public.pem` and is built into the apps (`ReleaseManifest.trustedKeys` in
`App/UpdateCore.swift`, `TRUSTED_KEYS` in `windows/src/update.rs` and `linux/src/update.rs`). The publish job
refuses to release if the secret is missing or doesn't match the public key. A backup of the private key is in
the login keychain of the release Mac (item "CloudSync update signing key (ed25519)", base64 of the PEM).
To replace the key: add the new public key to the three lists, release that, then change the secret.

## In-app updates

The apps ask GitHub for the latest release of `ibrahimbisen/cloud-sync` at start and every 30 minutes, without a login:
the repository must be public (while it is private GitHub answers 404 and the apps keep trying quietly). The Mac app, and
the Windows app since 4.7.0, install a new version without a question (while nothing transfers); the menus have "Check for Updates…".

- **Mac**: downloads `CloudSync-<v>-mac.dmg` and the manifest; it needs both. Checks the manifest's signature, SHA-256 and size and the disk image's Developer ID signature,
  then installs. The app hands the disk image (as an open file) to
  `CloudSyncUpdater`, the app's XPC service (`Contents/XPCServices/CloudSyncUpdater.xpc`, source
  `Updater/main.swift`). It is the only part that is not sandboxed (the app and the extension are); being an XPC
  service it needs no login item and nothing to approve. It checks the disk image again, mounts it, checks the
  app and its File Provider extension (`SecStaticCode`: Developer ID, team PBF542K4U3,
  `com.ibrahimbisen.cloudsync` / `com.ibrahimbisen.cloudsync.FileProvider`, version not older), stages the copy
  next to the installed app and swaps the two in one atomic rename, re-registers with Launch Services and replies;
  the app quits, and a detached copy of the helper deletes the old app, stops the old extension and opens the new
  app. If the new extension hasn't synced 4 minutes later ("database is locked"), the helper restarts
  `fileproviderd` and the app once. Logs: the app's `update.log` in its group container, and
  `~/Library/Logs/CloudSync Updater.log`.
  Test: `CloudSync --update-check --dry-run` asks GitHub, downloads and verifies, and says what it would do.
  CI: mac.yml installs the DMG over a copy with the helper and refuses bad ones; the manual workflow
  "Mac updater end-to-end" runs the whole Update path in /Applications on a runner.
  Local Network privacy: the new app has the same path and bundle id, and the helper unregisters every other
  copy from Launch Services (the mounted disk image, the old app), so the Local Network permission stays with the
  installed app; if macOS still blocks the extension, the app's relay carries its traffic as before.
  An SMAppService launch agent does not work here: macOS refuses agents of a sandboxed app unless they are
  sandboxed too ("target executable must be sandboxed because the app is sandboxed").
- **Windows**: downloads the installer and the manifest; installs only if the signature is valid and the SHA-256
  and size match. Runs `CloudSync-<v>-windows-setup.exe /S /RELAUNCH` and quits; the installer waits for the app
  to exit, replaces it and starts it again, without a window. Log: `%LOCALAPPDATA%\CloudSync\log.txt`.
  Since 4.7.0 without a question, at a moment when nothing goes on (the rules are in `windows/src/auto_update.rs`, and in
  [docs/windows.md](docs/windows.md#updates)). "Install updates automatically" (settings → Updates and about) is on unless
  the user turns it off; then the app asks "Update now?" as before. Versions up to 4.6.0 always ask, also for the step to
  4.7.0. A version that does not install is tried again after a day, then after three more, then only with "Check now". So a
  release that can't be installed needs a new version number: the same one is not tried for ever.
  Taking a release back (draft, or an older one as the latest) stops it on every PC that has not begun yet.
- **Linux**: no automatic install. `cloudsync run` logs a line and `cloudsync status` shows the new version,
  its download address, its SHA-256 from the signed manifest and the install commands (`cloudsync check-update` checks now).

## Apps up to 4.5.18

They know only the server folder `Applications/Cloud Sync Application`, not GitHub. To move them, put the files of one
release with the GitHub updater into that folder once, with their names unchanged, all from the same release (the manifest
holds the SHA-256 of exactly these files), the manifest first:

- `CloudSync-<v>-manifest.json`
- `CloudSync-<v>-mac.dmg`
- `CloudSync-<v>-windows-setup.exe` and `CloudSync-<v>-linux-x86_64.tar.gz`, if such PCs are still in use

| Installed Mac version | Manifest | Installs |
|---|---|---|
| 4.5.0 to 4.5.13 | used when it is there | asks "Update now?" |
| 4.5.14 | depends on the build (the rule came after the version number) | asks "Update now?" |
| 4.5.15 | required | asks "Update now?" |
| 4.5.16 to 4.5.18 | required | by itself, while nothing transfers |

Windows asks, Linux only shows the notice; both need the manifest. The app must be signed in. Once every device runs a
version with the GitHub updater, the folder is not needed any more.
