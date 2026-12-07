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
codesign --force --options runtime --timestamp=none -s - "$APP"
if [ "${1:-}" = "install" ]; then
  pkill -x hush 2>/dev/null && sleep 1 || true
  rm -rf /Applications/Hush.app
  cp -R "$APP" /Applications/Hush.app
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f /Applications/Hush.app
  echo "installed /Applications/Hush.app"
fi
