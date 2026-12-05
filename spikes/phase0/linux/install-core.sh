#!/bin/sh
# Assembles a shared Chromium core: CEF's runtime files plus the core host,
# all in one read-only directory that every particle starts from.
#   install-core.sh <cef_binary_dir> <core-host binary> <cores root>
set -eu
cef=$1 host=$2 root=$3
version=$(sed -n 's/^#define CEF_VERSION "\(.*\)"$/\1/p' "$cef/include/cef_version.h")
chromium=$(echo "$version" | sed 's/.*chromium-//')
core="$root/chromium-$chromium"

rm -rf "$core"
mkdir -p "$core"
cp -a "$cef/Release/." "$cef/Resources/." "$core/"
cp "$host" "$core/neutron-core-host"
strip "$core/libcef.so" "$core/neutron-core-host"
cat > "$core/core.json" <<EOF
{ "engine": "chromium", "version": "$chromium", "cef": "$version", "host": "neutron-core-host" }
EOF
chmod -R a-w "$core"
echo "$core"
