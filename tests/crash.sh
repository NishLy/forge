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
env = { TOKEN = "crash-test-secret" }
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

ulimit -Sn 1000
"$FORGE" up -d || exit 1
check "up" until_ 120 is web 2
check "a service gets its env" [ "$("$FORGE" exec -f forge.toml locked-1 -- sh -c 'echo $TOKEN')" = crash-test-secret ]
# The pattern must not be in our own command line.
check "... which no command line shows" eval '! cat /proc/[0-9]*/cmdline 2>/dev/null | grep -qa "crash-test-[s]ecret"'
limit() { awk '/^Max open files/ { print $4 }' "/proc/$1/limits"; }
check "the controller may open more files than we" [ "$(limit "$(field controller)")" -gt 1000 ]
check "... but not a service's command" [ "$("$FORGE" exec -f forge.toml locked-1 -- awk '/^Max open files/ { print $4 }' /proc/1/limits)" = 1000 ]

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
"$FORGE" scale web 2; until_ 20 eval '[ "$(pids | wc -w)" = 2 ]'

before=$(pids); c=$(field controller); kill -9 "$c"; sed -i 's/interval_secs = 1 }/interval_secs = 1 }\nenv = { A = "b" }/' forge.toml
check "a new controller keeps to the applied config" eval 'until_ 40 new_controller "$c"; sleep 3; [ "$(pids)" = "$before" ]'
"$FORGE" apply > /dev/null
check "... until forge apply" until_ 60 replaced "$before"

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

# A start that takes a while: a second `up` and a `down` in the middle of it.
name=slow$$
mkdir -p "$work/a/$name/img" "$work/b/$name"
cat > "$work/a/$name/forge.toml" <<T
[services.$name]
build = "img"
cmd = ["sleep", "infinity"]
volumes = ["data:/data"]
T
cp -r "$work/a/$name/." "$work/b/$name/"
build() { printf 'FROM alpine\nRUN sleep 6 && echo %s\n' "$1-$name" > "$work/a/$name/img/Dockerfile"; }
a() { "$FORGE" "$@" -f "$work/a/$name/forge.toml"; }
b() { "$FORGE" "$@" -f "$work/b/$name/forge.toml"; }
# Each project that runs it has its own network.
copies() { [ "$(pgrep -fa "forge run --name $name-1 " | grep -o -- '--net [0-9]*' | sort -u | wc -l)" = "$1" ]; }
controllers() { [ "$(pgrep -fc "forge up .*/$name/forge.toml")" = "$1" ]; }
refused() { local out; out=$("$@" 2>&1) && return 1; grep -qF "$work/a/$name" <<< "$out" && grep -qF "$work/b/$name" <<< "$out"; }

build 1
a up -d > first 2>&1 & first=$!
sleep 2
check "a second up -d during the start is refused" bash -c "! '$FORGE' up -d -f '$work/a/$name/forge.toml' > second 2>&1 && grep -q 'already up or starting' second"
check "... and the first one works" wait $first
check "... with one copy" eval 'until_ 20 copies 1; sleep 2; copies 1 && controllers 2' # the keeper and its controller

for c in up down ps logs enable; do check "$c from another directory of that name is refused" refused b $c; done
check "... scale too" refused "$FORGE" scale -f "$work/b/$name/forge.toml" "$name" 2
check "... restart too" refused "$FORGE" restart -f "$work/b/$name/forge.toml" "$name-1"
check "... and the project still runs" copies 1
a down > /dev/null
check "another directory can't delete its volumes once it is down" refused b down --volumes
check "... which are there" test -d "${state%/orch/*}/volumes/$name/data"

build 2
a up -d > first 2>&1 & first=$!
sleep 2
a down > /dev/null 2>&1
check "down during the start stops it" eval 'controllers 0 && copies 0'
sleep 8
check "... for good" eval 'controllers 0 && copies 0'
wait $first
a down --volumes > /dev/null
check "a name without a project or volumes is free" eval 'b down > /dev/null'

# A service without a health check, so a version that crashes after a second counts as healthy at first.
roll="$work/${work##*.}-roll"; mkdir "$roll"; cd "$roll"
state=$(dirname "$state")/$(basename "$roll")
# Before `up` starts, apply finds nothing to ask.
roll() { printf '[services.roll]\nimage = "alpine"\ncmd = [%s]\nreplicas = 2\n' "$1" > forge.toml; "$FORGE" apply > /dev/null 2>&1; }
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

"$FORGE" down > /dev/null

pid_of() { "$FORGE" ps | awk -v r="$1" '$3 == r { print $4 }'; }
replaces() { local p; p=$(pid_of roll-1); [ -n "$p" ] && kill -9 "$p" && until_ 20 eval '[ -n "$(pid_of roll-1)" ] && [ "$(pid_of roll-1)" != '"$p"' ] && run_two "sleep 9999"'; }

# An upgrade replaces the program's file while the project runs.
cp "$(command -v "$FORGE")" forge; ./forge up -d > /dev/null
check "a project to upgrade under" until_ 20 run_two "sleep 9999"
printf '#!/bin/sh\nexit 9\n' > new; chmod +x new; mv new forge
check "a replica starts after the program was replaced" replaces
sleep 1; c=$(field controller); kill -9 "$c"
check "... and a controller" until_ 20 new_controller "$c"
check "... that starts replicas" replaces
"$FORGE" down > /dev/null

# Nobody reads what `up` prints, or the disk that takes it is full.
"$FORGE" up 2>&1 | head -1 > /dev/null &
check "up goes on when its output is closed" eval 'until_ 20 run_two "sleep 9999" && replaces'
"$FORGE" down > /dev/null
"$FORGE" up > /dev/full 2>&1 &
check "... or can't be written" eval 'until_ 20 run_two "sleep 9999" && replaces'
"$FORGE" down > /dev/null

# A new controller builds a service while another one's port, set up first, has a replica that serves.
served="$work/${work##*.}-served"; mkdir -p "$served/img"; cd "$served"
state=$(dirname "$state")/$(basename "$served")
printf 'FROM alpine\nRUN true\n' > img/Dockerfile
printf '[services.api]\nimage = "nginx:alpine"\nports = ["127.0.0.1:18300:80"]\n\n[services.worker]\nbuild = "img"\ncmd = ["sleep", "infinity"]\n' > forge.toml
"$FORGE" up -d > /dev/null
check "a project that builds" until_ 60 curl -fs -o /dev/null -m 3 "$URL"
printf 'FROM alpine\nRUN sleep 8 && echo %s\n' "$served" > img/Dockerfile
sleep 1.5; c=$(field controller); kill -9 "$c"
sleep 1.5
check "its port serves while a new controller builds" bash -c "for i in 1 2 3 4 5; do curl -fs -o /dev/null -m 3 '$URL' || exit; sleep 0.5; done"
check "... which it then runs" until_ 30 eval '"$FORGE" logs | grep -q "new controller"'

# A reload that builds holds up nothing else.
worker() { local p; for p in $("$FORGE" ps | awk '$1 == "worker" && / healthy/ { print $4 }'); do tr '\0' ' ' < /proc/$p/cmdline; echo; done | grep -c -- "-- sleep $1"; }
printf 'FROM alpine\nRUN sleep 15 && echo %s-2\n' "$served" > img/Dockerfile
sed -i 's/"infinity"/"9999"/' forge.toml; "$FORGE" apply > /dev/null
sleep 2; p=$(pid_of api-1); kill -9 "$p"
check "a replica that dies during a build is replaced" until_ 8 eval '[ -n "$(pid_of api-1)" ] && [ "$(pid_of api-1)" != '"$p"' ]'
sed -i 's/"9999"/"9998"/' forge.toml; "$FORGE" apply > /dev/null
check "an edit during the build is loaded after it" until_ 60 eval '[ "$(worker 9998)" = 1 ]'
printf 'FROM alpine\nRUN sleep 60 && echo %s-3\n' "$served" > img/Dockerfile
"$FORGE" apply > /dev/null; sleep 2; start=$SECONDS
"$FORGE" down > /dev/null
check "down during a build is quick ($((SECONDS - start)) s)" [ $((SECONDS - start)) -le 15 ]
check "... and ends the build" eval '! pgrep -f "build-service $served" > /dev/null'

# An image that changes under its name rolls out when the file is next applied, and only then.
pinned="$work/${work##*.}-pinned"; mkdir -p "$pinned/img"; cd "$pinned"
state=$(dirname "$state")/$(basename "$pinned"); tag=forge-crash-pinned-$$; images=${state%/orch/*}/images
image() { printf 'FROM alpine\nRUN echo %s > /v\n' "$1" > img/Dockerfile; "$FORGE" build -t "$tag-$1" img > /dev/null 2>&1; }
image 1; image 2; mv "$images/$tag-1" "$images/$tag"
printf '[services.pin]\nimage = "%s"\ncmd = ["sleep", "infinity"]\n' "$tag" > forge.toml
"$FORGE" up -d > /dev/null
check "a service of a local image" until_ 20 eval '[ -n "$(pid_of pin-1)" ]'
before=$(pid_of pin-1); sleep 1; "$FORGE" apply > /dev/null; sleep 3
check "... that the same image keeps" [ "$(pid_of pin-1)" = "$before" ]
# As a pull does, another image takes its name.
mv "$images/$tag" "$images/$tag-1"; mv "$images/$tag-2" "$images/$tag"; "$FORGE" apply > /dev/null
check "... and a new one under its name replaces" until_ 30 eval '[ -z "$(pid_of pin-1)" ] && [ "$("$FORGE" exec -f forge.toml pin-2 -- cat /v 2>/dev/null)" = 2 ]'
"$FORGE" down > /dev/null; "$FORGE" rmi "$tag" > /dev/null 2>&1; "$FORGE" rmi "$tag-1" > /dev/null 2>&1

echo
[ "$fails" = 0 ] && echo "ALL PASSED" || echo "$fails FAILED"
exit "$fails"
