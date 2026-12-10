#!/bin/bash
# Build Hush.app and install it to /Applications.
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release
APP=target/Hush.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/hush "$APP/Contents/MacOS/hush"
cp packaging/Info.plist "$APP/Contents/Info.plist"
[ -f packaging/Hush.icns ] && cp packaging/Hush.icns "$APP/Contents/Resources/Hush.icns"
# Sign with the local code-signing certificate when it exists, so macOS keeps
# permissions (Screen Recording, Accessibility...) across rebuilds; an ad-hoc
# signature changes every build. Override with SIGN_IDENTITY=- (ad-hoc) or a name.
IDENTITY=${SIGN_IDENTITY:-}
if [ -z "$IDENTITY" ]; then
  IDENTITY=-
  security find-identity -p codesigning 2>/dev/null | grep -q '"Local Code Signing (Brady)"' && IDENTITY="Local Code Signing (Brady)"
fi
codesign --force --options runtime --timestamp=none -s "$IDENTITY" "$APP"
if [ "${1:-}" = "install" ]; then
  # Swap the bundle without quitting a running Hush: it keeps the old binary
  # until it relaunches. Copy first, then rename over, so the app is never missing.
  rm -rf /Applications/.Hush.app.new
  cp -R "$APP" /Applications/.Hush.app.new
  rm -rf /Applications/Hush.app
  mv /Applications/.Hush.app.new /Applications/Hush.app
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f /Applications/Hush.app
  echo "installed /Applications/Hush.app"
  pgrep -x hush >/dev/null && echo "Hush is running: quit and reopen it to use the new version." || true
fi
