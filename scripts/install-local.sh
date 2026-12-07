#!/bin/sh
# Build Philium and install it as the one and only Philium.app.
#
# Tauri leaves a full Philium.app under src-tauri/target/*/bundle. Spotlight indexes it and
# LaunchServices registers it, so every local build used to add another "Philium" to Launchpad
# and "Open With". This script replaces /Applications/Philium.app in place, deletes the build's
# copy, unregisters every other Philium.app, and keeps Spotlight out of target/.
# Usage: scripts/install-local.sh [--no-build] [--no-launch] [--keep-running]
#   --keep-running  swap the bundle without quitting Philium; the next restart runs the new build.
set -eu

ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
DEST="/Applications/Philium.app"
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
build=1
launch=1
quit=1
for a in "$@"; do
  case "$a" in
    --no-build) build=0 ;;
    --no-launch) launch=0 ;;
    --keep-running) quit=0 ;;
    *) echo "unknown option: $a" >&2; exit 2 ;;
  esac
done

TARGET="$ROOT/src-tauri/target"
mkdir -p "$TARGET"
# Spotlight skips folders that contain this file, so build output never shows up as an app.
touch "$TARGET/.metadata_never_index"

BUNDLE="$TARGET/release/bundle/macos/Philium.app"
if [ "$build" = 1 ]; then
  (cd "$ROOT" && npm install --no-audit --no-fund && npx tauri build --bundles app) || {
    # Updater signing fails without the release key, after the app itself is built. Accept that
    # case only when a fresh bundle exists.
    [ -d "$BUNDLE" ] && [ "$BUNDLE" -nt "$ROOT/package.json" ] || exit 1
  }
fi
[ -d "$BUNDLE" ] || { echo "no build at $BUNDLE" >&2; exit 1; }

# Quit the running app, then force it if it does not exit within 20 seconds.
if [ "$quit" = 1 ] && pgrep -f "$DEST/Contents/MacOS/" >/dev/null 2>&1; then
  osascript -e 'tell application id "app.philium" to quit' >/dev/null 2>&1 || true
  i=0
  while pgrep -f "$DEST/Contents/MacOS/" >/dev/null 2>&1 && [ "$i" -lt 20 ]; do sleep 1; i=$((i + 1)); done
  pkill -9 -f "$DEST/Contents/MacOS/" 2>/dev/null || true
  sleep 1
fi

# Replace in place: stage next to the destination, then swap, so a failed copy never leaves
# /Applications without Philium.
STAGE="/Applications/.Philium.app.installing"
rm -rf "$STAGE"
ditto "$BUNDLE" "$STAGE"
rm -rf "$DEST"
mv "$STAGE" "$DEST"
rm -rf "$BUNDLE" "$BUNDLE.tar.gz" "$BUNDLE.tar.gz.sig"

# Unregister every Philium.app LaunchServices knows about except the installed one.
"$LSREGISTER" -dump 2>/dev/null \
  | awk '/^path:/{sub(/^path: +/,""); sub(/ \(0x[0-9a-f]+\)$/,""); p=$0} /identifier: +app\.philium$/{print p}' \
  | sort -u | while IFS= read -r p; do
      [ "$p" = "$DEST" ] || "$LSREGISTER" -u "$p" >/dev/null 2>&1 || true
    done
"$LSREGISTER" -f "$DEST" >/dev/null 2>&1 || true

[ "$launch" = 1 ] && open "$DEST"
echo "installed $DEST"
