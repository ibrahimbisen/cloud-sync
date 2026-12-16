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

If a build fails, fix it, then delete and re-push the tag (`git push --delete origin v4.4.9`,
`git tag -f v4.4.9`, `git push origin v4.4.9`), or rebuild an existing tag with
`gh workflow run release.yml --ref v4.4.9 -f version=4.4.9`: an existing release gets its files replaced.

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

The apps look in the server folder `Applications/Cloud Sync Application` (where the fetcher below puts each
release) at start and every 30 minutes, over WebDAV. The Mac app installs a new version at once without a question
(while nothing transfers); the menus have "Check for Updates…".

- **Mac**: downloads `CloudSync-<v>-mac.dmg` and the manifest; it needs both (from 4.5.14 a DMG without its signed
  manifest is refused, as on Windows and Linux: put a DMG from a mac.yml run alone into the folder and no app
  updates to it). Checks the manifest's signature, SHA-256 and size and the disk image's Developer ID signature,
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
  Test: `CloudSync --update-check --dry-run` lists the folder, downloads and verifies, and says what it would do.
  CI: mac.yml installs the DMG over a copy with the helper and refuses bad ones; the manual workflow
  "Mac updater end-to-end" runs the whole Update path in /Applications on a runner.
  Local Network privacy: the new app has the same path and bundle id, and the helper unregisters every other
  copy from Launch Services (the mounted disk image, the old app), so the Local Network permission stays with the
  installed app; if macOS still blocks the extension, the app's relay carries its traffic as before.
  An SMAppService launch agent does not work here: macOS refuses agents of a sandboxed app unless they are
  sandboxed too ("target executable must be sandboxed because the app is sandboxed").
- **Windows**: downloads the installer and the manifest; installs only if the signature is valid and the SHA-256
  and size match. Runs `CloudSync-<v>-windows-setup.exe /S /RELAUNCH` and quits; the installer waits for the app
  to exit, replaces it and starts it again. Log: `%LOCALAPPDATA%\CloudSync\log.txt`.
- **Linux**: no automatic install. `cloudsync run` logs a line and `cloudsync status` shows the new version,
  its SHA-256 from the signed manifest and the install commands (`cloudsync check-update` checks now).

## Fetcher on the Mac

`tools/fetch-release.sh`, installed with `tools/install-fetcher.sh`, checks every 10 minutes for a
new release, verifies `SHA256SUMS` and copies the files into
`~/Library/CloudStorage/CloudSync-CloudSync/Applications/Cloud Sync Application/`.
Removing old versions is off until `DELETE_OLD=1` is set in
`~/Library/Application Support/CloudSyncFetcher/config`; the rule is at the top of the script.
Try it with `tools/fetch-release.sh --dry-run`. Log: `~/Library/Logs/CloudSyncFetcher.log`.
