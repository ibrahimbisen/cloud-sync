# Network: every request the Mac app makes

Source: `main` at 520b7d5 (v4.5.13). All paths are relative to the repository root. "App" = the menu-bar app
`CloudSync.app` (and its CLI, which is the same binary), "extension" = `CloudSyncFileProvider.appex`, "helper" = the
`CloudSyncUpdater.xpc` service.

There is exactly **one server**: `cloud.bisencloud.com` (`Shared/Config.swift:7`), a home Nextcloud. The only other
hosts the Mac code contacts are `1.1.1.1` (DNS over HTTPS, app only) and, indirectly, whatever a Live Doc page loads in
its web view. **The Mac app never talks to GitHub**: new versions reach it through a folder on the Nextcloud server,
filled by `tools/fetch-release.sh` (which uses `gh`), see [updater.md](updater.md).

Connection IDs (`N1` …) are used across the other files.

## Shared plumbing

| What | Where | Value |
|---|---|---|
| Base URL | `Shared/Config.swift:14` | `https://<host>`; `host` is `cloud.bisencloud.com` unless the test folder is the sync root and `debugHost` is set (`Config.swift:9-13`) |
| WebDAV files root | `Shared/Config.swift:27` | `https://<host>/remote.php/dav/files/<userID percent-encoded>` |
| WebDAV uploads root | `Shared/Config.swift:28` | `https://<host>/remote.php/dav/uploads/<userID>` |
| Path encoding | `Shared/WebDAV.swift:119-129` | every segment percent-encoded except `A-Za-z0-9-._~` |
| Auth | `Shared/WebDAV.swift:161-172` | `Authorization: Basic base64(<login>:<app password>)` on every request; password from the Keychain (`Shared/Keychain.swift:31-48`, cached in memory per process). Before that, `checkAccount`: no request for work of another account than the one signed in now (4.5.18, [flows.md](flows.md#sign-in-and-account-switch)) |
| User-Agent | `Shared/WebDAV.swift:168` | `CloudSync/1.0 (macOS)` (not set on status.php and DoH) |
| Session | `Shared/WebDAV.swift:77-96` | ephemeral `URLSession` with the `RedirectGuard` delegate, request timeout **15 s** (idle time, not total; PUT: 15 s + 1 s per MB up to 120 s; MOVE/DELETE 120 s), resource timeout **7 days**, `httpMaximumConnectionsPerHost` = **24** (`TransferGate.range.upperBound` 20 + 4, `WebDAV.swift:64`), no URL cache, no cookies, `waitsForConnectivity = false` |
| Proxy | `Shared/WebDAV.swift:87-107` | optional HTTPS proxy `127.0.0.1:<relayPort>` (the app's relay, see `N21`). TLS stays end to end |
| One session per process | `Shared/WebDAV.swift:61` | `WebDAV.shared`; app, extension and every CLI run have their own session, own `TransferGate`, own Keychain cache |
| 401 handling | `WebDAV.saw`, called by `send`, `downloadOnce`, `uploadTask`, `downloadZip` | clears the in-memory password cache so the next request re-reads the Keychain, and starts `AuthBackoff`: the same login is not sent again for 15, 30, 60, 120, then 300 s (a request in that time fails at once with `.unauthorized`, nothing goes on the wire). Every failed Basic login counts for Nextcloud's brute-force protection, which slows every login from this address. A different login (new password typed) or any answer that is not 401 lifts it |
| Redirects | `RedirectGuard` (session delegate, `WebDAV.swift`) | never followed to another host, another port or http (credentials stay with the server). GET/HEAD and body-less MKCOL/DELETE/MOVE follow a same-server redirect; `propfind` re-sends itself once on 301/302/307/308 (a collection without its trailing slash); an upload from a file is not re-sent. An unfollowed 3xx is `DAVError.http(3xx)` ("The server redirected the request") |
| Retry-After | `WebDAV.saw`, `withRetry` | the header of a 429/503 (seconds or a date) is the minimum pause before the next retry of a GET/PUT; over 2 minutes: no retry, the error goes on |
| Certificates | no delegate | the system's trust decision stands; a certificate error is `unreachable("secure connection refused, certificate not trusted …")`, never bypassed |
| Health monitor | `Shared/WebDAV.swift:204-220` | every answer/failure is reported to `WebDAV.monitor` (only set in the extension: `Extension/SyncEngine.swift:93-99` -> `ServerHealth`) |
| Error mapping | `Shared/WebDAV.swift:225-256` | see [errors-and-retries.md](errors-and-retries.md) |

ETags: read from `OC-ETag`, else `ETag`, `W/`, quotes and a `-gzip`/`-br` suffix (mod_deflate) stripped (`WebDAV.swift:131-140`). File ids from PUT/MOVE
answers: header `OC-FileId` (8+ zero-padded digits + instance id, `WebDAV.swift:150-157`).

PROPFIND body (all PROPFINDs except `--ls --raw`): `getlastmodified, getetag, getcontentlength, resourcetype,
oc:fileid, oc:permissions, oc:size` (`WebDAV.swift:298-302`). Parsed by `PropfindParser` (`WebDAV.swift:497-566`);
entries without `oc:fileid` are dropped (`WebDAV.swift:550`); an answer that does not contain the asked folder itself (compared as the same path after Unicode composition) is `badResponse`, so an empty 207 never reads as an empty folder; `oc:size` below 0 is 0; `getlastmodified` is read as IMF-fixdate, a one-digit day, a numeric zone, RFC 850, asctime or ISO 8601; the account prefix is cut only at a path-segment border; paths are decoded and made relative to the account root
(`WebDAV.swift:556-565`).

## Concurrency limits (per process)

| Limit | Where | Value |
|---|---|---|
| Transfers at once (GET file, GET zip, PUT, chunked upload) | `Shared/TransferGate.swift:15-102` | `min(Config.maxTransfers, ceiling)`; `maxTransfers` 1…20, default 20 (`Config.swift:108-114`); the ceiling halves on overload (once per 2 s burst) and grows +1 per 5 s after 10 s without trouble; `restrict(to: 2)` after an outage (`ServerHealth.swift:108`) |
| Big (chunked) uploads at once | `Shared/TransferGate.swift:19` | 3 (each holds a 16 MB chunk in memory) |
| Waiting for a slot | `Shared/TransferGate.swift:33-36` | polls every 150 ms; a cancelled waiter leaves without a slot |
| Connections per host | `Shared/WebDAV.swift:64,81` | 24 |
| macOS pipeline into the extension | `Extension/Info.plist:100-105` | 40 downloads, 20 uploads at a time |
| Server check (poll) listings | `Extension/SyncEngine.swift:693, 768-769` | 3 folders at a time, 1 while uploads are busy |
| Folder zips | `Extension/ZipPrefetch.swift:206-233` | one at a time per extension process |
| Pace of new extension work after trouble | `Extension/ServerHealth.swift:132-149`, `Shared/TransferGate.swift:106-123` | hold 2/4/8/16/30 s, then 2 requests/s doubling every 10 s, free at 40/s (~43 s) |
| "Upload to Cloud…" | `App/Uploader.swift:120-127, 193` | 20 upload tasks (TransferGate decides), 4 PROPFINDs at a time for the resume check |
| Live Docs, sharing, sign-in, update listing | — | no gate; ordinary session requests |

---

## N1 — `GET /status.php` (no auth)

- Code: `WebDAV.probeStatus` `Shared/WebDAV.swift:279-294`; `serverStatus` wrapper `WebDAV.swift:269-272`.
- Request: plain `GET https://<host>/status.php`, no auth, no User-Agent, through the proxy if set. Timeout per caller.
- Healthy = HTTP 200 + JSON with `installed != false` and `maintenance != true`. Anything else = `busy`; no answer =
  `noAnswer(connect:)`. Not reported to the health monitor (`WebDAV.swift:278`).
- Callers:

| Caller | File:line | Timeout | When |
|---|---|---|---|
| App reachability check | `App/Reachability.swift:27` | 8 s | at start, on every network path change, every 60 s while online, 5/10/20/40/60 s while offline, on "Sync Now", on `recheck`, and on `refresh()` when the extension recorded a failure < 10 s ago (`App/AppDelegate.swift:283`) |
| Extension `ServerHealth.check` probe | `Extension/ServerHealth.swift:153-180` | 8 s | before extension work (`ensureReachable`, `SyncEngine.swift:239-252`) only when in doubt: no answer of any kind for 30 s, strikes open, or offline (then ≤ 1 per 5 s); concurrent callers share one probe |
| "404 = deleted?" check | `Extension/SyncEngine.swift:427-434` | 8 s | every 404 on a fetch/list/move/modify before telling macOS "no such item" |
| Poll: folder timed out 4× | `Extension/SyncEngine.swift:717` | 8 s | decides "server" vs "only this folder" |
| Poll: before resolving missing items | `Extension/SyncEngine.swift:843` | 8 s | when items are marked missing |
| FrozenCleanup | `App/FrozenCleanup.swift:186` | 4 s (default) | before stat-ing gone frozen items (every 10 min) |

## N2 — `GET /ocs/v2.php/cloud/user?format=json` (sign-in check)

- Code: `WebDAV.whoami` `Shared/WebDAV.swift:175-188`.
- Headers: Basic auth with the **typed** login/password (not the Keychain), `OCS-APIRequest: true`,
  `Accept: application/json`, User-Agent. Timeout 15 s. Expects 200 and `ocs.data.id`.
- Triggers: Sign-in window (`App/AppDelegate.swift:1053-1071`), CLI `--whoami` (`App/CLI.swift:44-49`).
- Writes on success: defaults `user`, `userID`, Keychain item, clears `authFailed` (`App/AppDelegate.swift:1074-1087`).
  401 => "rejected" and the window shows again; any other error => saved anyway ("server unreachable right now").

## N3 — `PROPFIND Depth: 0` (stat)

- Code: `WebDAV.stat` `Shared/WebDAV.swift:315-318` -> `propfind` `WebDAV.swift:306-313`. Expects 207. Timeout 15 s.
- Headers: `Depth: 0`, `Content-Type: application/xml; charset=utf-8`.
- Callers (each one request unless stated):

| Caller | File:line | Purpose |
|---|---|---|
| `ensureRoot` | `Extension/SyncEngine.swift:476, 479` | root record, `root_fileid` meta |
| `storeEntry(path:)` | `Extension/SyncEngine.swift:498-500` | refresh one record after create/modify/delete refusal/merge |
| `freeConflictName` | `Extension/SyncEngine.swift:930-937` | up to **50** stats until a free `name (conflict DATE n).ext` |
| `resolveMissing` | `Extension/SyncEngine.swift:852-863` | one per top-level missing item: still there under the same file id? A 403/423/bad answer for one item leaves it (and what is below it) missing for the next check; it no longer fails the whole check |
| Chunked upload precondition | `Shared/WebDAV.swift:431-438` | emulates `If-Match` / `If-None-Match` before a chunked upload |
| `mergeLiveApp` | `Extension/LocalEdits.swift:76` | version the merged PUT builds on (≤ 5 rounds) |
| Folder zip before/after | `Extension/ZipPrefetch.swift:291, 303` | folder ETag must be unchanged across the zip download |
| Live Docs `head` | `App/LiveAPI.swift:54-57` | **every 1 s per open Live window** (`App/LiveAppWindow.swift:306-333`, `App/LiveEditor.swift:135-160`); every 10 s while the file is 404 |
| Live `get`/`put` without ETag | `App/LiveAPI.swift:33, 50` | fallback when GET/PUT answer has no ETag |
| Uploader conflict check | `App/Uploader.swift:230` | after 412 on create-only |
| FrozenCleanup | `App/FrozenCleanup.swift` (`run`, `pick`) | up to 500 per run (gone frozen tops + ghosts); with more than 500, the ones seen gone once go first and the others take turns, each run going on where the last one stopped (4.5.18: before, always the first 500) |
| CLI | `App/CLI.swift:430, 665` | tests |

## N4 — `PROPFIND Depth: 1` (folder listing)

Same request as N3 with `Depth: 1`.

| Caller | File:line | Timeout / retry | Trigger | Writes |
|---|---|---|---|---|
| `listFolder` | `Extension/SyncEngine.swift:521-541` | 15 s, no retry | Finder opens a folder whose saved listing is stale (`Extension/Enumerators.swift:63-72`) | `items`, `skipped`, folder `listed_etag` via `apply` (`SyncEngine.swift:550-621`) |
| Poll `pollFind` (changed folders) | `Extension/SyncEngine.swift:679-691, 701-724` | **45 s**, up to 3 retries after 3/6/12 s on `busy` | every server check, for each folder with `listed_etag != etag` | same |
| Poll root | `Extension/SyncEngine.swift:759` | 45 s + retries, `Depth: 0` | start of every check | root ETag |
| `listUnlistedFolders` | `Extension/SyncEngine.swift:804-822` | 45 s + retries | each check while "Keep all names on this Mac" is on: up to 25 never-listed folders | same |
| Non-recursive folder delete | `Extension/SyncEngine.swift:1320-1329` | 15 s | deleteItem without `.recursive` | none (emptiness check) |
| `listByLevels` (folder delete check) | `Shared/Store.swift:857-877` via `SyncEngine.swift:1420` | 15 s each | Depth infinity unavailable; ≤ 2000 folders | none |
| Uploader resume scan | `App/Uploader.swift:180-210` | 15 s, 4 parallel | "Upload to Cloud…" | none (in memory) |
| Updater release folder | `App/Updater.swift:90` | 15 s | 30 s after launch, every 30 min, manual | none |
| `LiveAPI.freePath` | `App/LiveAPI.swift:62-70` | 15 s | Make Live Doc / conversion | none |
| CLI `--ls`, `--test ls`, `--zip-test` | `App/CLI.swift:191, 971`, `App/ZipTests.swift:297` | 15 s (`--ls --raw`: 300 s, no body, `CLI.swift:186`) | manual | none |

## N5 — `PROPFIND Depth: infinity`

- `WebDAV.propfind(depth: -1)` sets `Depth: infinity` and a **300 s** timeout (`Shared/WebDAV.swift:306-309`).
- Callers: folder deletion safety check `folderTree` (`Extension/SyncEngine.swift:1408-1421`); if the answer did not
  really recurse (`Store.listingRecursed`, `Shared/Store.swift:842-850`) it falls back to N4 level by level.
  `--zip-test` (`App/ZipTests.swift:289`).

## N6 — `GET <file>` (download)

- Code: `WebDAV.download` `Shared/WebDAV.swift:324-365`. `URLSessionDownloadTask` to a temp file, moved to `dest`.
- Holds one TransferGate slot (not "big"). Expects 200. Request timeout 15 s (between bytes), resource 7 days.
- Retry: on `busy` (429/502/503/504, timeout, connection lost, relay CFNetwork error) up to **3 more tries after
  2, 4, 8 s** (`WebDAV.swift:333-344`); a GET is always safe to repeat.
- Progress: the task's progress is a child of the caller's `Progress`; cancelling it cancels the task.

| Caller | File:line | Destination | After |
|---|---|---|---|
| `fetch` (fetchContents) | `Extension/SyncEngine.swift:1445-1466` | `manager.temporaryDirectoryURL()/<UUID>` | content hash stored (`hashes`, onmac 0), file handed to macOS |
| `sameAsServer` | `Extension/SyncEngine.swift:1113-1129` | provider temp dir | only files ≤ 64 MB; compares SHA-256 |
| `mergeLiveApp` | `Extension/LocalEdits.swift:79` | provider temp dir | merges page code with server data |
| Updater manifest + DMG | `App/Updater.swift:144, 160` | `<group container>/Updates/.manifest-<UUID>`, `.<name>.part` | verified, renamed |
| CLI `--test cat`, `--zip-test --per-file` | `App/CLI.swift:976`, `App/ZipTests.swift:347` | temp | printed / compared |

## N7 — `GET <folder>` with `Accept: application/zip` (folder zip)

- Code: `WebDAV.downloadZip` `Shared/FolderZip.swift:646-690`. Nextcloud 30+ ZipFolderPlugin.
- URL: the folder URL; optional `?files=<JSON array of names, percent-encoded>` (loose files of a split folder).
  The name list is kept under `FolderZip.maxQuery` = 6000 chars (`FolderZip.swift:221`, `ZipPlanner.plan` 357-370).
- Headers: `Accept: application/zip`. Timeout **120 s** without a byte. One TransferGate slot. **No retry** and the
  failure is **not** reported to the health monitor (`FolderZip.swift:661` uses `mapAny` without `noted`).
- Response must be 200 with a `Content-Type` containing `zip`; moved to `<ZipCache>/<UUID>.partial/.archive.zip`.
- Progress: no Content-Length, so a 0.5 s timer copies `countOfBytesReceived` into the progress (`FolderZip.swift:673-686`).
- Caller: `ZipPrefetch.run` (`Extension/ZipPrefetch.swift:254-349`), wrapped by stat before/after (N3) and checked
  entry by entry (CRC-32, size, SHA-256) during extraction (`FolderZip.swift:136-175, 266-299`). Also `--zip-test`.
- Limits: zip ≤ 2 GB (`FolderZip.maxBytes`), ≥ 20 wanted files (`minFiles`), ≤ 64 MB or 25 % of extra bytes,
  cache ≤ 4 GB (`ZipPrefetch.maxCacheBytes`), free disk ≥ 2×zip + 2 GB (`FolderZip.swift:211-250`).

## N8 — `PUT <file>` (simple upload, < 64 MB)

- Code: `WebDAV.uploadSent` / `uploadOnce` `Shared/WebDAV.swift:377-426`. Streams from disk (`uploadTask(fromFile:)`).
- Headers: `Content-Type: application/octet-stream`, `OC-Total-Length: <size>`, `X-OC-Mtime: <unix secs>` (when known),
  `If-Match: "<etag>"` (edit of a known version), `If-None-Match: *` (create only).
- Expects 200/201/204. Returns `OC-ETag`/`ETag` and `OC-FileId` (`WebDAV.swift:142-157`).
- Retry: only on 429 and 503 (server refused before doing anything), 2/4/8 s; never after 502/504/timeout (the upload
  may have landed: a repeat would hit the precondition and make a needless conflict copy) (`WebDAV.swift:379-389`).
- One TransferGate slot.

| Caller | File:line | Precondition |
|---|---|---|
| New file (`createItem`) | `Extension/SyncEngine.swift:985` | `If-None-Match: *` |
| Conflict copy (new file, name taken) | `Extension/SyncEngine.swift:1016` | `If-None-Match: *` to `name (conflict DATE).ext` |
| Re-import edit | `Extension/SyncEngine.swift:1097` | `If-Match` server ETag |
| Edit (`modifyItem`) | `Extension/SyncEngine.swift:1273` | `If-Match` = base version ETag (or recorded ETag) |
| Conflict copy (edit) | `Extension/SyncEngine.swift:1246` | `If-None-Match: *` |
| `.live` merge | `Extension/LocalEdits.swift:102` | `If-Match` of the stat just before |
| "Upload to Cloud…" | `App/Uploader.swift:226, 235` | `If-None-Match: *` (conflict names `n` = 1…20) |
| CLI `--test put` | `App/CLI.swift:984` | none |

## N9 — Chunked upload v2 (files ≥ 64 MB)

Code: `Shared/WebDAV.swift:428-473`. Threshold `chunkThreshold` 64 MiB, chunk 16 MiB (`WebDAV.swift:66-67`).

1. If `ifMatch`: `stat` (N3); missing => 412, different ETag => 412. If `createOnly`: `stat`; exists => 412.
2. `MKCOL https://<host>/remote.php/dav/uploads/<user>/cloudsync-<UUID>` with `Destination: <target URL>`; 201.
3. For each 16 MiB chunk: `PUT …/cloudsync-<UUID>/00001`, `00002`, … with `Destination`, `OC-Total-Length`,
   `Content-Type: application/octet-stream`; body in memory; 201/204.
4. `MOVE …/cloudsync-<UUID>/.file` with `Destination`, `OC-Total-Length`, `Overwrite: T` (or `F` for create-only),
   `X-OC-Mtime`; **timeout 3600 s** (the server assembles the file before answering); 201/204.
5. On any error: `DELETE …/cloudsync-<UUID>` (best effort) and rethrow.

Holds one TransferGate slot with `big = true` (≤ 3 at once). Same retry rule as N8. Note the precondition is
check-then-act (see [risks.md](risks.md) R4).

## N10 — `MKCOL <folder>`

`WebDAV.mkcol` `Shared/WebDAV.swift:477-480`; expects 201 (405 => `alreadyExists`, 409 => `conflict`).
Callers: new folder from Finder (`Extension/SyncEngine.swift:957`; 405 => merge: listed again at next poll),
test root creation (`SyncEngine.swift:478`), Uploader destination and every missing folder (`App/Uploader.swift:110,
115, 163`), CLI tests (`App/CLI.swift:430, 666, 991`).

## N11 — `MOVE` (rename / move)

`WebDAV.move` `Shared/WebDAV.swift:482-486`: `Destination: <url>`, `Overwrite: F`; 201/204. 412 => target exists =>
collision error with the existing item (`Extension/SyncEngine.swift:1176-1186`). Callers: `modifyItem` with a new
name/parent, CLI `--test mv`.

## N12 — `DELETE`

`WebDAV.delete` `Shared/WebDAV.swift:488-493`: optional `If-Match: "<etag>"`; 200/204.

| Caller | File:line | If-Match |
|---|---|---|
| File deleted in Finder / moved to Trash | `Extension/SyncEngine.swift:1351-1364` | base version ETag (`Store.expectedETag`, `Shared/Store.swift:767-771`) |
| Folder deleted | `Extension/SyncEngine.swift:1366-1395` | none (Sabre has no collection ETag in preconditions); replaced by the tree check, see [flows.md](flows.md#folder-delete-with-safety-checks) |
| Chunk dir cleanup | `Shared/WebDAV.swift:470` | none |
| CLI `--delete <path>` | `App/CLI.swift:50-55` | **none**, any account path except `/` |
| CLI `--test rm`, Live tests | `App/CLI.swift:988, 651-654, 685` | none |

## N13–N15 — Live Docs (`.live` files)

Plain WebDAV, through `WebDAV.shared.send` (no TransferGate, no retry wrapper):

| ID | Request | Code | Timeout | Trigger |
|---|---|---|---|---|
| N13 | `GET <file.live>` | `App/LiveAPI.swift:22-36` | 30 s | open a doc (`App/LiveDocsView.swift:91-105`), convert (`LiveDocsView.swift:114`, `LiveEditor.swift:98`), editor load (`LiveEditor.swift:114`), each time the 1 s check sees a new ETag (`LiveAppWindow.swift:344`, `LiveEditor.swift:163`), CLI `--cat`, `--live-app-get/-set`. If the GET has no ETag: stat (N3) then GET again |
| N14 | `PUT <file.live>` `Content-Type: text/html; charset=utf-8`, `If-Match: "<etag>"`, or `If-None-Match: *` when no ETag is known or `createOnly` | `App/LiveAPI.swift:40-51` | 30 s | every page change (page debounces 400 ms, `LiveAppWindow.swift:576`), editor saves, conversions, quit/close flush (`LiveAppWindow.swift:528-536`, `LiveEditor.swift:239-245`, `AppDelegate.swift:120-127` caps it at 3 s). 412 => fetch, 3-way merge, retry (≤ 5/6 rounds) |
| N15 | `PROPFIND Depth 0` (ETag + `W` permission) | `App/LiveAPI.swift:54-57` | 15 s | **every second per open Live window**; every 10th second while 404 |

## N16 — `SEARCH /remote.php/dav/` (find every `.live`)

`App/LiveAPI.swift` (`search`, `collect`, `searchBody`). DAV basicsearch over `/files/<userID>` depth infinity, `displayname LIKE %.live`,
props `fileid, getlastmodified, owner-id, owner-display-name, permissions, resourcetype`, **500 results per request,
page after page** (4.5.18: ordered by name, SearchDAV's `firstresult` as the offset, until a page comes back short or
brings nothing new, at most 200 pages; a server that refuses the paged request gets the old single request; a page
that fails fails the whole search, and the list shown stays the last good one). Before: the first 500 only. Header
`Content-Type: text/xml; charset=utf-8`, timeout 30 s, expects 207. Triggers: app launch
(`App/AppDelegate.swift:61`), **every time the menu opens** (`AppDelegate.swift:481`), after a conversion
(`LiveEditor.swift:111`, `LiveDocsView.swift:135`), Live Docs window. Only one at a time (`LiveDocsView.swift:22-24`).

## N17 — OCS sharing API

Base `https://<host>/ocs/v2.php/apps/files_sharing/api/v1` (`App/Sharing.swift:39`), every call adds `format=json`,
headers `OCS-APIRequest: true`, `Accept: application/json`, Basic auth; forms are
`application/x-www-form-urlencoded` (`Sharing.swift:44-67`). Session timeout 15 s, no retry. 401 => `unauthorized`;
an OCS `statuscode` outside 100/200-299 => error text shown in the window.

| Method + path | Code | Trigger |
|---|---|---|
| `GET /shares?path=<p>&reshares=true` | `Sharing.swift:84-87` | share window opens, after every change |
| `GET /sharees?search=<q>&itemType=file|folder&perPage=20` | `Sharing.swift:89-104` | typing ≥ 2 chars, 300 ms debounce (`Sharing.swift:189-202`) |
| `POST /shares` form `path, shareType, permissions[, shareWith, password, expireDate]` | `Sharing.swift:106-116` | add person/group/email (read-only, perms 1), create public link (perms 1) |
| `PUT /shares/<id>` form `permissions` | `Sharing.swift:118-120` | can edit toggle (3 file, 15 folder) |
| `PUT /shares/<id>` form `password` or `expireDate` (`""` removes) | `Sharing.swift:123-125` | link options |
| `DELETE /shares/<id>` | `Sharing.swift:127-129` | remove |

Triggered by Finder "Share…" (`Extension/FileProviderExtension.swift:223-234` -> `shareRequest` -> app) and CLI
`--shares` (`App/CLI.swift:97-116`).

## N18 — DNS over HTTPS (`1.1.1.1`)

`ServerAddress.refreshFromPublicDNS` `Shared/Config.swift:188-198`: `GET https://1.1.1.1/dns-query?name=cloud.bisencloud.com&type=A`,
`Accept: application/dns-json`, timeout 5 s, `URLSession.shared` (not the WebDAV session, not proxied). Stores the
first A record in defaults `serverIP`. App only, from `Reachability.check` when the system lookup fails
(`App/Reachability.swift:26`) — i.e. on every reachability check while DNS is broken.

## N19 — System name lookup

`ServerAddress.systemAddresses` `Shared/Config.swift:165-185` (`getaddrinfo(host, "443", AF_INET)`, honours
`/etc/hosts`). Cached 20 s; after that the old answer is served while a background lookup refreshes
(`Config.swift:135-156`); `forget()` on network change (`App/Reachability.swift:15`, `Extension/SyncEngine.swift:331`).
Callers: `WebDAV.routeAroundBrokenDNS` (app reachability check, every CLI run `App/CLI.swift:35`), relay CONNECT
(`App/Relay.swift:115-121`), extension `checkLocalNetwork` (`SyncEngine.swift:332`), CLI `--status`.
Simulated failure: defaults `testNoDNS` (`CLI --test-no-dns on`).

## N20 — Local Network probe (TCP to host:443)

`LocalNetwork.isBlocked` `Shared/Config.swift:251-290`: `NWConnection(host, 443, tcp)`, 3 s; "blocked" if the path
reports `localNetworkDenied` (or ENETDOWN on a satisfied path). Extension only, from `checkLocalNetwork`
(`Extension/SyncEngine.swift:322-342`) at most every 30 s: at start, on `recheck`, on every request that could not
connect (`ServerHealth.onNoConnect`), and when the name lookup works again.

## N21 — Loopback relay (app) and the extension's proxy use of it

- Listener: `App/Relay.swift:27-50`, TCP on `127.0.0.1:<random port>`, `acceptLocalOnly`. Port and PID published in
  defaults `relayPort`, `relayPID`, then Darwin notification `relay`. On failure: cleared and retried after 5 s.
  Cleared at quit (`AppDelegate.swift:114-116`).
- Per connection (`Relay.swift:66-178`): reads the request head (≤ 8192 bytes). Accepts only
  `CONNECT <host>:443 HTTP/1.1` (case-insensitive) — anything else gets `403`. Connects to the host, or to
  `ServerAddress.fallback` (last DoH/system answer in `serverIP`, else the built-in `192.168.1.168`,
  `Config.swift:125, 162`) when the name doesn't resolve. `200 Connection Established` then byte pumping (256 KB reads)
  both ways; `502` if the server connection waits/fails. No idle timeout of its own.
- Users: the extension when macOS Local Network privacy blocks it or DNS fails (`SyncEngine.swift:345-362`); the app
  and CLI themselves when DNS fails (`WebDAV.routeAroundBrokenDNS`, `WebDAV.swift:112-115`).
- The extension checks the app is alive with `kill(pid, 0)` (`Config.swift:303-309`) and launches it if needed
  (`SyncEngine.swift:365-380`, ≤ once a minute).

## N22 — Browser opens (no request by the app itself)

- "Open in Browser": `https://<host>/f/<fileid>`, or `https://<host>/apps/files/?dir=<root>` for the root/unknown
  (`Extension/SyncEngine.swift:1519-1526`); opened by the extension if the app isn't running, else by the app via
  `openURL` (`FileProviderExtension.swift:213-222`, `App/AppDelegate.swift:826-830`).
- Share window "internal link" `https://<host>/f/<fileid>` copied to the clipboard (`App/Sharing.swift:165`).
- Live page links clicked by the user (`App/LiveAppWindow.swift:427, 505-511`).

## N23 — Live Doc pages (web view)

`App/LiveAppWindow.swift:76-95, 184-195`: the HTML from the server file runs in a `WKWebView` with a non-persistent
data store, `loadHTMLString(html, baseURL: nil)`. The page itself may load sub-resources and embedded frames from any
`http(s)` host (`LiveAppWindow.swift:424`); top-level navigation away is cancelled; downloads go to `~/Downloads`
(`LiveAppWindow.swift:439-461`). `LiveEditor` loads the bundled `live-editor.html` (`App/LiveEditor.swift:52-58`,
no external URLs in `App/Resources`).

## N24 — Updates (server folder)

`/Applications/Cloud Sync Application` (override: defaults `updateFolder`, `App/Updater.swift:17`): PROPFIND Depth 1
(N4), then GET of `CloudSync-<v>-manifest.json` and `CloudSync-<v>-mac.dmg` (N6) into `<container>/Updates`. Full
detail in [updater.md](updater.md).

## Not network but often mistaken for it

- XPC to `com.ibrahimbisen.cloudsync.updater` (launchd), see [updater.md](updater.md).
- `fileproviderd` calls, see [file-provider.md](file-provider.md).
- `NWPathMonitor` (`App/Reachability.swift:14-18`): no traffic, triggers N1.
