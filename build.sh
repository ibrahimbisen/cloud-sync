#!/bin/bash
# Builds and signs CloudSync.app.   ./build.sh            -> build/CloudSync.app
#                                   ./build.sh --install  -> installs to /Applications, launches it, removes the build copies
#                                   ./build.sh --dmg      -> build/Cloud Sync <version>.dmg, removes the build copies
set -euo pipefail
cd "$(dirname "$0")"

# Developer ID Application: Ibrahim Bisen (PBF542K4U3). No provisioning profile needed.
IDENTITY="${CLOUDSYNC_IDENTITY:-608704F8073122A14BBAF85153470B8AE6C6C6A8}"
BUILD_NUMBER="$(date +%Y%m%d%H%M%S)"   # always increases, so the system loads the new extension
# CI sets CLOUDSYNC_VERSION (from the release tag) to override MARKETING_VERSION in project.yml. A suffix ("4.6.0-rc.1")
# goes into CloudSyncVersion only: CFBundleShortVersionString takes just numbers.
VERSION_ARGS=()
[[ -n "${CLOUDSYNC_VERSION:-}" ]] && VERSION_ARGS=(MARKETING_VERSION="${CLOUDSYNC_VERSION%%-*}" CLOUDSYNC_FULL_VERSION="$CLOUDSYNC_VERSION")

xcodegen generate --quiet
xcodebuild -project CloudSync.xcodeproj -scheme CloudSync -configuration Release \
  -derivedDataPath build/dd CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO \
  CURRENT_PROJECT_VERSION="$BUILD_NUMBER" ${VERSION_ARGS[@]+"${VERSION_ARGS[@]}"} build -quiet

APP=build/CloudSync.app
rm -rf "$APP"
ditto build/dd/Build/Products/Release/CloudSync.app "$APP"
# The page of the new windows (windows/ui, shared with the Windows app). Without it the app has only its old menu.
for f in index.html app.css app.js; do
  cmp "windows/ui/$f" "$APP/Contents/Resources/$f" || { echo "windows/ui/$f is not in the app"; exit 1; }
done

# The updater helper (Updater/main.swift): an XPC service of the app, NOT sandboxed (it mounts the disk image and
# replaces the app in /Applications); the app and the extension stay sandboxed. Built with swiftc for the same
# architectures as the app.
XPC="$APP/Contents/XPCServices/CloudSyncUpdater.xpc"
rm -rf "$APP/Contents/XPCServices"
mkdir -p "$XPC/Contents/MacOS"
SLICES=()
for arch in $(lipo -archs "$APP/Contents/MacOS/CloudSync"); do
  xcrun swiftc -O -swift-version 5 -target "$arch-apple-macos15.0" -o "build/CloudSyncUpdater-$arch" \
    Updater/main.swift App/UpdateCore.swift App/UpdaterProtocol.swift
  SLICES+=("build/CloudSyncUpdater-$arch")
done
lipo -create -output "$XPC/Contents/MacOS/CloudSyncUpdater" "${SLICES[@]}"
rm -f "${SLICES[@]}"
APP_VERSION=$(/usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" "$APP/Contents/Info.plist")
sed -e "s/>VERSION</>$APP_VERSION</" -e "s/>BUILD</>$BUILD_NUMBER</" Updater/Info.plist > "$XPC/Contents/Info.plist"

codesign --force --options runtime --sign "$IDENTITY" "$XPC"
codesign --force --options runtime --sign "$IDENTITY" \
  --entitlements Extension/CloudSyncFileProvider.entitlements "$APP/Contents/PlugIns/CloudSyncFileProvider.appex"
codesign --force --options runtime --sign "$IDENTITY" --entitlements App/CloudSync.entitlements "$APP"
codesign --verify --deep --strict "$APP"
echo "Built $APP (build $BUILD_NUMBER)"

# Extra copies with the same bundle ID confuse macOS Local Network privacy (the installed extension gets
# blocked even with the toggle on). Never leave one registered.
LSREG=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
forget() { for copy in "$@"; do "$LSREG" -u "$copy" >/dev/null 2>&1 || true; rm -rf "$copy"; done; }
forget build/dd/Build/Products/Release/CloudSync.app

if [[ "${1:-}" == "--dmg" ]]; then
  VERSION="$(plutil -extract CFBundleShortVersionString raw "$APP/Contents/Info.plist")"
  STAGE="$(mktemp -d)"
  ditto "$APP" "$STAGE/CloudSync.app"
  ln -s /Applications "$STAGE/Applications"
  DMG="build/Cloud Sync $VERSION.dmg"
  # hdiutil create sometimes fails with "Resource busy" right after a build: try again.
  for try in 1 2 3 4; do
    hdiutil create -volname "Cloud Sync" -srcfolder "$STAGE" -format UDZO -ov "$DMG" && break
    [[ $try == 4 ]] && { echo "hdiutil create failed"; exit 1; }
    sleep 5
  done
  forget "$STAGE/CloudSync.app" "$APP"
  rm -rf "$STAGE"
  echo "Made $DMG"
  exit 0
fi

if [[ "${1:-}" == "--install" ]]; then
  osascript -e 'tell application id "com.ibrahimbisen.cloudsync" to quit' >/dev/null 2>&1 || true
  pkill -x CloudSync 2>/dev/null || true
  pkill -x CloudSyncFileProvider 2>/dev/null || true    # only our own extension
  rm -rf /Applications/CloudSync.app
  ditto "$APP" /Applications/CloudSync.app
  forget "$APP"
  open /Applications/CloudSync.app
  echo "Installed /Applications/CloudSync.app"
else
  "$LSREG" -u "$APP" >/dev/null 2>&1 || true      # keep the file for tests, but unregistered
fi
