#!/bin/sh
# Builds neutron-wkwebview-host, the macOS system webview core host, and
# assembles the installable core: the host plus its core.json, in one
# read-only directory. The engine is the system's WebKit.framework, so the
# core holds only the host. Needs macOS 14 or later and swiftc (Xcode or the
# Command Line Tools).
#   build.sh <build dir> <cores root>
# Prints the core directory.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
build=$1 root=$2
mkdir -p "$build"

# The page bridge is plain JavaScript in src/bridge.js, embedded as a Swift
# raw string.
{
  printf 'let kBridgeScript = #"""\n'
  cat "$here/src/bridge.js"
  printf '"""#\n'
} > "$build/BridgeScript.swift"

swiftc -O -swift-version 5 -target "$(uname -m)-apple-macos14.0" \
  -o "$build/neutron-wkwebview-host" "$here/src/main.swift" "$build/BridgeScript.swift"

plist=/System/Library/Frameworks/WebKit.framework/Resources/Info.plist
version=$(/usr/libexec/PlistBuddy -c 'Print CFBundleVersion' "$plist")
core="$root/system-$version"
if [ -d "$core" ]; then chmod -R u+w "$core"; fi
rm -rf "$core"
mkdir -p "$core"
cp "$build/neutron-wkwebview-host" "$core/neutron-wkwebview-host"
cat > "$core/core.json" <<EOF
{ "engine": "system", "version": "$version", "host": "neutron-wkwebview-host", "bundleHost": true }
EOF
chmod -R a-w "$core"
echo "$core"
