# File Provider: every call between macOS and Cloud Sync

The Cloud Sync folder in Finder (`~/Library/CloudStorage/CloudSync-CloudSync`) is a **replicated File Provider
domain**. macOS (`fileproviderd`) owns the files on disk; it calls the extension to list, download, upload, rename and
delete, and the app/extension call `NSFileProviderManager` to nudge macOS. This file lists both directions.

Domain: identifier `com.ibrahimbisen.cloudsync`, display name "Cloud Sync" (`Shared/Config.swift:32-33, 60-64`),
`supportsSyncingTrash = false` (`Config.makeDomain`). Principal class `FileProviderExtension`
(`Extension/FileProviderExtension.swift:5`), `NSExtensionPointIdentifier` `com.apple.fileprovider-nonui`, document
group = the app group (`Extension/Info.plist`). macOS starts and stops the extension process freely (often every
10–60 s while busy), so everything that must survive a restart lives in the shared database or the shared defaults.

IDs `F1` … are referenced in other files.

## Part 1 — calls macOS makes into the extension

All entry points are in `Extension/FileProviderExtension.swift`; the work is in `Extension/SyncEngine.swift`.
Every long call returns a `Progress`; a cancel from macOS completes the call once with `NSUserCancelledError`
(`Once`, `SyncEngine.swift:43-53`).

### F1 `init(domain:)` — `FileProviderExtension.swift:9-17`
Each time macOS starts the process. Side effects:
- `SyncEngine.shared` is built once per process (`SyncEngine.swift:75-107`): creates `blocklist.txt` if missing,
  opens the SQLite DB (crashes with `try!` if it can't), prunes tombstones > 30 days, **deletes every `ops` row in state
  `active`** (a new process has no running transfers), wires `ServerHealth` to `WebDAV.monitor`, and once per DB
  re-reports every item (`meta.badges != "5"`).
- `reopenIfNeeded` (DB file replaced by the app's wipe? reopen), `materialized.schedule()` (F12 below),
  `startRelayWatch()` (Darwin `relay` + `recheck` observers, first Local Network check),
  `_ = engine.zip` (ZipPrefetch init: unfinished zips of a dead process -> `zipFailed`, `.partial` batches deleted).

### F2 `item(for:)` — `FileProviderExtension.swift:29-42`
Answers from the DB only (`SyncEngine.record`, `SyncEngine.swift:486-493`); the root is created on first use by
`ensureRoot` (PROPFIND Depth 0, MKCOL of `/cloudsync-test` if that is the root and missing). Unknown id ->
`noSuchItem`.

### F3 `enumerator(for:)` — `FileProviderExtension.swift:172-179`
- `.workingSet` -> `WorkingSetEnumerator`; `.trashContainer` -> throws `NSFeatureUnsupportedError`; anything else ->
  `FolderEnumerator(container:)`.

### F4 `FolderEnumerator.enumerateItems` — `Extension/Enumerators.swift:55-77`
Finder opened a folder (or a single document subscription).
1. A file id: answers the one item.
2. "Keep all names on this Mac" on (defaults `offlineNames`, default on) and the folder's `listed_etag == etag`:
   answers from the DB at once, no request.
3. Otherwise `SyncEngine.listFolder` (`SyncEngine.swift:521-541`): PROPFIND Depth 1 (N4), `apply` writes children,
   marks vanished ones `missing`, records `listed_etag`. Blocked folder: DB children, no request.
   Offline and listed before: DB children. 404: `notFound` check (N1) -> `noSuchItem` only if `status.php` is healthy;
   the root never becomes "deleted" (busy instead).
Items reported in batches ≤ 500 (`Enumerators.swift:3-15`).

### F5 `FolderEnumerator.enumerateChanges` / `currentSyncAnchor` — `Enumerators.swift:79-89`
Answers from the DB: changes of that folder since the anchor, 200 per page (`changePageSize`, `Enumerators.swift:18-32`).
Anchors are `"<generation>|<seq>[|<id>]"` (`SyncEngine.swift:447-459`); an anchor of another generation (DB wiped),
below `tomb_floor`, or above the current seq -> `syncAnchorExpired` (macOS re-enumerates everything).

### F6 `WorkingSetEnumerator.enumerateItems` — `Enumerators.swift:101-109`
Every item in the DB, 1000 per page (`Store.itemsPage`), batches ≤ 500. Happens after a domain add/reset or an expired
anchor. The page token names the last row sent (`r<rowid>`), not a count: with `LIMIT/OFFSET` (until 4.5.17) every item
deleted while macOS paged made it skip one item of the next page. A database that can't be read ends the listing with an
error (macOS asks again), never with a short list.

What macOS was handed: every answer (these pages, a folder's listing, a page of changes) clears the `unseen` mark of
the records in it (`Store.markShown`). See [storage.md](storage.md) (`unseen`) and the folder delete in
[flows.md](flows.md#folder-delete-with-safety-checks).

A database read that fails is never "no such item" or "this folder is empty" for macOS (it would remove its copies):
`SyncEngine.lookup` / `shown` and `Store.changesPage` answer with `cannotSynchronize` (macOS retries), since 4.5.18.

### F7 `WorkingSetEnumerator.enumerateChanges` — `Enumerators.swift:121-140`
**The heartbeat.** macOS calls it after every `signalEnumerator(.workingSet)` (the app sends one every 60 s, see
[timers.md](timers.md)).
- Mid-page anchor (`seq|id`): next page only, no new server check.
- Else `pollSoon()` (`SyncEngine.swift:653-674`) starts a server check in the background unless one runs or the last
  ended < 10 s ago (< 90 s while uploads are busy, < 60 s while other transfers run; the end time is shared across
  processes via defaults `lastPoll`).
- Then waits for the check up to **12 s** (`pollWait`), not at all while transfers run (`waitForPoll`,
  `SyncEngine.swift:732-740`), answers the page, and if the check is still running signals the working set again
  (keeps the process alive and gets the rest later).
The check itself is described in [flows.md](flows.md#server-change-check-poll).

### F8 `fetchContents(for:version:)` — `FileProviderExtension.swift:44-74`
A file is opened, or macOS downloads a pinned/requested file.
1. `transfers.begin("download:<id>")` -> `ops` row `active`, Darwin `changed`.
2. `fetchFromZip` (`SyncEngine.swift:1437-1443`): if ZipPrefetch planned/has the file (folder zip), wait for it
   (up to 30 s for planning, then the zip job), rename it out of `ZipCache` and answer. The bytes were counted with
   the zip (`skipBytes`).
3. Else `fetch` (`SyncEngine.swift:1445-1466`): `ensureReachable` (pace), GET (N6) into
   `manager.temporaryDirectoryURL()/<UUID>`, SHA-256 of the file into `hashes` (onmac 0).
4. Completion with `(url, Item)`; then `handedOver(id)` marks it `materialized = 1` at once and re-reports folders
   within 4 s (`SyncEngine.swift:157-214`).
Errors -> `fpError` (`SyncEngine.swift:389-413`); a failed download is **not** kept as a waiting op
(`Transfers.end`, `SyncEngine.swift:1614`). The `version` argument is ignored: the newest server bytes are fetched.

### F9 `createItem(basedOn:fields:contents:options:)` — `FileProviderExtension.swift:76-103`
New file/folder in the Cloud Sync folder (also every file of a **re-import**, with `.mayAlreadyExist`).
- Block list, symlink or a name Nextcloud never stores (`Blocklist.serverRefuses`: `.part`, `.filepart`, backslash) -> `excludedFromSync` (stays local, recorded in `skipped`, no history row).
- Folder: MKCOL (N10), 405 -> merge with the existing server folder, then stat (N3).
- File: PUT/chunked with `If-None-Match: *` (N8/N9). 412 (name taken) -> decision tree in
  [flows.md](flows.md#conflict-copy) (same size+second = already there; re-import edit via content hashes;
  `sameAsServer` byte compare ≤ 64 MB (in a re-import, with the same size and second: any size there is room for), which throws busy/unauthorized/cancelled on a transient download failure instead of answering "different" (4.5.15); (a `create` with `mayAlreadyExist` and no contents propagates a transient DAV error from its stat as busy instead of refusing); else upload as `name (conflict YYYY-MM-DD).ext`).
- Answer fields: the unsupported ones (tags, dates, xattrs…) are handed back as "pending" (kept local only,
  `SyncEngine.swift:59-60`); `shouldFetchContent = true` when the server's version is not the one just sent.
- `ops` key `create:<templateID>`; 403 -> `cannotSynchronize` (macOS stops retrying until the file changes,
  `SyncEngine.swift:418-424`).

### F10 `modifyItem(_:baseVersion:changedFields:contents:options:)` — `FileProviderExtension.swift:105-138`
- Only local fields / a date touch -> answered at once, nothing sent (`FileProviderExtension.swift:111-115`).
- Moved to Trash (`parent == .trashContainer`) -> **server delete** (`deleteOnServer` with `.recursive`,
  `SyncEngine.swift:1151-1157`). If refused, the server item is returned (and fetched again for a file).
- Blocked item (frozen) or renamed onto a blocked or refused name (see F9) -> `excludedFromSync`; nothing is sent for it.
- Rename/move -> MOVE `Overwrite: F` (N11); 412 -> collision error with the existing item; 404 -> first look at the new path (same file ID = the MOVE had landed, done), then the old path (still there = busy), only then `notFound`
  check (4.5.15); 409 -> `notFound(parent)`. Before the MOVE the server is asked whether it has this very item at the old path
  (`placeForMove`, `Store.movePlace`). A move to another folder is noted (`moves`) until it is on the server.
- Unknown id with new contents (deleted on the server, edited here) -> uploaded as a new file (`create`), never `noSuchItem`.
- Content change -> unchanged check by hash (no upload if the bytes equal the base version's), `.live` merge, upload
  with `If-Match` = base content version (N8/N9); 412 -> `.live` merge or **keep both** (conflict copy).
  See [flows.md](flows.md#upload-edit-of-an-existing-file).
- `ops` key `modify:<id>`.

### F11 `deleteItem(identifier:baseVersion:options:)` — `FileProviderExtension.swift:140-170`
- Unknown id -> success (nothing on the server). Blocked, or renamed to a blocked name here -> forgotten locally without tombstone, server copy kept.
- File: DELETE with `If-Match: <base ETag>` (N12); 412 -> `rejectedDeletion` with the server's item (macOS puts the
  server version back).
- Folder: non-recursive -> must be empty (PROPFIND Depth 1); recursive -> full tree check then DELETE without
  If-Match. See [flows.md](flows.md#folder-delete-with-safety-checks).
- 404 anywhere -> treated as done. `ops` key `delete:<id>`.

### F12 `materializedItemsDidChange` — `FileProviderExtension.swift:22-25`
What is downloaded changed. Schedules `MaterializedSync` (`SyncEngine.swift:1660-1771`): at most one pass per 60 s
across processes (defaults `materializedPassAt`, `materializedPassGap`; gap doubles to 900 s after a failure). A pass
reads `manager.enumeratorForMaterializedItems()` page by page (each failed page retried after 3/10/30 s on a new
enumerator), then `applyMaterialized` sets `items.materialized` and bumps the folders above (badges). Since 4.5.15 it no longer records the versions it shows as `hashes.onmac` (they are the newest macOS knows, not necessarily on disk).

### F13 `performAction(identifier:onItemsWithIdentifiers:)` — `FileProviderExtension.swift:183-252`
Finder context menu items declared in `Extension/Info.plist` (`NSExtensionFileProviderActions`):

| Action id (`com.ibrahimbisen.cloudsync.action.`) | Menu title | Shown when | What happens |
|---|---|---|---|
| `share` | Share… | exactly 1 item | defaults `shareRequest` `{id,path,name,dir}`; app not running -> `open cloudsync://share`, else Darwin `share`; app shows the share window (N17) |
| `makeLive` | Make Live Doc | 1 item ending `.html`/`.htm` | defaults `liveRequest` `{path, mode: convert}`; `cloudsync://live` or Darwin `live` |
| `openLive` | Open Live Doc | 1 item ending `.live` | same with `mode: open` |
| `pin` | Always Keep on This Mac | any item with `userInfo.pinned != true` | `items.pinned = 1, lazy = 0` (+ `keeps` row removed: a pin without end date), ZipPrefetch plans zips for big folders, `signalEnumerator(.workingSet)`; macOS then downloads (content policy `downloadEagerlyAndKeepDownloaded`) |
| `keepFor` | Keep on This Mac for… | same | defaults `keepRequest` `{ids,names}`; `cloudsync://keep` or Darwin `keep`; app asks for days (1…3650, default 7) and writes `keeps(id, until)` |
| `cloudonly` | Keep Only in Cloud | any item with `userInfo.onMac == true` | `pinned = 0`, `lazy = 1` on the chosen items, `keeps` row removed (`Store.setKeep`, `Shared/Store.swift:705-724`), `evictItem` per id (5 tries, 1.5 s apart, folder by folder if `nonEvictableChildren`) |
| `openInBrowser` | Open in Browser | exactly 1 item | `https://<host>/f/<id>`; opened here if the app isn't running, else defaults `openURL` + Darwin `openurl` |

"App running" is `NSRunningApplication.runningApplications(withBundleIdentifier: "com.ibrahimbisen.cloudsync")`.

### F14 Item properties macOS reads — `Extension/Item.swift`

| Property | Value | Line |
|---|---|---|
| `itemIdentifier` | Nextcloud `oc:fileid` (root = `NSFileProviderItemIdentifier.rootContainer`, `Store.rootID`) | 17 |
| `parentItemIdentifier` | DB `parent` | 19 |
| `filename` | DB `name` (NFC) | 21 |
| `contentType` | from the extension; folders `.folder` unless a package extension | 23-31 |
| `documentSize`, `contentModificationDate` | DB `size`, `mtime` | 33-35 |
| `capabilities` | from Nextcloud permission letters: `W` write, `C`/`K` add, `D` delete, `N` rename, `V` move; empty perms = everything | 37-51 |
| `itemVersion` | content = server ETag (folders `"dir"`); metadata = `name|parent|mtime|perms|pinned lazy|badge` | 54-58 |
| `decorations` | one of `…decoration.local` "On this Mac", `.partial` "Partly on this Mac", `.cloud` "Cloud only" (`SyncEngine.badge`, `SyncEngine.swift:114-123`); none for the root | 13-15 |
| `userInfo` | `pinned` (effectively pinned, incl. by a folder above), `onMac` — used by the action rules | 61-64 |
| `contentPolicy` | root `downloadLazily`; pinned `downloadEagerlyAndKeepDownloaded`; `lazy` `downloadLazily`; else inherited | 66-71 |

### Errors returned to macOS — `SyncEngine.fpError` (`SyncEngine.swift:389-413`)

| Cause | Returned | macOS behaviour |
|---|---|---|
| `DAVError.busy/unreachable`, server not judged offline | `NSCocoaErrorDomain NSXPCConnectionReplyInvalid` with "The server is busy…" | retries this item later, others continue |
| same while `ServerHealth.isOffline` | `NSFileProviderError.serverUnreachable` | parks every item of that kind until `signalErrorResolved(.serverUnreachable)` |
| 401 | `notAuthenticated`; defaults `authFailed = true` | parks until `signalErrorResolved(.notAuthenticated)` (app, after sign-in; the extension too, when a listing or check works again while `authFailed` is set) |
| 403 on create/modify | `cannotSynchronize` | stops until the file changes |
| 507 | `insufficientQuota`; defaults `quotaFullAt` | parks until `signalErrorResolved(.insufficientQuota)`: the extension sends it after a good check, at most every 10 minutes (`SyncEngine.authOK`) |
| cancel | `NSUserCancelledError` | |
| 404 | busy; the next check decides (`notFound`); `noSuchItem` only for a blocked item or one the database no longer has | retries |
| block list | `excludedFromSync` | keeps the item local-only; re-offered after `signalErrorResolved(.excludedFromSync)` |
| other | `NSXPCConnectionReplyInvalid` wrapping the text | retried |

## Part 2 — calls the app and extension make to macOS

| # | Call | Caller (file:line) | When |
|---|---|---|---|
| M1 | `NSFileProviderManager.getDomainsWithCompletionHandler` | `App/AppDelegate.swift:167`, `App/CLI.swift:879` | app launch, menu open after a domain error, `--reset-domain` path |
| M2 | `NSFileProviderManager.add(domain)` | `AppDelegate.swift:181, 1097`, `CLI.swift:899` | no domain yet (or an old one that synced trash): **DB moved to a `.bak` backup first** (`Store.wipe`; domain lookups: 5 tries over ~60 s only if the database has items, otherwise one try, so a first run adds the domain at once. An empty list is settled by `add()`; per Apple's header add() on an existing identifier succeeds (updates it), so the app backs up only if the new domain's folder is readable and empty, else keeps the database); account switch; CLI reset |
| M3 | `NSFileProviderManager.remove(domain, mode: .preserveDirtyUserData)` | `AppDelegate.swift:1091`, `CLI.swift:889` | sign-in as another account; CLI reset. Unsynced files are moved to a folder macOS returns, shown in an alert |
| M4 | `signalEnumerator(for: .workingSet)` | app: `AppDelegate.swift:193` (every 60 s while reachable, Sync Now, back online, keep, block list, after sign-in, after Upload to Cloud, after frozen cleanup); extension: `SyncEngine.swift:1529` (poll found changes / still running, handed-over flush, applyMaterialized, conflict copy, new folder merge, serverWorks), `:1478` (evict), `FileProviderExtension.swift:194` (pin); CLI `:784, 953, 1005` | |
| M5 | `signalErrorResolved(.serverUnreachable)` | app `AppDelegate.swift:238, 250` (back online, Sync Now); extension `SyncEngine.swift:293` (5 s after the first answer following an "unreachable"), `:359` (relay now in use) | |
| M6 | `signalErrorResolved(.notAuthenticated)` | `AppDelegate.swift:1084` | after a successful sign-in |
| M7 | `signalErrorResolved(.excludedFromSync)` | `AppDelegate.swift:1014`, `CLI.swift:952` | block list edited |
| M8 | `requestDownloadForItem(withIdentifier:)` | `App/DownloadPump.swift:223-245` | pinned files still missing (≤ 40 per round, 8 while uploads are busy; zip-cached ones first, ≤ 400), every 10 s while needed |
| M9 | `evictItem(identifier:)` | `SyncEngine.swift:1495-1517`, `CLI.swift:1001` | Keep Only in Cloud, end of a timed keep (poll `expireKeeps`), `--test evict` |
| M10 | `enumeratorForMaterializedItems()` | `SyncEngine.swift:1709, 1750` | MaterializedSync passes (≥ 60 s apart) |
| M11 | `enumeratorForPendingItems()` | `AppDelegate.swift:1261` (PendingWatcher), `CLI.swift:788` (`--pending`) | every 60 s (pollTick), menu open, Sync Now. Stops after 500 names / 20 000 cleanup items |
| M12 | `getUserVisibleURL(for: .rootContainer)` | `AppDelegate.swift:206, 813, 971, 1146, 1163`, `DownloadPump.swift:250`, `CLI.swift:750` | Open Folder, frozen cleanup, Make Live Doc panel, Upload to Cloud panels, pinned reader |
| M13 | `getIdentifierForUserVisibleFile(at:)` | `AppDelegate.swift:986, 1182` | double-clicked `.live` file, upload destination folder |
| M14 | `globalProgress(for: .uploading / .downloading)` | `AppDelegate.swift:330-331` | first menu refresh (KVO-free reads afterwards) |
| M15 | `temporaryDirectoryURL()` | `SyncEngine.swift:1115, 1450`, `Extension/LocalEdits.swift` | every download / compare / live merge |
| M16 | Security-scoped access to the root URL | `AppDelegate.swift:210, 973, 1170`, `App/FrozenCleanup.swift` | reading the CloudStorage folder from the sandboxed app |
| M17 | Reading files in the CloudStorage folder (`lstat`, `contentsOfDirectory`, `open`+`read` 1 byte) | `App/FrozenCleanup.swift` (LocalTree), `App/DownloadPump.swift` (PinnedReader) | frozen cleanup every 10 min; "reading mode" of the pump makes macOS download by opening the file |
| M18 | `NSWorkspace.open(URL)` / `openApplication(at:)` | `FileProviderExtension.swift:203, 217, 230, 242`, `SyncEngine.swift:365-380`, `AppDelegate.swift:829` | launch the app / open browser |

## Other macOS services used

| Service | Where | Why |
|---|---|---|
| `SMAppService.mainApp.register()` | `App/AppDelegate.swift:92`, `App/PreferencesView.swift` | open at login (defaults `openAtLogin`, default on) |
| Keychain (`SecItem*`, `SecAccessCreate`, `SecTrustedApplicationCreateFromPath`) | `Shared/Keychain.swift` | app password, readable by app and extension without prompts |
| `NWPathMonitor` | `App/Reachability.swift:14-18` | network changes |
| `NWListener` / `NWConnection` | `App/Relay.swift`, `Shared/Config.swift:251-290` | relay, Local Network probe |
| Local Network privacy prompt | `NSLocalNetworkUsageDescription` in both Info.plists | the server is on the LAN |
| `NSStatusBar`, `NSMenu`, `NSAlert`, `NSOpenPanel`, SwiftUI windows | `App/AppDelegate.swift` and views | UI |
| `WKWebView` (non-persistent store) | `App/LiveAppWindow.swift`, `App/LiveEditor.swift` | Live Docs |
| `NSPasteboard` | `App/Sharing.swift` | copy share links |
| Launch Services (URL scheme `cloudsync`, document type `com.ibrahimbisen.cloudsync.live`) | `App/Info.plist` | Finder actions launching the app, double-click `.live` |
| XPC + launchd (`NSXPCConnection(serviceName: "com.ibrahimbisen.cloudsync.updater")`) | `App/Updater.swift` | updater helper, see [updater.md](updater.md) |
| `os.Logger` subsystem `com.ibrahimbisen.cloudsync` (categories `extension`, app) | `Extension/SyncEngine.swift:7` and app files | unified log |
