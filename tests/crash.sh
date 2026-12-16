#!/usr/bin/env bash
# Kills the parts of a project started with `forge up -d` and checks that it goes on.
#   FORGE=/path/to/forge tests/crash.sh      (default: forge on PATH)
# Needs: Linux, curl, a free 127.0.0.1:18300. First run pulls nginx:alpine and alpine.
set -uo pipefail

FORGE=${FORGE:-forge}
URL=http://127.0.0.1:18300/
work=$(mktemp -d "${TMPDIR:-/tmp}/forge-crash.XXXXXX")
state=${XDG_DATA_HOME:-$HOME/.local/share}/forge/orch/$(basename "$work" | tr . _)
cd "$work"
cat > forge.toml <<'T'
[services.web]
image = "nginx:alpine"
ports = ["127.0.0.1:18300:80"]
replicas = 2
health = { cmd = ["wget", "-qO-", "http://127.0.0.1/"], interval_secs = 1 }

[services.locked]
image = "alpine"
cmd = ["sleep", "infinity"]
egress = ["example.com:80"]

[services.noisy]
image = "alpine"
cmd = ["sh", "-c", "while true; do head -c 3000000 /dev/zero | tr '\\0' x; echo; sleep 1; done"]
T
fails=0
check() { local what=$1; shift; if "$@"; then echo "PASS  $what"; else echo "FAIL  $what"; fails=$((fails + 1)); fi; }
field() { grep -m1 "\"$1\"" "$state/state.json" 2>/dev/null | tr -dc 0-9; }
holder() { grep -A1 '"net"' "$state/state.json" | tail -1 | tr -dc 0-9; }
healthy() { "$FORGE" ps | grep -c "^$1 .* healthy"; }
# until SECONDS COMMAND...: poll until it succeeds.
until_() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -ge $end ] && return 1; sleep 0.2; done; }
is() { [ "$(healthy "$1")" = "$2" ]; }
new_controller() { local c; c=$(field controller); [ -n "$c" ] && [ "$c" != "$1" ] && kill -0 "$c" 2>/dev/null; }
pids() { "$FORGE" ps | awk '/^web / { print $4 }' | sort | tr '\n' ' '; }
running() { [ "$(pgrep -f 'forge run --name web-' | while read -r p; do tr '\0' '\n' < /proc/$p/cmdline | grep -m1 '^web-'; done | sort -u | wc -l)" = "$1" ]; }
# Two healthy replicas, none of them among the PIDS given.
replaced() { is web 2 && ! pids | tr " " "\n" | grep -qxF "$(tr " " "\n" <<< "${1% }")"; }
nothing_left() { ! pgrep -f "forge run --name (web|noisy|locked)-|forge net --keep|forge up --" >/dev/null; }
cleanup() { [ -n "${load:-}" ] && kill "$load" 2>/dev/null; "$FORGE" down -f "$work/forge.toml" >/dev/null 2>&1; "$FORGE" down >/dev/null 2>&1; rm -rf "$work"; }
trap cleanup EXIT

"$FORGE" up -d || exit 1
check "up" until_ 120 is web 2

(while true; do curl -s -o /dev/null -m 10 -w '%{exitcode} %{http_code}\n' "$URL"; sleep 0.02; done > requests) & load=$!
before=$(pids)
ip=$("$FORGE" exec -f forge.toml locked-1 -- nslookup -type=a example.com | awk '/^Address: / { print $2; exit }')
by_ip() { "$FORGE" exec -f forge.toml locked-1 -- wget -T 10 -qO /dev/null --header 'Host: example.com' "http://$1/" 2>/dev/null; }
sleep 1.5 # the state is written every second
for i in 1 2 3; do
  c=$(field controller)
  kill -9 "$c"
  check "a new controller after kill $i" until_ 20 new_controller "$c"
  sleep 2
done
kill $load; load=""
# A request that is under way at the moment of a kill is cut.
bad=$(grep -vc '^0 200$' requests)
check "requests go on ($bad of $(wc -l < requests) failed)" [ "$bad" -le 3 ]
check "the same replicas" [ "$before" = "$(pids)" ]
check "an address that DNS gave before still passes the egress rule" by_ip "$ip"
check "... and another one does not" bash -c "! '$FORGE' exec -f forge.toml locked-1 -- wget -T 5 -qO /dev/null http://1.1.1.1/ 2>/dev/null"
check "a replica reaches another by name" "$FORGE" exec -f forge.toml web-1 -- wget -qO /dev/null http://web/

kill -9 "$(pgrep -f 'forge run --name web-1 ' | head -1)"
check "a replica that dies is replaced" until_ 20 bash -c "'$FORGE' logs | grep -q 'web-1 crashed'"
check "... and healthy" until_ 20 is web 2
"$FORGE" scale web 3
check "scale" until_ 20 is web 3
c=$(field controller); kill -9 "$c"
check "the scaled count stays" eval 'until_ 40 new_controller "$c"; sleep 2; is web 3'
"$FORGE" scale web 2

before=$(pids); c=$(field controller); kill -9 "$c"; sed -i 's/interval_secs = 1 }/interval_secs = 1 }\nenv = { A = "b" }/' forge.toml
check "an edit while the controller is dead rolls out" until_ 60 replaced "$before"

c=$(field controller); kill -9 "$(holder)"
check "the project recovers from a dead network" until_ 60 new_controller "$c"
check "... and serves" until_ 60 curl -fs -o /dev/null -m 10 "$URL"

kill -9 "$(field keeper)" "$(field controller)"
sleep 0.5
check "up -d after everything but the replicas died" "$FORGE" up -d
check "... is healthy" until_ 60 is web 2
check "... with one copy of each" running 2

check "logs stay small" until_ 60 test -f "$state/logs/noisy-1.log.1"
sleep 5
size=$(du -sm "$state" | cut -f1)
check "... all of them ($size MB)" [ "$size" -le 60 ]
check "... with the last lines at hand" bash -c "'$FORGE' logs -n 5 | grep -q ."

kill -9 "$(field controller)"; "$FORGE" down > /dev/null
sleep 1.5
check "down right after a kill leaves nothing" nothing_left

# A service without a health check, so a version that crashes after a second counts as healthy at first.
roll="$work/${work##*.}-roll"; mkdir "$roll"; cd "$roll"
state=$(dirname "$state")/$(basename "$roll")
# Renamed into place: a controller that reads a half-written file may not look again.
roll() { printf '[services.roll]\nimage = "alpine"\ncmd = [%s]\nreplicas = 2\n' "$1" > new; mv new forge.toml; }
roll_pids() { "$FORGE" ps | awk '/^roll .* healthy/ { print $4 }'; }
# How many healthy replicas run the command given.
runs() { local p; for p in $(roll_pids); do tr '\0' ' ' < /proc/$p/cmdline 2>/dev/null | grep -- "-- $1"; done | wc -l; }
run_two() { [ "$(runs "$1")" = 2 ]; }
roll '"sleep", "infinity"'
"$FORGE" up -d > /dev/null
check "a service to roll out" until_ 20 run_two "sleep infinity"
roll '"sh", "-c", "sleep 1; exit 3"'
gaps=0; end=$((SECONDS + 15))
while [ $SECONDS -lt $end ]; do [ "$(runs "sleep infinity")" -ge 1 ] || gaps=$((gaps + 1)); sleep 0.2; done
check "a good replica serves while a crashing version rolls out ($gaps gaps)" [ "$gaps" = 0 ]
check "... which is tried once" [ "$("$FORGE" logs | grep -c 'roll-. crashed')" = 1 ]
sleep 1; c=$(field controller); kill -9 "$c"
check "a new controller for it" until_ 20 new_controller "$c"
before=$(roll_pids); kill -9 $before; sleep 2
check "the good version comes back after the controller and its last replicas died" until_ 20 run_two "sleep infinity"
before=$(roll_pids); roll '"sleep", "infinity"'
sleep 3
check "... and stays when the file goes back to it" [ "$before" = "$(roll_pids)" ]
roll '"sleep", "9999"'
check "another version in the file rolls out" until_ 40 run_two "sleep 9999"

echo
[ "$fails" = 0 ] && echo "ALL PASSED" || echo "$fails FAILED"
exit "$fails"
