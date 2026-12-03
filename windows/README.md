# Cloud Sync for Windows

Windows version of the Cloud Sync macOS app. Shows the Nextcloud account (`cloud.bisencloud.com`) as
**Cloud Sync** in File Explorer, like OneDrive: files show a cloud icon, download when opened, and
"Always keep on this device" / "Free up space" work. Built in Rust on the Windows Cloud Files API.

## Install (user)

Run `dist\CloudSync-Setup-1.0.0.exe`. No admin needed. On the last page, keep "Start Cloud Sync" checked.
The browser opens the Nextcloud sign-in page; approve it. The folder is `%USERPROFILE%\Cloud Sync`.
It's not code-signed yet: if SmartScreen warns, click **More info → Run anyway**.

## Build

- **On Windows (recommended for fixing bugs):** install Rust (MSVC toolchain), then `cargo build --release`.
  The exe is `target\release\cloudsync.exe`. Run it directly to test (it starts in the tray).
  Installer: install NSIS, change the `File` line in `installer\installer.nsi` to `target\release\cloudsync.exe`,
  run `makensis installer\installer.nsi`.
- **On the Mac:** `./build.sh` (cross-compiles with MinGW, then makes `dist\CloudSync-Setup-<version>.exe`).

Tests: `cargo test` (logic), `cargo test live_noauth -- --ignored` (real server, no login needed).

## Files

| File | What it does |
|---|---|
| `src/main.rs` | Start-up, single instance, `--unregister` (used by the uninstaller) |
| `src/app.rs` | Sign-in (Nextcloud Login Flow v2 in the browser), registering the sync root, starting/stopping |
| `src/engine.rs` | Cloud Files callbacks, upload worker, server poller (every 60 s) |
| `src/dav.rs` | Nextcloud WebDAV client (PROPFIND, ranged GET, PUT, chunked upload ≥ 64 MB, MOVE, DELETE) |
| `src/store.rs` | SQLite record of server items (`%LOCALAPPDATA%\CloudSync\cloudsync.sqlite`) |
| `src/blocklist.rs` | Block list, same rules as the Mac app (`%LOCALAPPDATA%\CloudSync\blocklist.txt`) |
| `src/tray.rs` | Tray icon and menu |
| `installer/installer.nsi` | Per-user installer, start at login, uninstaller |

Log: `%LOCALAPPDATA%\CloudSync\log.txt` (tray → Show Log). Password: Windows Credential Manager
(`CloudSync:cloud.bisencloud.com`).

## Status: built on a Mac, NOT yet run on Windows

Checked on the Mac: it compiles for Windows, the logic tests pass, and the server code works against the real
server (TLS, status, starting sign-in, rejecting a wrong password). Nothing below has run on Windows yet.
Test in this order and fix what breaks:

1. Install, sign in in the browser, tray shows "Up to date".
2. `Cloud Sync` appears in File Explorer's sidebar; folders list; opening a file downloads it.
3. Create, edit, rename, move, delete a file and a folder: check the change on the server (web).
4. Change a file on the server (web): it updates on the PC within ~1 minute.
5. Right-click → Free up space / Always keep on this device.
6. A file ≥ 64 MB uploads (chunked).
7. Quit and restart: edits made while it was closed upload.

Known limits / risks to check first:
- The cloud-filter crate's docs say "build with the MSVC toolchain"; the Mac build uses MinGW (GNU). If
  callbacks misbehave in the MinGW build, build natively with MSVC.
- Deletes and renames made while the app is closed are not uploaded (only edits are found on restart).
- Remote renames are applied only within the same folder; a server-side move to another folder shows up as
  delete + new (the local copy of a downloaded file is re-downloaded).
- Names Windows can't show (trailing space or dot, `: * ? " < > |`, `CON` etc., or names that differ only
  in case) are skipped and counted in the tray. Example on the server: `Done Projects/Reach Earn Platform Website `
  (trailing space).
- Edit conflicts: if a file changed on both sides, the server version wins and the PC's version is uploaded
  next to it as `name (conflict PC-NAME date).ext`.
- If the sign-in breaks (password revoked), use tray → Sign Out, then Sign In.
