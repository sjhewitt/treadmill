#!/bin/sh
# Build Treadmill.app into ./dist.
set -e
cd "$(dirname "$0")"

cargo build --release

APP=dist/Treadmill.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp bundle/Info.plist "$APP/Contents/Info.plist"
cp target/release/treadmill "$APP/Contents/MacOS/treadmill"

# Ad-hoc signature keeps the Bluetooth (TCC) grant stable across rebuilds.
codesign --force -s - "$APP"

echo "Built $APP"
echo "Install:  cp -R $APP /Applications/"
echo "CLI:      ln -sf /Applications/Treadmill.app/Contents/MacOS/treadmill /usr/local/bin/treadmill"
