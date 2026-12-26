# Main flows, end to end

Participants used below: **User/Finder**, **FPD** (`fileproviderd`), **Ext** (File Provider extension), **DB**
(shared SQLite), **App** (menu-bar app), **S** (Nextcloud at `cloud.bisencloud.com`), **H** (updater helper).
File:line references point at the code that does each step.

- [Upload of a new file](#upload-of-a-new-file)
- [Upload: edit of an existing file](#upload-edit-of-an-existing-file)
- [Download on demand](#download-on-demand)
- [Download of pinned folders ("Always Keep on This Mac")](#download-of-pinned-folders)
- [Folder zip prefetch](#folder-zip-prefetch)
- [Server change check (poll)](#server-change-check-poll)
- [Local delete of a file](#local-delete-of-a-file)
- [Folder delete with safety checks](#folder-delete-with-safety-checks)
- [Conflict copy](#conflict-copy)
- [Re-import](#re-import)
- [Rename / move](#rename--move)
- [Keep Only in Cloud / timed keep](#keep-only-in-cloud--timed-keep)
- [Server unreachable and back](#server-unreachable-and-back)
- [Local Network blocked / DNS broken: relay](#local-network-blocked--dns-broken-relay)
- [Sign-in and account switch](#sign-in-and-account-switch)
- [Upload to Cloud (USB)](#upload-to-cloud-usb)
- [Share](#share)
- [Live Docs](#live-docs)
- [Updater](#updater)

## Upload of a new file

```mermaid
sequenceDiagram
    participant U as User/Finder
    participant FPD as fileproviderd
    participant Ext as Extension
    participant DB
    participant S as Nextcloud
    U->>FPD: save new file in CloudStorage
    FPD->>Ext: createItem(template, contents URL)
    Ext->>Ext: isExcluded? (block list / symlink / .part, .filepart, backslash names) → excludedFromSync, row in skipped
    Ext->>DB: ops "create:<id>" active, Darwin changed
    Ext->>Ext: ensureReachable(pace): ServerHealth.admit + check (status.php only if in doubt)
    alt size < 64 MB
        Ext->>S: PUT file, If-None-Match: *, X-OC-Mtime, OC-Total-Length (TransferGate slot)
    else ≥ 64 MB
        Ext->>S: PROPFIND Depth 0 (name free?)
        Ext->>S: MKCOL uploads/<user>/cloudsync-<uuid> + PUT 16 MB chunks + MOVE .file (Overwrite F, 3600 s)
    end
    alt 201/204
        S-->>Ext: OC-ETag, OC-FileId
        Ext->>DB: items row from the answer (no PROPFIND), hashes (onmac 1)
        Ext-->>FPD: item (fetch again if the server version differs)
    else 412 name taken
        Note over Ext: see "Conflict copy" / "Re-import"
    else 409
        Ext-->>FPD: busy, the next check looks for the parent folder
    else 403
        Ext-->>FPD: cannotSynchronize
    else busy / timeout
        Ext-->>FPD: retryable error (op stays "waiting")
    end
    Ext->>DB: ops removed, history row, files_up+1
```

Code: `FileProviderExtension.swift:76-103`, `SyncEngine.create` `:939-1040`, `storeUploaded` `:1046-1061`,
`WebDAV.uploadSent` `:377-426`, chunked `:428-473`. A new **folder** is `MKCOL` then one `PROPFIND Depth 0`
(`:954-974`); 405 = exists → merged, listed at the next check.

## Upload: edit of an existing file

```mermaid
flowchart TD
    A[modifyItem: contents changed] --> B{only local fields?}
    B -- yes --> Z[answer at once, nothing sent]
    B -- no --> T{parent = Trash?}
    T -- yes --> DEL[deleteOnServer recursive: see delete flows]
    T -- no --> BL{blocked old or new path?}
    BL -- yes --> EX[excludedFromSync, stays local]
    BL -- no --> MV{name/parent changed?}
    MV -- yes --> MOVE[MOVE Overwrite F; 412 → collision]
    MV -- no --> C
    MOVE --> C{contents changed?}
    C -- no --> DONE[return item]
    C -- yes --> H[hash local file if a known version has the same size]
    H --> SAME{hash = base version's or newest known?}
    SAME -- yes --> NOUP[no upload; PROPFIND; fetch if server moved on]
    SAME -- no --> LIVE{app-mode .live and data not trusted?}
    LIVE -- yes --> MERGE[mergeLiveApp: stat, GET, page code + server data, PUT If-Match, ≤5 rounds]
    LIVE -- no --> PUT[PUT If-Match = base ETag]
    PUT -- 2xx --> REC[PROPFIND, hashes onmac 1, fetch if a newer save followed]
    PUT -- 412 --> K{.live merge possible?}
    K -- yes --> MERGE
    K -- no --> KB[keep both: conflict copy]
```

Code: `SyncEngine.modify` `:1132-1297`; base ETag `:1200-1202`; unchanged check `:1207-1228`; keep both
`:1238-1251`; merge `Extension/LocalEdits.swift:72-…`.

## Download on demand

```mermaid
sequenceDiagram
    participant U as User/App opening a file
    participant FPD as fileproviderd
    participant Ext as Extension
    participant Z as ZipPrefetch / ZipCache
    participant S as Nextcloud
    U->>FPD: open cloud-only file
    FPD->>Ext: fetchContents(id)
    Ext->>Ext: ops "download:<id>" active
    Ext->>Z: content(id): cached? planned? burst of ≥10 requests in 10 s → plan zip of their common folder
    alt in a zip (cached or queued)
        Z-->>Ext: wait ≤ 30 s planning, ≤ 15 min for the zip; rename file out of ZipCache
    else not zipped
        Ext->>Ext: ensureReachable(pace)
        Ext->>S: GET file (TransferGate slot; retries 2/4/8 s on busy)
        alt 404
            Ext->>S: GET /status.php (8 s)
            Ext-->>FPD: busy (folder listed at the next check) or unreachable
        end
    end
    Ext->>Ext: SHA-256 → hashes (onmac 0)
    Ext-->>FPD: temp URL + item
    Ext->>Ext: handedOver: items.materialized = 1 now; folders re-reported within 4 s
```

Code: `FileProviderExtension.swift:44-74`, `SyncEngine.fetchFromZip` `:1437-1443`, `fetch` `:1445-1466`,
`handedOver` `:163-214`, `ZipPrefetch.content` `ZipPrefetch.swift:75-102`.

## Download of pinned folders

```mermaid
sequenceDiagram
    participant U as User
    participant FPD as fileproviderd
    participant Ext as Extension
    participant App
    participant DB
    U->>FPD: Finder action "Always Keep on This Mac"
    FPD->>Ext: performAction(pin, ids)
    Ext->>DB: items.pinned = 1, lazy = 0, subtree re-reported (contentPolicy downloadEagerly…)
    Ext->>Ext: zip.pinned(ids): plan folder zips now
    Ext->>FPD: signalEnumerator(.workingSet)
    FPD->>Ext: fetchContents for a few files at a time (macOS's own pace)
    loop App refresh (≥ every 10 s while files are missing)
        App->>DB: PinnedBacklog: pinnedCounts / pinnedMissing
        App->>FPD: requestDownloadForItem (≤ 400 cached + ≤ 40 other, 8 while uploads busy)
        alt noSuchItem
            App->>FPD: requestDownloadForItem(parent folders) → macOS lists them
        end
        alt nothing arrives for 600 s × backoff
            App->>App: reading mode: open + read 1 byte, 2 at a time
        end
        App->>App: sweep ZipCache (≥ 60 s)
    end
    Ext->>DB: MaterializedSync / handedOver mark files on the Mac
    App->>App: menu "N of M files done", stalled after 15 s → "Waiting for macOS…"
```

Code: `FileProviderExtension.swift:189-197`, `Store.setKeep` `:705-724`, `App/DownloadPump.swift`,
`AppDelegate.transferSummary` `:327-366`.

## Folder zip prefetch

```mermaid
flowchart TD
    P[plan top folder: pinned or a request burst] --> R{planned < 10 min ago? planning? blocked? root?}
    R -- yes --> X[skip]
    R -- no --> PL[ZipPlanner: folders with ≥ 20 wanted files, ≤ 2 GB per zip, loose files via ?files=, failed in last hour skipped]
    PL --> Q[queue jobs, one worker]
    Q --> UP{uploads busy?}
    UP -- yes --> W[wait ≤ 90 s for a pause]
    UP -- no --> CACHE
    W --> CACHE{cache + zip ≤ 4 GB? wait ≤ 60 s}
    CACHE -- no --> SK[skipped: per-file downloads]
    CACHE -- yes --> DISK{free ≥ 2×zip + 2 GB? folder listing current?}
    DISK -- no --> SK
    DISK -- yes --> S1[PROPFIND Depth 0: same id + ETag as DB?]
    S1 -- changed --> SK
    S1 -- same --> GZ[GET folder Accept: application/zip, 120 s idle timeout]
    GZ --> S2[PROPFIND Depth 0 again: ETag unchanged?]
    S2 -- changed --> F[failed: zipFailed 1 h]
    S2 -- same --> EXT[extract: CRC, size, blocked names left out, SHA-256 per file]
    EXT --> COMMIT[rename .partial → batch, manifest.json]
    COMMIT --> SERVE[fetchContents takes files by rename]
    GZ -- error --> F2{offline/busy/cancel?}
    F2 -- yes --> SK
    F2 -- no --> F
```

Code: `Extension/ZipPrefetch.swift:145-349`, `Shared/FolderZip.swift:211-378` (planner), `:646-690` (request).

## Server change check (poll)

```mermaid
sequenceDiagram
    participant App
    participant FPD as fileproviderd
    participant Ext as Extension
    participant DB
    participant S as Nextcloud
    App->>FPD: signalEnumerator(.workingSet) (every 60 s, also while the app thinks offline; Sync Now writes defaults syncNowAt first)
    FPD->>Ext: WorkingSetEnumerator.enumerateChanges(anchor)
    Ext->>Ext: pollSoon: skip if running or lastPoll < 10 s (90 s uploading, 60 s transferring), except Sync Now (syncNowAt newer than the last check); Sync Now during a check queues one more
    Ext->>Ext: ensureReachable (no pacing)
    Ext->>DB: block list changed? → relist unblocked folders
    Ext->>S: PROPFIND Depth 0 root (45 s, retries 3/6/12 s)
    loop dirtyFolders (listed_etag ≠ etag), 3 at a time (1 while uploads busy)
        Ext->>S: PROPFIND Depth 1 (45 s + retries)
        Ext->>DB: apply: upsert children, new seq for visible changes, vanished → missing, listed_etag = etag
        Note over Ext: every 30 s: signal working set with what's found so far
    end
    alt items missing
        Ext->>S: GET /status.php (8 s) – no answer → missing items wait
        loop each top missing item
            Ext->>S: PROPFIND Depth 0 at old path: same file id → restoreMissing
        end
        Ext->>DB: if every changed folder was listed: deleteSubtree + tombstones for the rest (blocked ones kept)
    end
    opt offline names on
        Ext->>S: ≤ 25 never-listed folders, PROPFIND Depth 1
    end
    Ext->>DB: expire timed keeps (evict), prune ops, lastPoll
    Ext->>App: Darwin changed
    Ext-->>FPD: changes page ≤ 200 (within 12 s), more pages on request
    FPD->>Ext: item(for:) / fetchContents for what changed (pinned) …
```

ETags propagate up in Nextcloud, so only folders on the path to a change are listed. Code: `SyncEngine.swift:623-877`.

## Local delete of a file

```mermaid
sequenceDiagram
    participant U as User
    participant FPD as fileproviderd
    participant Ext as Extension
    participant S as Nextcloud
    U->>FPD: delete file (or move to Trash)
    alt deleted
        FPD->>Ext: deleteItem(id, baseVersion)
    else moved to Trash
        FPD->>Ext: modifyItem(parent = .trashContainer) → deleteOnServer(recursive)
    end
    Ext->>Ext: unknown id → done; blocked → forget locally, server copy kept
    Ext->>S: DELETE file, If-Match: "<base version ETag>" (recorded ETag if before first sync)
    alt 204 / 404
        Ext->>Ext: deleteSubtree + tombstone (seq)
        Ext-->>FPD: success
    else 412 (changed on server since)
        Ext->>S: PROPFIND Depth 0
        Ext-->>FPD: rejectedDeletion(server item) → macOS restores the server version
    end
```

Code: `SyncEngine.delete` `:1301-1305`, `deleteOnServer` `:1309-1364`, `Store.expectedETag` `:767-771`. Nextcloud
moves the file to its own trash bin.

## Folder delete with safety checks

```mermaid
flowchart TD
    D[deleteItem folder / folder moved to Trash] --> U{known? blocked?}
    U -- unknown --> OK0[success, nothing sent]
    U -- blocked --> FG[forget locally, server kept]
    U -- known --> RC{options.recursive?}
    RC -- no --> L1[PROPFIND Depth 1: more than itself?]
    L1 -- yes --> NE[directoryNotEmpty]
    L1 -- 404 --> FIN[finishDelete: tombstones]
    L1 -- empty --> DELETE
    RC -- yes --> TREE[folderTree: PROPFIND Depth infinity, 300 s]
    TREE -- really recursed --> CHK
    TREE -- one level only / error --> LV[listByLevels: Depth 1 per folder, each sub-folder ETag must match, ≤ 2000 folders]
    LV -- nil --> REF[refuse: changed while listed or too big]
    LV --> CHK
    TREE -- 404 --> FIN
    TREE -- busy/unreachable/auth --> ERR[throw: macOS retries]
    CHK{folder id in the tree?} -- no --> REF2[refuse: not the same folder]
    CHK -- yes --> UB{Store.unknownBelow}
    UB -- item unknown/changed/moved in --> REF3[refuse with its path]
    UB -- item known but not handed to macOS yet: unseen --> REF3
    UB -- all known as they are and shown --> LAST{PROPFIND folder: same id and ETag as before the listing?}
    LAST -- no, 3 times --> REF
    LAST -- yes --> DELETE[DELETE folder, no If-Match]
    DELETE -- 204/404 --> FIN
    DELETE -- 412 --> REF4[refuse]
    REF & REF2 & REF3 & REF4 --> RS[refuse: PROPFIND folder, return server item → rejectedDeletion; folder comes back]
```

Code: `SyncEngine.deleteOnServer` `:1309-1396`, `folderTree` `:1408-1421`, `Store.unknownBelow` `:806-836`,
`listingRecursed` `:842-850`, `listByLevels` `:857-877`. Logged as `deletion refused, folder kept (<why>)`.
A never-listed folder or sub-folder is no exception since 4.5.15: what the server has in it must be known here.
Since 4.5.18 "known" is not enough: an item a server check recorded a moment ago (another device's new file, a file's
new version, an item moved in) carries `items.unseen` until an enumeration answer handed it to macOS
(`Store.markShown`). While it does, the deletion is refused, the unseen items get a new `seq`
(`Store.resendUnseen`) and the working set is signalled, so the next try goes through. Before, the usual order after
the Mac was offline (the check first, then the deletions that waited) deleted such items with the folder.
A blocked item in it on the server refuses the deletion too (`Store.blockedBelow`; not `.DS_Store`, `._*`,
`Thumbs.db`, `desktop.ini` or `Icon\r`, which go with the folder: `Store.withoutJunk`), and one moved out of it here whose MOVE is
not on the server yet holds it back (`Store.movingOut`), unless macOS has it back in the folder (`Store.moveAnswer`).
The decision is `Store.mayDelete`; a refusal is told in the menu and in Settings → History, with the item that is in the way.
Weak spots: see [risks.md](risks.md) R2.

## The server lost much at once

`resolveMissing` looks at all missing items together (`RemovalCheck.decide`): an empty server, a folder with more than 500
items that is gone or empty, or more than a tenth of all items (at least 500, at most 5,000) in 24 hours is held. The items
stay, macOS is still told of them, and the settings window asks under "Needs attention" (`App/WindowState.swift`). The
menu row "Review … Items Removed Online…" (`App/HeldRemovals.swift`) is there only while the old menu stands alone, so
nobody is asked twice.
`Store.approveRemovals(token:)` is for exactly the list shown; the next check then removes it.

An edited file that is not at its path is searched for by file ID once (`findAgain`, SEARCH): found, the edit goes to its new
place, else it goes up as new. A known ID with another name, size and date is another item (`Store.isAnother`).

## Conflict copy

```mermaid
flowchart TD
    A[PUT with If-None-Match or If-Match gets 412] --> W{where}
    W -- createItem --> C1{same size and second, and same content?}
    C1 -- yes --> AT[already there: mark on Mac, no upload]
    C1 -- no --> RI{re-import edit? see Re-import}
    RI -- handled --> END
    RI -- no --> SZ{same size and mayAlreadyExist and ≤ 64 MB?}
    SZ -- yes --> CMP[GET server copy, compare SHA-256]
    CMP -- same --> AT
    CMP -- different --> CN
    SZ -- no --> CN[freeConflictName: stat 'name (conflict YYYY-MM-DD[ n]).ext', n ≤ 50]
    W -- modifyItem --> LV{.live merge possible?}
    LV -- yes --> MERGE[merge, no copy]
    LV -- no --> KB[PROPFIND server item]
    KB --> CN
    CN --> TAKEN{that name already holds this file: same size, second and content?}
    TAKEN -- yes --> REC
    TAKEN -- no --> PUTC[PUT copy with If-None-Match: *]
    PUTC --> REC[PROPFIND copy, hashes; signal working set]
    REC --> RET[macOS gets: create → the copy as the item; modify → the server item + fetch, the copy appears as a new item]
```

Names: `conflictName` (`Shared/Config.swift`, the name is cut so the copy stays within Nextcloud's 250 bytes), e.g. `Report (conflict 2026-12-15).pdf`, `a (conflict 2026-12-15).tar.gz` (4.5.18: a known double extension stays whole, on all three clients),
`Report (conflict 2026-12-15 2).pdf`. Uploader (USB) uses the same names with n ≤ 20 but treats **same size** as the
same file (`App/Uploader.swift`): since 4.5.15 only with the same size **and** modification second (`Store.alreadyUploaded`). A modify whose 412 comes from its own lost answer and whose file is over 64 MB (no content comparison) is adopted by the same size-and-second rule when this Mac noted that it sent it there (table `sent`; smaller ones are compared by content), and a modify whose PUT landed but whose record could not be read is kept from the PUT's answer (`storeAfterEdit`).

## Re-import

When macOS loses its records (rebuilt database, domain re-added) it offers every local file again as
`createItem(.mayAlreadyExist)`.

```mermaid
flowchart TD
    A[createItem mayAlreadyExist → PUT If-None-Match: * → 412] --> S[PROPFIND existing server item]
    S --> M{same size and mtime second?}
    M -- yes --> SAME[already there]
    M -- no --> H{content hashes known for this id?}
    H -- no --> CMP
    H -- yes --> R{Store.reimportMatch local hash vs server ETag}
    R -- same --> SAME
    R -- stale: an older version this Mac had --> TAKE[take server version, fetch]
    R -- edit: server version was on this Mac onmac=1 --> PUT[PUT If-Match server ETag; .live: only if data block matches]
    PUT -- 412 --> CMP
    R -- unknown --> CMP{same size and ≤ 64 MB?}
    CMP -- bytes equal --> SAME
    CMP -- else --> KEEP[conflict copy: keep both]
```

Code: `SyncEngine.create` `:986-1021`, `reimportEdit` `:1067-1109`, `sameAsServer` `:1113-1129`,
`Store.reimportMatch` `:782-786`.

## Rename / move

`modifyItem` with `.filename`/`.parentItemIdentifier` → `MOVE <old> Destination: <new>, Overwrite: F`
(`SyncEngine.swift:1176-1194`). 412 → collision with the existing item (macOS renames); 404 → `notFound` check;
409 → `notFound` for the new parent. Before the MOVE a PROPFIND makes sure that the old path has this very item (file ID). MOVE carries `If-Match` for a file. A rename the server refuses for good
(`Store.refusesRename`) is undone here. Moving into a blocked name makes the item local-only: nothing is sent, and the
`deleteItem` that macOS sends then only forgets it (`leaveOnServer`, table `left_there`); the server's copy comes back under its name. Moving to Trash = delete.

## Keep Only in Cloud / timed keep

```mermaid
sequenceDiagram
    participant U as User
    participant FPD as fileproviderd
    participant Ext as Extension
    participant App
    U->>FPD: "Keep Only in Cloud"
    FPD->>Ext: performAction(cloudonly)
    Ext->>Ext: pinned = 0, lazy = 1, keeps row removed
    Ext->>FPD: signalEnumerator; evictItem per id (5 tries 1.5 s; per child if non-evictable children)
    U->>FPD: "Keep on This Mac for…"
    FPD->>Ext: performAction(keepFor)
    Ext->>App: defaults keepRequest + Darwin keep (or cloudsync://keep)
    App->>U: "how many days?" (1…3650, default 7)
    App->>App: setKeep(pinned, until), history, signalEnumerator
    Note over Ext: end of each server check: expired keeps → unpin + evict; keeps row and history "expired" only after the eviction ran
```

## Server unreachable and back

```mermaid
sequenceDiagram
    participant Ext as Extension
    participant FPD as fileproviderd
    participant App
    participant S as Nextcloud
    Ext->>S: requests fail (no connect ×3 or any ×5, ≥ 4 s apart)
    Ext->>Ext: ServerHealth offline: unreachableOpen = true, ReachCache false, Darwin changed
    Ext-->>FPD: serverUnreachable for new work (macOS parks all uploads)
    App->>S: status.php (60 s, or 5/10/20/40/60 s backoff)
    Ext->>S: status.php ≤ every 5 s when work arrives
    S-->>Ext: any HTTP answer
    Ext->>Ext: recovered: slow start 2/s doubling, TransferGate 2
    Ext->>FPD: after 5 s: signalErrorResolved(.serverUnreachable) + signal working set
    S-->>App: status.php OK twice → online
    App->>FPD: signalErrorResolved(.serverUnreachable) + signal working set
```

## Local Network blocked / DNS broken: relay

```mermaid
sequenceDiagram
    participant Ext as Extension
    participant App as App relay 127.0.0.1:port
    participant DNS as getaddrinfo / 1.1.1.1
    participant S as Nextcloud
    Ext->>Ext: a request can't connect → checkLocalNetwork (≤ 30 s)
    Ext->>DNS: lookup host (cached 20 s)
    alt name fails or NWConnection says localNetworkDenied
        Ext->>Ext: relayPort from defaults (PID alive?)
        alt app not running
            Ext->>App: openApplication (≤ 1/min); lanBlockedAt for the menu
            App->>App: Relay.start: listen, defaults relayPort/PID, Darwin relay
            App-->>Ext: Darwin relay → updateRelay
        end
        Ext->>Ext: URLSession proxy = 127.0.0.1:port; relayActive; forgive strikes; signalErrorResolved
        Ext->>App: CONNECT cloud.bisencloud.com:443
        App->>DNS: lookup (fallback: serverIP from DoH or 192.168.1.168)
        App->>S: TCP 443
        App-->>Ext: 200 Connection Established, then bytes both ways (TLS end to end)
    end
```

Code: `SyncEngine.swift:307-380`, `App/Relay.swift`, `Shared/Config.swift:124-200, 249-310`.

## Sign-in and account switch

```mermaid
flowchart TD
    A[launch: no user / no password / authFailed] --> W[Sign-in alert: username + app password]
    W --> Q[GET /ocs/v2.php/cloud/user with typed credentials]
    Q -- 401 --> W
    Q -- ok --> F[finishSignIn]
    Q -- unreachable --> U{same login as signed in now?}
    U -- yes, keeps the stored user id --> F
    U -- no, signed in as another login --> X[alert, nothing changed]
    U -- not signed in before --> F
    F --> SW{different user id than before?}
    SW -- no --> K[Keychain item for user, defaults user/userID, authFailed false, signalErrorResolved notAuthenticated, signal]
    SW -- yes --> R[uploader cancel, remove domain preserveDirtyUserData, wipe DB, remoteRoot = '', add domain, Darwin reset, alert with preserved path]
```

A Keychain save that fails puts the old `user` / `userID` back (else the next try would see no switch). The
unreachable rules are `AccountChange` (`Shared/Config.swift`, tested in `MeterTests`).

**Work belongs to one account (4.5.18).** The login is read anew for every request, so work that began for the
old account must not go out after the switch. Each request is checked in `WebDAV.makeRequest`
(`checkAccount`, `AccountChange.same`): work of another account than the one signed in now fails with
"signed in to another account" (`DAVError.unreachable`), before the password is read and again after it.

- Extension: the database has its account in `meta.account` (`Store.account`). `ensureRoot` writes it with the
  root; a database from before 4.5.18 gets the account that is signed in at its first start (`adoptAccount`), and
  the app writes the old account into it before a switch. The process keeps that account in memory and never
  changes it (`SyncEngine.account`). When the app has moved the database away for another account,
  `reopenIfNeeded` ends the process (`exit(0)`); macOS starts a new one for the new folder.
- App: a Live Docs window (`LiveAPI.Server.account`), a share window (`ShareModel.account`) and an "Upload to
  Cloud" (`Uploader.account`) carry the user ID of the account that started them (`WebDAV.asAccount`,
  `WebDAV.workAccount`). After a switch such a window says "Signed in to another account" and keeps its changes
  on screen; closing it asks. A doc is opened, and an HTML file made live, as one piece of work of one account
  (`LiveDocsModel.open`, `convert`): the window that comes of it is that account's.
- `finishSignIn` writes the new user ID first, then the login name, then the password. A request that carries
  the new login thus always sees the new ID in the check.

Not run on a Mac: the extension part and the windows. The harness tests the rule, the request check, the database
part and the upload (`NetworkTests` 12, `SafetyTests`, `LiveTests`, `UploadTests`).

Code: `AppDelegate.swift:1053-1108`.

## Upload to Cloud (USB)

Menu "Upload to Cloud…" or files opened with the app (`open -a`, drag to the icon): pick sources (any readable
folder), pick a destination inside the Cloud Sync folder (or `--upload-to`), then the app (not the extension) uploads
straight to the server: walk sources (block list, symlinks skipped; a folder that cannot be read counts as failed and is named in `upload-failures.txt`, the walk goes on) → PROPFIND Depth 1 of existing destination folders
(4 at a time) → MKCOL missing folders (all levels of the destination too) → up to 20 upload tasks through the app's TransferGate, `If-None-Match: *` →
412: same size and second = "already there", else conflict names n ≤ 20 → one retry pass (one at a time, folders ensured) →
`upload-failures.txt` → `signalEnumerator` so the files show up. Size and date are read again just before each file is sent; a chunked upload whose file changed meanwhile is not joined (fails, retried once). Files dropped on the app during a run wait and start after it. Nothing is copied to the Mac. Code:
`App/Uploader.swift`, `AppDelegate.swift:1130-1199`.

## Share

Finder "Share…" → extension writes `shareRequest` → Darwin `share` / `cloudsync://share` → app window →
OCS `GET /shares?path&reshares=true`; typing → `GET /sharees` (300 ms debounce); add → `POST /shares`; toggle edit →
`PUT /shares/<id> permissions`; link password/expiry → `PUT`; remove → `DELETE`. Code: `App/Sharing.swift`.

## Live Docs

```mermaid
sequenceDiagram
    participant W as Live window (WKWebView)
    participant App
    participant S as Nextcloud
    participant Other as Other device
    App->>S: GET file.live (30 s) → page HTML + data block
    App->>W: loadHTMLString (baseURL nil, non-persistent store); localStorage shim
    loop every 1 s
        App->>S: PROPFIND Depth 0 (ETag, W permission)
        alt ETag changed
            App->>S: GET, 3-way merge (base/local/remote), push into page
        end
    end
    W->>App: storage changed (400 ms debounce)
    App->>S: PUT text/html If-Match ETag (≤ 5 rounds; 412 → GET + merge)
    Other->>S: PUT (another device)
    Note over App,S: the Finder copy of the .live file syncs through the extension as a normal file; its modify path merges page code with server data
```

When the file can no longer take the window's changes (4.5.18):

- **Doc windows** (`App/LiveSession.swift`, the editor): the file is gone (404), another kind of file took its place,
  or the server refuses the save (403). The page stops taking typing. Edits it already holds are saved first as a new
  doc next to the old file (`name 2.live`), or at the top of the account when that folder takes no file. When no place
  takes them the window stays open, read only, to copy from.
- **App windows** (`App/LiveAppWindow.swift`, a page with its own code): the page cannot be made read only. When the
  person could save and no longer can, and the page holds changes of its own (`LiveAppFile.stranded`), the page is not
  loaded again with the server's data, and the status line says that the changes are not saved. A viewer from the
  start is never asked: what its page writes is not saved, by design.
- A window that holds changes the server has not taken asks before it closes (`LiveUnsaved`), the app asks before it
  quits, and no update installs meanwhile (`Updater.unsavedWork`).
- The list of Live Docs asks the server page after page (500 results each, `LiveAPI.search`).

Code: `App/LiveAppWindow.swift`, `App/LiveEditor.swift`, `App/LiveSession.swift`, `App/LiveAPI.swift`,
`Shared/LiveAppFile.swift`, `Extension/LocalEdits.swift`. Tests: `App/LiveTests.swift`, `tools/live-page-test`.

## Updater

```mermaid
sequenceDiagram
    participant CI as GitHub Actions
    participant GH as GitHub Release
    participant App
    participant H as CloudSyncUpdater (XPC)
    CI->>GH: tag v* → build, sign manifest (ed25519), SHA256SUMS, draft release, all files, publish
    App->>GH: GET releases/latest (30 s after launch, every 30 min; ETag, no login)
    App->>GH: newer: GET manifest + GET DMG → <group>/Updates (redirect to GitHub's storage host)
    App->>App: manifest signature, SHA-256, size; DMG Developer ID signature
    App->>App: wait until idle (2 min checks); install at once, no question (24 h hold per version after a try)
    App->>H: install(dmg file handle, version) — code-sign checked both ways
    H->>H: copy ≤ 1 GiB, verify, hdiutil attach, ditto to staging, Check.app (team, ids, version ≥ installed), unquarantine
    H->>H: renamex_np RENAME_SWAP, lsregister, spawn finisher
    H-->>App: (true, "")
    App->>App: terminate (Live Docs flush ≤ 3 s)
    H->>H: finisher: wait ≤ 90 s (+SIGTERM 15 s), pkill CloudSyncFileProvider, delete old app, open new app
    App->>App: new launch: finishPreviousUpdate; extension must poll within 240 s else restartFileService (killall fileproviderd)
```
