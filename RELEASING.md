# Releasing Cloud Sync

One version number for Mac, Windows and Linux. A release is made by pushing a tag `v<version>`.

```
git tag v4.4.9 && git push origin v4.4.9
```

or, without a local tag: `gh workflow run release.yml -f version=4.4.9` (GitHub creates the tag).

GitHub Actions (`.github/workflows/release.yml`) then builds all platforms from that commit and
publishes the GitHub Release `v4.4.9` with:

- `CloudSync-4.4.9-mac.dmg` (signed with Developer ID, team PBF542K4U3, not notarized)
- `CloudSync-4.4.9-windows-setup.exe`
- `CloudSync-4.4.9-linux.<ext>` (once `.github/workflows/linux.yml` exists and is enabled in release.yml)
- `SHA256SUMS`

The version comes from the tag: CI sets the Mac `MARKETING_VERSION` and the Windows
`Cargo.toml` version from it, so you don't have to edit them first (do bump `MARKETING_VERSION` in
`project.yml` anyway so local `./build.sh` builds show the same number). A version with a suffix
(`v4.4.9-beta`) becomes a prerelease; the Mac bundle version then is `4.4.9`.

If a build fails, fix it, then delete and re-push the tag (`git push --delete origin v4.4.9`,
`git tag -f v4.4.9`, `git push origin v4.4.9`), or run the workflow again with the same version:
an existing release gets its files replaced.

Every push to `main` also builds the Mac (`mac.yml`), Windows (`windows.yml`) and Linux apps; the
results are downloadable as workflow artifacts for 14 days.

## Signing secrets (repository → Settings → Secrets → Actions)

`MACOS_CERT_P12_BASE64`, `MACOS_CERT_PASSWORD` (Developer ID Application certificate + key),
`MACOS_SIGN_IDENTITY` (its SHA-1). The team id PBF542K4U3 is in mac.yml. No provisioning profile is needed.
The certificate expires 2031-04-08.

## Fetcher on the Mac

`tools/fetch-release.sh`, installed with `tools/install-fetcher.sh`, checks every 10 minutes for a
new release, verifies `SHA256SUMS` and copies the files into
`~/Library/CloudStorage/CloudSync-CloudSync/Applications/Cloud Sync Application/`.
Removing old versions is off until `DELETE_OLD=1` is set in
`~/Library/Application Support/CloudSyncFetcher/config`; the rule is at the top of the script.
Try it with `tools/fetch-release.sh --dry-run`. Log: `~/Library/Logs/CloudSyncFetcher.log`.
