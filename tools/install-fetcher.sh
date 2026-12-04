#!/bin/bash
# Installs (or updates) the Cloud Sync release fetcher on this Mac:
#   ~/Library/Application Support/CloudSyncFetcher/fetch-release.sh   (copy of tools/fetch-release.sh)
#   ~/Library/Application Support/CloudSyncFetcher/config             (settings; created once, kept on update)
#   ~/Library/LaunchAgents/com.ibrahimbisen.cloudsync.fetcher.plist   (runs it every 10 minutes and at login)
#   ~/Library/Logs/CloudSyncFetcher.log                               (log)
#   ./install-fetcher.sh             install / update
#   ./install-fetcher.sh --uninstall remove the LaunchAgent and the installed copy (keeps the log)
set -euo pipefail
LABEL=com.ibrahimbisen.cloudsync.fetcher
SUPPORT="$HOME/Library/Application Support/CloudSyncFetcher"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
DOMAIN="gui/$(id -u)"

launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
if [[ "${1:-}" == "--uninstall" ]]; then
  rm -f "$PLIST" "$SUPPORT/fetch-release.sh"
  echo "Uninstalled (config and log kept)"; exit 0
fi

mkdir -p "$SUPPORT" "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"
install -m 755 "$(dirname "$0")/fetch-release.sh" "$SUPPORT/fetch-release.sh"
if [[ ! -f "$SUPPORT/config" ]]; then
  cat > "$SUPPORT/config" <<'EOF'
# Settings for fetch-release.sh (shell syntax, read at every run). See the top of the script for all.
# 1 = really delete old versions in the Cloud Sync Application folder after a new release is copied.
DELETE_OLD=0
# 1 = also fetch prereleases (versions like 4.4.9-beta).
INCLUDE_PRERELEASE=0
EOF
fi

cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array><string>/bin/bash</string><string>$SUPPORT/fetch-release.sh</string></array>
  <key>StartInterval</key><integer>600</integer>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>StandardOutPath</key><string>/dev/null</string>
  <key>StandardErrorPath</key><string>$HOME/Library/Logs/CloudSyncFetcher.log</string>
</dict>
</plist>
EOF
launchctl bootstrap "$DOMAIN" "$PLIST"
echo "Installed $LABEL (runs every 10 minutes). Log: ~/Library/Logs/CloudSyncFetcher.log"
