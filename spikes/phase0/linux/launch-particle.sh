#!/bin/sh
# Stand-in for a particle's native launcher: picks the core, gives the
# particle its own profile and window class, and starts its own core host.
#   launch-particle.sh <core dir> <particle id> <url> [extra switches...]
set -eu
core=$1 id=$2 url=$3
shift 3
profile="${NEUTRON_DATA:-$HOME/.local/share/neutron}/particles/$id/profile"
mkdir -p "$profile"
exec "$core/neutron-core-host" \
  --neutron-particle="$id" \
  --neutron-profile="$profile" \
  --neutron-url="$url" \
  --class="$id" \
  "$@"
