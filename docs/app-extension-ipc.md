# App ↔ extension: every link between the processes

Processes involved:

| Process | Binary | Sandbox | Started by |
|---|---|---|---|
| Menu-bar app | `CloudSync.app/Contents/MacOS/CloudSync` (bundle id `com.ibrahimbisen.cloudsync`) | yes (`App/CloudSync.entitlements`: app group, network client **and server**, Downloads read-write, user-selected read-only) | login item (`SMAppService`), user, `cloudsync://` URLs, the extension (relay), the updater finisher |
| CLI | same binary with arguments (`App/main.swift` runs `CLI.run` first) | same | user / scripts |
| File Provider extension | `CloudSync.app/Contents/PlugIns/CloudSyncFileProvider.appex` | yes (`Extension/*.entitlements`: app group, network client) | `fileproviderd` only |
| Updater helper | `CloudSync.app/Contents/XPCServices/CloudSyncUpdater.xpc` (`com.ibrahimbisen.cloudsync.updater`) | **no** | launchd on the app's first XPC message; itself (`--after-exit`) |

There is **no XPC between the app and the extension**. They share four things: the app-group container (SQLite DB,
`blocklist.txt`, `ZipCache/`), the app-group `UserDefaults` suite, Darwin notifications, and the Keychain item.
Plus `NSFileProviderManager` calls that go through `fileproviderd` ([file-provider.md](file-provider.md) part 2) and
the loopback relay (TCP).

App group: `PBF542K4U3.com.ibrahimbisen.cloudsync` (`Shared/Config.swift:31`); container via
`FileManager.containerURL(forSecurityApplicationGroupIdentifier:)` (`Config.swift:39-45`).

## 1. Darwin notifications (`Notify`, `Shared/Config.swift:204-229`)

`CFNotificationCenterGetDarwinNotifyCenter`, no payload (`object`/`userInfo` nil), `deliverImmediately`.
Handlers run on the main queue. One handler per name per process (a second `observe` replaces the first). Any process
of the user (sandboxed or not) can post or observe these names; payloads are always read from the shared defaults.

| Name (`com.ibrahimbisen.cloudsync.`…) | Posted by (file:line) | Observed by | Effect |
|---|---|---|---|
| `changed` | extension: `SyncEngine.swift:85, 90, 212, 247, 361, 402, 439, 792, 924, 1166, 1486`, `Transfers` `:1573, 1585, 1619, 1655` (≤ 1/s while bytes move), `ZipPrefetch.swift:336`; app: `AppDelegate.swift:890` | app `AppDelegate.swift:52` | `refreshSoon()`: menu/status icon refresh, coalesced to ≤ 4/s (0.25 s) |
| `openurl` | extension `FileProviderExtension.swift:220` | app `AppDelegate.swift:53` | open defaults `openURL` in the browser, then remove the key |
| `reset` | app `AppDelegate.swift:1100` (account switch), CLI `CLI.swift:904` (`--reset-domain`/`--set-root`) | app `AppDelegate.swift:54` | reopen the DB (`Store()`), refresh |
| `recheck` | CLI `CLI.swift:257` (`--test-no-dns`), `:943` (`--test offline`) | app `AppDelegate.swift:55` (reachability check now); extension `SyncEngine.swift:311-315` (Local Network/DNS check now, ignoring the 30 s limit) | |
| `share` | extension `FileProviderExtension.swift:232` | app `AppDelegate.swift:56` | read and remove defaults `shareRequest`, open the share window |
| `keep` | extension `FileProviderExtension.swift:205` | app `AppDelegate.swift:57` | read and remove `keepRequest`, ask for days, write `keeps` |
| `relay` | app `Relay.swift:24, 39` (relay started/stopped) | extension `SyncEngine.swift:310` | `updateRelay()`: set or clear the session proxy |
| `live` | extension `FileProviderExtension.swift:244`, CLI `CLI.swift:399` (`--open-live`) | app `AppDelegate.swift:58` | read and remove `liveRequest`, open/convert a Live Doc |

When the app is **not running**, the extension launches it instead of posting: `NSWorkspace.open(cloudsync://share |
keep | live)` (`FileProviderExtension.swift:203, 230, 242`), handled by `application(_:open:)`
(`AppDelegate.swift:932-942`; host `settings` opens Settings). For the relay it launches the app bundle directly
(`SyncEngine.swift:365-380`, ≤ once a minute, not activated).

## 2. Shared defaults (app-group `UserDefaults`, `Config.defaults`, `Shared/Config.swift:46`)

Stored in `~/Library/Group Containers/PBF542K4U3.com.ibrahimbisen.cloudsync/Library/Preferences/PBF542K4U3.com.ibrahimbisen.cloudsync.plist`.
No locking: last writer wins; each key has one writer role.

### Account and settings

| Key | Type | Written by | Read by | Notes |
|---|---|---|---|---|
| `user` | String | app sign-in `AppDelegate.swift:1078`, legacy migration `:1026` | `Config.user` (`Config.swift:17-20`) everywhere (Basic auth login, Keychain account) | |
| `userID` | String | app `AppDelegate.swift:1079` (from OCS `whoami`) | `Config.userID` (`Config.swift:22-25`): DAV paths, Live Docs keys | falls back to `user` |
| `idUnconfirmed` | String | app sign-in, when it was saved while the server gave no answer: `guess` (the ID is only the typed login name) or `kept` (the ID from before) | app `confirmAccount` (`AppDelegate.swift`): asks the server who the login is when it answers again (back online, each 60 s tick), puts the ID right or handles another account like a sign-in to it, then removes the key | added 4.5.18; a login the server refuses (401/403) is not asked again until the next sign-in or app start |
| `remoteRoot` | String | CLI `--set-root` (`CLI.swift:897`), app account switch (`AppDelegate.swift:1095`, cleared) | `Config.remoteRoot` (`Config.swift:49-52`): every server path | `""` = account root; `/cloudsync-test` enables test helpers and `debugHost` |
| `authFailed` | Bool | extension on 401 (`SyncEngine.swift:402`), cleared on success (`:438`); app after sign-in (`AppDelegate.swift:1082`); CLI `--set-password` (`CLI.swift:79`) | app launch (`AppDelegate.swift:88`, shows sign-in), menu (`:392`), CLI `--status` | |
| `offlineNames` | Bool (default true) | Settings → General (`PreferencesView.swift:28`) | extension `Enumerators.swift:64`, `SyncEngine.swift:805` | keep every name on the Mac (crawl 25 folders/poll) |
| `openAtLogin` | Bool (default true) | Settings (`PreferencesView.swift:23`) | app launch `AppDelegate.swift:91` | `SMAppService` register/unregister |
| `maxTransfers` | Int 1…20 (default 20) | Settings (`PreferencesView.swift:36`), CLI `--parallel` (`CLI.swift:87`) | `TransferGate` for every transfer, both processes (`Config.swift:108-114`) | |
| `debugHost` | String | CLI `--test offline on/off` (`CLI.swift:942`, `10.255.255.1`), cleared by reset (`:896`) | `Config.host` (`Config.swift:9-13`) | only used when `remoteRoot == /cloudsync-test` |
| `testNoDNS` | Bool | CLI `--test-no-dns` (`CLI.swift:255`) | `ServerAddress.lookup` (`Config.swift:149`) | simulated broken DNS |

### Requests from the extension to the app (mailbox keys; the app removes them once read)

| Key | Payload | Writer | Reader |
|---|---|---|---|
| `openURL` | absolute URL string | `FileProviderExtension.swift:219` | `AppDelegate.swift:826-830` |
| `shareRequest` | `{id, path, name, dir:"0/1"}` | `FileProviderExtension.swift:227` | `AppDelegate.swift:996-1009` |
| `keepRequest` | `{ids:[…], names:[…]}` | `FileProviderExtension.swift:201` | `AppDelegate.swift:866-891` |
| `liveRequest` | `{path, mode: open/convert}` | `FileProviderExtension.swift:240`, CLI `--open-live` `CLI.swift:396` | `AppDelegate.swift:951-959` |
| `uploadRequest` | `{dest, at}` (valid 300 s) | CLI `--upload-to` `CLI.swift:39` | `AppDelegate.swift:1136-1150` (next opened files go there without a panel) |

### Health and network state

| Key | Writer | Reader | Meaning |
|---|---|---|---|
| `reachOK`, `reachAt` | `ReachCache.set` (`Config.swift:233-236`): app Reachability, extension `onOffline`/`onBack` (`SyncEngine.swift:84, 89, 357`) | app `refresh` (`AppDelegate.swift:283`: a failure < 10 s old triggers a check), CLI `--status` | last reachability + time |
| `syncNowAt` | app `syncNow` | extension `pollSoon` (`PollGate.mayPoll`): a request newer than the last check, under 2 min old, skips the gap | |
| `lastPoll` | extension end of every successful check (`SyncEngine.swift:790`) | extension `pollSoon` gap across processes (`:659`), app menu "Checked HH:MM" (`AppDelegate.swift:395`), Sync Now spinner, updater health (`:101`), CLI | |
| `lanBlockedAt` | `LocalNetwork.setBlocked` (`Config.swift:292-294`) from the extension (`SyncEngine.swift:247, 352`) | `LocalNetwork.recentlyBlocked` (< 120 s) app menu (`AppDelegate.swift:414`) | macOS Local Network privacy blocks the extension |
| `relayPort`, `relayPID` | app `Relay.swift:22-23, 37-38` | `LocalNetwork.relayPort` (`Config.swift:303-309`, checks the PID with `kill(pid, 0)`) | relay endpoint |
| `relayActive` | extension `SyncEngine.swift:350` | Settings `PreferencesView.swift:15, 49`, CLI `--status` | extension currently uses the relay |
| `serverIP` | `ServerAddress.lookup` (`Config.swift:150`), DoH (`:197`) | `ServerAddress.fallback` (`:162`) in the relay | last resolved IPv4 |
| `unreachableOpen` | extension `SyncEngine.swift:273` (true), `:289` (false) | next extension process `SyncEngine.swift:264` | an "unreachable" error was returned and not yet resolved |
| `resolvedFor` | extension `SyncEngine.swift:290` (453) | `SyncEngine.swift:265` | one-time release of items parked by versions < 4.5.3 |
| `uploadsBusyAt` | extension `UploadLoad` (`ServerHealth.swift:221`, ≤ every 10 s) | app `DownloadPump.swift:148` (pinned downloads wait 120 s after the last busy stamp) | |
| `materializedPassAt`, `materializedPassGap` | extension `SyncEngine.swift:1699, 1704` | `MaterializedSync.schedule` (`:1689-1691`) | ≥ 60 s between passes, any process |
| `zipFailed` | `{folderID: time}` `ZipPrefetch.swift:221-225` (and init `:58-63`) | `ZipPrefetch.swift:158` (no zip for 1 h) | |
| `zipRunning` | `{folderID: time}` `ZipPrefetch.swift:244-248` | next process's init `ZipPrefetch.swift:59-63` (→ `zipFailed`) | |
| `pumpReading` | app `DownloadPump.swift:52-55` | same | pinned downloads by opening files instead of `requestDownloadForItem` |

### App-only keys in the same suite

`updateFolder`, `updateSnoozed`, `updatePending`, `updateHealthChecked` (`App/Updater.swift:17-23`, see
[updater.md](updater.md)); `liveOrder.<userID>`, `livePinned.<userID>` (`App/LiveDocsView.swift:20, 54`).

### App-only keys in the app's own `UserDefaults.standard` (sandbox container)

`menuFilesOpen` (`AppDelegate.swift:680-681`), `liveZoom:<server path>` (`LiveAppWindow.swift:732-745`),
`liveLocal:<server path>` (`LiveAppWindow.swift:751-757`).

Unused: `Config.Key.lastError` (declared `Config.swift:79`, never read or written).

## 3. Shared SQLite database

`<group container>/cloudsync.sqlite` (+ `-wal`, `-shm`), opened by the app, the extension and some CLI commands
(`Shared/Store.swift`). Writers: mainly the extension; the app writes `keeps`/`items` (Keep for…), `history`,
`frozen_gone`, tombstones (FrozenCleanup), and wipes the file on a fresh domain or account switch
(`Store.wipe`: the file is renamed to a `.bak-<time>` backup, not deleted, since 4.5.15). A process notices a wipe through the file number (`isReplaced`,
`Store.swift:142-145`) and reopens. Full schema in [storage.md](storage.md#sqlite-database).

What the app reads from it: `ops` (menu rows), `meta` counters (`bytes_*`, `files_*`), `skipped` count,
`items` for pinned counts (`PinnedBacklog`), `history` (Settings → History), names for pending rows, paths for
Live Docs/upload destinations.

## 4. Other shared files

| Path in the group container | Writer | Reader |
|---|---|---|
| `blocklist.txt` | app (Blocked Files window, `App/BlocklistView.swift`), user by hand; created with defaults by both (`Blocklist.ensureFile`) | both via `BlocklistStore.shared` (re-read when mtime changes, checked ≤ 1/s); the app's 60 s `pollTick` notices hand edits (`AppDelegate.swift:226-233`) |
| `ZipCache/` | extension (ZipPrefetch) | app `ZipCacheReport`, `DownloadPump` (cached files first, sweeps), `ZipCache.purge()` at app launch (`AppDelegate.swift:42`) |
| `Updates/`, `update.log`, `upload-failures.txt` | app only | app |

## 5. Keychain item (shared)

Generic password, service `com.ibrahimbisen.cloudsync`, account = `Config.user`, label
"Cloud Sync (Nextcloud app password)" (`Shared/Keychain.swift`). Written only by the app (sign-in) and CLI
`--set-password`; its ACL lists both the app and the `.appex` as trusted (`SecTrustedApplicationCreateFromPath`), so
the extension reads it without a prompt. Each process caches the password in memory; a 401 drops the cache; a missing
item is retried at most every 10 s. Details in [storage.md](storage.md#keychain).

## 6. Loopback relay (TCP)

App listens on `127.0.0.1:<port>`; the extension uses it as an HTTPS proxy when Local Network privacy blocks it or
DNS fails. Port/PID handover through defaults + Darwin `relay`. See [network.md](network.md#n21--loopback-relay-app-and-the-extensions-proxy-use-of-it).

## 7. Through `fileproviderd`

The app cannot call the extension directly; it asks macOS, which then calls the extension:

| App wants | App calls | Extension then sees |
|---|---|---|
| a server check now | `signalEnumerator(.workingSet)` | `WorkingSetEnumerator.enumerateChanges` → `pollSoon` |
| retry parked items | `signalErrorResolved(.serverUnreachable / .notAuthenticated / .excludedFromSync)` | the parked create/modify/delete/fetch calls again |
| a pinned file downloaded | `requestDownloadForItem` | `fetchContents` |
| (pinned reader) | `open()` + `read(1 byte)` of the file | `fetchContents` |
| file id for a path | `getIdentifierForUserVisibleFile` | nothing (answered by macOS) |
| pending items | `enumeratorForPendingItems` | nothing |

## 8. App ↔ updater helper (XPC)

`NSXPCConnection(serviceName: "com.ibrahimbisen.cloudsync.updater")`, protocol `UpdaterProtocol`
(`App/UpdaterProtocol.swift`): `ping`, `install(dmg:version:)`, `restartFileService`. Both sides check the peer's code
signature. Full detail in [updater.md](updater.md#xpc-protocol).

## 9. Extension → app launch and browser

- `NSWorkspace.openApplication(at: <app bundle>)` from the extension when the relay is needed and the app is not
  running (`SyncEngine.swift:365-380`).
- `NSWorkspace.open(url)` for "Open in Browser" when the app is not running (`FileProviderExtension.swift:217`).
