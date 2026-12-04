#!/bin/bash
# Cloud Sync release fetcher (runs every 10 minutes from a LaunchAgent, see tools/install-fetcher.sh).
#
# Checks the latest GitHub Release of the private repo with `gh` (its own sign-in; the token is never
# read or written here). If that release is newer than what is in DEST, it downloads the Mac, Windows
# and Linux files, checks them against SHA256SUMS and copies them into DEST (a CloudSync folder, so
# they upload to the server). Then it deals with old versions: see "DELETION RULE" below.
#
#   fetch-release.sh                    normal run (what the LaunchAgent does)
#   fetch-release.sh --dry-run          download and verify, but copy and delete nothing; list what it would do
#   fetch-release.sh --dest DIR         use another folder (for tests)
#   fetch-release.sh --tag v4.4.9-test  use this release instead of the latest
#   fetch-release.sh --prerelease       also consider prereleases when looking for the latest
#
# Settings can be changed in $CONFIG (shell syntax, read at every run), e.g. DELETE_OLD=1.
set -uo pipefail
export PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"

# ---------------------------------------------------------------------------------------------
# Settings
REPO="ibrahimbisen/cloud-sync"
DEST="$HOME/Library/CloudStorage/CloudSync-CloudSync/Applications/Cloud Sync Application"
SUPPORT="$HOME/Library/Application Support/CloudSyncFetcher"
CONFIG="$SUPPORT/config"
LOG="$HOME/Library/Logs/CloudSyncFetcher.log"
CACHE="$HOME/Library/Caches/CloudSyncFetcher"
DELETE_OLD=0            # 0 = only log what would be deleted, 1 = really delete old versions
INCLUDE_PRERELEASE=0

# DELETION RULE. A file is an "old version" when it is in one of OLD_DIRS (relative to DEST, "." is
# DEST itself, not recursive), its name matches one of OLD_GLOBS, and it is not one of the files of
# the release just fetched. Folders in OLD_DIRS (except ".") that end up empty are removed too.
# Anything in PROTECT is never touched. Edit these lists (here or in $CONFIG) to change the rule.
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
  "CloudSync-Setup-*.exe"           # old Windows installers
  "CloudSyncWin-source*.zip"        # old Windows source zips
)
PROTECT=(
  "Dev Files"
  ".claude"
)
# ---------------------------------------------------------------------------------------------

DRY_RUN=0; TAG=""
[ -f "$CONFIG" ] && . "$CONFIG"
while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --dest) DEST="$2"; shift ;;
    --tag) TAG="$2"; shift ;;
    --prerelease) INCLUDE_PRERELEASE=1 ;;
    --log) LOG="$2"; shift ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done

mkdir -p "$(dirname "$LOG")" "$CACHE"
# Keep the log small: when it passes 256 KB, keep the last 500 lines.
if [ -f "$LOG" ] && [ "$(stat -f %z "$LOG" 2>/dev/null || echo 0)" -gt 262144 ]; then
  tail -n 500 "$LOG" > "$LOG.tmp" && mv "$LOG.tmp" "$LOG"
fi
log() { local line; line="$(date '+%Y-%m-%d %H:%M:%S') $*"; echo "$line" >> "$LOG"; [ -t 1 ] || [ "$DRY_RUN" = 1 ] && echo "$line"; return 0; }

# One run at a time (a run after wake-up can overlap a slow download).
LOCK="$CACHE/lock"
if ! mkdir "$LOCK" 2>/dev/null; then
  if [ -n "$(find "$LOCK" -maxdepth 0 -mmin +60 2>/dev/null)" ]; then rm -rf "$LOCK"; mkdir "$LOCK" || exit 0
  else exit 0; fi
fi
WORK=""
cleanup() { rm -rf "$LOCK"; [ -n "$WORK" ] && rm -rf "$WORK"; }
trap cleanup EXIT

[ "$DRY_RUN" = 1 ] && log "--- dry run (nothing is copied or deleted) dest=$DEST"

if ! command -v gh >/dev/null; then log "ERROR: gh not found"; exit 1; fi
if [ ! -d "$DEST" ]; then log "dest folder not available (CloudSync not mounted?): $DEST"; exit 0; fi
if ! ls "$DEST" >/dev/null 2>&1; then log "ERROR: cannot read $DEST (permission?)"; exit 1; fi

# --- Which release? ------------------------------------------------------------------------------
if [ -z "$TAG" ]; then
  if [ "$INCLUDE_PRERELEASE" = 1 ]; then
    TAG=$(gh release list -R "$REPO" --exclude-drafts --limit 1 --json tagName --jq '.[0].tagName // ""' 2>"$CACHE/gh.err")
  else
    TAG=$(gh release view -R "$REPO" --json tagName --jq .tagName 2>"$CACHE/gh.err")
  fi
  rc=$?
  if [ $rc -ne 0 ]; then
    if grep -qi 'release not found' "$CACHE/gh.err"; then exit 0; fi   # no release yet
    log "cannot reach GitHub (offline?), will retry: $(head -c 200 "$CACHE/gh.err" | tr '\n' ' ')"
    exit 0
  fi
  [ -n "$TAG" ] || exit 0
fi
VERSION="${TAG#v}"

# --- What does DEST have? ------------------------------------------------------------------------
version_of() {  # file name -> version, or nothing
  case "$1" in
    CloudSync-*-mac.dmg) v="${1#CloudSync-}"; echo "${v%-mac.dmg}" ;;
    "Cloud Sync "*.dmg) v="${1#Cloud Sync }"; v="${v%.dmg}"; case "$v" in *" "*) ;; *) echo "$v" ;; esac ;;
  esac
}
HAVE=""
for f in "$DEST"/*.dmg; do
  [ -e "$f" ] || continue
  v=$(version_of "$(basename "$f")"); [ -n "$v" ] || continue
  HAVE=$(printf '%s\n%s\n' "$HAVE" "$v" | sed '/^$/d' | sort -V | tail -1)
done

ASSETS=$(gh release view "$TAG" -R "$REPO" --json assets --jq '.assets[].name' 2>"$CACHE/gh.err") || {
  log "cannot read release $TAG (offline?), will retry: $(head -c 200 "$CACHE/gh.err" | tr '\n' ' ')"; exit 0; }
FILES=$(printf '%s\n' "$ASSETS" | grep -E "^CloudSync-$(printf '%s' "$VERSION" | sed 's/[.]/\\./g')-(mac\.dmg|windows-setup\.exe|linux[.-].+)$" || true)
if [ -z "$FILES" ] || ! printf '%s\n' "$ASSETS" | grep -qx SHA256SUMS; then
  log "release $TAG has no CloudSync files or no SHA256SUMS, skipping"; exit 0
fi

missing=""
while IFS= read -r f; do [ -f "$DEST/$f" ] || missing="$missing $f"; done <<< "$FILES"
newest=$(printf '%s\n%s\n' "${HAVE:-0}" "$VERSION" | sort -V | tail -1)
CHANGED=0
if [ -n "$missing" ] && { [ "$newest" = "$VERSION" ] || [ -z "$HAVE" ]; }; then
  log "release $TAG is new (folder has ${HAVE:-nothing}); fetching:$missing"
  WORK=$(mktemp -d "$CACHE/dl.XXXXXX")
  if ! gh release download "$TAG" -R "$REPO" -D "$WORK" -p 'CloudSync-*' -p SHA256SUMS 2>"$CACHE/gh.err"; then
    log "download failed (offline?), will retry: $(head -c 200 "$CACHE/gh.err" | tr '\n' ' ')"; exit 0
  fi
  # Every file must be listed in SHA256SUMS and match.
  while IFS= read -r f; do
    grep -q "  $f\$" "$WORK/SHA256SUMS" || { log "ERROR: $f is not in SHA256SUMS, nothing copied"; exit 1; }
  done <<< "$FILES"
  if ! (cd "$WORK" && grep -E "  CloudSync-" SHA256SUMS | shasum -a 256 -c - >/dev/null 2>"$CACHE/sha.err"); then
    log "ERROR: checksum mismatch, nothing copied: $(head -c 300 "$CACHE/sha.err" | tr '\n' ' ')"; exit 1
  fi
  log "checksums OK for $(echo $FILES | tr '\n' ' ')"
  if [ "$DRY_RUN" = 1 ]; then
    while IFS= read -r f; do log "would copy $f -> $DEST/"; done <<< "$FILES"
  else
    while IFS= read -r f; do
      cp -X "$WORK/$f" "$DEST/.$f.part" && mv -f "$DEST/.$f.part" "$DEST/$f" || { log "ERROR: copy of $f failed"; rm -f "$DEST/.$f.part"; exit 1; }
      log "copied $f"
    done <<< "$FILES"
    CHANGED=1
  fi
elif [ "$newest" != "$VERSION" ]; then
  exit 0   # folder already has something newer than the release
fi

# --- Old versions --------------------------------------------------------------------------------
# Only when all files of this release are in DEST (or in a dry run), and only after an update or a
# dry run, so the log isn't repeated every 10 minutes.
[ "$CHANGED" = 1 ] || [ "$DRY_RUN" = 1 ] || exit 0
is_current() { printf '%s\n' "$FILES" | grep -qxF "$1"; }
is_protected() { local p; for p in "${PROTECT[@]}"; do [ "$1" = "$p" ] && return 0; done; return 1; }
OLD=()
for d in "${OLD_DIRS[@]}"; do
  is_protected "$d" && continue
  dir="$DEST/$d"; [ "$d" = "." ] && dir="$DEST"
  [ -d "$dir" ] || continue
  for g in "${OLD_GLOBS[@]}"; do
    for f in "$dir"/$g; do
      [ -f "$f" ] || continue
      b=$(basename "$f")
      [ "$d" = "." ] && is_current "$b" && continue
      [ "$d" = "." ] && is_protected "$b" && continue
      OLD+=("$f")
    done
  done
done
if [ ${#OLD[@]} -eq 0 ]; then log "no old versions to remove"; exit 0; fi
really=0; [ "$DELETE_OLD" = 1 ] && [ "$DRY_RUN" = 0 ] && really=1
for f in "${OLD[@]}"; do
  if [ $really = 1 ]; then rm -f "$f" && log "deleted ${f#$DEST/}" || log "ERROR: could not delete ${f#$DEST/}"
  else log "would delete ${f#$DEST/}"; fi
done
for d in "${OLD_DIRS[@]}"; do
  [ "$d" = "." ] && continue; is_protected "$d" && continue
  [ -d "$DEST/$d" ] || continue
  left=$(find "$DEST/$d" -mindepth 1 ! -name .DS_Store 2>/dev/null | head -1)
  if [ $really = 1 ]; then
    [ -z "$left" ] && { rm -f "$DEST/$d/.DS_Store"; rmdir "$DEST/$d" && log "deleted empty folder $d"; }
  else
    # would the folder be empty after the deletions above?
    rest=$(find "$DEST/$d" -mindepth 1 ! -name .DS_Store 2>/dev/null | while IFS= read -r x; do
      keep=1; for f in "${OLD[@]}"; do [ "$x" = "$f" ] && keep=0; done; [ $keep = 1 ] && echo "$x"; done | head -1)
    [ -z "$rest" ] && log "would delete empty folder $d"
  fi
done
[ $really = 1 ] || log "deletion is OFF (DELETE_OLD=0 or --dry-run); nothing was deleted"
exit 0
