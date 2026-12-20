#!/usr/bin/env bash
set -euo pipefail

architecture=${1:?expected a macOS architecture}
script_dir=$(cd -- "$(dirname -- "$0")" && pwd)
working_dir=$(mktemp -d)
cat > "$working_dir/probe.swift" <<'PROBE'
import Darwin
import Foundation

guard CommandLine.arguments.dropFirst().first == "--binding-stdin" else { exit(2) }
let result = URL(fileURLWithPath: CommandLine.arguments[0])
    .deletingLastPathComponent() // MacOS
    .deletingLastPathComponent() // Contents
    .deletingLastPathComponent() // App bundle
    .deletingLastPathComponent() // Working directory
    .appendingPathComponent("observed.json")
try FileHandle.standardInput.readDataToEndOfFile().write(to: result, options: .atomic)
PROBE
xcrun swiftc -target "$architecture-apple-macos15.0" "$working_dir/probe.swift" -o "$working_dir/probe"
bash "$script_dir/build-app.sh" "$architecture" "$working_dir/probe" 0.1.0 "$working_dir/package"

cat > "$working_dir/package/Connect.mrdconnect" <<'DOCUMENT'
{"schema_version":1,"instance_id":"c2493670-7fb0-4267-84cd-a403d7fb896e","display_name":"Matrix document smoke","public_base_url":"https://remote.example.org/"}
DOCUMENT

ditto -c -k --sequesterRsrc "$working_dir/package" "$working_dir/package.zip"
ditto -x -k "$working_dir/package.zip" "$working_dir/extracted"
app="$working_dir/extracted/Matrix Remote Desktop.app"
document="$working_dir/extracted/Connect.mrdconnect"
codesign --verify --deep --strict "$app"
lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
"$lsregister" -f "$app"
open "$document"
for attempt in {1..30}; do
  if cmp -s "$document" "$working_dir/extracted/observed.json"; then
    echo 'LaunchServices delivered the binding document to the native app'
    exit 0
  fi
  sleep 1
done
echo 'LaunchServices document was not delivered to the client process' >&2
exit 1
