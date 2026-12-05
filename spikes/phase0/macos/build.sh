#!/bin/bash
# Builds the macOS spike: one shared core (framework plus helper apps) and two
# particle apps, Discord.app and Slack.app, whose executables load that core.
#   build.sh <cef_binary dir> <work dir> <cores root> <particles dir>
set -euo pipefail
cef=$1 work=$2 cores=$3 particles=$4
src=$(cd "$(dirname "$0")/../core-host" && pwd)
arch=$(uname -m)
mkdir -p "$work" "$cores" "$particles"

cmake -G Ninja -S "$cef" -B "$work/cef" -DPROJECT_ARCH="$arch" -DCMAKE_BUILD_TYPE=Release >"$work/cmake.log"
ninja -C "$work/cef" libcef_dll_wrapper >"$work/ninja.log"
wrapper="$work/cef/libcef_dll_wrapper/libcef_dll_wrapper.a"
flags=(-std=c++20 -O2 -I"$cef" -mmacosx-version-min=12.0)
clang++ "${flags[@]}" "$src/helper_mac.cc" "$wrapper" -framework AppKit -o "$work/helper"
clang++ "${flags[@]}" -x objective-c++ "$src/main_mac.mm" -x none "$wrapper" \
  -framework AppKit -framework Cocoa -framework IOSurface -o "$work/particle"

plist() { # <path> <executable> <bundle id> <extra keys>
  cat >"$1" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>$2</string>
  <key>CFBundleName</key><string>$2</string>
  <key>CFBundleIdentifier</key><string>$3</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.0.1</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
  $4
</dict></plist>
EOF
}

version=$(sed -n 's/^#define CEF_VERSION "\(.*\)"$/\1/p' "$cef/include/cef_version.h")
core="$cores/chromium-${version##*chromium-}"
rm -rf "$core"
mkdir -p "$core"
cp -R "$cef/Release/Chromium Embedded Framework.framework" "$core/"
for spec in "::" " (Alerts):.alerts" " (GPU):.gpu" " (Plugin):.plugin" " (Renderer):.renderer"; do
  suffix=${spec%%:*}
  id=${spec#*:}
  id=${id#:}
  name="Neutron Helper$suffix"
  mkdir -p "$core/$name.app/Contents/MacOS"
  cp "$work/helper" "$core/$name.app/Contents/MacOS/$name"
  plist "$core/$name.app/Contents/Info.plist" "$name" "dev.neutron.core.helper$id" "<key>LSUIElement</key><true/>"
done
echo "{ \"engine\": \"chromium\", \"version\": \"${version##*chromium-}\", \"cef\": \"$version\" }" >"$core/core.json"

for name in Discord Slack; do
  app="$particles/$name.app"
  rm -rf "$app"
  mkdir -p "$app/Contents/MacOS"
  cp "$work/particle" "$app/Contents/MacOS/$name"
  lower=$(echo "$name" | tr '[:upper:]' '[:lower:]')
  plist "$app/Contents/Info.plist" "$name" "com.example.$lower" \
    "<key>NSPrincipalClass</key><string>NeutronApplication</string>
  <key>NeutronCoreDir</key><string>$core</string>
  <key>NSCameraUsageDescription</key><string>Spike: camera permission test</string>"
done
echo "$core"
