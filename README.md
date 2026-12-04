# Cloud Sync

macOS app that shows a Nextcloud account in Finder (File Provider): files download when opened, changes sync both ways.

## Install

1. Open `Cloud Sync 1.1.dmg` (in the folder above this one) and drag **Cloud Sync** to **Applications**.
   It isn't notarized yet: if macOS blocks it, click **Open Anyway** in System Settings → Privacy & Security.
2. Open Cloud Sync and sign in with your Nextcloud username and an app password
   (Nextcloud → Settings → Security → Devices & sessions → Create new app password).
3. Turn it on: System Settings → General → Login Items & Extensions → File Providers → Cloud Sync.

The server (`cloud.bisencloud.com`) is set in `Shared/Config.swift`.

## Build

Needs Xcode, XcodeGen (`brew install xcodegen`) and a Developer ID Application certificate.

```
./build.sh             # build/CloudSync.app, signed
./build.sh --install   # also replaces /Applications/CloudSync.app (not while files are transferring)
```

Use your own certificate with `CLOUDSYNC_IDENTITY="Developer ID Application: …" ./build.sh`.

## Linux

`linux/` is a small command-line version for Linux: it keeps `~/CloudSync` in two-way sync with Nextcloud
(no files-on-demand) and runs as a systemd user service. See [linux/README.md](linux/README.md).
GitHub Actions builds it as `CloudSync-<version>-linux-x86_64.tar.gz` (artifact `linux`).
