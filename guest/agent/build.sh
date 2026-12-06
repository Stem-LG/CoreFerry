#!/bin/sh
# Builds the capture probe inside the macOS guest. Run there from this directory: sh build.sh
#
# FerryProbe.app is a small loader (loader.c), ad-hoc signed, that macOS grants the Screen Recording
# permission to. TCC remembers an ad-hoc app by its code hash, so the app is built once and left alone
# (pass --app to rebuild it; grant.sh then grants it again, which needs SIP off and sudo). The capture
# code is libferry.dylib, which the loader opens at launch and which can be rebuilt any time.
set -e
cd "$(dirname "$0")"
APP="$HOME/CoreFerry/FerryProbe.app"
if [ ! -f "$APP/Contents/MacOS/ferry-probe" ] || [ "$1" = "--app" ] || ! grep -q ferry_main "$APP/Contents/MacOS/ferry-probe"; then
    rm -rf "$APP"
    mkdir -p "$APP/Contents/MacOS"
    clang -O2 loader.c -o "$APP/Contents/MacOS/ferry-probe"
    cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>app.corethic.coreferry.probe</string>
  <key>CFBundleName</key><string>FerryProbe</string>
  <key>CFBundleExecutable</key><string>ferry-probe</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSUIElement</key><true/>
</dict></plist>
EOF
    codesign --force --sign - "$APP"
    echo "built $APP"
    sudo -n sh grant.sh "$APP" || echo "could not grant Screen Recording; allow FerryProbe in System Settings"
    sudo -n sh grant.sh "$APP" kTCCServiceAccessibility || echo "could not grant Accessibility; allow FerryProbe in System Settings"
fi
swiftc -O -emit-library agent.swift -o libferry.dylib
codesign --force --sign - libferry.dylib
echo "built $(pwd)/libferry.dylib"
