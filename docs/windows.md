# Windows client (`windows/`)

A separate Rust program (`CloudSync.exe`), the Windows counterpart of the Mac File Provider: it registers
`%USERPROFILE%\Cloud Sync` as a **Cloud Files sync root** (the API OneDrive uses), so File Explorer shows server
files as placeholders and downloads them when opened. A tray icon, no CLI. Server is fixed:
`HOST = cloud.bisencloud.com` (`config.rs:22`).

Source: `windows/src/` (`main.rs` start, `app.rs` sign-in and lifecycle, `engine.rs` Cloud Files callbacks,
worker, poller, `census.rs` what was renamed, moved or deleted while the app was closed, `names.rs` name rules and the
plans that need no Windows (what goes when the server deleted a folder, where an item went, the wait after a failed
change), `queue.rs` the order of the name changes that wait for the server, `dav.rs` WebDAV, `propfind.rs` folder list reader (same file as Linux), `store.rs` SQLite, `config.rs` paths,
password, log, `blocklist.rs`, `tray.rs`, `updater.rs` + `update.rs`; tests only: `fake.rs` a stand-in for the server
on 127.0.0.1, `engine_tests.rs` the engine on a real sync root), installer `windows/installer/installer.nsi`.
Line numbers are those of main `520b7d5`; 4.5.18 moved many of them in `engine.rs`: the function name is the anchor.

## Processes and OS links

| Link | Code | Notes |
|---|---|---|
| Single instance | named mutex `Local\CloudSyncSingleInstance`, `main.rs:31-38` | a second launch opens the folder and exits |
| Windows version check | `cloud_filter::root::is_supported`, `main.rs:41-50` | needs Windows 10 1709+, NTFS; else a message box |
| Sync root registration | `register_root`, `app.rs:158-180`; `root_info`, `app.rs:143-155`; id `sync_root_id`, `app.rs:52-57` (provider name + current user SID + user id) | hydration `Full`, policy `AutoDehydrationAllowed`, pinning allowed, population `Full`, blob `HOST\0user_id`. A non-empty folder is moved aside to `Cloud Sync (old YYYY-MM-DD HHMM)` first |
| Cloud Filter connection | `Session::new().connect(root, Filter)`, `app.rs:111-127` | lives on its own thread; dropping it disconnects |
| Callbacks from Windows | `impl SyncFilter for Filter`, `engine.rs:835-1022` | table below |
| Tray icon | `tray.rs:198-230` (`Shell_NotifyIconW`, `SetTimer` 2 s), menu `tray.rs:88-160` | re-adds the icon when Explorer restarts (`TaskbarCreated`) |
| Browser | `open_url` (`ShellExecute`), `tray.rs:51-57` | sign-in page, web Files app |
| Explorer / Notepad | `open_path`, `tray.rs:58-60` | folder, `log.txt`, `blocklist.txt` |
| Credential Manager | `CredReadW` / `CredWriteW` / `CredDeleteW`, target `CloudSync:cloud.bisencloud.com` (`config.rs:26`), `CRED_PERSIST_LOCAL_MACHINE` | app password |
| Installer | `installer.nsi`: per-user install to `%LOCALAPPDATA%\Programs\Cloud Sync`, `HKCU\...\Run\CloudSync` autostart, uninstall key; `taskkill /IM CloudSync.exe /F` before copying; uninstall runs `CloudSync.exe --unregister` | `/S /RELAUNCH` used by the updater |
| `--unregister` | `main.rs:27-30` → `app::unregister_all` = `sign_out` | for the uninstaller |

## Cloud Files callbacks (Windows → app)

| Callback | Code | Trigger | What the app does | Network |
|---|---|---|---|---|
| `fetch_data` | `engine.rs:837-877` | a placeholder's bytes are read (open, copy, pinned hydrate) | `GET` with `Range` for the requested range, written to Windows in **1 MB** pieces (`TRANSFER_CHUNK`, `engine.rs:42`) with progress; size mismatch → `NotInSync` | W4 |
| `fetch_placeholders` | `engine.rs:879-914` | a folder is opened for the first time | `PROPFIND Depth 1`, filters (block list, illegal Windows names, names differing only in case), creates placeholders, marks the folder `listed` | W2 |
| `delete` | `engine.rs:916-937` | delete requested | refuses root and paths with a pending rename (`InUse`); remembers folder ids | — |
| `deleted` | `engine.rs:939-944` | a folder delete finished | queues `DeleteDirectory` | (W9 later) |
| `rename` | `engine.rs:946-960` | rename/move requested | refuses moving **into** the root from outside (`NotSupported`). Moving out of the root (to the Recycle Bin, or to another folder) is allowed and queues `MovedOut` with the item's NTFS id (4.5.18; before, the server copy stayed for good) | (W10 later) |
| `renamed` | `engine.rs:962-971` | rename done | queues `Rename` | (W8 later) |
| `dehydrate` | `engine.rs:973-980` | "Free up space" / auto-dehydration | allowed only if the known server size equals the file size | — |
| `closed` | `engine.rs:982-985` | a handle is closed | deleted → `DeleteFile`, else `Sync(path)` (upload check) | (W5-W7, W9 later) |
| `state_changed` | `engine.rs:987-1020` | Windows' state watcher: writes, new files, pin/unpin | queues `Sync` for each path and walks folders that are fully local (never a cloud-only one: that would download its listing); watcher stopped → error "Restart Cloud Sync to resume uploads" | — |

Errors to Windows (`net_error`, `engine.rs:211-225`): unreachable → `NetworkUnavailable` (+ status "offline"),
401 → `AuthenticationFailed`, 404 → `NotInSync`, 403 → `AccessDenied`, else `Unsuccessful`.

## Network (every request)

`ureq` agents from `agent()` (`dav.rs:105-118`): connect **15 s**, response timeout per agent (main **120 s**,
`slow` **3600 s** for chunk joins, sign-in **20 s**), body **600 s**, User-Agent `CloudSync/<version> (Windows)`,
the system TLS (SChannel). Basic auth with the app password. No retry inside a request; the worker retries.

| # | Request | Code | Sent when | Details |
|---|---|---|---|---|
| W1 | `POST /index.php/login/v2` | `login_start`, `dav.rs:363-378` | first start / Sign in | Login Flow v2: returns the browser URL + poll endpoint/token |
| W1b | `POST <poll endpoint>` (`token=…`) | `login_poll`, `dav.rs:380-400` | every **2 s** while signing in (`app.rs:79-87`) | 404 = not yet; 200 = login name + app password |
| W1c | `GET /ocs/v2.php/cloud/user?format=json` | `whoami`, `dav.rs:402-421` | after sign-in | user id for WebDAV paths |
| W2 | `PROPFIND Depth 1` | `propfind`, `dav.rs:156-175` | `fetch_placeholders`, poller per changed listed folder (`poll_dir`, `engine.rs:311-385`), `populate`, update check | props incl. `oc:fileid`, `oc:size`; the answer is read while it arrives (`read_propfind` → `propfind.rs`, crate `xml`), a cut or broken answer is an error, never a shorter list |
| W3 | `PROPFIND Depth 0` | `stat`, `dav.rs:176-181` | every poll (root ETag), after `PUT`, after `MKCOL`, rename 412 check | — |
| W4 | `GET` + `Range: bytes=a-b` | `get_range`, `dav.rs:183-238` | `fetch_data`, update download | checks `Content-Range`; a server ignoring `Range` is skipped forward; size mismatch error |
| W5 | `PUT` | `put` (`dav.rs`) | worker `upload` (`engine.rs`) | `If-Match: "<etag>"` when the local file is the known server file (placeholder blob = known id, or a plain file saved over a known path; `based_on`, `dav.rs`), else `If-None-Match: *`; `OC-Total-Length`, `X-OC-Mtime`; sent on the 3600 s agent. 412 → server copy gone: uploaded again create-only; same size + mtime as the local file: an earlier try landed, ETag adopted; else W7 |
| W6 | chunked v2 | `put_chunked` (`dav.rs`) | files ≥ **64 MB**, **16 MB** chunks | `stat` before the upload and again right before the `MOVE` (still the ETag replaced, or absent for a new file); `MKCOL uploads/<user>/cloudsync-<ns>` with `Destination`, chunk `PUT`s `00001…`, final `MOVE .file` with `If: <target> (["etag"])` + `Overwrite: T` for an edit, `Overwrite: F` for a new file (no `If-Match`: it would be checked against the `.file`); 404 → target asked: there/free → upload restarted once, edit target gone = 412; on failure `DELETE` of the upload folder |
| W7 | conflict copy `PUT` | `put_conflict_copy` (`engine.rs`) | `PUT` answered 412 and the server still has the file | `name (conflict <PC> YYYY-MM-DD HHMM[ n]).ext` (`conflict_name`), `If-None-Match: *`, next number on 412 (up to 20) |
| W8 | `MKCOL` | `mkcol`, `dav.rs:314-317` | `ensure_remote_dir` before uploads/renames (`engine.rs:421-441`) | 405 → exists, then `stat` must be a folder |
| W9 | `MOVE` | `mv`, `dav.rs:319-327` | `Rename` work (`move_remote`, `engine.rs`) | `Overwrite: F`; 404 = never uploaded, or gone on the server; 412 with source gone = already moved; 412 with the source there = the name is taken: see "Deletes, moves and renames"; 403 = refused, the rename is undone here |
| W10 | `DELETE` | `delete` (`dav.rs`) | `DeleteFile` / `DeleteDirectory` work → `delete_remote` (`engine.rs`) | only for paths known in the store, never the root, never blocked paths. Files: `If-Match` with the known ETag (none known → refused). Folders: **no `If-Match`** (Nextcloud answers 412), sent only after `folder_delete_refusal` listed the server tree level by level (W2 per folder, ≤ 2000 folders; `list_by_levels`) and found every item below in the store with the same id, files at the same ETag (`unknown_below`). Refused (unknown/changed item, changed while listed, 412) → logged "deletion refused, kept on the server", item restored as a placeholder (`restore_from_server`; a folder unlisted) |
| W11 | update listing + files | `updater::try_check` / `prepare`, `updater.rs:129-232` | first after **60 s**, then every 30 min | W2 on `Applications/Cloud Sync Application`, W4 for manifest and installer |
| W12 | `GET /status.php` | `server_up`, `dav.rs:344-354` | only tests (`dav.rs:554, 576`) | not used by the app |

## Worker and poller

- Worker (`run_worker`, `engine.rs`): wakes every **500 ms**; first the name changes (`DeleteFile`,
  `DeleteDirectory`, `Rename`, `MovedOut`; `apply_change`), from the queue in `queue.rs`; then every pending `Sync`
  path (`sync_path`) unless a name change touches it; a failing path waits **30 s** before the next try.
- The queue of name changes (`queue.rs`, `Changes::round`): a change waits for each change before it that has to
  do with the same item, or with a folder above or below it (paths compared in any letter case). Every other change
  is sent at once. A change that failed waits **2, 4, 8, 16, then 30 s** (`names::next_wait`). When the server as a
  whole fails (unreachable, 401) the round ends, and the next one starts after the same kind of wait: one request,
  whatever the number of changes that wait. Before 4.5.18 the changes were one line: the first one that failed was
  tried again every 500 ms, and held back every delete and rename made after it until the app was started again.
- Upload (`engine.rs:503-566`): skipped if the placeholder is in sync with no modified data; opens the file
  with read-only sharing (blocks writers during the upload); after `PUT` checks the USN did not change
  ("file changed during upload"), converts/updates the placeholder with the server file id and marks it in sync.
  On conflict the server ETag is cleared so the next poll replaces the local copy with the server version.
- Pin state (`apply_pin_state`, `engine.rs:568-591`): "Always keep on this device" → hydrate; "Free up space" →
  dehydrate only if in sync and the server size matches.
- Directory delete waits until no handle holds the folder (`OpenFileById`, error 32 → retry) and skips it if the
  folder came back (undelete), `engine.rs:600-610`.
- Poller (`start_poller`, `engine.rs:798-816`): every **60 s** or on "Sync now": `stat("")`; same root ETag and
  root listed → done (one request). Else `poll_dir` walks **listed** folders whose ETag changed: new items →
  placeholders (a server rename inside the same folder is applied as a local rename by file id); changed files →
  `refresh_file` (`engine.rs:387-419`: only if in sync and unmodified, then metadata updated and **dehydrated**;
  pinned files queued for re-download); gone items → removed locally only if nothing in them is unsynced
  (`remove_local_if_clean`, `engine.rs:661-682`); a folder's ETag is stored only after its walk succeeded. A file that cannot be refreshed or a sub-folder that fails does not end the folder's walk: the rest is applied, the folder keeps its old ETag and is walked again next check (fatal: 401 / unreachable end it). Every folder above it keeps its old ETag too, up to the top (4.5.18, `poll_dir` returns `Ok(false)`): a check starts at the top and stops there when the top's ETag is the stored one. Before, only the folder itself kept its ETag, so what waited in it (the new version of a file that was open in a program) was applied only after something else changed on the server.

## Timers

| # | Loop | Code | Interval |
|---|---|---|---|
| WT1 | worker | `run_worker` (`engine.rs`) | **500 ms** batches; failing path back-off **30 s**; failing name change **2, 4, 8, 16, 30 s**, each change for itself (`queue.rs`); an item that leaves the folder is given **15 s** to arrive (`MOVE_OUT_WAIT`) |
| WT2 | poller | `engine.rs:806` | **60 s**, or at once on "Sync now" (`app::sync_now`, `app.rs:182-187`, also queues a scan of the root) |
| WT3 | sign-in poll | `app.rs:79-87` | **2 s** until approved or cancelled |
| WT4 | updater | `updater.rs:60-79` | first check **60 s** after start (**120 s** after a re-sign-in), then **30 min** (`CHECK_INTERVAL_SECS`); **2 min** while files transfer (`BUSY_RETRY_SECS`); "Later" snoozes a version **24 h** |
| WT5 | tray tooltip | `tray.rs:178-182, 222` | **2 s** (`SetTimer`) |
| WT6 | sign-out pause | `app.rs:200` | 500 ms after stopping the engine |

## Local storage

| What | Where | Code |
|---|---|---|
| Sync folder | `%USERPROFILE%\Cloud Sync` | `config.rs:42-48` |
| Data dir | `%LOCALAPPDATA%\CloudSync` (falls back to the temp dir) | `config.rs:33-40` |
| Settings | `settings.json`: `user`, `user_id` | `config.rs:50-85` |
| Password | Credential Manager, generic, target `CloudSync:cloud.bisencloud.com` | `config.rs:87-125` (`password`, `set_password`, `clear_password`) |
| DB | `cloudsync.sqlite` (WAL, busy **5 s**) | `store.rs:48-61` |
| Block list | `blocklist.txt`, re-read when it changes; defaults add `desktop.ini`, `Thumbs.db`, `~$*`. Read as UTF-8 (with or without a byte order mark) or UTF-16 (`decode`); only a missing file means the defaults, a file that can't be read keeps the last good list (4.5.18) | `blocklist.rs:9-13, 122-` |
| Log | `log.txt`, rotated to `log.old.txt` above **5 MB** | `config.rs:131-145` |
| Update state | `update.json` (snoozed versions) and `Updates\` with the downloaded installer (`.part` while loading; other files there deleted) | `updater.rs:92-114, 188-232` |
| Registry | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\CloudSync`, `HKCU\...\Uninstall\CloudSync` | `installer.nsi:66-74` |
| Cloud Files registration | Windows' sync root list (provider, SID, account) | `app.rs:52-57, 158-180` |

DB tables (`store.rs`): `items(path PK, parent, id, etag, isdir, size, mtime, listed, local_id)` with indexes on
`parent` and `id`; `meta(k PK, v)` (key `account`: a different user id clears the store, `app.rs`; key `root`: the
volume serial number and NTFS id of the Cloud Sync folder the `local_id` values belong to). `local_id` is the NTFS file
id of the item's placeholder, written down at each start (`census`) and when a placeholder is made or adopted. Every
write returns its error (4.5.18): a change is not taken for stored when the database refused it.

## Tray menu

`handle_command`, `tray.rs:128-160`: Open folder, Open on the web (`/apps/files`), Sync now, Open log,
Edit block list, Check for updates (→ `updater::check_now`), Sign in (opens the pending browser URL or
restarts sign-in), Sign out (confirm; unregisters the sync root — cloud-only files disappear — deletes the
password, settings and DB, `app.rs:198-215`; since 4.5.18 it also ends the engine's worker, `Core::stop_worker`:
before, the worker of the signed-out account lived on and tried what was still queued every 30 s; and the update checker, `updater::stop`: before, it kept the engine and its login, listed the release folder of the signed-out account every 30 min, and "Check for updates" used that login. After Sign out "Check for updates" says "Sign in first"), Quit. Status lines from `app::status_lines`, `app.rs:226-`.

One start at a time (`STARTING`, `app::start`, 4.5.18): while a start waits for the server, a second click on
Sign in does nothing. Before, it started a second sign-in, and two engines when both were approved. A start whose
connection to Windows fails ends its worker (`Core::stop_worker`).

## Updates

`updater.rs`: newest newer `CloudSync-<v>-windows-setup.exe` in `Applications/Cloud Sync Application`; the signed
manifest (`CloudSync-<v>-manifest.json`, ed25519, `update::TRUSTED_KEYS`) is **required** (`updater.rs:196-198`);
size and SHA-256 must match; a refused file is deleted and the next older candidate tried (up to 5). Waits while
anything uploads/downloads/queues. Asks (Update / Later). Right before running, the SHA-256 is checked again;
then `setup.exe /S /RELAUNCH` detached and the app quits (`install`, `updater.rs:234-254`); the installer kills
`CloudSync.exe`, copies, restarts it.

## Differences from the Mac app worth knowing

- Folder deletes are checked against the server tree before the `DELETE` (stricter than the Mac: no blind spots for
  never-listed sub-folders); a refused one comes back in Explorer. See [risks.md](risks.md) R19.
- A folder this PC never opened has no store rows for what the server has in it, so the check refuses it. For such a
  folder (its own row never listed; only items in never-listed folders) the listed items are recorded, the tree is
  listed again and checked once more (log: "never opened on this PC; recording its N server items"). Anything still
  unknown or changed (added meanwhile, or in a folder that was opened here) still refuses the deletion.
- 412 on an upload: if the server's file has the same size and modification time as the local file (`X-OC-Mtime`
  is sent), an earlier try of this same upload landed (a later step failed): no conflict copy, the server ETag is
  adopted (`is_same_upload`). No content hash: the server gives none cheaply.
- Chunked upload: a 404 asks the target: present (edit) or free (new file) → the upload restarts once; an edit
  whose target is gone stays a 412 (R4).
- Every upload carries a server-side precondition (`If-Match` / `If-None-Match: *`; chunked: `If:` / `Overwrite: F` on
  the `MOVE`), see R20. On 412 the server version keeps the name and this PC's version becomes a conflict copy.
- Server deletions remove local copies only when they are fully in sync; otherwise the local copy stays (see
  "Deletes, moves and renames" below for a deleted folder with local-only files in it).
- Conflict copy names include the PC name and time.
- Root not listed in the store (database new or lost while Windows already filled the folder; Windows never asks again):
  the check adopts it (`adopt_folder`, `engine.rs`): missing placeholders are created, folders already filled here are
  taken over as listed, files already here are compared by size and time with the server (different: refreshed; not
  refreshable: stored without ETag, so the upload creates only if the name is free, else a conflict copy). Before,
  such a PC never showed new server files and "Sync Now" did nothing.
- A folder's check: a placeholder that can't be created, a file in use that can't be removed, or a failing sub-folder
  keeps the folder and the folders above it "not checked" (tried again at the next check, 60 s later); one server rename that only changes letter case
  (`a.txt` -> `A.txt`) renames the local file in place (it used to delete it as "gone"); a file the user deleted
  here keeps its old ETag in the store, so a still-queued delete can't remove a newer server version.
- A plain local file with the name of a new server file is not adopted as the server's file (no overwrite): conflict copy.
- Names that differ only in letter case (4.5.18): of such names the one this PC already has stays the visible one
  (`names::case_twins_hidden`; it was the first one listed, so a new `Report.txt` could take the place of the known
  `report.txt`, whose local copy was then removed). An item replaced on the server by one whose name differs only in
  case (a rename made as delete + create) gets its placeholder when the old local item is removed (`poll_dir`); before,
  the PC showed nothing in its place.
- The tray shows "Server check failed: ..." when the last check failed; a panic in a check, upload or delete is caught
  and retried, it no longer ends the poller or worker. Skipped names are counted once each. Names: `names.rs`
  (also COM0, LPT0, superscript digits, "CON .txt", over 255 characters). Sign-in survives a dropped connection and
  ends after 20 minutes.

## Deletes, moves and renames (4.5.18)

Checked on the GitHub `windows-latest` runner by `engine_tests.rs` (a real sync root, made-up files, the stand-in
server of `fake.rs`). Not checked by a person in Explorer on a PC.

**While the app runs**

- **Recycle Bin, or a move out of the folder.** Windows reports both as a rename to a path outside the sync root, not
  as a delete. The `rename` callback queues `MovedOut` with the NTFS id. The worker waits until the item has left (up
  to `MOVE_OUT_WAIT`, 15 s), then asks where that id is now (`names::place`): `RecycleBin` or `Outside` → the server
  copy is deleted through the guards of every delete (`delete_remote`: `If-Match` for a file, the tree check for a
  folder); `Same` or `InRoot` (it came back) → nothing is deleted. Before 4.5.18 the server copy stayed for good, and
  the item came back on the next PC.
- **A move out to another folder of the same drive deletes the server copy** (as a move to another drive always did).
  The file itself is whole at its new place, also one that was cloud-only (checked on the runner).
- **Restore from the Recycle Bin**: the file is a plain file again and is uploaded as a new file.
- **A delete the server refuses** (the file changed there, 412; or no right to delete it, 403): nothing is deleted,
  the server's item comes back here as a placeholder (`restore_from_server`). Before 4.5.18 a 403 was asked for again
  without end. When a new file has the place by then (a program that saves by "delete, then write anew"), the row is
  stored without an ETag: the new file goes up beside the server's version as a conflict copy. Before, it replaced a
  version another device had saved meanwhile.
- **A rename or move the server refuses** (403, or 412 because another device has put an item under the new name):
  the item gets its old name and place back here (`undo_rename`, `move_no_replace`: never over another item), and the
  server's item of the new name shows up at the next check. Before 4.5.18 the `MOVE` was asked for without end; the
  item could not be renamed or deleted here meanwhile ("in use") and its edits were not uploaded. Not undone, and
  tried again every 30 s: when the old name is taken here by now, or the old folder is gone.
- **A file moved over another file ("Replace")**: Windows reports the rename only. The `rename` callback writes down
  the file that is at the target (`note_replaced`: its server id and NTFS id). When the `MOVE` answers 412, the
  replaced file is deleted on the server and the `MOVE` sent again (`delete_replaced`), if all of this holds: the
  store has that file at the path, its local file is no more (`path_of_id`), and the server has the version this PC
  knew (`If-Match`). Else the rename is undone as above. The moved file keeps its own server id: share links of the
  replaced file end. Folders are never replaced this way.
- **A file renamed here while another device deletes it**: the check of the server leaves the item alone while its
  rename waits (`rename_pending` in `poll_dir`), and removes it under its new name at the next check. Before, its
  rows were dropped at once; the renamed file stayed here with no row, and a cloud-only one could not be opened.
  The same holds for a move to another folder: when the `MOVE` answers "not found" for an item the store has
  (`Moved::NotThere`, `move_remote`), the folder it is in now is listed again at the next check
  (`Store::relist`). Before, only the folder it came from was looked at, and the item stayed in the new folder for
  good. A cloud-only file that is not "in sync" (Windows clears that mark on a rename or move) counts as the
  server's copy (`names::local_kind`): before, it was kept as this PC's own and its upload failed every 30 s.
- **Rename or move inside the folder**: one `MOVE`, no `GET`, no `PUT`; a cloud-only file stays cloud-only. Before, the
  renamed file was downloaded and uploaded again (`upload` now skips a file whose size and time are the server's:
  `names::same_version`).
- **A program that saves by putting a new file in the place of the old one** (most editors): no rename reaches the
  server; one `PUT` over the same server file (its file id stays), the helper file never goes to the server.

**While the app is closed** (`Core::census`, run at each start before Windows is connected; rules in `census.rs`)

Windows reports nothing about that time, so the folder is compared with the store:

| What the folder shows | What the app does |
|---|---|
| The item's placeholder (same server id, same NTFS id) at another path | `MOVE` on the server (queued like a rename made now) |
| The item is gone, and the file with its NTFS id is an entry of the Recycle Bin | server `DELETE`, through the same guards |
| The item is gone and nothing shows where to (deleted for good, a cloud-only file, an emptied bin) | **no delete**: its row is dropped, its folder is listed again, the item comes back from the server |
| Edited or new files | uploaded, as before |

A delete is sent only when local state proves that the user removed the item. It is never sent when:
the Cloud Sync folder is another folder than the one the ids were written down in (made anew, restored, another drive:
`meta.root` differs, all `local_id` are cleared); the database is new or lost (root not listed); a folder cannot be
read (the look ends with nothing concluded); the parent of the item is not provably the same folder.
Known limit: an item deleted for good while the app was closed comes back. That is the safe direction.

**What the server did**

- **A folder deleted on the server that holds files of this PC only** (block-listed names such as `Thumbs.db`, files
  not uploaded yet): the dead placeholders and the in-sync files are removed, the local-only files and the folders
  that hold them stay (`names::remove_gone`). Before, the whole folder stayed, full of placeholders that could not be
  opened. A new file in it makes the folder on the server again.
- **An upload into a folder that is gone on the server** (`PUT` or `MKCOL` answered 409): the folder is made again
  with the folders above it and the upload is sent again (`remake_remote_dir`). Before, the 409 was retried for ever.
- **The check of a folder** (`poll_dir`) reads the store before it asks the server and looks again before it removes
  anything: a file uploaded while the answer was on its way is not removed as "deleted on the server". A sub-folder
  is never stored as listed with its new ETag before its own content was fetched.
- **After a lost database**, placeholders of items the server deleted meanwhile are removed when the folder is
  adopted (`adopt_folder`); files with data stay. A folder that is no placeholder (made on this PC, not uploaded
  yet) is this PC's own and stays, also when it is empty (`names::local_kind`). An item that is in the store by
  then but not in the server's list (this PC sent it after the list was made) is left alone, and the folder is
  listed again at the next check. A take-over that leaves something to do (`adopt_folder` returns `Ok(false)`)
  makes the folders above it be listed again too.
