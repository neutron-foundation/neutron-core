#!/bin/sh
# Assembles the Linux system webview core: the WebKitGTK core host plus its
# core.json, in one read-only directory. The engine itself is the system's
# libwebkitgtk-6.0, so the core holds only the host.
#   assemble-core.sh <neutron-webkitgtk-host binary> <cores root>
# Prints the core directory.
set -eu
host=$1 root=$2
version=$(pkg-config --modversion webkitgtk-6.0)
core="$root/system-$version"

if [ -d "$core" ]; then chmod -R u+w "$core"; fi
rm -rf "$core"
mkdir -p "$core"
cp "$host" "$core/neutron-webkitgtk-host"
strip "$core/neutron-webkitgtk-host"
cat > "$core/core.json" <<EOF
{ "engine": "system", "version": "$version", "host": "neutron-webkitgtk-host" }
EOF
chmod -R a-w "$core"
echo "$core"
