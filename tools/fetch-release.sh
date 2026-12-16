#!/bin/bash
# Cloud Sync release fetcher (runs every 10 minutes from a LaunchAgent, see tools/install-fetcher.sh).
#
# Checks the latest GitHub Release of the private repo with `gh` (its own sign-in; the token is never
# read or written here). If that release is newer than what is in DEST, it downloads the Mac, Windows
# and Linux files and the signed manifest (CloudSync-<v>-manifest.json, checked by the apps' updaters),
# checks them against SHA256SUMS and copies them into DEST (a CloudSync folder, so they upload to the
# server). Then it deals with old versions: see "DELETION RULE" below.
#
#   fetch-release.sh                    normal run (what the LaunchAgent does)
#   fetch-release.sh --dry-run          download and verify, but copy and delete nothing; list what it would do
#   fetch-release.sh --dest /abs/DIR    use another folder (for tests; must be an absolute path)
#   fetch-release.sh --tag v4.4.9-test  use this release instead of the latest
#   fetch-release.sh --prerelease       also consider prereleases when looking for the latest
#
# Settings can be changed in $CONFIG (shell syntax, read at every run), e.g. DELETE_OLD=1.
# Safety: the script never uses the working directory (it cds to / first). It only lists files with
# `find "$DEST/<dir>" -maxdepth 1` and deletes only through delete_path, which refuses anything that
# is not a plain file or folder inside DEST.
set -euo pipefail
export PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
cd /

# ---------------------------------------------------------------------------------------------
# Settings
REPO="ibrahimbisen/cloud-sync"
DEST="$HOME/Library/CloudStorage/CloudSync-CloudSync/Applications/Cloud Sync Application"
SUPPORT="$HOME/Library/Application Support/CloudSyncFetcher"
CONFIG="${CLOUDSYNC_FETCH_CONFIG:-$SUPPORT/config}"
LOG="$HOME/Library/Logs/CloudSyncFetcher.log"
CACHE="$HOME/Library/Caches/CloudSyncFetcher"
DELETE_OLD=0            # 0 = only log what would be deleted, 1 = really delete old versions (set it in $CONFIG)
INCLUDE_PRERELEASE=0

# DELETION RULE. A file is an "old version" when it is directly in one of OLD_DIRS (relative to
# DEST; "." is DEST itself; not recursive), its name matches one of OLD_GLOBS, and it is not one of
# the files of the release just fetched. Folders in OLD_DIRS (except ".") that end up empty are
# removed too. Names in PROTECT are never touched. Edit these lists (here or in $CONFIG).
OLD_DIRS=(
  "."
  "Older CloudSync Versions"
  "Windows"
)
OLD_GLOBS=(
  "Cloud Sync *.dmg"                # old Mac DMGs: Cloud Sync 4.4.8.dmg, Cloud Sync 3.1 (conflict …).dmg
  "CloudSync-*-mac.dmg"             # Mac DMGs from GitHub releases
  "CloudSync-*-windows-setup.exe"   # Windows installers from GitHub releases
  "CloudSync-*-linux[.-]*"          # Linux builds from GitHub releases (…-linux-x86_64.tar.gz)
  "CloudSync-*-manifest.json"       # signed release manifests (for the in-app updaters)
  "CloudSync-Setup-*.exe"           # old Windows installers
  "CloudSyncWin-source*.zip"        # old Windows source zips
)
PROTECT=(
  "Dev Files"
  ".claude"
)
# ---------------------------------------------------------------------------------------------

DRY_RUN=0
TAG=""
if [ -f "$CONFIG" ]; then . "$CONFIG"; fi
while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --dest) DEST="${2:?--dest needs a folder}"; shift ;;
    --tag) TAG="${2:?--tag needs a tag}"; shift ;;
    --prerelease) INCLUDE_PRERELEASE=1 ;;
    --log) LOG="${2:?--log needs a file}"; shift ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done

# DEST must be an absolute, plain path (no . or .. parts) and not a top-level or home folder.
DEST="${DEST%/}"
case "$DEST" in
  /*/*) ;;
  *) echo "refusing DEST '$DEST': must be an absolute folder path" >&2; exit 2 ;;
esac
case "$DEST/" in
  */./*|*/../*|*//*) echo "refusing DEST '$DEST': no . or .. parts allowed" >&2; exit 2 ;;
esac
if [ "$DEST" = "$HOME" ] || [ "$DEST" = "$HOME/Library" ]; then echo "refusing DEST '$DEST'" >&2; exit 2; fi

mkdir -p "$(dirname "$LOG")" "$CACHE"
# Keep the log small: when it passes 256 KB, keep the last 500 lines.
if [ -f "$LOG" ] && [ "$(stat -f %z "$LOG" 2>/dev/null || echo 0)" -gt 262144 ]; then
  tail -n 500 "$LOG" > "$LOG.tmp" && mv "$LOG.tmp" "$LOG"
fi
log() {
  local line
  line="$(date '+%Y-%m-%d %H:%M:%S') $*"
  echo "$line" >> "$LOG"
  if [ -t 1 ] || [ "$DRY_RUN" = 1 ]; then echo "$line"; fi
}
gh_err() { head -c 200 "$CACHE/gh.err" 2>/dev/null | tr '\n' ' '; }

# One run at a time (a run after wake-up can overlap a slow download).
LOCK="$CACHE/lock"
if ! mkdir "$LOCK" 2>/dev/null; then
  if [ -n "$(find "$LOCK" -maxdepth 0 -mmin +60 2>/dev/null)" ]; then
    rm -rf "$LOCK"; mkdir "$LOCK" || exit 0
  else
    exit 0
  fi
fi
WORK=""
cleanup() { rm -rf "$LOCK"; if [ -n "$WORK" ]; then rm -rf "$WORK"; fi; }
trap cleanup EXIT

if [ "$DRY_RUN" = 1 ]; then log "--- dry run (nothing is copied or deleted) dest=$DEST"; fi

if ! command -v gh >/dev/null; then log "ERROR: gh not found"; exit 1; fi
if [ ! -d "$DEST" ]; then log "dest folder not available (CloudSync not mounted?): $DEST"; exit 0; fi
if ! ls "$DEST" >/dev/null 2>&1; then log "ERROR: cannot read $DEST (permission?)"; exit 1; fi

# --- Which release? ------------------------------------------------------------------------------
if [ -z "$TAG" ]; then
  if [ "$INCLUDE_PRERELEASE" = 1 ]; then
    query=(gh release list -R "$REPO" --exclude-drafts --limit 1 --json tagName --jq '.[0].tagName // ""')
  else
    query=(gh release view -R "$REPO" --json tagName --jq .tagName)
  fi
  if ! TAG=$("${query[@]}" 2>"$CACHE/gh.err"); then
    if grep -qi 'release not found' "$CACHE/gh.err"; then exit 0; fi   # no release yet
    log "cannot reach GitHub (offline?), will retry: $(gh_err)"
    exit 0
  fi
  if [ -z "$TAG" ]; then exit 0; fi
fi
VERSION="${TAG#v}"

# --- What does DEST have? ------------------------------------------------------------------------
version_of() {  # file name -> version, or nothing
  local v
  case "$1" in
    CloudSync-*-mac.dmg) v="${1#CloudSync-}"; echo "${v%-mac.dmg}" ;;
    "Cloud Sync "*.dmg) v="${1#Cloud Sync }"; v="${v%.dmg}"; case "$v" in *" "*) ;; *) echo "$v" ;; esac ;;
  esac
  return 0
}
HAVE=""
while IFS= read -r -d '' f; do
  v=$(version_of "$(basename "$f")")
  if [ -n "$v" ]; then HAVE=$(printf '%s\n%s\n' "$HAVE" "$v" | sed '/^$/d' | sort -V | tail -1); fi
done < <(find "$DEST" -mindepth 1 -maxdepth 1 -type f -name '*.dmg' -print0)

if ! ASSETS=$(gh release view "$TAG" -R "$REPO" --json assets --jq '.assets[].name' 2>"$CACHE/gh.err"); then
  log "cannot read release $TAG (offline?), will retry: $(gh_err)"; exit 0
fi
VERSION_RE=$(printf '%s' "$VERSION" | sed 's/[.]/\\./g')
FILES=$(printf '%s\n' "$ASSETS" | grep -E "^CloudSync-$VERSION_RE-(mac\.dmg|windows-setup\.exe|linux[.-][A-Za-z0-9._-]+|manifest\.json)$" || true)
if [ -z "$FILES" ] || ! printf '%s\n' "$ASSETS" | grep -qx SHA256SUMS; then
  log "release $TAG has no CloudSync files or no SHA256SUMS, skipping"; exit 0
fi

# The small signed manifest goes first, so it is in the folder before the disk image the updaters look for.
FILES=$({ printf '%s\n' "$FILES" | grep -E -- '-manifest\.json$' || true; printf '%s\n' "$FILES" | grep -Ev -- '-manifest\.json$' || true; })

missing=""
while IFS= read -r f; do
  if [ ! -f "$DEST/$f" ]; then missing="$missing $f"; fi
done <<< "$FILES"
newest=$(printf '%s\n%s\n' "${HAVE:-0}" "$VERSION" | sort -V | tail -1)
CHANGED=0
if [ -n "$missing" ] && { [ "$newest" = "$VERSION" ] || [ -z "$HAVE" ]; }; then
  log "release $TAG is new (folder has ${HAVE:-nothing}); fetching:$missing"
  WORK=$(mktemp -d "$CACHE/dl.XXXXXX")
  if ! gh release download "$TAG" -R "$REPO" -D "$WORK" -p 'CloudSync-*' -p SHA256SUMS 2>"$CACHE/gh.err"; then
    log "download failed (offline?), will retry: $(gh_err)"; exit 0
  fi
  # Every file must be listed in SHA256SUMS and match.
  while IFS= read -r f; do
    if ! awk -v f="$f" '$2 == f { ok = 1 } END { exit !ok }' "$WORK/SHA256SUMS"; then log "ERROR: $f is not in SHA256SUMS, nothing copied"; exit 1; fi
  done <<< "$FILES"
  if ! (cd "$WORK" && grep -E "  CloudSync-" SHA256SUMS | shasum -a 256 -c - >/dev/null 2>"$CACHE/sha.err"); then
    log "ERROR: checksum mismatch, nothing copied: $(head -c 300 "$CACHE/sha.err" | tr '\n' ' ')"; exit 1
  fi
  log "checksums OK for $(printf '%s\n' "$FILES" | tr '\n' ' ')"
  if [ "$DRY_RUN" = 1 ]; then
    while IFS= read -r f; do log "would copy $f -> $DEST/"; done <<< "$FILES"
  else
    while IFS= read -r f; do
      if cp -X "$WORK/$f" "$DEST/.$f.part" && mv -f "$DEST/.$f.part" "$DEST/$f"; then
        log "copied $f"
      else
        log "ERROR: copy of $f failed"; rm -f "$DEST/.$f.part"; exit 1
      fi
    done <<< "$FILES"
    CHANGED=1
  fi
elif [ "$newest" != "$VERSION" ]; then
  exit 0   # folder already has something newer than the release
fi

# --- Old versions --------------------------------------------------------------------------------
# Every run (so a cleanup that failed half-way is finished later); quiet when there is nothing to do.
REALLY=0
if [ "$DELETE_OLD" = 1 ] && [ "$DRY_RUN" = 0 ]; then REALLY=1; fi

is_current() { printf '%s\n' "$FILES" | grep -qxF "$1"; }
is_protected() { local p; for p in "${PROTECT[@]}"; do if [ "$1" = "$p" ]; then return 0; fi; done; return 1; }
# The only place that deletes anything. $1 = absolute path; $2 = file|dir.
delete_path() {
  local p="$1" kind="$2" rel
  case "$p" in "$DEST"/?*) ;; *) log "ERROR: refusing to delete '$p' (not inside $DEST)"; exit 1 ;; esac
  rel="${p#"$DEST"/}"
  case "/$rel/" in */./*|*/../*|*//*) log "ERROR: refusing to delete '$p' (. or .. in path)"; exit 1 ;; esac
  if is_protected "${rel%%/*}" || is_protected "$(basename "$p")"; then log "ERROR: refusing to delete protected '$rel'"; exit 1; fi
  if [ -L "$p" ]; then log "ERROR: refusing to delete symlink '$rel'"; exit 1; fi
  if [ "$REALLY" != 1 ]; then
    if [ "$kind" = dir ]; then log "would delete folder $rel (empty by then)"; else log "would delete $rel"; fi
    return 0
  fi
  if [ "$kind" = file ] && [ -f "$p" ]; then
    if rm -f -- "$p"; then log "deleted $rel"; else log "ERROR: could not delete $rel"; fi
  elif [ "$kind" = dir ] && [ -d "$p" ]; then
    rm -f -- "$p/.DS_Store" 2>/dev/null || true
    if rmdir -- "$p"; then log "deleted empty folder $rel"; else log "ERROR: could not delete folder $rel"; fi
  fi
  return 0
}

OLD=()
for d in "${OLD_DIRS[@]}"; do
  if is_protected "$d"; then continue; fi
  if [ "$d" = "." ]; then dir="$DEST"; else dir="$DEST/$d"; fi
  if [ ! -d "$dir" ] || [ -L "$dir" ]; then continue; fi
  while IFS= read -r -d '' f; do
    b=$(basename "$f")
    if [ "$d" = "." ] && is_current "$b"; then continue; fi
    if is_protected "$b"; then continue; fi
    for g in "${OLD_GLOBS[@]}"; do
      # shellcheck disable=SC2254  # $g is a pattern on purpose; `case` does no splitting or globbing of files
      case "$b" in $g) OLD+=("$f"); break ;; esac
    done
  done < <(find "$dir" -mindepth 1 -maxdepth 1 -type f -print0 | sort -z)
  if ! find "$dir" -mindepth 1 -maxdepth 1 >/dev/null 2>&1; then log "could not list $d (busy?), will retry"; exit 0; fi
done

if [ ${#OLD[@]} -eq 0 ]; then if [ "$CHANGED" = 1 ] || [ "$DRY_RUN" = 1 ]; then log "no old versions to remove"; fi; exit 0; fi
for f in "${OLD[@]}"; do delete_path "$f" file; done
for d in "${OLD_DIRS[@]}"; do
  if [ "$d" = "." ] || is_protected "$d" || [ ! -d "$DEST/$d" ] || [ -L "$DEST/$d" ]; then continue; fi
  # Is the folder empty once the files above are gone?
  rest=""
  while IFS= read -r -d '' x; do
    keep=1
    for f in "${OLD[@]}"; do if [ "$x" = "$f" ]; then keep=0; fi; done
    if [ $keep = 1 ]; then rest="$x"; break; fi
  done < <(find "$DEST/$d" -mindepth 1 ! -name .DS_Store -print0 2>/dev/null)
  # A folder that cannot be listed right now is never treated as empty.
  if ! find "$DEST/$d" -mindepth 1 >/dev/null 2>&1; then log "could not list $d (busy?), will retry"; continue; fi
  if [ -z "$rest" ]; then delete_path "$DEST/$d" dir; fi
done
if [ "$REALLY" != 1 ]; then log "deletion is OFF (DELETE_OLD=0 or --dry-run); nothing was deleted"; fi
exit 0
