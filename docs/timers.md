# Timers and background loops

Everything that runs by itself, per process. "Gap" = minimum time between two runs.

## Menu-bar app (`App/`)

| # | Loop | Code | Interval | What it does | Talks to |
|---|---|---|---|---|---|
| T1 | `pollTick` | `AppDelegate.swift:80, 226-233` | every **60 s** | block list edited by hand? → `blocklistChanged`; `signalEnumerator(.workingSet)` (even when the app's own check says offline; the extension decides) (→ extension server check); `PendingWatcher.refresh` | fileproviderd |
| T2 | UI `tick` | `AppDelegate.swift:81, 265-269` | every **1 s**; refresh only if the menu is open, something transfers or the icon shows an arrow, else every 3rd tick (3 s) | `refresh()`: reopens DB if replaced, reachability re-check if the extension saw a failure < 10 s ago, speed from `meta` byte counters (EMA 0.3/0.7), status icon/tooltip, `transferSummary` (→ `PinnedBacklog`, `DownloadPump.tick`) | DB, maybe N1 |
| T3 | Frozen cleanup | `AppDelegate.swift:82-84, 201-224` | first after **60 s**, then every **600 s**; only when reachable | `FrozenCleanup.run`: walks the CloudStorage folder (blocked subtrees), `status.php` (4 s) + ≤ 500 stats (in turn when there are more, `FrozenCleanup.pick`), forgets frozen items gone from Mac and server, `frozen_gone`, ghost tombstones; then `signalEnumerator` | files, server, DB |
| T4 | `refreshSoon` | `AppDelegate.swift:274-278` | 0.25 s after a Darwin `changed` (coalesced) | `refresh()` | DB |
| T5 | Reachability | `App/Reachability.swift:13-48` | network change; then **60 s** while online; **5, 10, 20, 40, 60 s** while failing | `routeAroundBrokenDNS`, DoH if lookup fails, `GET /status.php` 8 s; 2 failures in a row → offline; flip → `onChange` (back online: `signalErrorResolved(.serverUnreachable)` + signal) | N1, N18, N19 |
| T6 | Relay listener retry | `App/Relay.swift:53` | 5 s after a listener failure | listen again on a new port | — |
| T7 | Updater first check | `App/Updater.swift:53` | **30 s** after launch | `check(manual: false)`; a newer valid update is installed at once, no question | N4, N6 |
| T8 | Updater timer | `App/Updater.swift:54-56` | every **30 min** | same | N4, N6 |
| T9 | Updater idle wait | `App/Updater.swift` (`waitForIdle`) | every **2 min** while an update waits for idle | install once nothing transfers | — |
| T10 | Post-update health | `App/Updater.swift:326-353` | every **20 s**, decides at 240 s, gives up at 1800 s | restart fileproviderd via the helper once per version | XPC |
| T11 | DownloadPump | `App/DownloadPump.swift:78-93` (called from T2) | gap **10 s** while pinned files are missing or the cache holds pinned files; forced when the backlog just reached 0 | `requestDownloadForItem` (≤ 400 cached + ≤ 40 others, 16 in parallel, waits ≤ 30 s for answers), parent folders for `noSuchItem`, zip-cache sweep (≥ 60 s apart), reading mode; nothing asked or opened below 1 GB free disk | fileproviderd, ZipCache, DB |
| T12 | PinnedReader | `App/DownloadPump.swift:273-…` | inside T11 while in reading mode | opens ≤ 2 files at a time (batch 40, 2 non-cached), reads 1 byte; a read slower than 30 s + (file size / 5 MB/s) pauses 300→600 s | CloudStorage files |
| T13 | PinnedBacklog recount | `AppDelegate.swift:342-346`, `App/TransferMeter.swift` | max age 3 s while pinned files are missing, 15 s while downloading, else 30 s; skipped if `meta.seq` unchanged | recursive SQL over pinned folders | DB |
| T14 | Settings → General | `App/PreferencesView.swift:17` | every **2 s** while the window is open | re-reads relay/Local Network state for display | defaults |
| T15 | Share window search | `App/Sharing.swift:189-202` | 300 ms debounce while typing (≥ 2 chars) | `GET /sharees` | N17 |
| T16 | Share "Copied" label | `App/Sharing.swift:262-265` | 1.5 s | UI only | — |
| T17 | Live Doc window | `App/LiveAppWindow.swift:306-333` | every **1 s** per open window (404: every 10 s) | `PROPFIND Depth 0`; new ETag → GET + merge; local changes → PUT | N13–N15 |
| T18 | Live Doc page debounce | `App/LiveAppWindow.swift:577` (page JS) | 400 ms after the last change | posts storage → save | N14 |
| T19 | Live editor | `App/LiveEditor.swift:135-160` | every **1 s** while open (stops on 404) | same as T17 for the HTML editor | N13–N15 |
| T20 | Open uploads batch | `AppDelegate.swift:1130-1134` | 1 s after the last opened file | start "Upload to Cloud" | — |
| T21 | Block list refresh | `AppDelegate.swift:1016` | 3 s after a change | `refresh()` | — |
| T22 | Open Folder | `AppDelegate.swift:818` | 5 s | second activation of Finder | — |
| T23 | Quit flush cap | `AppDelegate.swift:120-127` | ≤ 3 s at quit | Live Doc saves | N14 |
| T24 | Live Docs list | `AppDelegate.swift:61, 481` | at launch and **every menu open** | `SEARCH` for `.live` files | N16 |
| T25 | `PendingWatcher` | `AppDelegate.swift:1255-1264` | with T1, menu open, Sync Now | `enumeratorForPendingItems` (≤ 500 names) | fileproviderd |

## File Provider extension (`Extension/`)

The process lives only while macOS keeps it (stopped after seconds of idleness, restarted on demand), so most "timers"
are gaps measured against shared defaults rather than repeating timers.

| # | Loop | Code | Interval / gap | What it does |
|---|---|---|---|---|
| E1 | Server check (`pollSoon` → `runPoll`) | `SyncEngine.swift:653-800` | on each working-set `enumerateChanges` (app signals every 60 s); gap **10 s** (90 s while uploads busy, 60 s while other transfers run), measured from `lastPoll`, not for Sync Now (`PollGate`, `Shared/Config.swift`); immediately again while never-listed folders remain | root PROPFIND, changed folders 3 at a time, missing items, ≤ 25 unlisted folders, expire keeps, prune ops, `lastPoll`, Darwin `changed`; hands partial results to macOS every 30 s |
| E2 | Working-set answer wait | `Enumerators.swift:119-140`, `SyncEngine.swift:732-740` | ≤ **12 s** (0 while transferring) | waits for E1, then answers; re-signals if E1 still runs |
| E3 | Transfers flush | `SyncEngine.swift:1557-1572, 1632-1656` | every **1 s** while a transfer with progress runs | byte counters + `ops.done` in one transaction, Darwin `changed` if bytes moved |
| E4 | Handed-over flush | `SyncEngine.swift:157-214` | **4 s** after the first download hand-over | re-reports folders above (badges), signals, Darwin `changed` |
| E5 | MaterializedSync | `SyncEngine.swift:1683-1771` | on start and every `materializedItemsDidChange`; gap **60 s** (doubles to 900 s after failures), across processes; page retries 3/10/30 s | mirrors macOS's downloaded set into `items.materialized` and `hashes.onmac` |
| E6 | `serverWorks` | `SyncEngine.swift:279-296` | **5 s** after the first answer following an "unreachable" | `signalErrorResolved(.serverUnreachable)`, signal working set |
| E7 | Local Network / DNS check | `SyncEngine.swift:322-342` | gap **30 s**; at start, on `recheck`, on every no-connect, when the name works again | `NWConnection` probe 3 s, sets relay proxy |
| E8 | App launch for relay | `SyncEngine.swift:365-380` | ≤ once a **minute** | `openApplication` |
| E9 | ServerHealth hold / slow start | `ServerHealth.swift:113-149` | holds 2–30 s, ramp ~43 s | paces new work |
| E10 | ServerHealth probe | `ServerHealth.swift:153-180` | ≤ every 4 s (5 s offline), only when in doubt (> 30 s since an answer) | `GET /status.php` 8 s |
| E11 | UploadLoad stamp | `ServerHealth.swift:212-223` | ≤ every 10 s while busy | defaults `uploadsBusyAt` |
| E12 | TransferGate growth | `TransferGate.swift:83-91` | +1 after 10 s calm, then every 5 s | |
| E13 | TransferGate wait | `TransferGate.swift:33-36` | 150 ms polling | |
| E14 | Zip planning wait | `ZipPrefetch.swift:86-89` | 200 ms × ≤ 150 (30 s) | a fetch waits for planning |
| E15 | Zip wait | `ZipPrefetch.swift:96-100` | 200 ms polling, ≤ **15 min** | a fetch waits for its zip |
| E16 | Zip uploads-first | `ZipPrefetch.swift:261-265` | 5 s polling, ≤ **90 s** | zip waits for an upload pause |
| E17 | Zip cache room | `ZipPrefetch.swift:267-273` | 2 s × ≤ 30 | waits for ≤ 4 GB in the cache |
| E18 | Zip housekeeping | `ZipPrefetch.swift:352-360` | ≤ every **5 min**, on a fetch | `ZipCache.purge` |
| E19 | Zip progress | `FolderZip.swift:673-686` | **0.5 s** | copies bytes received into the progress |
| E20 | Download retry pauses | `WebDAV.swift:333-344` | 2, 4, 8 s | |
| E21 | Poll listing retry | `SyncEngine.swift:679-691` | 3, 6, 12 s | |
| E22 | Evict retry | `SyncEngine.swift:1495-1517` | 1.5 s × ≤ 5 | |
| E23 | Tombstone prune | `Store.swift:557-562` via `SyncEngine.init` | each process start | tombstones > 30 days |
| E24 | Ops prune | `SyncEngine.swift:789` | end of each check | waiting ops > 15 min, waiting downloads |

## Updater helper (`Updater/main.swift`)

| # | Loop | Interval |
|---|---|---|
| U1 | Finisher waits for the app to exit | 200 ms polling, ≤ 90 s, then SIGTERM and ≤ 15 s |
| U2 | After `killall fileproviderd` | 3 s before `open` |
| U3 | launchd | starts the helper on the first XPC message; ends it when idle / when the app quits |

## Outside the app

| # | Loop | Interval |
|---|---|---|
| X1 | Release fetcher LaunchAgent `com.ibrahimbisen.cloudsync.fetcher` | every **600 s** + at login (`tools/install-fetcher.sh:41-42`) |
| X2 | CI | on push to `main`, on `v*` tags, manual |

Linux and Windows loops: see [linux.md](linux.md#timers) and [windows.md](windows.md#timers).

## How the app's 60 s tick becomes server traffic

```mermaid
sequenceDiagram
    participant App as App (T1 every 60 s)
    participant FPD as fileproviderd
    participant Ext as Extension
    participant S as Nextcloud
    App->>FPD: signalEnumerator(.workingSet)
    FPD->>Ext: WorkingSetEnumerator.enumerateChanges(anchor)
    Ext->>Ext: pollSoon() (skip if < 10/60/90 s since lastPoll)
    Ext->>S: PROPFIND Depth 0 (root, 45 s)
    alt root ETag changed somewhere below
        loop dirty folders, 3 at a time (1 while uploading)
            Ext->>S: PROPFIND Depth 1
        end
    end
    Ext-->>FPD: changes page (≤ 200) within 12 s
    Ext->>FPD: signalEnumerator again if more / still running
```
