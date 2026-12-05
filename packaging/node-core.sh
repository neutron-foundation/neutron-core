#!/bin/sh
# Assembles the Node runtime core: a Node binary plus Neutron's backend SDK
# (sdk/js, and sdk/electron when present), ready for `neutron cores install`.
#   packaging/node-core.sh <node executable> <staging root>
# Prints the core directory.
set -eu
node=$1 root=$2
repo=$(cd "$(dirname "$0")/.." && pwd)
version=$("$node" -p 'process.versions.node')
core="$root/node-$version"
rm -rf "$core"
mkdir -p "$core/bin" "$core/sdk"
case $node in *.exe) exe=node.exe ;; *) exe=node ;; esac
cp "$node" "$core/bin/$exe"
cp -R "$repo/sdk/js" "$core/sdk/js"
[ -d "$repo/sdk/electron" ] && cp -R "$repo/sdk/electron" "$core/sdk/electron" && rm -rf "$core/sdk/electron/test"
cat > "$core/core.json" <<JSON
{ "engine": "node", "version": "$version", "host": "bin/$exe" }
JSON
echo "$core"
