#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 4 ]]; then
  echo 'usage: build-app.sh <arm64|x86_64> <matrix-connect> <version> <output-directory>' >&2
  exit 2
fi

architecture=$1
client=$2
version=$3
output=$4
[[ $architecture == arm64 || $architecture == x86_64 ]]
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
app="$output/Matrix Remote Desktop.app"
mkdir -p "$output"
mkdir "$app"
mkdir -p "$app/Contents/MacOS"
install -m 0755 "$client" "$app/Contents/MacOS/matrix-connect"
install -m 0644 "$source_dir/Info.plist" "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $version" "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $version" "$app/Contents/Info.plist"
xcrun swiftc -swift-version 5 -target "$architecture-apple-macos15.0" -O "$source_dir/main.swift" "$source_dir/screen.swift" \
  -o "$app/Contents/MacOS/Matrix Remote Desktop"
plutil -lint "$app/Contents/Info.plist"

if [[ -n ${MACOS_SIGNING_IDENTITY:-} ]]; then
  codesign --force --options runtime --timestamp --sign "$MACOS_SIGNING_IDENTITY" "$app/Contents/MacOS/matrix-connect"
  codesign --force --options runtime --timestamp --sign "$MACOS_SIGNING_IDENTITY" "$app"
else
  codesign --force --sign - "$app/Contents/MacOS/matrix-connect"
  codesign --force --sign - "$app"
fi
codesign --verify --deep --strict "$app"
