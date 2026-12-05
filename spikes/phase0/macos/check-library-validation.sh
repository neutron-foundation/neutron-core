#!/bin/bash
# Phase 0 check: can a particle signed by one developer, with the hardened
# runtime that notarization requires, load a core signed by someone else?
#   check-library-validation.sh <core dir> <particle .app>
# Signs copies of both with two different identities, with and without the
# com.apple.security.cs.disable-library-validation entitlement, and reports
# whether the framework loads and a page renders. Identities are ad hoc and
# then two self-signed certificates, since CI has no Developer ID.
set -uo pipefail
core=$1 app=$2
name=$(basename "$app" .app)
work=$(mktemp -d)
here=$(cd "$(dirname "$0")" && pwd)
port=9331
failed=0

make_identity() { # <common name>; prints the SHA-1 of a self-signed code signing identity
  local cn=$1 kc="$work/spike.keychain-db"
  [ -f "$kc" ] || {
    security create-keychain -p spike "$kc"
    security set-keychain-settings "$kc"
    security unlock-keychain -p spike "$kc"
    security list-keychains -d user -s "$kc" $(security list-keychains -d user | tr -d '"')
  }
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=$cn" \
    -addext "keyUsage=critical,digitalSignature" -addext "extendedKeyUsage=critical,codeSigning" \
    -keyout "$work/$cn.key" -out "$work/$cn.crt" 2>/dev/null
  openssl pkcs12 -export -legacy -passout pass:spike -inkey "$work/$cn.key" -in "$work/$cn.crt" \
    -out "$work/$cn.p12" 2>/dev/null ||
    openssl pkcs12 -export -passout pass:spike -inkey "$work/$cn.key" -in "$work/$cn.crt" -out "$work/$cn.p12"
  security import "$work/$cn.p12" -k "$kc" -P spike -T /usr/bin/codesign >/dev/null
  security set-key-partition-list -S apple-tool:,apple: -s -k spike "$kc" >/dev/null 2>&1
  openssl x509 -in "$work/$cn.crt" -noout -fingerprint -sha1 | sed 's/.*=//; s/://g'
}

run_variant() { # <label> <core identity> <particle identity> <entitlements file or "">
  local label=$1 core_id=$2 particle_id=$3 ent=$4 dir="$work/$RANDOM"
  mkdir -p "$dir"
  cp -R "$core" "$dir/core"
  cp -R "$app" "$dir/$name.app"
  /usr/libexec/PlistBuddy -c "Set :NeutronCoreDir $dir/core" "$dir/$name.app/Contents/Info.plist"

  codesign --force --sign "$core_id" "$dir/core/Chromium Embedded Framework.framework/Libraries/"*.dylib 2>/dev/null
  codesign --force --sign "$core_id" "$dir/core/Chromium Embedded Framework.framework" || return 1
  for h in "$dir/core/"*.app; do codesign --force --sign "$core_id" "$h" || return 1; done
  codesign --force --options runtime ${ent:+--entitlements "$ent"} --sign "$particle_id" "$dir/$name.app" || return 1

  "$dir/$name.app/Contents/MacOS/$name" --neutron-url="data:text/html,<h1>ok</h1>" \
    --neutron-profile="$dir/profile" --neutron-debug-port=$port >"$dir/log" 2>&1 &
  local pid=$! rendered=no
  for _ in $(seq 60); do
    curl -s "localhost:$port/json/list" | grep -q '"type": "page"' && { rendered=yes; break; }
    kill -0 $pid 2>/dev/null || break
    sleep 0.25
  done
  pkill -KILL -P $pid 2>/dev/null
  kill -KILL $pid 2>/dev/null
  sleep 1
  local loaded=no
  grep -q "neutron: loaded" "$dir/log" && loaded=yes
  local reason
  reason=$(grep -m1 -o "dlopen.*" "$dir/log" | sed 's/.*: //' | cut -c1-160)
  printf '%-58s framework loaded: %-3s  page rendered: %-3s %s\n' "$label" "$loaded" "$rendered" "$reason"
  echo "$loaded"/"$rendered" >"$work/last"
  rm -rf "$dir"
}

expect() { # <label> <expected loaded/rendered>
  if [ "$(cat "$work/last")" = "$2" ]; then echo "PASS  $1"; else echo "FAIL  $1 (expected $2, got $(cat "$work/last"))"; failed=1; fi
}

ent="$here/particle.entitlements"
noent=""

echo "== ad hoc signatures"
run_variant "hardened particle, no entitlement" - - "$noent"; adhoc_plain=$(cat "$work/last")
run_variant "hardened particle, disable-library-validation" - - "$ent"
expect "ad hoc: entitlement lets the particle load the core" yes/yes

echo "== two different self-signed identities (stand-ins for two teams)"
core_id=$(make_identity "Neutron Core Test")
particle_id=$(make_identity "Particle Test")
run_variant "hardened particle, no entitlement" "$core_id" "$particle_id" "$noent"
# Library validation compares Team IDs, and self-signed identities have none,
# so only Developer ID certificates from two teams can show the block.
if [ "$(cat "$work/last")" = no/no ]; then
  echo "PASS  different signers: library validation blocks the core without the entitlement"
else
  echo "INFO  different signers without the entitlement still loaded: these identities have no Team ID, so this needs Developer ID certificates from two teams"
fi
run_variant "hardened particle, disable-library-validation" "$core_id" "$particle_id" "$ent"
expect "different signers: entitlement lets the particle load the core" yes/yes
echo "(ad hoc without entitlement: $adhoc_plain)"

rm -rf "$work"
exit $failed
