# Known risks and weak spots

Found while mapping the connections (main `520b7d5`, v4.5.13). Nothing here was changed by the mapping (4.5.15 fixed R18 for the Mac, see its row): this is a list to
decide on, not a list of fixes. Severity is a judgement: **high** = can lose or overwrite data without asking,
**medium** = wrong state, privacy or security weakness that needs another mistake to hurt, **low** = noise,
cost or confusion.

## Data safety

| # | Sev. | Risk | Where | What can happen |
|---|---|---|---|---|
| R1 | high (reduced) | `CloudSync --delete <path>` deletes any account path below the top level | `App/CLI.swift:50-70`, `Config.deletablePath` | Since 4.5.15 it refuses `/`, top-level items and `.`/`..`, and needs `--yes`; still no `If-Match` and not limited to the sync root. A typo deletes a whole server folder (it goes to the Nextcloud trash bin). See [cli.md](cli.md). |
| R2 | high | Folder-delete safety check has deliberate blind spots | `Shared/Store.swift:806-835` (`unknownBelow`), used at `Extension/SyncEngine.swift:1383` | The check that refuses to delete a folder whose server contents this Mac never saw returns "nothing unknown" when the **folder itself was never listed** (`:807`) and skips everything **inside sub-folders that were never listed** (`:832`). Deleting such a folder in Finder deletes it on the server with everything another device put in it. See [flows.md](flows.md#folder-delete-with-safety-checks). |
| R3 | medium | Finder "Move to Trash" = server delete | `Extension/SyncEngine.swift:1151-1156` | The Mac trash is not synced: moving to the Trash deletes recursively on the server (Nextcloud trash bin keeps it). Emptying or restoring the Mac trash does not bring it back by itself. |
| R4 | low (reduced) | Chunked upload `If-Match` is check-then-act, then guarded by the `If` header on the MOVE (checked live: a big edit goes through; the refusal case could not be provoked) | `Shared/WebDAV.swift:431-438` (stat), `:461` (`MOVE … Overwrite: T`) | For files ≥ the chunk threshold the ETag is compared with a `stat` before the upload; the final `MOVE` overwrites without a precondition. A server change between the `stat` and the `MOVE` (minutes for big files) is overwritten without a conflict copy. Same pattern on Windows (`windows/src/dav.rs:260-266, 293-301`). |
| R5 | fixed 4.5.15 | Folder upload treated "same size" as "same file" (now size and modification second, `Store.alreadyUploaded`) | `App/Uploader.swift:215, 230` | The USB / folder uploader skips a file when the server has one of the same size at that path (before and after a 412). A changed file of identical size is silently not uploaded. The extension uses content hashes instead. |
| R19 | high | Windows: folder delete has no safety check and no precondition | `windows/src/engine.rs:632-647` (`delete_remote`), `windows/src/dav.rs:329-336` | Deleting a folder in Explorer deletes it on the server with everything in it, including files this PC never listed. `DELETE` carries no `If-Match`; the only guards are "known in the store", "not blocked", "not the root". |
| R20 | medium | Windows: uploads without server-side precondition | `windows/src/engine.rs:520-535`, `windows/src/dav.rs:240-256, 293-301` | A file the PC has no server id for is `PUT` with neither `If-Match` nor `If-None-Match: *`, so a file of the same name created on the server meanwhile is overwritten. Chunked uploads end with `MOVE Overwrite: T` (see R4). Nextcloud versions keep the old content. |
| R21 | medium | Linux: folder deletes probably never go through | `linux/src/engine.rs:399-408`, `linux/src/dav.rs:310-320` | `DeleteRemote` sends `If-Match` with the folder's ETag. The Mac code notes that Nextcloud (Sabre) answers **412 to any `If-Match` on a folder** (`Extension/SyncEngine.swift:1367`; `App/MeterTests.swift:365`). If so, every local folder deletion fails with "changed on the server meanwhile" on every pass, forever (the folder stays on the server, the error repeats in the log). Not tested here on Linux. |
| R22 | medium | Linux: trash fallback deletes permanently | `linux/src/trash.rs:23-40` | When moving to `~/.local/share/Trash` fails (other file system, permissions), the local file or folder is removed with `remove_file` / `remove_dir_all`. |
| R23 | low | Linux: mass-delete guard is per pass | `linux/src/plan.rs:214-236` | Up to `max(n/2, 500)` deletions per pass go through without asking; a slow mistake (several passes) is not caught. |

## Updates

| # | Sev. | Risk | Where | What can happen |
|---|---|---|---|---|
| R6 | medium | Mac: signed manifest is optional | `App/Updater.swift:151-153` | Without `CloudSync-<v>-manifest.json` the Mac update relies on the Developer ID signature only ("no manifest … relying on the code signature"). Linux and Windows **require** the manifest (`windows/src/updater.rs:196-198`, `linux/src/update_notice.rs:104-108`). Anyone who can write to `Applications/Cloud Sync Application` on the account and holds a team-signed DMG (e.g. an older build renamed) can offer it; the helper's version checks (`Updater/main.swift:166-169`) limit this to the named, not-older version. |
| R7 | low | Helper strips quarantine | `Updater/main.swift:100-104, 170` | Builds are Developer ID signed, not notarized; the helper removes `com.apple.quarantine` from the staged app so Gatekeeper does not block it. Safe only as long as the signature checks before it hold. |
| R8 | low | Helper installs over the caller's own bundle path | `Updater/main.swift:229-236, 309` | The install target is derived from the calling process's executable path (`proc_pidpath`). A copy of the app in an unusual place updates that copy, not `/Applications`. |
| R9 | low | Release fetcher sources its config as shell | `tools/fetch-release.sh:61` | `. "$CONFIG"` runs whatever is in the config file with the fetcher's rights. |

## Network, privacy and local trust

| # | Sev. | Risk | Where | What can happen |
|---|---|---|---|---|
| R10 | medium | Live Docs run server-provided HTML/JS | `App/LiveAppWindow.swift:425` | `.live` pages are loaded into a `WKWebView` with a bridge to Swift; any `http(s)` sub-frame is allowed (`decisionHandler(.allow)` for non-main frames). A shared doc from another user can embed any site. Top-level navigation only by a click. |
| R11 | low | Live Docs poll every second, outside the health gate | `App/LiveAppWindow.swift:306-333`, `App/LiveEditor.swift:135-160` | One ETag check per second per open window, not through `TransferGate` / `ServerHealth`, so they keep going while the rest of the app backs off from a struggling server. |
| R12 | low | Live Docs `SEARCH` on every menu open | `App/AppDelegate.swift:481` → `App/LiveDocsView.swift:22-35` | Each time the menu opens a WebDAV `SEARCH` goes out (only one at a time). |
| R13 | medium | DNS fallback leaks the host name and pins an address | `Shared/Config.swift:186-198` (DoH to `1.1.1.1`), `Shared/Config.swift:125` (built-in `192.168.1.168`) | When the system resolver fails, the server name is sent to Cloudflare over HTTPS. A built-in private IP is tried as the server address; on a foreign network that address can be someone else's machine (TLS still checks the certificate against the real name, so this is a reachability, not a confidentiality, issue). |
| R14 | low | Loopback relay accepts any local process | `App/Relay.swift:9, 104-125` | Any process on the Mac can open a CONNECT tunnel through the app, but only to the Cloud Sync server on port 443. |
| R15 | low | Darwin notifications are unauthenticated | `Shared/Config.swift:203-228` | Any local process can post `com.ibrahimbisen.cloudsync.*` names and make the app/extension refresh, signal or re-read state. They carry no data, so the effect is extra work. |
| R16 | low | Keychain access by path | `Shared/Keychain.swift:72-84` | The ACL trusts the app and the extension by path (`SecTrustedApplicationCreateFromPath`); after an update macOS may ask again, or a moved app loses silent access. |

## State and observability

| # | Sev. | Risk | Where | What can happen |
|---|---|---|---|---|
| R17 | medium | SQLite errors are swallowed | `Shared/Store.swift` (many `try? db.run` / `try? db.rows`, e.g. `:204-211, 240`), busy timeout 5 s (`:19`) | A locked or broken DB makes writes vanish silently: a counter, a tombstone or a keep row can be lost without a log line. See [storage.md](storage.md). |
| R18 | low | Shared container falls back to the temp dir (Mac: fixed in 4.5.15, `Store()` fails instead) | `Shared/Config.swift:39-42`; Windows `windows/src/config.rs:33-40` | If the app group container is unavailable (Windows still; on the Mac only files, no database), the DB and files go to a temp directory without a warning, and app and extension may no longer see the same data. |
| R24 | low | Download of zips not reported to the health monitor | `Shared/FolderZip.swift:658-…` | Zip prefetch runs through `TransferGate` but its failures/successes do not feed `ServerHealth`, so the strike/hold logic does not see them. |
| R25 | low | Materialized-set drops logged only above 1000 | `Extension/SyncEngine.swift:135-140` | Smaller unexpected drops in macOS's list of local files are not written down. |
| R26 | low | Dead key | `Shared/Config.swift:79` | `Config.Key.lastError` is defined but never read or written. |
| R27 | low | App and extension judge reachability separately | `App/Reachability.swift:13-48`, `Extension/SyncEngine.swift:268` (`reportedUnreachable`) | The menu can say "online" while the extension is in a hold (or the reverse) until the next tick; the header precedence in [menu-counters.md](menu-counters.md) decides which one shows. |

## Numbering

R1–R27 are stable ids used from other files (`cli.md`, `flows.md` → R2, `network.md` → R4, `linux.md` → R21,
`windows.md` → R19, R20). Gaps in a table are entries listed under another heading.
