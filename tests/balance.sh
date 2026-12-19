#!/usr/bin/env bash
# Service names in `forge up`: every replica gets its share, and addresses stay when replicas and controllers change.
#   FORGE=/path/to/forge tests/balance.sh      (default: forge on PATH)
# Needs: Linux, nftables. First run pulls alpine.
set -uo pipefail

FORGE=${FORGE:-forge}
work=$(mktemp -d "${TMPDIR:-/tmp}/forge-balance.XXXXXX")
state=${XDG_DATA_HOME:-$HOME/.local/share}/forge/orch/$(basename "$work" | tr . _)/state.json
cd "$work"
cat > forge.toml <<'T'
[services.api]
image = "alpine"
cmd = ["nc", "-lk", "-p", "7000", "-e", "hostname"]
health = { cmd = ["nc", "-z", "127.0.0.1", "7000"], interval_secs = 1 }
replicas = 3
ingress = ["web"]

[services.web]
image = "alpine"
cmd = ["sleep", "infinity"]

[services.other]
image = "alpine"
cmd = ["sleep", "infinity"]

[services.half]
image = "alpine"
cmd = ["sh", "-c", "hostname | grep -q 1 && exec sleep infinity; exec nc -lk -p 7000 -e hostname"]
health = { cmd = ["true"] }
replicas = 2
ports = ["127.0.0.1:18290:7000"]

[services.down]
image = "alpine"
cmd = ["sleep", "infinity"]
health = { cmd = ["false"] }
T
fails=0
check() { local what=$1; shift; if "$@"; then echo "PASS  $what"; else echo "FAIL  $what"; fails=$((fails + 1)); fi; }
until_() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -ge $end ] && return 1; sleep 0.2; done; }
is() { [ "$("$FORGE" ps | grep -c "^$1 .* healthy")" = "$2" ]; }
in_() { local r=$1; shift; timeout 20 "$FORGE" exec -f forge.toml "$r" -- "$@"; }
# ask REPLICA: who answers 30 connections to `api`, as "count name" lines.
ask() { in_ "$1" sh -c 'for i in $(seq 30); do nc -w 2 api 7000 </dev/null; done' | sort | uniq -c; }
spread() { local got; got=$(ask "$1"); echo "$got"; [ "$(awk '$1 == 10' <<< "$got" | wc -l)" = 3 ]; }
# Any replica of any service turning healthy or going rewrites the rules, which restarts the round robin at
# the first replica: a run of 30 that one lands in comes out 11/10/9. Measure until a run sees none.
equal() { until_ 20 spread "$1"; }
vip() { in_ web-1 awk "\$2 == \"$1\" { print \$1 }" /etc/hosts; }
addr() { in_ "$1" ip -4 -o addr show eth0 | awk '{ print $4 }' | cut -d/ -f1; }
controller() { grep -m1 '"controller"' "$state" | tr -dc 0-9; }
replaced() { local c; c=$(controller); [ -n "$c" ] && [ "$c" != "$1" ] && kill -0 "$c" 2>/dev/null; }
# The rejected connection must fail at once, not time out.
refused() { local t=$SECONDS; ! in_ web-1 nc -w 10 "$1" 7000 </dev/null 2>/dev/null && [ $((SECONDS - t)) -le 3 ]; }
trap '"$FORGE" down >/dev/null 2>&1; rm -rf "$work"' EXIT

"$FORGE" up -d || exit 1
check "up" until_ 120 eval 'is api 3 && is web 1'
check "30 connections reach 3 replicas equally" equal web-1
check "a service that can't reach another still can't" bash -c "! timeout 20 '$FORGE' exec -f forge.toml other-1 -- nc -w 3 api 7000 </dev/null 2>/dev/null | grep -q api"
# half-1 is "healthy" but doesn't listen: the published port must go on to half-2.
published() { for _ in $(seq 10); do [ "$(timeout 5 bash -c 'exec 3<>/dev/tcp/127.0.0.1/18290; cat <&3')" = half-2 ] || return 1; done; }
check "a published port skips a replica whose app doesn't listen" eval 'until_ 20 is half 2 && published'
check "a name with no healthy replica refuses at once" refused down
name=$(vip api)

freed="$(addr api-2) $(addr api-3)"
"$FORGE" scale api 1; check "scale down" until_ 20 eval '[ "$("$FORGE" ps | grep -c "^api ")" = 1 ]' # gone, not just stopping
check "a replica reaches itself through its service's name" grep -q "30 api-1" <(ask api-1)
"$FORGE" scale web 2; check "scale another service up" until_ 20 is web 2
got=$(addr web-2)
check "it doesn't get an address just freed ($got, not $freed)" [ -n "$got" -a "${freed/$got/}" = "$freed" ]

(in_ web-1 sh -c '(sleep 12; echo) | nc api 7000' > open) & open=$!
c=$(controller); kill -9 "$c"
check "a new controller" until_ 20 replaced "$c"
sleep 2
sed -i 's/^\[services.down\]/[services.another]/' forge.toml; "$FORGE" apply > /dev/null
"$FORGE" scale api 3; check "scale up" until_ 20 is api 3
check "the name keeps its address ($name)" [ "$(vip api)" = "$name" ]
check "connections still reach all" equal web-1
wait $open; check "a connection open through all this gets its answer" grep -q api-1 open

echo
[ "$fails" = 0 ] && echo "ALL PASSED" || echo "$fails FAILED"
exit "$fails"
