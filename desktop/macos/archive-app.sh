#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
  echo 'usage: archive-app.sh <path-to-app> <output-zip>' >&2
  exit 2
fi
app=$1
output=$2
codesign --verify --deep --strict "$app"

if [[ -n ${MACOS_NOTARY_PROFILE:-} ]]; then
  working_dir=$(mktemp -d)
  trap 'rm -f -- "$working_dir/notarization.zip"; rmdir -- "$working_dir"' EXIT
  ditto -c -k --sequesterRsrc --keepParent "$app" "$working_dir/notarization.zip"
  xcrun notarytool submit "$working_dir/notarization.zip" --keychain-profile "$MACOS_NOTARY_PROFILE" --wait
  xcrun stapler staple "$app"
  xcrun stapler validate "$app"
  spctl --assess --type execute "$app"
fi

ditto -c -k --sequesterRsrc --keepParent "$app" "$output"
