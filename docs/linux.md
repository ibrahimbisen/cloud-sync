# Linux client (`linux/`)

A separate Rust program (`cloudsync`), not a port of the Mac app: no virtual file system, no placeholders.
It keeps an ordinary local folder in **two-way sync** with a WebDAV folder by comparing three lists
(local scan, server listing, last synced state). One binary, a CLI, optionally run as a systemd user service.

Source: `linux/src/` (`main.rs` CLI, `dav.rs` WebDAV, `propfind.rs` folder list reader, `engine.rs` the pass, `plan.rs` decisions, `state.rs`
SQLite, `config.rs` settings and password, `trash.rs`, `blocklist.rs`, `update.rs` / `github.rs` / `update_notice.rs`),
`linux/cloudsync.service`. All line numbers are against main `520b7d5`.

## Processes

| Process | Started by | Lifetime |
|---|---|---|
| `cloudsync run` | systemd user unit `cloudsync.service` (`ExecStart=%h/.local/bin/cloudsync run`, `Restart=on-failure`, `RestartSec=30`, `Nice=10`, `IOSchedulingClass=idle`) or by hand | forever: loop below |
| `cloudsync sync` | the user | one pass, then exit |
| other commands | the user | short |
| `systemctl --user daemon-reload / enable --now cloudsync.service` | `cloudsync install-service` (`main.rs:437-459`) | child processes |

Only one `sync`/`run` at a time per user: an exclusive lock on `data_dir/lock` (`take_lock`, `main.rs:154-161`);
`status` only probes it (`is_running`, `main.rs:163-169`).

## Network (every request)

All requests go through `ureq` agents built in `agent()` (`dav.rs:111-121`): connect timeout **15 s**,
response timeout **120 s** (a second "slow" agent with **3600 s** for joining chunks), body timeout **600 s**,
User-Agent `CloudSync/<version> (Linux)`, the platform's certificate store, HTTP status not treated as error
(mapped by `check`, `dav.rs:71-84`). Basic auth on every request (`basic`, `dav.rs:330`). No retries inside a
request: a failure ends that action, the next pass tries again.

| # | Request | Code | Sent when | Headers / body | Answer handling |
|---|---|---|---|---|---|
| L1 | `PROPFIND Depth: 1` | `propfind`, `dav.rs:164-180` | every pass, per changed folder (`list_remote`, `engine.rs:202-244`); update check | props: `getlastmodified`, `getetag`, `getcontentlength`, `resourcetype`, `oc:fileid` (no `oc:size`, no permissions) | 207 read while it arrives (`read_propfind` → `propfind.rs`, crate `xml`; up to 512 MB of text, not held in memory); cut or broken answer = error, never a shorter list (cut → "unreachable", not XML → `Bad`); `fileid` present = Nextcloud ("nc"), enables the ETag cache |
| L2 | `PROPFIND Depth: 0` | `stat`, `dav.rs:182-193` | login (root check), after upload without ETag, conflict (current server copy), conflict-name probe, `MKCOL` 405 check | same body | single entry |
| L3 | `GET` | `get`, `dav.rs:195-224` | `Download` action, conflict (fetch server copy), update manifest | `Accept-Encoding: identity` | streamed to `.cloudsync-<pid>-<n>.part`, returns `ETag` header. Own agent (`download_agent`): **no total body limit**, 5 min per read (R28) |
| L4 | `PUT` | `put`, `dav.rs:226-248` | `Upload`, conflict copy upload | `If-Match: "<etag>"` when replacing, else `If-None-Match: *`; `X-OC-Mtime` | 412 → `Precondition` (→ conflict path) |
| L5 | chunked upload v2 | `put_chunked` (`dav.rs`) | files ≥ **64 MB** (chunks of **16 MB**), only when the URL has the Nextcloud `/remote.php/dav/files/` shape (`uploads_base`) | `stat` before the upload and again right before the `MOVE` (must still be the ETag replaced, or absent for a new file); `MKCOL uploads/<user>/<id>` with `Destination`; `PUT` chunks with `OC-Total-Length`; `MOVE .file` with `If: <target> (["etag"])` + `Overwrite: T`, or `Overwrite: F` for a new file, on the slow agent (no `If-Match`: it would be checked against the `.file` and always fail) | 412 (or 404 with an edit's target gone) → conflict path; other 404 → target asked, upload restarted once; failure → `DELETE` of the upload folder |
| L6 | `MKCOL` | `mkcol`, `dav.rs:303-308` | `MkcolRemote` action | — | 405 → `Exists`, then `stat` must say folder |
| L7 | `DELETE` | `delete` (`dav.rs`); folders: `delete_remote_folder` (`engine.rs`) | `DeleteRemote` action | files: `If-Match: "<etag of the listing>"`; folders: **no `If-Match`** (Nextcloud answers 412 to it on a folder), sent only after `list_tree` (L1 per folder, level by level, ≤ 2000 folders) found every item below in `synced` (files at the same ETag) | 404 = done; file 412 → "changed on the server meanwhile"; folder refused (unknown/changed item, changed while listed, 412) → its `synced` rows dropped, so the next pass downloads it again, reported as an error; refuses the root |
| L8 | `GET /ocs/v2.php/cloud/user?format=json` | `nextcloud_user_id`, `dav.rs:344-363` | `login` only | `OCS-APIRequest: true` | user id for the WebDAV URL; not Nextcloud → `None` |
| L9 | latest release + manifest | `update_notice::check`, `github.rs` | `run` every **30 min**, `check-update`, `status` reads the cached result | `GET https://api.github.com/repos/ibrahimbisen/cloud-sync/releases/latest`, then the manifest from `github.com` (redirect to any `https` host); no login is sent | 404 = private or no release; see [updater.md](updater.md#when-there-is-no-answer) |

No `MOVE` for renames: a local rename is an upload of the new name plus a delete of the old one; a server rename
is a download plus a local delete. No `status.php`, no DNS tricks, no relay, no proxy handling beyond `ureq`'s.

## The sync pass (`Engine::sync_once`, `engine.rs:246-326`)

1. Folder missing but state not empty → **stop** ("it would look like everything was deleted"), `engine.rs:264-272`.
2. `list_remote` (`engine.rs:202-244`): walk the server with Depth 1 from the root. A folder whose ETag equals the
   cached one (and the server is Nextcloud) is **not** listed again: its subtree is copied from the `remote` table.
   A full walk without cache at most every **30 min** (`FULL_LIST_EVERY`, `engine.rs:25`; `meta.last_full_list`).
   Blocked paths are not listed.
3. `scan_local` (`engine.rs`): walks the folder; skips `.cloudsync-*.part` temp files; symlinks, sockets,
   unreadable entries and blocked paths become "opaque" (left alone on both sides; `hides` says what an opaque folder
   covers). An entry of the **top** folder that cannot be read ends the pass with an error (4.5.18): what was not
   read is not taken for deleted here, so nothing is deleted on the server.
4. `plan::plan` (`plan.rs:116-195`): three-way decision per path:
   new on one side → upload/mkcol or download/mkdir; changed on one side → copy that way; changed on both →
   `Conflict`; deleted on one side and unchanged on the other → delete on the other side; deleted on one side but
   edited on the other → **the edit wins**; folder deleted on one side with new things inside on the other → kept.
   File on one side and folder on the other → `Skip`.
5. Mass-delete guard (`plan::mass_delete_reason`, `plan.rs:214-236`): holds back **all deletions** of the pass when
   the local folder is empty but server items would be deleted, the server is empty but local items would be
   deleted, or more than `max(n/2, 500)` items would be deleted on either side. Override:
   `cloudsync sync --allow-mass-delete`.
6. Actions applied in order (`apply`, `engine.rs:328-419`); a failed folder creation skips everything below it;
   a fatal error ends the pass: 401, or "unreachable" (502-504, timeout) when the root also does not answer a Depth 0 `PROPFIND` (`server_down`) or after 5 in a row; a 502/504 on one file or folder only fails that item (R29). A folder the server will not list (403, 423, 5xx) does not end the pass: it is reported in the pass's errors, nothing below it is downloaded or deleted, and neither it nor a folder above it is kept in the saved list, so the next pass lists them again (`list_remote`, `sync_inner`; tests `linux/tests/listing.rs`, `linux/tests/kept.rs`). (Before 4.5.18 the folders above stayed in the saved list: a folder two levels down that failed once looked deleted at the next pass, R46.)
7. `remote` table replaced with the new listing; `meta.last_sync`, `last_result`, `last_ok` written.

Edge cases handled in code:
- Download goes to a temp file and is renamed over the target only if the local file is still exactly as
  planned (size + mtime), `install`, `engine.rs:451-462`.
- Upload refuses a file that changed since the scan (`engine.rs:470-488`); a change during the upload is
  caught on the next pass (the row keeps the old size/time).
- Local delete goes to the freedesktop Trash (`~/.local/share/Trash/files` + `info`, `trash.rs`), or for an item on another
  file system to that file system's `$topdir/.Trash-$uid`. Never deleted permanently: if no trash takes it, it stays,
  the error is reported and the next pass tries again (the `synced` row is kept). Details (R22): the name is reserved
  with a new `.trashinfo`, and a name already in `files/` (a leftover without info) is never replaced: the next `.N` is
  used. Names over 200 bytes are cut (extension kept, `~hash` added; the original is in `Path=`). `Path=` is
  percent-encoded from the raw bytes (non-UTF-8 names work), `.Trash-$uid` uses `getuid()`. An item that fails is
  not retried for 1 minute, doubling up to 1 hour (`InBackoff`): it is reported once per try, not on every pass.
- Chunked upload: a 404 (upload folder or `.file` expired) asks the target: present (edit) or free (new file) →
  the upload restarts once; an edit whose target is gone stays a conflict (R4). A `PUT` that landed but whose
  `synced` row was not written needs no special case here: the retry's 412 goes to `conflict`, which sees the same
  size and second (or the same bytes) and just records the ETag.
- A folder deleted (or renamed) on the server that holds never-synced items here (skip list: `.git`, `node_modules`…;
  links; names that are not UTF-8): only the synced items go to the trash (`trash_synced_below`), the folder and its
  row stay for the rest, and nothing is sent to the server for it (`survey`; the action is dropped before the
  mass-delete check). Until 4.5.17 the whole folder went to the trash. Once the kept items are gone, the folder goes too.
- A listing with no entry of the asked folder (an empty 207, hrefs outside the account's path, another folder's
  listing) is an error, not an empty folder: the folder is left alone this pass (the root: the pass fails).
- The skip list is read again before every pass of `cloudsync run` (`reload_blocklist` in `lib.rs` →
  `Engine::set_blocklist`; test `an_edited_skip_list_applies_at_the_next_pass` in `tests/webdav.rs`). Only a missing file
  means the defaults; a file that can't be read is an error at start and keeps the last good list while running
  (it used to be overwritten with the defaults). Bytes that are not UTF-8 and a byte order mark are tolerated.
- Folder deletes: the whole tree is synced on every pass, so a never-opened folder does not exist here; an unknown
  item below a folder is another device's and refuses the deletion (no "list and record" step, unlike Windows).
- Conflict (`engine.rs:490-528`): same size + same second → same file; else download the server copy, compare
  bytes (`same_content`, `engine.rs:546`); different → local file renamed `name (conflict YYYY-MM-DD[ n]).ext`
  (`plan::conflict_name`, `plan.rs:239`; free name checked locally, in the listing and with `stat`, up to 50),
  server version installed under the original name, the copy uploaded with `If-None-Match: *`.
- Hunt 7 additions: names from the server with `..`, `.`, an empty part or NUL are dropped in `parse_propfind` (R30); a server file named `.cloudsync-*.part` is never listed (the scan deletes such names); a download keeps the mode of the file it replaces (`install`); a local folder is walked again right before it goes to the trash (`unsynced_below`) and kept if something in it is new (R31); a clock set back no longer freezes the ETag cache; conflict copy names are cut to 250 bytes.
- 4.5.18: a name with a percent sign (`100%25 done.txt` on the wire) is decoded once, also when the server sends
  full URLs as hrefs (`dav::entry`, `raw_url_path`; it was decoded twice, which gave another name: the local copy
  went to the trash and the wrong name could not be downloaded). The skip list compares names in one Unicode form
  (NFC, crate `unicode-normalization`), so `é` typed as one character matches a name stored as `e` + accent. The
  conflict copy of `a.tar.gz` is `a (conflict …).tar.gz`. A folder list is read while it arrives (`propfind.rs`,
  crate `xml`), not held whole in memory. A folder made where a synced file was (the other side deleted the file)
  is a new folder, also when it is empty (`plan.rs`: before, an empty one went to the trash, or was deleted on the
  server). A download gets its row from the size and time read before the file gets its name (`install`).
- State DB damaged (`quick_check`, not a database): moved to `state.sqlite.corrupt-<time>`, a new empty one is made, the next pass is a first sync (R32).
- Changing server, user or folder (`pairing` meta) clears the state DB (`engine.rs:127-131`); a changed block
  list clears the remote cache (`engine.rs:132-135`).

## Timers

| # | Loop | Code | Interval | What it does |
|---|---|---|---|---|
| LT1 | `run` main loop | `main.rs:272-330` | every `interval_secs` (config, default **60 s**, `--interval`, minimum **5 s**) | one sync pass |
| LT2 | after 401 | `main.rs` | `max(interval, 300 s)` | wait longer after an auth failure; first the saved sign-in is re-read and a changed password or setting is used at once (`credentials_changed`, R33) |
| LT3 | file watcher | `start_watcher`, `main.rs:332-360` (`notify`, inotify) | on any change in the folder, after **2 s** settle | wakes LT1 early (events drained). Events only in skip-list paths, partial downloads or non-UTF-8 names are ignored (`engine::event_matters`); a failed start is retried after 10 min |
| LT4 | update notice | `main.rs:292-303` | first pass, then every **30 min** (`update::CHECK_INTERVAL_SECS`) | L9; logs a new version once per version |
| LT5 | full server walk | `engine.rs:25, 202-206` | at most every **30 min** | ignores the ETag cache |
| LT6 | keyring call limit | `config.rs` `keyring::with_timeout` | **10 s** per call | a locked Secret Service can't hang the service |
| LT7 | systemd restart | `cloudsync.service` | **30 s** after a crash | `Restart=on-failure` |

## Local storage

| What | Where | Code |
|---|---|---|
| Settings | `$XDG_CONFIG_HOME/cloudsync/config.json` (`~/.config/cloudsync/`): `dav_url`, `user`, `folder`, `interval_secs` | `config.rs:30-80` |
| Block list | `~/.config/cloudsync/blocklist.txt` (gitignore-style, same rules as Mac) | `config.rs:42`, `blocklist.rs` |
| Password | 1. env `CLOUDSYNC_PASSWORD`; 2. file `~/.config/cloudsync/password` (mode 0600); 3. Secret Service, service `CloudSync`, account `user@server` | `load_password`, `config.rs:145-156`; `store_password` prefers the keyring and deletes the file when the keyring round-trips |
| State DB | `$XDG_DATA_HOME/cloudsync/state.sqlite` (WAL, busy timeout **10 s**; a damaged file is set aside, see above) | `state.rs:18-40` |
| Lock | `~/.local/share/cloudsync/lock` | `main.rs:154-161` |
| Update notice | `~/.local/share/cloudsync/update.json` (0600) | `update_notice.rs:26-30, 84` |
| Download temps | `<folder>/<dir>/.cloudsync-<pid>-<n>.part` | `engine.rs:22-23, 421-425` |
| Trash | `~/.local/share/Trash/{files,info}`; other file systems: `$topdir/.Trash-$uid/{files,info}` | `trash.rs` |
| Log | stderr only (journal under systemd) | `main.rs:118-120` |
| Service unit | `~/.config/systemd/user/cloudsync.service` | `main.rs:437-459` |

State tables (`state.rs:18-23`):

| Table | Columns | Meaning |
|---|---|---|
| `synced` | `path` PK, `isdir`, `etag`, `size`, `mtime_ns` | what both sides agreed on after the last pass (the "base") |
| `remote` | `path` PK, `isdir`, `etag`, `size`, `mtime`, `nc` | the last server listing (ETag cache for LT5) |
| `meta` | `k` PK, `v` | `pairing`, `blocklist`, `last_full_list`, `last_sync`, `last_result`, `last_ok` |

## CLI

`HELP` at `main.rs:19-40`, dispatch `run_cli`, `main.rs:54-84`.

| Command | Code | Talks to | Notes |
|---|---|---|---|
| `login [--server URL] [--user NAME] [--folder DIR] [--password-stdin] [--dav-url URL]` | `main.rs:171-250` | L8, L2 | prompts for what is missing (a bare host gets `https://`; password read from stdin when not a terminal, else `rpassword`); `--dav-url` skips the OCS lookup (any WebDAV server); finds the user id over OCS, builds the WebDAV URL, checks the root, stores the password (keyring or 0600 file), writes `config.json` |
| `sync [--allow-mass-delete]` | `main.rs:259-270` | L1-L7 | one pass under the lock; prints the report; exit 1 on errors |
| `run [--interval SECONDS]` | `main.rs:272-330` | all | the loop above |
| `status` | `main.rs:362-407` | local only | server, user, folder, where the password is, running or not, counts and last results from `meta`, cached update notice |
| `check-update` | `main.rs:409-420` | L9 | **announces only**; Linux never installs anything itself |
| `logout` | `main.rs:422-435` | local only | deletes the password (keyring + file) and the state DB (+ `-wal`, `-shm`); files stay |
| `install-service` | `main.rs:437-459` | systemd | writes the unit with the real binary path, `daemon-reload`, `enable --now` |
| `version` / `--version` / `-V`, `help` | `main.rs:54-84` | — | |

## Updates

Linux uses the same GitHub Releases as the other clients (`update.rs` and `github.rs` are the same files as on Windows;
`CHECK_INTERVAL_SECS` 30 min, same ed25519 trusted key). A newer `CloudSync-<v>-linux-x86_64.tar.gz` is announced
**only** when its signed manifest is there, verifies and lists the file (`update_notice::check`). The notice holds the
download address and the SHA-256 to check by hand; the file itself is not downloaded or installed. No sign-in is needed
and any WebDAV server will do. A check that fails keeps the notice there is.

## Differences from the Mac app worth knowing

- Real files, not placeholders: everything on the server is downloaded.
- Deletions go both ways but are guarded by the mass-delete check; a folder deleted here is also checked against a
  fresh server listing (every item below must be in `synced`, files at the same ETag), stricter than the Mac's
  "unknown below" (no blind spots for never-listed sub-folders).
- Conflict copies are named with the date only (Mac adds more detail); same-content check by bytes.
- Folder `DELETE` carries no `If-Match` (like the Mac app since Nextcloud answers **412** to any `If-Match` on a
  folder, `Extension/SyncEngine.swift:1367`); the tree check above replaces it. See [risks.md](risks.md) R21.
