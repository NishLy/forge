#!/usr/bin/env bash
# End-to-end test of the demo: build cache, dev hot reload, up (replicas, self-healing, rolling update),
# persistent named volumes, and clean shutdown. Works on a copy, so the repo is never edited.
#   FORGE=/path/to/forge ./test.sh      (default: forge on PATH)
# Needs: Linux, go, curl, a free 127.0.0.1:18090. First run pulls redis:alpine.
set -uo pipefail

FORGE=${FORGE:-forge}
URL=http://127.0.0.1:18090/
work=$(mktemp -d "${TMPDIR:-/tmp}/forge-demo.XXXXXX")
cp -r "$(dirname "$0")"/. "$work"
cd "$work"
fails=0 bg=""

pass() { echo "PASS  $*"; }
fail() { echo "FAIL  $*"; fails=$((fails + 1)); }
check() { local what=$1; shift; if "$@"; then pass "$what"; else fail "$what"; fi; }

# Poll until the response matches a pattern (or time runs out).
wait_for() {
  local pattern=$1 secs=$2
  for _ in $(seq $((secs * 2))); do
    curl -fs "$URL" 2>/dev/null | grep -q -- "$pattern" && return 0
    sleep 0.5
  done
  return 1
}
# Status of N requests: prints the number that failed.
failed_requests() {
  local n=$1 bad=0
  for _ in $(seq "$n"); do curl -fs -m 2 "$URL" >/dev/null || bad=$((bad + 1)); sleep 0.05; done
  echo "$bad"
}
no_leftovers() { ! pgrep -f "forge run --name (api|cache)" >/dev/null; }
stop_bg() { [ -n "$bg" ] && kill -INT "$bg" 2>/dev/null && timeout 30 tail --pid="$bg" -f /dev/null; bg=""; }
cleanup() {
  stop_bg
  "$FORGE" down --volumes >/dev/null 2>&1
  "$FORGE" unshare -- rm -rf "$work"
}
trap cleanup EXIT

echo "== build: second run is all cache hits"
check "first build" "$FORGE" build api
check "second build cached" bash -c "'$FORGE' build api | grep -q '0 built'"

echo "== dev: hot reload"
"$FORGE" dev > dev.log 2>&1 & bg=$!
check "dev serves v1" wait_for "hello v1 from api" 240
check "cache started before api" bash -c "grep -n 'started' dev.log | head -1 | grep -q cache"
sed -i 's/version = "v1"/version = "v2"/' api/main.go
check "edit rebuilds and restarts api" wait_for "hello v2 from api" 60
check "api reaches redis by name (count shared)" bash -c "curl -fs $URL | grep -q 'visits=[0-9]'"
check "cache was not restarted" bash -c "[ \$(grep -c 'started cache' dev.log) = 1 ]"
check "merged, prefixed logs" grep -q "api *| api v2 listening" dev.log
stop_bg
check "dev leaves nothing running" no_leftovers

echo "== up: replicas, self-healing, rolling update"
"$FORGE" up > up.log 2>&1 & bg=$!
check "up serves" wait_for "hello v2" 120
hosts=$(for _ in $(seq 10); do curl -fs "$URL"; done | grep -o 'from api-[0-9]*' | sort -u | wc -l)
check "two replicas behind one port (saw $hosts)" [ "$hosts" = 2 ]
check "ps shows healthy replicas" bash -c "'$FORGE' ps | grep -c healthy | grep -q 3"

victim=$(pgrep -f "forge run --name api-1 " | head -1)
kill -9 "$victim"
check "no failed requests while a replica dies" [ "$(failed_requests 40)" = 0 ]
check "crashed replica is restarted" bash -c "sleep 4; grep -q 'crashed' up.log && '$FORGE' ps | grep -c healthy | grep -q 3"
check "killed replica's overlay is removed" test ! -e "${XDG_DATA_HOME:-$HOME/.local/share}/forge/containers/api-1-$victim"

sed -i 's/GREETING = "hello"/GREETING = "hi"/' forge.toml
sleep 2
check "a saved edit waits for forge apply" bash -c "curl -fs '$URL' | grep -q 'hello v2'"
"$FORGE" apply > /dev/null
bad=$(failed_requests 150)
check "rolling update: 0 failed requests (got $bad)" [ "$bad" = 0 ]
check "update is live" wait_for "hi v2" 60

echo "== persistent volumes"
before=$(curl -fs "$URL" | grep -o 'visits=[0-9]*' | cut -d= -f2)
"$FORGE" down >/dev/null; bg_pid=$bg; bg=""; timeout 30 tail --pid="$bg_pid" -f /dev/null
check "down leaves nothing running" no_leftovers
"$FORGE" up > up2.log 2>&1 & bg=$!
wait_for "hi v2" 120
after=$(curl -fs "$URL" | grep -o 'visits=[0-9]*' | cut -d= -f2)
check "visit count survives down/up ($before -> $after)" [ "${after:-0}" -gt "${before:-0}" ]
"$FORGE" down --volumes >/dev/null; bg_pid=$bg; bg=""; timeout 30 tail --pid="$bg_pid" -f /dev/null
check "everything stopped" no_leftovers

echo
if [ "$fails" = 0 ]; then echo "ALL PASSED"; else echo "$fails FAILED (logs kept in $work)"; trap 'stop_bg; "$FORGE" down --volumes >/dev/null 2>&1' EXIT; fi
exit "$fails"
