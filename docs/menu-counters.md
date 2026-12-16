# The menu: every number and where it comes from

The menu-bar app shows a status icon, a header (title + subtitle), an overall progress row, optional per-file rows,
and static actions. All of it is computed in `AppDelegate.refresh()` → `snapshot()` (`App/AppDelegate.swift:280-466`)
and drawn by `updateMenu`/`build` (`:492-…, 621-670`). Nothing in the menu asks the server directly except the
Live Docs submenu (SEARCH on every menu open).

## When it refreshes

| Trigger | Code |
|---|---|
| Every 1 s if the menu is open or something transfers, else every 3 s | `tick` `:265-269` |
| ≤ 0.25 s after a Darwin `changed` from the extension (coalesced) | `refreshSoon` `:274-278` |
| Menu opens: pending set re-read, full rebuild, Live Docs reload | `menuWillOpen` `:472-482` |
| Reachability flip, sign-in, block list change (+3 s), keep, uploads | various |

## Inputs

| Input | Source | Freshness |
|---|---|---|
| `ops` rows (active/waiting uploads, downloads, changes) | shared DB, written by the extension's `Transfers` | progress written once a second; a download's row only once it has run 1 s (`Transfers.rowDelay`), so files renamed out of the zip cache never show as active |
| `meta.bytes_up/bytes_down` | shared DB (`Transfers.flush`) | ≤ 1 s |
| `meta.files_up/files_down` | shared DB (`Transfers.end`) | at each finished file; fast downloads in a batch (when the last running transfer ends, 200 files or 2 s) |
| Pinned counts `(onMac, left)` | `PinnedBacklog` → `Store.pinnedCounts` (recursive SQL) on a background queue | 3 s / 15 s / 30 s max age, skipped when `meta.seq` didn't move (`AppDelegate.swift:342-346`, `TransferMeter.swift:178-235`) |
| macOS global progress (uploading / downloading) | `NSFileProviderManager.globalProgress(for:)` (`:329-336`) | live (KVO-free reads) |
| Pending set names | `PendingWatcher` (`:1245-1329`) → `enumeratorForPendingItems` | every 60 s, menu open, Sync Now; ≤ 500 names, ≤ 20 000 cleanup items |
| "Upload to Cloud…" counters | in-process `Uploader` | live |
| Zip cache "ready" files | `DownloadPump.ready/cacheLeft` (scans `<group>/ZipCache` manifests) | each pump round (≥ 10 s) |
| Reachability | `Reachability.isReachable` (app's own `status.php` checks; one check at a time, later calls join it) | 60 s / backoff |
| Auth | `Config.user`, Keychain password present, defaults `authFailed` | each refresh |
| Local Network blocked | defaults `lanBlockedAt` < 120 s | each refresh |
| Last check | defaults `lastPoll` | written by the extension at the end of each server check |
| Skipped count | `SELECT COUNT(*) FROM skipped` | each refresh |
| Domain error | `setupDomain` (`getDomains`/`add` errors) | launch, menu open |

## Header (title / subtitle / icon) — first match wins (`snapshot`, `:410-463`)

| # | Condition | Title | Subtitle | Icon |
|---|---|---|---|---|
| 1 | domain error | Something went wrong | the error | `exclamationmark.icloud` |
| 1b | macOS refused the last `signalEnumerator` (domain missing, file service off) | macOS does not answer Cloud Sync | the error | `exclamationmark.icloud` |
| 2 | no user / no password / `authFailed` | Sign in needed | Choose Sign In… | `exclamationmark.icloud` |
| 3 | Local Network blocked < 2 min ago | Local Network blocked | Turn on Cloud Sync in Privacy & Security → Local Network | `exclamationmark.icloud` |
| 4 | app reachability = false | Offline | "N changes will upload when the server is back" or "Server unreachable" | `icloud.slash` |
| 5 | any op active or Uploader running | Uploading X files, Y waiting to download / Uploading X, downloading Y / Downloading X / Uploading X / Syncing N items | `↑ speed ↓ speed` | `arrow.clockwise.icloud` |
| 6 | Sync Now pressed (until `lastPoll` passes it and ≥ 1.2 s, max 15 s) | Checking for changes… | host | same |
| 7 | count > 0 (ops + pending names + uploader remaining) | N items waiting | Checked HH:MM [· N skipped by block list] | same |
| 8 | pinned files missing and stalled ≥ 15 s | Waiting for macOS to download N files | "K getting ready in the download cache" or Checked | same |
| 9 | pinned files missing | Downloading N files | same | same |
| 10 | overall total > done | Getting files ready… | Checked | same |
| 11 | pinned backlog > 0 | Waiting for macOS to download N files | Checked | same |
| 12 | pinned cache files left | Finishing downloads… | Clearing the download cache | same |
| 13 | reachability unknown | Connecting… | host | — |
| 13b | reachable, nothing transfers, no `lastPoll` for over 10 minutes (or since launch) | Not checking the server | Checked HH:MM · choose Sync Now | `exclamationmark.icloud` |
| 14 | "Keep Only in Cloud" cleanup items in the pending set | Up to date | Removing N items from this Mac | `icloud` |
| 15 | otherwise | Up to date | Checked HH:MM [· N skipped] | `icloud` |

A non-empty sync root adds ` · /root` to the subtitle. The status item's tooltip is "Cloud Sync: <title>".

Counts used above:
- `ups` = active upload ops + Uploader remaining (≥ 1 while it runs).
- `downs` = max(active download ops, files left in the overall download meter (pinned: every file still to come)).
- `count` = all ops + pending names not already an op + Uploader remaining.

## Speed (`refresh`, `:284-295`)

`speed = 0.3 × previous + 0.7 × (Δ bytes / Δ t)` per direction, from `meta.bytes_*` (+ Uploader's bytes sent), sampled
at most every 0.2 s; drops to 0 at once when no bytes moved. Note the extension counts bytes from `Progress` objects,
so a file served from the zip cache is not counted again (`skipBytes`).

## Overall row "N of M files done" (`TransferMeter`, `App/TransferMeter.swift`)

Per direction (`TransferMeter.update`, `:44-84`):
- A batch starts when something is active or macOS's global progress runs; `base` = finished-files counter then.
- `done` = counter − base (or macOS's done if larger); `total` = done + max(macOS remaining, active) when macOS has
  a total, else done + active + waiting.
- The bar = done + finished part of running files, capped; stays 5 s after the end (`quietTime`), then disappears.

Pinned downloads (`pinnedSide`, `:86-120`): while any pinned file is missing, downloads are counted from the DB
instead: done = files on the Mac now − on the Mac when the batch began; total = done + still missing. **Stalled**
when nothing is active and no file arrived for 15 s (`stallTime`) → header #8.

Both directions (`TransferSummary`, `:124-171`): percent is 100 only when every file is done (else ≤ 99); the bar
never slips back while the total stays (`holding`, `floor`); lines `↓ a of b downloaded · n now · m to go`,
`↑ …uploaded…`. "Upload to Cloud" adds its own sent/existing/sending counts to the up side (`AppDelegate.swift:355-362`).

## Per-file rows ("Show files", remembered in `UserDefaults.standard` `menuFilesOpen`)

- Up to **5 uploads and 5 downloads** (`shownFiles`), each `name  NN%` from `ops.done/total`; a section row
  "Uploading N files · X of Y · speed" (`updateRows`, `:770-795`).
- Up to **8 pending/waiting names** + "+N more" (`buildFiles`, `:660-670`); waiting ops show "waiting" with the cloud
  badge.
- "Upload to Cloud: i of n · current file" row while the Uploader runs.
- Rows keep their order while they transfer (`inOrder`, `:372-376`).

## Static part

Sync Now (⌘R: writes `syncNowAt`, signals the working set at once, then after the reachability check `signalErrorResolved(.serverUnreachable)` + signals again), Upload to
Cloud… / Cancel Upload, Open Cloud Sync Folder, pinned Live Docs, Live Docs submenu (filled from the last SEARCH),
Blocked Files…, Settings…, Check for Updates…, Sign In… / Account, version, Quit (`buildStatic`, `:734-761`).

## Settings → History

`history` table, newest 500 (`App/PreferencesView.swift` HistoryPane). Kinds: `download`, `create`, `modify`,
`delete` (op prefixes), `zip`, `expired`, `cloudonlyPartial`, `keep`; error text if the transfer failed.

## Known gaps

- The app's "Offline" comes from its own `status.php` checks; the extension may be offline (strikes) while the app
  says online, and the reverse; `ReachCache` only nudges a re-check (`AppDelegate.swift:283`).
- macOS's pending set may list items without names (shown as the DB name or "Unnamed item (id)").
- Pending names beyond 500 are not counted.
