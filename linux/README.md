# Cloud Sync for Linux

Keeps a folder (default `~/CloudSync`) in two-way sync with your Nextcloud over WebDAV.
Every file is a normal local file: there is no files-on-demand.
It is a single static binary for x86_64 that runs on any distribution.

## Install

```sh
tar xzf CloudSync-*-linux-x86_64.tar.gz
cd CloudSync-*-linux-x86_64
install -Dm755 cloudsync ~/.local/bin/cloudsync   # make sure ~/.local/bin is on your PATH
```

## Sign in

Create an app password in Nextcloud first: **Settings > Security > Devices & sessions > Create new app password**.

```sh
cloudsync login                       # asks for the server, user name and app password
cloudsync login --server https://cloud.example.com --user jdoe --folder ~/CloudSync
```

The password goes into the desktop keyring (Secret Service: GNOME Keyring, KWallet). On a machine
without one, it is kept in `~/.config/cloudsync/password` (readable only by you).

## Sync

```sh
cloudsync sync               # sync once
cloudsync run                # keep syncing: on every local change, and every 60 s for server changes
cloudsync status             # account, folder, last sync and its result
cloudsync install-service    # run `cloudsync run` in the background at every login (systemd user service)
journalctl --user -u cloudsync -f   # follow the service log
cloudsync logout             # forget the password and the sync state (your files stay)
```

Without `install-service`, copy `cloudsync.service` to `~/.config/systemd/user/` and run
`systemctl --user daemon-reload && systemctl --user enable --now cloudsync`.
To keep it running when you are logged out: `loginctl enable-linger $USER`.

## How it decides

A small database (`~/.local/share/cloudsync/state.sqlite`) remembers each file as it was at the last
sync: the server's ETag and the local size and time. Each pass compares the folder, the server and
that state:

- New or changed on one side: copied to the other side.
- Changed on both sides: both are kept. The server's version keeps the name; yours becomes
  `name (conflict YYYY-MM-DD).ext` and is uploaded too (the same naming as the Mac app).
- Deleted on one side and unchanged on the other: deleted there too. On the server it goes to the
  Nextcloud trash bin, on this machine to your desktop trash.
- Deleted on one side but edited on the other: the edit wins and is copied back.
- Something missing on one side is **only** deleted on the other when the state proves it was
  synced before. The first sync, and the first sync of a folder that already has files, never
  deletes anything: it merges both sides.
- If a pass would delete a lot at once (the folder is empty or missing, e.g. a drive that is not
  mounted), it holds the deletions back. Run `cloudsync sync --allow-mass-delete` if you meant it.
- Uploads use If-Match / If-None-Match, so an upload never replaces a server change it has not seen.

## Skip list

`~/.config/cloudsync/blocklist.txt`, gitignore-style, one pattern per line. Defaults (as on the Mac):
`node_modules`, `.git`, `.DS_Store`, `.venv`, `__pycache__`, `dist`, `build`, `.next`, `*.tmp`, `*.log`,
`.Trash*`, `~$*`. A trailing `/` matches folders only, a leading `/` anchors to the sync folder,
`**` matches any number of folders. Skipped items are never uploaded, downloaded or deleted: when another device
deletes or renames their folder, they stay where they are and only the synced files go to the trash. An edit of the
file applies at the next pass of `cloudsync run` (no restart). Names are compared in one Unicode form, so a pattern
with `é` matches the name however the file system stores it.

## Limits

- One account and one folder per user.
- Renames and moves are sent as a delete plus a new copy (the old name goes to the trash).
- Symbolic links, sockets and names that are not UTF-8 are left alone (not synced).
- A file that is a folder on the other side is skipped and reported.
- Server changes are noticed at the next check (every 60 s; `cloudsync run --interval N`).
- No tray icon: use `cloudsync status` or the journal.

## Build

```sh
cargo test
cargo build --release --target x86_64-unknown-linux-musl   # needs musl-tools
```

The integration test (`tests/webdav.rs`) runs against a local WebDAV server, never a real account:

```sh
python3 -m venv /tmp/dav && /tmp/dav/bin/pip install wsgidav cheroot
/tmp/dav/bin/wsgidav --config tests/wsgidav.yaml --root "$(mktemp -d)" &
CLOUDSYNC_TEST_DAV=http://127.0.0.1:8765 CLOUDSYNC_TEST_USER=alice CLOUDSYNC_TEST_PASS=s3cret \
  cargo test --test webdav -- --test-threads=1
```

GitHub Actions (`.github/workflows/linux.yml`) runs both and builds `CloudSync-<version>-linux-x86_64.tar.gz`.
