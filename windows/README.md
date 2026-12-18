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

Tests: `cargo test` (logic; on Windows also the stand-in server), `cargo test live_noauth -- --ignored` (real
server, no login needed). On Windows only, the engine on a real sync root under `target\`, with made-up files and the
stand-in server (CI runs it, `.github/workflows/windows.yml`):
`cargo test --locked engine::on_this_pc::engine_on_this_pc -- --ignored --exact --nocapture --test-threads=1`

## Files

| File | What it does |
|---|---|
| `src/main.rs` | Start-up, single instance, `--unregister` (used by the uninstaller) |
| `src/app.rs` | Sign-in (Nextcloud Login Flow v2 in the browser), registering the sync root, starting/stopping |
| `src/engine.rs` | Cloud Files callbacks, upload worker, server poller (every 60 s) |
| `src/census.rs` | At each start: what was renamed, moved or sent to the Recycle Bin while the app was closed |
| `src/queue.rs` | The deletes and renames that wait for the server: which one waits for which, and for how long after a failure |
| `src/names.rs` | Name rules, conflict names, and plans that need no Windows (what goes when the server deleted a folder, where an item went) |
| `src/propfind.rs` | Reads a folder list while it arrives (same file as `linux/src/propfind.rs`) |
| `src/update.rs`, `src/github.rs`, `src/updater.rs` | Update rules and the requests to GitHub Releases (both the same files as on Linux), and the updater |
| `src/fake.rs`, `src/engine_tests.rs` | Tests only: a stand-in for the Nextcloud server on 127.0.0.1, and the engine test |
| `src/dav.rs` | Nextcloud WebDAV client (PROPFIND, ranged GET, PUT, chunked upload ≥ 64 MB, MOVE, DELETE) |
| `src/store.rs` | SQLite record of server items (`%LOCALAPPDATA%\CloudSync\cloudsync.sqlite`) |
| `src/blocklist.rs` | Block list, same rules as the Mac app (`%LOCALAPPDATA%\CloudSync\blocklist.txt`) |
| `src/tray.rs` | Tray icon and menu |
| `installer/installer.nsi` | Per-user installer, start at login, uninstaller |

Log: `%LOCALAPPDATA%\CloudSync\log.txt` (tray → Show Log). Password: Windows Credential Manager
(`CloudSync:cloud.bisencloud.com`).

## Status: tested on the Windows CI runner, NOT yet by a person on a PC

Since 4.5.18 the engine runs in CI on a GitHub Windows runner: a real Cloud Files sync root, made-up files and a
stand-in server on 127.0.0.1 (`src/engine_tests.rs`: first listing, open, new, edit, rename, move, Recycle Bin, move
out, restore, save by replace, server-side deletes and renames, what is done while the app is closed, a lost
database). Explorer itself, a real Nextcloud server, other drives and a long time offline are not covered.
Test in this order on a PC and fix what breaks:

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
- Made while the app is closed (found at the next start): a rename or move inside the folder is sent to the
  server; an item sent to the Recycle Bin is deleted on the server. An item deleted for good (Shift+Delete, an
  emptied Recycle Bin) is NOT deleted on the server: it comes back. Nothing proves that the user removed it.
- A file or folder moved out of the Cloud Sync folder (also to another folder of the same drive) is deleted on the
  server; the moved copy is whole.
- Remote renames are applied only within the same folder; a server-side move to another folder shows up as
  delete + new (the local copy of a downloaded file is re-downloaded).
- Names Windows can't show (trailing space or dot, `: * ? " < > |`, `CON` etc., or names that differ only
  in case) are skipped and counted in the tray. Example on the server: `Done Projects/Reach Earn Platform Website `
  (trailing space).
- Edit conflicts: if a file changed on both sides, the server version wins and the PC's version is uploaded
  next to it as `name (conflict PC-NAME date).ext`.
- If the sign-in breaks (password revoked), use tray → Sign Out, then Sign In.
