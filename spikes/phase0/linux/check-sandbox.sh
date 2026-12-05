#!/bin/bash
# Phase 0 check: does a particle on the shared core start with Chromium's
# sandbox on, and which sandbox does it get?
#   check-sandbox.sh <core dir> <mode>
# Modes:
#   userns     use unprivileged user namespaces as they are configured now
#   suid       make the core's chrome-sandbox root-owned SUID (needs sudo)
#   apparmor   install neutron-core.apparmor so the host may create user
#              namespaces under Ubuntu's restriction (needs sudo, AppArmor)
# Needs an X display. Exits 0 when a page renders in a sandboxed renderer.
set -u
core=$1 mode=$2
here=$(cd "$(dirname "$0")" && pwd)
port=9321

echo "kernel.unprivileged_userns_clone=$(cat /proc/sys/kernel/unprivileged_userns_clone 2>/dev/null || echo n/a)"
echo "kernel.apparmor_restrict_unprivileged_userns=$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || echo n/a)"

case $mode in
userns) ;;
suid)
  sudo chown root:root "$core/chrome-sandbox"
  sudo chmod 4755 "$core/chrome-sandbox"
  ;;
apparmor)
  sed "s#@CORES@#$(dirname "$core")#" "$here/neutron-core.apparmor" | sudo tee /etc/apparmor.d/neutron-core >/dev/null
  sudo apparmor_parser -r /etc/apparmor.d/neutron-core || exit 1
  ;;
*) echo "unknown mode $mode"; exit 2 ;;
esac

data=$(mktemp -d)
NEUTRON_DATA=$data "$here/launch-particle.sh" "$core" com.example.sandboxed "data:text/html,<h1>sandboxed</h1>" \
  --neutron-debug-port=$port >"$data/log" 2>&1 &
host=$!

ok=1
for _ in $(seq 50); do
  curl -s "localhost:$port/json/list" | grep -q '"type": "page"' && { ok=0; break; }
  kill -0 $host 2>/dev/null || break
  sleep 0.2
done

if [ $ok -eq 0 ]; then
  renderer=$(pgrep -n -f -- "--type=renderer")
  echo "browser user ns:  $(readlink /proc/$host/ns/user) pid ns: $(readlink /proc/$host/ns/pid)"
  echo "renderer user ns: $(readlink /proc/$renderer/ns/user) pid ns: $(readlink /proc/$renderer/ns/pid)"
  if [ "$(readlink /proc/$host/ns/pid)" = "$(readlink /proc/$renderer/ns/pid)" ]; then
    echo "FAIL  renderer is not in its own namespace"
    ok=1
  else
    echo "PASS  page rendered in a sandboxed renderer ($mode)"
  fi
else
  echo "FAIL  no page rendered ($mode); host log:"
  grep -iE "sandbox|fatal" "$data/log" | head -5
fi
pkill -KILL -P $host 2>/dev/null
kill -KILL $host 2>/dev/null
rm -rf "$data"
exit $ok
