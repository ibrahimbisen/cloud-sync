# Command line: every option and what it touches

The app binary is also the CLI: `App/main.swift` calls `CLI.run(CommandLine.arguments)` first and only starts the
menu-bar app when it returns nil (`App/CLI.swift:33-36, 815-816`). Run it as
`/Applications/CloudSync.app/Contents/MacOS/CloudSync --option …`. It runs in the app's sandbox with the app's
entitlements, the shared defaults, the shared DB and the same Keychain item.

Every option except `--test-no-dns` first calls `WebDAV.routeAroundBrokenDNS()` (`CLI.swift:35`): a name lookup
(`getaddrinfo`), and if it fails, the CLI's requests go through the app's relay (if the app runs).

Legend for "Touches": **S** server (WebDAV/OCS), **D** shared DB, **K** Keychain, **P** shared defaults,
**F** fileproviderd, **N** Darwin notification, **X** XPC helper, **W** writes something.

## Account and settings

| Option | Code | Touches | What it does / edge cases |
|---|---|---|---|
| `--whoami` | `CLI.swift:44-49` | S K | `GET /ocs/v2.php/cloud/user` with the stored login; prints login and user id |
| `--set-password` | `:72-81` | K P W | reads the app password from **stdin**, stores it for `Config.user` (must be signed in), clears `authFailed`. Does not verify it with the server |
| `--parallel [N]` | `:82-90` | P W | prints or sets `maxTransfers` (1…20); applies to the next transfer in every process |
| `--set-root <path>` | `:94-96`, `resetDomain` `:886-907` | F D P N W | `NSFileProviderManager.remove(domain, .preserveDirtyUserData)`, moves the DB to a `.bak` backup (not when the remove failed, unless the domain is not registered at all), clears `debugHost`, sets `remoteRoot` (`/` = whole account), `add(domain)`, posts `reset`. The Finder folder is rebuilt from scratch |
| `--status [-v]` | `:91-93`, `status` `:850-884` | K P D F | prints root, container, account, password present, reachability cache, auth, files at once, DNS/relay, login item, last poll, item/seq/skipped/ops counts, pinned backlog, frozen-gone count, every op; `-v` every item (`d/-`, `P` pinned, `M` missing, id, etag, path) and skipped entries; domain registered |
| `--upload-to <folder>` | `:37-43` | P W | stores `uploadRequest {dest, at}`; files opened with `open -a CloudSync.app …` within **5 min** upload there without the panel |

## Server operations

| Option | Code | Touches | What it does / edge cases |
|---|---|---|---|
| `--ls [path] [--raw]` | `:180-197` | S | `PROPFIND Depth 1` of any account path (default `/`). `--raw`: no body, 300 s timeout, prints the XML |
| `--delete <path>` | `:50-55` | S W | **`DELETE` of any account path except `/`**, no `If-Match`, no test-folder guard, no confirmation; goes to the Nextcloud trash bin. Not limited to the sync root. See [risks.md](risks.md) |
| `--cat <path>` | `:385-393` | S | GET (via `LiveAPI.get`, 30 s) of any account path, bytes to stdout |
| `--shares <path> [--link-test] [--search <q>]` | `:97-116` | S (W in test folder) | lists shares (OCS); `--link-test` only below `/cloudsync-test/`: creates a public link, makes it editable, deletes it; `--search` queries sharees |
| `--zip-test <folder> [--per-file]` | `:249-251`, `App/ZipTests.swift:280-…` | S | read-only: PROPFIND infinity/levels, GET the folder as zip, compare with the listing; `--per-file` also GETs every file |
| `--test <cmd> …` | `:813-814`, `test` `:938-1021` | S D F P N | only when `remoteRoot == /cloudsync-test` (`:939`); paths are inside the test folder, `..` refused: |
| ↳ `--test ls <p>` | `:970-973` | S | PROPFIND Depth 1 with size, id, etag |
| ↳ `--test cat <p>` | `:974-978` | S | GET (with retries) |
| ↳ `--test put <p>` | `:979-986` | S W | PUT from stdin, no precondition |
| ↳ `--test rm <p>` / `mkdir <p>` / `mv <p> <dest>` | `:987-992, 1008-1011` | S W | DELETE / MKCOL / MOVE `Overwrite: F` |
| ↳ `--test pin|unpin <p>` | `:993-1007` | D F W | sets `items.pinned`, new seq, signals the working set |
| ↳ `--test evict <p>` | `:1000-1002` | F | `evictItem` |
| ↳ `--test url <p>` | `:998-999` | — | prints `https://<host>/f/<id>` |
| ↳ `--test offline on|off` | `:940-946` | P N | `debugHost = 10.255.255.1` (unroutable) or cleared; posts `recheck` |
| ↳ `--test block add|remove <pattern>` | `:947-956` | W F | edits `blocklist.txt`, `signalErrorResolved(.excludedFromSync)`, signals |
| ↳ `--test upload-demo [dest]` | `:957-959`, `uploadDemo` `:910-935` | S W | builds `$TMPDIR/usb-demo` (incl. an 80 MB file and blocked items) and uploads it with the real Uploader |
| ↳ `--test open-folder` | `:807-812` | F | same code as the menu's "Open Folder" (any root) |
| `--test-no-dns on|off` | `:252-259` | P N | `testNoDNS` (simulated failed lookup), posts `recheck` |

## File Provider and local state (no server)

| Option | Code | Touches | What it does |
|---|---|---|---|
| `--pending` | `:787-806` | F | `enumeratorForPendingItems` (≤ 5000 items, 30 s), prints each item's upload/download state and errors |
| `--progress [seconds]` | `:707-744` | F D | every second for N s (default 10): macOS global progress, ops counts, pinned backlog, the menu's overall line |
| `--frozen-cleanup [--dry-run]` | `:745-786` | F D S W | reads the pending set, runs `FrozenCleanup` twice `minAge` (60 s) apart (needs `status.php` + stats), prints what it forgot/reported, signals the working set |
| `--zip-cache [-v]` | `:705-706`, `ZipCacheReport` (`App/DownloadPump.swift`) | D | cache size, batches, pinned files on the Mac / missing / waiting in the cache, what the pump would ask (dry run) |

## Live Docs

| Option | Code | Touches | What it does |
|---|---|---|---|
| `--open-live <path> [convert]` | `:394-400` | P N | sets `liveRequest`, posts `live`: the running app opens (or converts) it |
| `--live-app-get <path>` | `:376-384` | S | GET, prints the data block keys/values |
| `--live-app-set <path> <key> <value>` | `:358-375` | S W | GET, change one key, PUT with `If-Match` (any account path; refuses unreadable data blocks) |
| `--live-test` | `:660-694` | S W | in `/cloudsync-test` (created and removed if missing): create-only PUT, 412 checks, GET, HEAD, SEARCH, DELETE |
| `--live-app-e2e` | `:401-659` | S W | real window end-to-end test on `/cloudsync-test/e2e-<time>.live`; removes `/cloudsync-test` at the end only when this run made it |
| `--live-merge-test` | `:260-357` | — | pure merge tests |

## Updates

| Option | Code | Touches | What it does |
|---|---|---|---|
| `--update-check [--folder <f>] [--busy]` | `:200-220` | S D W | the real `Updater.find`: lists the release folder, downloads and verifies a newer DMG into `<group>/Updates`, prints what the app would do; never installs |
| `--update-install <version> < file.dmg` | `:221-237` | X W | copies stdin to a temp DMG and calls the helper's `install` **exactly like the Update button**: the helper replaces the app this process runs from and relaunches it (CI) |
| `--update-helper` | `:238-246` | X | `ping` the helper (10 s) |
| `--update-unit-test` | `:198-199` | — | version/manifest/policy tests |

## Design previews and pure tests (no server)

| Option | Output |
|---|---|
| `--signin-preview [user] [--error] [--light]` (`:56-71`) | `<group>/signin-preview.png` |
| `--menu-preview [--files] [--light]` (`:117-158`) | `<group>/menu-preview.png` |
| `--share-preview [--light]` (`:159-179`) | `<group>/share-preview.png` |
| `--menu-test` (`:695-702`) | menu row layout check |
| `--meter-test` (`:703-704`, `App/MeterTests.swift`) | progress counting + data-safety decisions on scratch DBs in `$TMPDIR` |
| `--zip-unit-test` (`:247-248`) | zip reader/planner/cache tests in `$TMPDIR` |

## Other command lines

| Program | Options | Doc |
|---|---|---|
| `CloudSyncUpdater` (helper) | `--verify-app`, `--install-dmg … --target … --version …`, `--after-exit <pid> --open <app> [--stop-extension] [--restart-fileproviderd] [--remove <dir>]` | [updater.md](updater.md#command-line-tests-ci) |
| `tools/fetch-release.sh` | `--dry-run`, `--dest`, `--tag`, `--prerelease`, `--log` | [updater.md](updater.md#2-release-fetcher-toolsfetch-releasesh-toolsinstall-fetchersh) |
| `tools/install-fetcher.sh` | `[--uninstall]` | same |
| `build.sh` | `[--dmg | --install]` | [updater.md](updater.md#1-ci-and-release-githubworkflows) |
| Linux `cloudsync` | see [linux.md](linux.md#cli) | |
| Windows `CloudSync.exe` | see [windows.md](windows.md) | |
