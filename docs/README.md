# Cloud Sync: map of every connection

What every part of Cloud Sync talks to — the server, macOS, the other processes, the disk — with the code that
does it (`file:line`), when it happens, how often, its limits and edge cases. Written against `main` at
`520b7d5` (v4.5.13). Line numbers drift as code changes; the function names next to them are the stable anchor.

## The pieces

```mermaid
flowchart LR
  subgraph Mac
    U[User / Finder] --> FPD[fileproviderd]
    FPD <-->|F1-F14, M1-M18| EXT[File Provider extension<br/>CloudSyncFileProvider.appex]
    APP[Menu-bar app + CLI<br/>CloudSync.app] -->|M calls| FPD
    APP <-->|app group: SQLite, defaults,<br/>Darwin notifications, Keychain| EXT
    APP <-->|XPC| HELP[Updater helper<br/>CloudSyncUpdater.xpc]
    EXT -.->|proxy CONNECT| RELAY[Loopback relay in the app]
  end
  EXT -->|WebDAV N3-N12| NC[(Nextcloud<br/>cloud.bisencloud.com)]
  APP -->|status.php, OCS, WebDAV,<br/>Live Docs, SEARCH| NC
  RELAY --> NC
  APP -->|DoH| CF[1.1.1.1]
  GH[GitHub Releases] -->|tools/fetch-release.sh| NC
  LIN[Linux client] -->|WebDAV L1-L9| NC
  WIN[Windows client<br/>Cloud Files API] -->|WebDAV, Login Flow W1-W12| NC
```

## Files

| File | What it covers | IDs |
|---|---|---|
| [network.md](network.md) | Every request the Mac app and extension send: method, URL, headers, timeouts, who sends it, when, how often, what answers mean; shared plumbing (sessions, auth, DNS fallback, relay), concurrency limits | N1–N24 |
| [file-provider.md](file-provider.md) | Every call `fileproviderd` makes into the extension and what it answers (enumeration, anchors, fetch, create, modify, delete, actions, item properties, errors), and every call the app/extension makes to macOS | F1–F14, M1–M18 |
| [app-extension-ipc.md](app-extension-ipc.md) | Processes, Darwin notifications (who posts, who listens), shared defaults keys, shared DB/files, Keychain, relay, XPC, launches | — |
| [storage.md](storage.md) | Every SQLite table and column, every file and cache (zip cache, updates), Keychain item, defaults key, log | — |
| [timers.md](timers.md) | Every timer and background loop in app, extension, helper; intervals, gaps, what each one touches | T1–T25, E1–E24, U1–U3, X1–X2 |
| [errors-and-retries.md](errors-and-retries.md) | Error mapping, per-request retries, TransferGate / ServerHealth / UploadLoad pacing, errors returned to macOS, safety refusals | — |
| [flows.md](flows.md) | Mermaid diagrams of every main flow: uploads, download on demand / pinned / zip prefetch, server change check, file and folder delete (with safety checks), conflict copy, re-import, rename, keep / cloud-only, offline and back, relay, sign-in, folder upload, share, Live Docs, updater | 16 diagrams |
| [menu-counters.md](menu-counters.md) | Every number and line in the menu: inputs, refresh triggers, header precedence, speed, known gaps | — |
| [cli.md](cli.md) | Every command-line option of the Mac app and what it touches; the other command-line tools | — |
| [updater.md](updater.md) | From git tag to installed app: CI, release fetcher, app updater, XPC helper, protocol, finisher | — |
| [linux.md](linux.md) | Linux client: requests, sync pass, timers, storage, CLI, updates | L1–L9, LT1–LT7 |
| [windows.md](windows.md) | Windows client: Cloud Files callbacks, requests, worker/poller, timers, storage, tray, installer, updates | W1–W12, WT1–WT6 |
| [risks.md](risks.md) | Known risks and weak spots found while mapping, with severity | R1–R46 |
| [tests.md](tests.md) | Every test: what it covers, how to run it, which CI workflow runs it, and what no test covers | — |

## Quick facts

- **One server.** Every client talks to one Nextcloud; the Mac and Windows clients have the host built in
  (`Shared/Config.swift:7`, `windows/src/config.rs:22`), Linux asks at `login`.
- **The extension does the syncing on the Mac.** The app never uploads or downloads synced files itself
  (except the folder uploader and Live Docs); it nudges `fileproviderd`, which calls the extension.
- **No XPC between app and extension.** They share the app-group container, defaults, Darwin notifications
  and the Keychain item ([app-extension-ipc.md](app-extension-ipc.md)).
- **Updates come through the server, not GitHub.** `tools/fetch-release.sh` copies releases into
  `Applications/Cloud Sync Application` on the account; all three clients read that folder ([updater.md](updater.md)).
- **Three different sync models.** Mac: File Provider (placeholders, on-demand). Windows: Cloud Files
  (placeholders, on-demand). Linux: full two-way copy of a plain folder.

## Conventions

- Paths are relative to the repository root; `:123` after a file means a line, `:120-140` a range.
- "App" = `CloudSync.app` (menu bar + CLI, same binary), "extension" = `CloudSyncFileProvider.appex`,
  "helper" = `CloudSyncUpdater.xpc`.
- IDs (`N4`, `F8`, `T11`, `R2` …) are stable references between the files.
