# Local storage: every file, table, key and log of the Mac app

`<group>` = `~/Library/Group Containers/PBF542K4U3.com.ibrahimbisen.cloudsync` (`Config.container`,
`Shared/Config.swift:39-45`; if the app group is unavailable it silently falls back to the process's temp directory,
`Config.swift:41`, and the app shows "App Group container unavailable", `AppDelegate.swift:164`).

## Overview

| What | Path | Writers | Readers | Limits / cleanup |
|---|---|---|---|---|
| SQLite DB | `<group>/cloudsync.sqlite` (+`-wal`, `-shm`) | extension (most), app, CLI | all | wiped on fresh domain / account switch; see below |
| Block list | `<group>/blocklist.txt` | app (Blocked Files), user | app, extension | none; defaults written if missing |
| Folder-zip cache | `<group>/ZipCache/<uuid>[.partial]/` | extension | extension, app | ≤ 4 GB planned; batches expire 1 h (pinned 24 h); see below |
| Update downloads | `<group>/Updates/` | app updater | app, helper (via file handle) | one version kept; deleted after a successful update |
| Update log | `<group>/update.log` | app | user | deleted when > 500 KB (`Updater.swift:42`) |
| Upload failures | `<group>/upload-failures.txt` | app Uploader (`Uploader.swift:167-173`) | user | rewritten after each run; deleted when no failures; lines `remote\tsize\treason` (files that failed, and source folders that could not be read, with size 0) |
| Shared defaults | `<group>/Library/Preferences/PBF542K4U3.com.ibrahimbisen.cloudsync.plist` | app, extension, CLI | all | see [app-extension-ipc.md](app-extension-ipc.md#2-shared-defaults-app-group-userdefaults-configdefaults-sharedconfigswift46) |
| App's own defaults | `~/Library/Containers/com.ibrahimbisen.cloudsync/Data/Library/Preferences/com.ibrahimbisen.cloudsync.plist` | app | app | `menuFilesOpen`, `liveZoom:<path>`, `liveLocal:<path>` (never pruned) |
| Keychain item | login keychain, service `com.ibrahimbisen.cloudsync` | app, CLI | app, extension, CLI | see below |
| Extension temp files | `NSFileProviderManager.temporaryDirectoryURL()/<UUID>` | extension | macOS (moves the file in) | macOS cleans; extension deletes compare/merge temps (`SyncEngine.swift:1116`) |
| Files in Finder | `~/Library/CloudStorage/CloudSync-CloudSync/` | macOS (`fileproviderd`) | user, app (read-only: frozen cleanup, pinned reader, upload panels) | owned by macOS |
| Live Docs downloads | `~/Downloads/<name>[ n]` | app (WKDownload, `LiveAppWindow.swift:439-461`) | user | |
| Helper log | `~/Library/Logs/CloudSync Updater.log` (+ `.old`) | helper | user, app message | rotated at 1 MB |
| Helper temp | `$TMPDIR/CloudSyncUpdate-<UUID>/` (helper's temp), mount point inside | helper | helper | removed after install |
| Staging next to the app | `/Applications/.CloudSync-update-<8 hex>/` | helper | helper finisher | removed after the app quits or by the next update |
| Unified log | `os.Logger` subsystem `com.ibrahimbisen.cloudsync`, categories `extension` (`SyncEngine.swift:7`), `pump` (`DownloadPump.swift:5`); `NSLog` from the app | | `log show --predicate 'subsystem == "com.ibrahimbisen.cloudsync"'` | system-managed |
| Login item | `SMAppService.mainApp` | app | macOS | |
| CLI test temps | `$TMPDIR/cloudsync-meter-*`, `cloudsync-safety-*`, `cloudsync-zip-*`, `cloudsync-ziptest-*`, `usb-demo`, `update-test-*.dmg` | CLI test commands | | |

## SQLite database

Code: `Shared/Store.swift`. Open flags `READWRITE|CREATE|FULLMUTEX`, `busy_timeout 5000 ms`,
`journal_mode=WAL`, `synchronous=NORMAL`, `cache_size=-512` (512 KB), `temp_store=MEMORY` (`Store.swift:14-21`).
One connection per `Store` instance; the app opens a new one when the file is replaced (file number changed,
`isReplaced` `:142-145`). A failed write (e.g. `SQLITE_BUSY` after 5 s) is handled by what it can cost (4.5.18):

- **In a transaction** (`db.tx`): one write that fails undoes the whole transaction and the transaction throws
  (`inTx` / `txFailure`), also for the `try?` writes inside it. Half a change is never stored.
- **A write that decides an answer to macOS, a delete, an edit or a missed change** throws to its caller, which gives
  macOS an error to retry or does the step again at the next check (`SyncEngine.storeEntry`, `Store.setKeep`,
  `restoreMissing`, the transactions of the server check). A read error is not "nothing" either: `relPathChecked`
  throws where "no path" would decide an answer, and `nextSeq` never takes a number it cannot read for 0 (inside a
  transaction the failed read fails the transaction).
- **Still `try?`**, because a lost write is put right by itself or only costs a display value: the transfer list,
  history, counters and the skipped list; `setMaterialized`, `bump` and the badge passes (written again at the next
  pass); `markShown`, `resendUnseen`, `markUnlistedForListing`, `forgetKeeps` (done again by design); `setContentHash`,
  `confirmOnMac` (a lost one only makes a later comparison more careful); the root's row and ETag (written again at
  the next check); `meta.account` (the process keeps the account in memory, the next start writes it again). See
  [risks.md](risks.md) R17.

`Store.wipe()` (4.5.15) does not delete: it renames the three files to `cloudsync.sqlite.bak-<YYYYMMDD-HHmmss>` (+`-wal`, `-shm`), and returns false (database untouched) if the rename fails. A database with no `items` row is deleted instead (a launch that synced nothing would push the one real backup out). Five backups are kept; beyond that the ones with the fewest items go first (oldest among equals), so the backup with the most items is never pruned. The app checks the result (domain setup, account switch; an account switch that cannot move the database is aborted and the old login put back, with an alert). `Store()` at the default path now fails without the App Group container (no temporary-directory database). Called by the app on a fresh domain (`AppDelegate.swift:179`)
and an account switch (`:1094`), and by CLI reset.

### `meta (key TEXT PRIMARY KEY, value TEXT)`

| key | Meaning | Written | Read |
|---|---|---|---|
| `seq` | last change sequence number | `nextSeq()` (`:220`) inside every change | anchors, `changesPage` |
| `generation` | random UUID per DB | migrate (`:182`) | anchors: another generation = anchor expired |
| `tomb_floor` | highest seq of pruned tombstones | `pruneTombstones` (`:557-562`) | anchors below it expire |
| `bytes_up`, `bytes_down` | byte counters | `Transfers.flush` (≤ 1/s) `addBytes` (`:682-686`) | menu speed (`AppDelegate.swift:284`) |
| `files_up`, `files_down` | finished-file counters | `Transfers.end` `addFinishedFile` (`:689-691`); fast downloads in batches (`count:`) | menu progress (`TransferMeter`) |
| `root_fileid` | server file id of the sync root | `ensureRoot` (`SyncEngine.swift:482`) | `apply`, `storeUploaded` (skip the root) |
| `account` | user ID of the account this database belongs to (4.5.18) | `ensureRoot` with the root; `adoptAccount` for a database from before 4.5.18 (extension start, app before a switch) | `SyncEngine.storeOpened` (the process works for this account only), `reopenIfNeeded` |
| `blocklist_sig` | block list in force when last applied | `applyBlocklistChange` (`SyncEngine.swift:909`) | same (detects edits) |
| `badges` | badge design version (`"5"`) | `SyncEngine.init` (`:100-106`) | same |

### `items` — every server item the Mac knows

| Column | Type | Meaning |
|---|---|---|
| `id` | TEXT PK | Nextcloud `oc:fileid` (root = `NSFileProviderItemIdentifier.rootContainer.rawValue`) |
| `parent` | TEXT | parent id |
| `name` | TEXT | NFC name |
| `isdir` | INTEGER | |
| `etag` | TEXT | server ETag (folders: propagated ETag) |
| `size`, `mtime` | INTEGER, REAL | server values |
| `perms` | TEXT | `oc:permissions` letters |
| `listed_etag` | TEXT NULL | folder ETag at its last full listing; NULL = never listed; `''` = must be listed again |
| `pinned` | INTEGER | "Always Keep on This Mac" |
| `missing` | INTEGER | vanished from a listing, decided at the end of the check |
| `seq` | INTEGER | change sequence for enumerateChanges |
| `touched` | REAL | time of the last local change (a listing older than this doesn't overwrite it) |
| `materialized` | INTEGER (added) | on disk per macOS (badges, pinned counts) |
| `lazy` | INTEGER (added) | "Keep Only in Cloud" chosen here |
| `unseen` | INTEGER (added 4.5.18) | not 0: a server listing brought this item, a file's new version, or its move into this folder, and macOS has not been handed that change yet (the value is the `seq` of the change). Set in `apply` / `Store.record(for:)` / `restoreMissing`, cleared by `Store.markShown` after an enumeration answer. A folder deletion is refused while an item below is `unseen` (`unknownBelow`) |

Indexes: `items_parent`, `items_seq`, partial `items_pinned WHERE pinned = 1` (`:161-162, 198`).
Writers: extension (`apply`, `storeEntry`, `storeUploaded`, `modify`, `deleteSubtree`, `restoreMissing`,
`setMaterialized`, `bump`), app (`setKeep` for Keep for…, `forgetSubtree` in FrozenCleanup). No size limit.

### `tombstones (id PK, parent, seq, at)` — deletions to report to macOS
Written by `deleteSubtree(tombstone: true)` (local or server delete), `forgetSubtree(reportTop:)`,
`reportGhostDeleted` (FrozenCleanup). Removed when the id shows up again. **Pruned after 30 days** at every extension
start (`pruneTombstones`), which raises `tomb_floor`.

### `skipped (path PK, parent, origin, at)` — block-listed items
`origin` `server` (server item not synced) or `local` (local item kept local). Counted in the menu
("N skipped by block list"). Cleared per folder on each listing (`clearSkipped`), below a deleted folder, and for
`local` entries no longer blocked.

### `ops (id PK, name, kind, state, done, total, error, updated)` — the menu's transfer list
`id` = `download:<id>`, `create:<template id>`, `modify:<id>`, `delete:<id>`; `kind` `download`/`upload`/`change`;
`state` `active`/`waiting`. Written by `Transfers` (extension). Cleanup: active rows deleted at each extension start
(`clearActiveOps`), waiting rows older than 15 min and all waiting downloads deleted at the end of each check
(`pruneOps`, `SyncEngine.swift:789`). Progress updates batched once per second.

### `keeps (id PK, until)` — "Keep on This Mac for…"
Written by the app (`AppDelegate.swift:886` → `setKeep(until:)`); expired ones are unpinned and evicted at the end of
each check (`expireKeeps`, `SyncEngine.swift:826-833`); removed by any later pin/unpin. The row of an ended keep stays
until its eviction is done (`Store.forgetKeeps`, 4.5.17): the extension is often stopped within seconds, and a row deleted
first left the files on the Mac for good.

### `history (at, kind, name, error)` — Settings → History
Written by `Transfers.end` (every finished transfer, `kind` = op prefix), `expired`, `cloudonlyPartial`, `keep`.
Downloads that finished within a second are written in batches (`Transfers.writeBatch`: when the last running transfer
ends, 200 files, or 2 s after the first), with the time each one finished.
**Capped at the newest 500 rows** on every insert (`:746-749`); "Clear" deletes all.

### `frozen_gone (id PK, at)`
Tops of frozen (block-listed) subtrees no longer on this Mac; replaced as a whole by each FrozenCleanup run
(`setFrozenGone`, `:377-383`). Excluded from pinned counts.

### `moves (id PK, target, at)`
Moves to another folder made here that the server has not taken yet (`Store.noteMove`, `recordMove`). While there is one, the
folder the item leaves is not deleted on the server: the deletion waits 15 minutes, then it is refused. The note ends when the
server has the move, the item is back in the folder or is deleted; if macOS can't say where it is, after one refusal.

### `unblocked (id PK)`
Items just taken off the block list, until the next whole check. One that is gone from the server then is forgotten without
telling macOS, so its files stay on this Mac, and macOS is asked to offer them again (`reimportItems`), so they go up as new.

### `held (id PK, path)`, `removals (at, n)`
Items that the server lost at once and that stay here until the user agrees; `meta` `held_token` and `approved_removals` name
the list. `removals`: how many the server's deletions took here, for the limit of 24 hours (`Shared/AgreedRules.swift`).

### `left_there (id PK, at, dropped)`, `reused (id PK)`, `sent (path PK, size, mtime, at)`
Renamed to a blocked name here: macOS's deletion of it is not sent. File IDs the server gave to another item: taken when macOS
has heard of the old one's deletion (`meta` `taken_seq`). `dropped`: macOS sent that deletion; one that
comes again before macOS was handed the server's copy is not sent either. Files over 64 MB this Mac sent (30 days), to know an upload again.

### `hashes (id, etag, size, hash, data, at, onmac; PK (id, etag))` — content hashes
SHA-256 (1 MB chunks, `ContentHash`, `Extension/LocalEdits.swift:10-30`) of the bytes the Mac got for or sent as a
server version. `data` = hash of a `.live` file's data block. `onmac` = the Mac is known to have held that version.
**8 rows per item** kept (`:576-589`). Written after every download, upload, compare and merge; `onmac` confirmed by
uploads from this Mac and modify base versions (`confirmOnMac`); since 4.5.15 not by materialized passes (the version they show is the newest macOS knows, not what is on disk). Deleted with the item.

## Keychain

| Attribute | Value |
|---|---|
| Class | generic password |
| Service | `com.ibrahimbisen.cloudsync` (`Config.keychainService`) |
| Account | `Config.user` (login name) |
| Label | "Cloud Sync (Nextcloud app password)" |
| Access | `SecAccessCreate` with trusted apps = the app itself + `Contents/PlugIns/CloudSyncFileProvider.appex` (`Keychain.swift:72-84`) |
| Written | sign-in (`AppDelegate.swift:1080`), CLI `--set-password`; deleted when the login name changes (`:1077`) |
| Read | every request (`WebDAV.makeRequest` → `Keychain.password()`), cached per process; missing → re-read ≤ every 10 s |
| Legacy | `Keychain.legacyAccount` reads the account name of any item with that service (pre-sign-in installs) |

## Block list file (`<group>/blocklist.txt`)

gitignore-like patterns, one per line, `#` comments (`Shared/Blocklist.swift:4-8`). Defaults: `node_modules`, `.git`,
`.DS_Store`, `.venv`, `__pycache__`, `dist`, `build`, `.next`, `*.tmp`, `*.log`, `.Trash*`, `~$*`, `chrome-profile`, `desktop.ini`,
`Thumbs.db`, `._*` (new installs; the same as on Windows but for `.git`). `tools/block-patterns.tsv` has the test cases for both apps.
Case-insensitive (`fnmatch FNM_CASEFOLD`). Re-read by each process when its mtime changes (checked ≤ 1/s,
`BlocklistStore`, `:108-128`). Effect: never uploaded, never downloaded, never deleted on either side ("frozen").
Reading (4.5.18, `Blocklist.read`): only a missing file means the defaults. A file that is there but can't be read keeps
the list that was in force (and "Blocked Files…" does not save over it); bytes that are not UTF-8 no longer drop the
whole list (their line matches nothing), a byte order mark is ignored. Patterns and names are compared in NFC.

## Folder-zip cache (`<group>/ZipCache/`)

`Shared/FolderZip.swift:380-645`, used by `Extension/ZipPrefetch.swift`.
- `<uuid>.partial/` while downloading/unpacking (`.archive.zip` inside), renamed to `<uuid>/` with `manifest.json`
  (`{created, folder, entries: {id: {rel, size, etag, mtime, hash}}, pinned}`); files named by item id.
- A file is handed to macOS only if id, path, size, ETag and mtime still match (`ZipCache.matches`); it is **moved**
  out, so each file leaves once; others are deleted.
- Expiry: 1 h (`maxAge`), 24 h for pinned folders; partials deleted at the next extension start and after 6 h
  (`partialMaxAge`: a 2 GB zip over a slow link takes more than an hour, and the app's sweep removed its folder under it);
  `purge` at app launch, by the extension at most every 5 min when a download asks for a file
  (`ZipPrefetch.housekeeping`, `Extension/ZipPrefetch.swift:352-360`; no timer), and swept by the app's
  `DownloadPump` (≥ 60 s apart) for files already on the Mac.
- Space: a zip needs free space ≥ 2 × size + 2 GB (`FolderZip.enoughSpace`); the cache aims ≤ 4 GB
  (`ZipPrefetch.maxCacheBytes`). A single file download (`SyncEngine.fetch`) needs its size + 200 MB free
  (`FolderZip.roomForFile`, else Cocoa 640 "out of space" before any byte is fetched); the app's `DownloadPump` asks for
  and opens nothing below 1 GB free (`DownloadPump.minFree`).
- Two zip entries that are one name in NFC (é composed and decomposed) are placed for neither file (`FolderZip.extract`,
  and `ZipPrefetch.plan` leaves both out of `expected`); a cache file name of `.`, `..`, `manifest.json`, `.archive.zip`
  is refused.

## Update downloads (`<group>/Updates/`)

`CloudSync-<v>-mac.dmg` (+ transient `.CloudSync-<v>-mac.dmg.part`). Everything else in the
folder is deleted before a download (`Updater.swift:135-136`); the folder is deleted after a confirmed update
(`:314`).

## Lifecycle fixes (hunt 2, after 4.5.16)

- Recursive queries in `Shared/Store.swift` stop at `Store.maxDepth` (512) levels: two folders that were each other's parent (seen in two listings of one check) made them run for ever with the database lock held.
- `SyncEngine.signalWorkingSet` sends at most one signal per 2 s; a signal inside the gap is sent at its end.
- The check (`runPoll`) makes the root record itself when the database is new; enumerators and the `reset` Darwin notification reopen a database the app moved away.
