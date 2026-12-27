# Cloud Sync for Windows

Windows version of the Cloud Sync macOS app. Shows the Nextcloud account (`cloud.bisencloud.com`) as
**Cloud Sync** in File Explorer, like OneDrive: files show a cloud icon, download when opened, and
"Always keep on this device" / "Free up space" work. Built in Rust on the Windows Cloud Files API.

## Install (user)

Run `dist\CloudSync-Setup-4.7.0.exe`. No admin needed. On the last page, keep "Start Cloud Sync" checked.
The welcome window opens. Choose "Sign in with your browser": the browser opens the Nextcloud sign-in page; approve it. The folder is `%USERPROFILE%\Cloud Sync`.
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
`cargo test --locked engine::on_this_pc::engine_on_this_pc -- --ignored --exact --nocapture --test-threads=1`, and the
same with `sync::transfers_on_this_pc`, `sync::guards_on_this_pc`, `safety::edits_on_this_pc`,
`safety::removals_on_this_pc`, `window::pause_on_this_pc`, `window::limits_on_this_pc`,
`window::window_on_this_pc`, `window::updates_on_this_pc` and the tests of `src/engine_review_tests.rs` (`review::…_on_this_pc`) and of
`src/engine_transfer_tests.rs` (`transfers::…_on_this_pc`), of `src/engine_hunt_tests.rs` (`hunt::…_on_this_pc`: what is
rearranged while the app is closed, how programs save, quick renames), of `src/engine_extra_tests.rs`
(`extra::…_on_this_pc`: big folders that are deleted, what the server refuses, conflicts whose upload fails, the sign-out),
of `src/engine_names_tests.rs` (`names::…_on_this_pc`: items and folders that have another name by the time the server is told)
and of `src/engine_halfway_tests.rs` (`halfway::…_on_this_pc`: saves, swaps and restarts that end halfway, a damaged
database, files deleted while a program has them open, refused renames), of `src/engine_during_tests.rs` (`during::…_on_this_pc`:
changes while the app starts, saves during an upload, a server list without details) and of `src/engine_guard_tests.rs`
(`guarded::…_on_this_pc`: the server's only copy of a file stays as long as something needs it) and of `src/engine_agree_tests.rs`
(`agree::…_on_this_pc`: what the Windows and the Mac app agreed on, with the Mac's requests: names in other capitals, names
that Windows can't show or that are not synced, files renamed there and changed here), all of them in the workflow,
after `engine::on_this_pc::`. The installer's pieces: `installer/test/test.ps1 -MakeNsis <makensis.exe>`. The tests
use a data folder and a sync root ID of their own (`CloudSyncTest!…`) and no password store, so an installed Cloud Sync
is not touched. `engine::on_this_pc::sync::start_with_many_items` measures a start (`CLOUDSYNC_TEST_ITEMS=100000`).
`engine::on_this_pc::random::random_changes_on_this_pc` makes random changes on both sides, with pauses, restarts and a server
that is down, and checks that both sides end up equal and no text is lost: `CLOUDSYNC_SEED` (the workflow takes 1 to 5) and
`CLOUDSYNC_ROUNDS` (4). A failure prints its seed and what was done.

## Files

| File | What it does |
|---|---|
| `src/main.rs` | Start-up, single instance, `--unregister` (used by the uninstaller) |
| `src/app.rs` | Sign-in (Nextcloud Login Flow v2 in the browser), registering the sync root, starting/stopping |
| `src/engine.rs` | Cloud Files callbacks, the threads for uploads and downloads, server poller (every 60 s) |
| `src/plain.rs` | What went wrong, in words for the user (the details are in the log) |
| `src/ui_api.rs` | What the window shows (`state`) and does (`command`); the only meeting point of window and engine |
| `src/control.rs`, `src/progress.rs` | Pause and speed limits for all transfers together; the bytes of each transfer |
| `src/feed.rs` | What happened lately (50) and the problems that need the user, kept in the database |
| `src/prefs.rs`, `src/startup.rs` | Pause, limits and whether updates ask first (`prefs.json`); start at login, and the user's "off" that the installer respects |
| `src/lanes.rs` | What is uploaded or downloaded next: 8 uploads at once (2 of files ≥ 64 MB), 2 downloads to keep files here, never two for one path |
| `src/listing.rs` | Reads a folder on this disk with the state of every item in it at once, and which items need a look |
| `src/census.rs` | At each start: what was renamed, moved or sent to the Recycle Bin while the app was closed |
| `src/queue.rs` | The deletes and renames that wait for the server: which one waits for which, and for how long after a failure |
| `src/names.rs` | Name rules, conflict names, and plans that need no Windows (what goes when the server deleted a folder, where an item went) |
| `src/propfind.rs` | Reads a folder list while it arrives (same file as `linux/src/propfind.rs`) |
| `src/update.rs`, `src/github.rs`, `src/updater.rs` | Update rules and the requests to GitHub Releases (both the same files as on Linux), and the updater |
| `src/auto_update.rs` | When an update is installed by itself, what it waits for, and when a version that does not install is given up. Rules only, tested on every OS |
| `src/fake.rs`, `src/engine_tests.rs`, `src/engine_sync_tests.rs`, `src/engine_safety_tests.rs`, `src/engine_window_tests.rs`, `src/engine_review_tests.rs`, `src/engine_transfer_tests.rs`, `src/engine_hunt_tests.rs`, `src/engine_extra_tests.rs`, `src/engine_halfway_tests.rs`, `src/engine_names_tests.rs`, `src/engine_during_tests.rs`, `src/engine_guard_tests.rs`, `src/engine_agree_tests.rs`, `src/engine_random_tests.rs`, `src/store_upgrade_tests.rs` | Tests only: a stand-in for the Nextcloud server on 127.0.0.1, and the engine tests |
| `src/dav.rs` | Nextcloud WebDAV client (PROPFIND, ranged GET, PUT, chunked upload ≥ 64 MB, MOVE, DELETE) |
| `src/store.rs` | SQLite record of server items (`%LOCALAPPDATA%\CloudSync\cloudsync.sqlite`) |
| `src/blocklist.rs` | Block list, same rules as the Mac app (`%LOCALAPPDATA%\CloudSync\blocklist.txt`); both are tested with `tools/block-patterns.tsv` |
| `src/engine_guard.rs` | The guard in front of every request that deletes something on the server or replaces a file there: `dav.rs` sends none without its permit |
| `src/watch.rs` | Tells changes in the folder when the watcher of the cloud-filter library has ended |
| `src/tray.rs` | Tray icon, its short menu, and the full menu for a PC without WebView2 |
| `src/ui/`, `ui/`, `preview/` | The windows (panel, settings, sign-in): see `ui/README.md` |
| `installer/installer.nsi` | Per-user installer, start at login, uninstaller |
| `installer/app.nsh`, `installer/test` | How the installer stops the running app and replaces its exe; `test.ps1` tries it with a made-up program |

Log: `%LOCALAPPDATA%\CloudSync\log.txt` (settings → Updates and about → Show log). Password: Windows Credential Manager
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
  Only when all of it is on this disk there: what was only in the cloud (in a new folder that left before the server had it) stays
  on the server and comes back here, and "Needs attention" says so. The one outside can't be opened, and can be deleted.
- A folder that you put into the Recycle Bin is deleted on the server, with what was only in the cloud in it. (That is in the
  server's own trash then, not in the Recycle Bin of this PC.)
- Remote renames are applied only within the same folder; a server-side move to another folder shows up as
  delete + new (the local copy of a downloaded file is re-downloaded). Not so for a file that was changed here and is not sent
  yet: it is looked for on the server by its id (in the folders that have changed, 200 at most), follows, and is sent there. When
  it is not found, it goes up as a new file under its old name. The same when two folders swap their names there. A file deleted
  here before this PC has heard of that comes back at its new place.
- Names Windows can't show (trailing space or dot, `: * ? " < > |`, `CON` etc., or names that differ only
  in case) are skipped, and "Needs attention" lists them. Example on the server: `Done Projects/Reach Earn Platform Website `
  (trailing space). An item that was here already when another device gave it such a name keeps its old name here, and
  everything done to it goes to the server's item. (Not when it was moved to another folder in the same step, and not after the
  database was lost: then it is removed here, or what was changed goes up under the old name.)
- A file or folder made here while the server has one whose name differs only in capitals: a folder becomes that one, a file with
  another content becomes a conflict copy. (The names in a folder are asked for every 20 seconds at most: made on two devices
  within that time, there can be two, and one of them is hidden.)
- An item that gets a name of the block list here, or one that ends in `.part` or `.filepart`: it is downloaded, stays on this PC
  only, and "Needs attention" says so. The server keeps it under its old name, and it comes back here with that. The names
  `*.part` and `*.filepart` are never sent, whatever the list says.
- A folder that is deleted here while the server has something in it that this PC does not show comes back, and "Needs
  attention" names the item. `desktop.ini`, `Thumbs.db`, `.DS_Store`, `Icon` and `._*` do not count: they go with the folder.
- Links (symbolic links and junctions) are not synced; "Needs attention" lists them. Tags and extended attributes of a Mac are not
  synced either.
- `[` and `\` in the block list mean what they do on the Mac (`fnmatch`) since 4.6: `file[1].txt` blocks `file1.txt`. For the file
  `file[1].txt` itself the line is `file\[1].txt`. A file that only the old meaning kept here is uploaded after the update.
- Edit conflicts: if a file changed on both sides, the server version wins and the PC's version is uploaded
  next to it as `name (conflict PC-NAME date).ext`.
- If the sign-in breaks (password revoked), use "Sign in again" in the panel: the folder, the database and what waits to be
  sent stay. Only the same account is accepted. (Sign Out warns when something is not sent yet.)
- Nothing the server deleted is removed here until you agree (settings → Needs attention →
  Review) when it would be more than a tenth of what this PC knows (at least 500, at most 5,000 items) within 24
  hours, when a folder with more than 500 items is gone or empty, or when the top folder is empty. This lasts until
  you answer, also after a restart. Your answer is for the items shown. Moved items do not count.
- **Going back to version 4.5.19 or older: only when "Needs attention" shows no items deleted online.** The older version does not know that these items wait for your answer: it removes them from this PC at
  its first check, without a question. Answer first (or put the files back on the server), wait until that is
  gone, and only then install the older version.
- **A server restored from an old backup: do not rely on this PC to have kept the newer files.** Its state counts like any
  other change online. A file that is older on the server replaces this PC's newer copy. A file that was made after the
  backup is removed here, like any that was deleted online. Only when that is as much as described above (more than a tenth
  of all, a large folder, or an empty account) does Cloud Sync ask first. Edits that were not sent yet are kept. Before you
  restore a server, quit Cloud Sync on every PC and copy the Cloud Sync folder's downloaded files somewhere else.
- A lost database (deleted by hand, or damaged): a file that is downloaded here and has the same size and time as the one on
  the server counts as the same. If another device changed it since and kept both, this PC goes on showing the old content,
  and the next edit here replaces the server's version without a conflict copy. (The server says nothing by which this could
  be told without downloading every file again.)
- Programs can save, replace, rename and delete a file while it is being sent. A file of up to 16 MB is sent as it was at the
  beginning, and then once more. A larger one that is changed meanwhile is sent anew from the beginning; the server never
  gets a mixture of two versions. One that is saved all the time, and takes longer to send than the pauses between two
  saves, arrives only when that ends.
- The server lists an item and gives no details of it (an error of its own): nothing is changed or removed here because of
  that, a folder that has such an item in it is not deleted on the server, and "Needs attention" says so.
- At the start Cloud Sync looks through the folder. Until that is over (seconds, with several 100,000 items longer), Windows
  lets a delete, a rename and the first opening of a folder wait; after 40 seconds it refuses them ("in use").
- A file another device changed a moment ago: it opens with the new version when the size is the same. With another
  size the first open fails, the placeholder is replaced, and the next open works. A server whose answers contradict
  its lists (another size, no ETag) gives an error after one new try.
- Pause: what is on its way has 5 seconds to finish, then it is broken off. A file of 64 MB or more goes on later after
  the last 16 MB part that arrived; a smaller one is sent anew. A file that is opened still downloads. "Always keep on
  this device" and "Free up space" wait, and the server is not checked. Deletes and renames that wait are kept in the
  database, so a restart does not lose them. (4.5.19 and older do not read that list: resume before going back.)
- A damaged database is put aside as `cloudsync.damaged.sqlite`, and a new one is filled from the folder and the server.
  Deletes that waited for the server are lost with it: those items come back.
- Speed limits are for all transfers of a direction together, opened files too, and are at least 16 KB/s. Updates of
  the app are not limited.
- Updates install by themselves since 4.7 (settings → Updates and about → "Install updates automatically"; off: Cloud Sync
  asks). Transfers, a check of the server, a sign-in, an open question, something typed and a Cloud Sync window in front are
  never interrupted, however long they last: a PC that transfers without a pause of 30 seconds gets no update by itself. Changes
  that only wait hold it back for an hour at most, and not at all in a pause or without the server. They go on after the
  update, and a pause stays a pause. A removal that you have agreed to, and that did not begin within that hour, is asked again.
- On a PC without WebView2 there is no switch for that in the menu. `"askBeforeUpdate": true` in `prefs.json` does the same
  (quit Cloud Sync first).
- A name taken off the block list: files on this PC are uploaded at once. Items on the server that it hid show up when
  something in their folder changes there.
