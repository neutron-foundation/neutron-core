#!/bin/sh
# Builds the `neutron` .deb that particle packages depend on: the neutron
# command and the per-machine core directory.
#   packaging/neutron-deb.sh <neutron binary> <out dir>
set -eu
bin=$1 out=$2
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$(dirname "$0")/../Cargo.toml" | head -1)
arch=$(dpkg --print-architecture)
stage=$(mktemp -d)
mkdir -p "$stage/usr/bin" "$stage/opt/neutron/cores" "$stage/DEBIAN"
install -m 755 "$bin" "$stage/usr/bin/neutron"
cat > "$stage/DEBIAN/control" <<CONTROL
Package: neutron
Version: $version
Architecture: $arch
Maintainer: Neutron <noreply@neutron.dev>
Description: Neutron runtime for desktop web apps
 Runs Neutron particles on shared, separately installed web engine cores.
CONTROL
mkdir -p "$out"
dpkg-deb --root-owner-group --build "$stage" "$out/neutron_${version}_${arch}.deb"
rm -rf "$stage"
