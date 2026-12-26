# Errors, retries, backoff and pacing

Layers, from the wire up:

1. `WebDAV` maps transport errors and HTTP statuses to `DAVError` and reports each outcome to a monitor.
2. Per-request retries (downloads, a few uploads, poll listings).
3. `TransferGate` (parallel transfers) and `ServerHealth` (holds + slow start) in the extension.
4. `SyncEngine.fpError` turns errors into File Provider errors; **macOS** owns the retry schedule of failed items.
5. The app's own loops (Reachability, DownloadPump, Live Docs) have their own retry rules.

## 1. Error mapping (`Shared/WebDAV.swift`)

### Transport errors (`map`, `mapAny`, `:225-240`)

| URLSession / CFNetwork | DAVError | Reported to monitor as |
|---|---|---|
| `URLError.cancelled` | `.cancelled` | nothing |
| `.timedOut` | `.busy("timed out")` | `noAnswer` |
| `.networkConnectionLost` | `.busy("connection lost")` | `noAnswer` |
| `.badServerResponse`, `.cannotParseResponse`, `.zeroByteResource`, `.httpTooManyRedirects`, `.resourceUnavailable`, decode errors (a broken HTTP/2 stream, a cut answer) | `.busy("bad answer (n)")` | `noAnswer` |
| certificate errors (`serverCertificate*`, `secureConnectionFailed`, client certificate) | `.unreachable("secure connection refused, certificate not trusted …")` (never bypassed) | `noConnect` |
| any other `URLError` (no network, refused, DNS…) | `.unreachable(text)` | `noConnect` |
| `kCFErrorDomainCFNetwork` (e.g. 310: proxy CONNECT failed) | `.busy("relay <code>")` | nothing (not a `URLError`; `noted` only sees `.busy` from `mapAny` → `noAnswer`) |

Note `DAVError.isUnreachable` is true for both `.unreachable` **and** `.busy` (`WebDAV.swift:30-32`), so
`SyncEngine.isOffline(error)` treats a busy server like an offline one in `listFolder` (serves the DB copy) and in
ZipPrefetch (zip "skipped", not "failed").

### HTTP statuses (`check`, `:242-256`)

| Status | DAVError | Typical meaning here |
|---|---|---|
| expected set | ok | 200/201/204/207 per call |
| 401 | `.unauthorized` | wrong app password; Keychain cache cleared (`:194, 354, 413`) |
| 403 | `.forbidden` | read-only share, server rule |
| 404 | `.notFound` | gone (verified by `status.php` before telling macOS) |
| 405 | `.alreadyExists` | MKCOL on an existing folder |
| 409 | `.conflict` | parent folder missing |
| 412 | `.preconditionFailed` | `If-Match` / `If-None-Match` failed, MOVE target exists |
| 423 | `.locked` | file locked on the server |
| 507 | `.insufficientStorage` | quota |
| 429, 502, 503, 504, 408, 520-524 | `.busy("HTTP n")` | overload; 408/520-524 = a proxy in front (Cloudflare) |
| 200 with `text/html` on PUT / DELETE | `.badResponse` | a proxy's login page, not the server |
| 3xx not followed (other host, http, a body) | `.http(n)` ("The server redirected the request") | |
| other | `.http(n)` | |

`isTransient` (`:36-38`): `unreachable`, `busy`, `unauthorized`, `cancelled`, `local` (trouble on this Mac: unreadable file, full disk, locked Keychain).

## 2. Per-request retries

| What | Code | Retries | Pauses | Condition |
|---|---|---|---|---|
| GET file (`download`) | `WebDAV.swift:324-344` | 3 | 2, 4, 8 s (at least the server's `Retry-After`; over 2 min: none) | `.busy` only (GET is idempotent). 64 MB or more, of a known version (`PartialDownload`): goes on where it broke off (`Range`, `If-Range` with a strong ETag; any other answer starts from zero), and each try that gets 16 MB further than ever starts the count again |
| PUT / chunked upload | `WebDAV.swift:377-390` | 3 | 2, 4, 8 s | only HTTP **429/503** (refused before work); never after 502/504/timeouts (the write may have landed) |
| One chunk of a chunked upload | `WebDAV.swift` (`uploadChunked`) | 3 | 2, 4, 8 s | `.busy` (timeout, dropped connection, 429/5xx); a chunk replaces itself, so only it is sent again. Before the final MOVE the file's size and date are compared with the start: changed = failed (`409`), chunks deleted |
| Chunked upload failure | `WebDAV.swift` (`sendParts`, `keepsParts`) | — | — | the parts stay when the upload broke off (busy, no connection, 401, 423, 5xx, cancel) and the next try within 20 h of the last part goes on after them (`UploadParts`, checked by SHA-256; one upload at a time per path, of app or extension: `UploadPartsStore.claim`, a file lock); else `DELETE` of the chunk folder. Rethrow |
| Poll PROPFIND (`pollFind`) | `SyncEngine.swift:679-691` | 3 | 3, 6, 12 s | `.busy` and server not offline; timeout 45 s each |
| Poll folder that still fails | `SyncEngine.swift:701-724` | next check | ≥ 10 s | `status.php` healthy → only that folder is left "dirty"; missing items wait (`deleteGone = false`) |
| Folder zip | `FolderZip.swift:649-690`, `ZipPrefetch.swift:338-348` | none | — | offline/busy/cancel → "skipped" (planned again ≥ 10 min later); other errors → folder marked `zipFailed` for **1 h** (per-file downloads meanwhile) |
| `freeConflictName` | `SyncEngine.swift` | up to 50 names | — | each one a stat; then `.http(409)`. A name taken by a file of the same size and modification second is the copy an earlier try made (answer lost): used, not uploaded again (no "(conflict … 2)", "… 3") |
| Live merge (`mergeLiveApp`) | `Extension/LocalEdits.swift:72-…` | 5 rounds | — | 412 → re-stat, re-merge |
| Live window save | `App/LiveAppWindow.swift` (`sync`) | 5 rounds | — | 412 → GET, 3-way merge. 403 → no more saves; changes the page holds stay in the window, which asks before it closes |
| Live editor save | `App/LiveSession.swift` (`save`) | 6 rounds | — | same. 404, 403 or a file that is no live doc → edits go to a new doc, the page becomes read only |
| Evict | `SyncEngine.swift:1495-1517` | 5 tries | 1.5 s | not for `unsyncedEdits`/`nonEvictable`; `nonEvictableChildren` → per child |
| Materialized pass page | `SyncEngine.swift:1742-1759` | 3 | 3, 10, 30 s | new enumerator each time; pass failure doubles the gap (60 → 900 s) |
| Uploader ("Upload to Cloud…") | `App/Uploader.swift` | one retry pass | — | failed jobs retried once at the end; remaining written to `upload-failures.txt`. A source folder that cannot be read counts as failed and is listed there too (not retried) |
| Updater, request to GitHub | `App/ReleaseSource.swift`, `ReleaseCheck` (`App/UpdateCore.swift`) | none in the same check | — | the next check (30 min) asks again; after 403/429 no request before the time GitHub gives (1 to 60 min) |

## 3. Pacing in the extension

### TransferGate (`Shared/TransferGate.swift`) — per process (app has its own for its uploads)
- Limit = `min(maxTransfers (1…20, default 20), ceiling)`; chunked uploads ≤ 3 at once.
- Overload (`.busy` or HTTP 429) → `ceiling` halved, at most once per 2 s burst (`:66-73`).
- Success → `ceiling + 1` once 10 s have passed since the last trouble, then every 5 s (`:83-91`).
- `restrict(to: 2)` after an outage (`ServerHealth.recovered`).
- Waiters poll every 150 ms; cancelled waiters leave.

### ServerHealth (`Extension/ServerHealth.swift`)
- **Strikes**: a request that could not connect = connect strike; timed out / dropped = silent strike; at most one
  strike per 4 s (`strikeGap`). Any HTTP answer clears them.
- **Offline** when 3 connect strikes or 5 strikes in total (`:78-92`) → `onOffline`: `reportedUnreachable()`,
  `ReachCache false`, Darwin `changed`. From then on `fpError` returns `serverUnreachable` (macOS parks all items).
- **Trouble** (408/429/502/503/504/520-530, any strike): hold new work 2, 4, 8, 16, 30 s, or as long as `Retry-After` says, at most 120 s (level +1 per round, −1 per 30 s calm),
  then **slow start** 2 req/s doubling every 10 s, free at 40/s (~43 s) (`trouble` `:113-126`, `SlowStart`
  `TransferGate.swift:106-123`). `admit()` waits for a turn (≤ 50 loops) before uploads/changes/downloads
  (`ensureReachable(pace: true)`); listings and polls are not paced.
- **Check** before work (`check` `:153-166`): no status call if an answer came < 30 s ago and no strikes; one shared
  probe otherwise, ≤ every 4 s (≤ every 5 s while offline). Probe = `GET /status.php`, 8 s.
- **Back**: the first HTTP answer while offline → `recovered()` (slow start, TransferGate 2) and `onBack` →
  `serverWorks()` which 5 s later calls `signalErrorResolved(.serverUnreachable)` + signals the working set
  (`SyncEngine.swift:279-296`).
- **Relay switch**: `forgive()` clears strikes (`:95-97`).

### UploadLoad (`ServerHealth.swift:190-224`)
Busy = ≥ 5 uploads/changes in flight or ≥ 10 started in 120 s. Effects: poll gap 90 s and 1 folder at a time; folder
zips wait up to 90 s; app's DownloadPump asks for 8 non-cached files instead of 40 for 120 s after the last stamp.

## 4. What macOS is told (`SyncEngine.fpError`, `:389-413`; `uploadError`, `:418-424`)

| Error | File Provider error | Kept in the menu as |
|---|---|---|
| busy / unreachable while not offline | `NSCocoaErrorDomain NSXPCConnectionReplyInvalid` ("The server is busy…") | upload/change: `waiting` op; download: removed |
| busy / unreachable while offline | `serverUnreachable` | `waiting` |
| `.unauthorized` (also locally, while `AuthBackoff` holds the login back after a 401) | `notAuthenticated` (+ defaults `authFailed`, Darwin `changed`) | `waiting` |
| `.forbidden` on create/modify | `cannotSynchronize` | removed (history entry with the error) |
| `.insufficientStorage` | `insufficientQuota` | `waiting` |
| `.cancelled` | `NSUserCancelledError` | removed |
| 404, or another item at the path | `notFound()`: busy (retried), and the item's folder is listed at the next check, which finds the new place or records the deletion; `noSuchItem` only for a blocked item. Until 4.5.19 `noSuchItem`: macOS removed its copy, with an edit sent in the same call | |
| 412 on a file delete | `rejectedDeletion` with the server item | |
| 403 / 423 on a delete (4.5.15) | `rejectedDeletion` with the server item (`refuse`) | not retried forever; a folder refused for unlisted items below gets them marked for listing at the next check |
| 400, 413, 414, 415, 422 on a create/change (`uploadError`, `DAVError.refusesForGood`) | `cannotSynchronize` | removed (history entry with the error); not sent again until the file changes. Before: generic error, "waiting" and retried for good |
| 412 on MOVE | `fileProviderErrorForCollision` with the existing item | |
| 409 on create/move | `notFound(parent)`: busy, the next check decides | |
| block list | `excludedFromSync` | dropped (no op, no history) |
| other `DAVError` | `NSXPCConnectionReplyInvalid` wrapping the text | `waiting` |

`Transfers.retryable` (`SyncEngine.swift:1622-1630`) decides `waiting` vs removed. Waiting ops older than 15 min are
pruned at the end of each check; failed downloads are never kept.

macOS's own retry: items failed with a generic error are retried by `fileproviderd` with its backoff; items failed
with `serverUnreachable`/`notAuthenticated`/`excludedFromSync` wait for `signalErrorResolved` of that code
(app: back online, Sync Now, sign-in, block list change; extension: `serverWorks`, relay switch).

## 5. Safety checks that turn into refusals (no retry loop)

| Check | Where | Outcome |
|---|---|---|
| File delete `If-Match` base ETag | `SyncEngine.swift:1351-1364` | 412 → refuse, server version re-downloaded |
| Folder delete tree check | `SyncEngine.swift:1366-1395` | unknown/changed item below, folder changed during walk, > 2000 folders, not the same folder → refuse (logged `deletion refused …`), server folder stays and comes back |
| Missing items | `SyncEngine.swift:839-877` | `status.php` must answer, each top missing item stat'ed; still there → restored |
| 404 on fetch/list/move | `SyncEngine.swift:427-434` | busy, the folder is listed again (`Store.relistFolder`) |
| Account root 404 | `SyncEngine.swift:536` | never "deleted": busy |

## 6. App-side loops

| Loop | Rule |
|---|---|
| Reachability (`App/Reachability.swift:35-48`) | online: every 60 s; a failure counts only if the next check (5 s later) fails too; offline: 5, 10, 20, 40, 60 s |
| Relay listener | failed → cleared, retry in 5 s (`Relay.swift:53`) |
| DownloadPump (`App/DownloadPump.swift`) | every 10 s while pinned files are missing; asked files re-asked after 600 s × backoff (doubling to 6×, i.e. 1 h) if nothing arrived; `noSuchItem` → re-ask in 60 s and request the parent folders; no file arriving → "reading mode" (opens files, 2 at a time, pause 300–600 s when macOS is slow) |
| Updater | busy → re-test every 2 min, then install without asking; version hold 24 h after an install try; health watch 20 s / 240 s / 1800 s |
| Sign-in | 401 → window again; unreachable → saved anyway |
| Live windows | 1 s HEAD; offline → status text, keeps trying each second; 404 → every 10 s |
| Sharing | no retry; error shown in the window |
| Keychain missing | re-read ≤ every 10 s |
