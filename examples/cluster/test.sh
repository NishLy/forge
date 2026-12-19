#!/usr/bin/env bash
# End-to-end test of `forge cluster` on one machine: 3 agents, each its own "node" (own
# XDG_DATA_HOME), and a controller. Checks placement, failover, agent and controller restarts,
# a rolling update and a clean shutdown. Works on a copy, so the repo is never edited.
#   FORGE=/path/to/forge ./test.sh      (default: forge on PATH)
# Needs: Linux, curl, free ports 127.0.0.2:17801-17803 and 127.0.0.1:18291. Pulls redis:alpine and python:3-alpine.
# Temp files go to $TMPDIR (default /tmp), which must not be NTFS/FAT (overlays need a Linux filesystem).
# IMAGES=dir keeps the image cache there between runs (default: pulled into the temp dir each run).
set -uo pipefail

FORGE=${FORGE:-forge}
URL=http://127.0.0.1:18291/
# The agents' address: not the loopback that replicas publish on, as another machine's would be.
AT=127.0.0.2
work=$(mktemp -d "${TMPDIR:-/tmp}/forge-cluster.XXXXXX")
cp -r "$(dirname "$0")"/. "$work"
cd "$work"
head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > token
images=${IMAGES:-$work/images}
fails=0 ctl="" agents=("" "" "" "")

pass() { echo "PASS  $*"; }
fail() { echo "FAIL  $*"; fails=$((fails + 1)); }
check() { local what=$1; shift; if "$@"; then pass "$what"; else fail "$what"; fi; }

# Node i keeps its data in node$i/ and shares one image cache, pulled once.
start_agent() {
  local i=$1
  mkdir -p "node$i/forge"
  [ -e "node$i/forge/images" ] || ln -s "$images/forge/images" "node$i/forge/images"
  XDG_DATA_HOME=$work/node$i "$FORGE" agent --listen "$AT:1780$i" --token-file token --name "node$i" --cpus 2 --memory-mb 1024 >> "agent$i.log" 2>&1 &
  agents[$i]=$!
  disown  # no "Killed" job notices when the test kills it
}
start_ctl() { XDG_DATA_HOME=$work/ctl "$FORGE" cluster up >> ctl.log 2>&1 & ctl=$!; }
cl() { XDG_DATA_HOME=$work/ctl "$FORGE" cluster "$@"; }
# `cluster ps` rows of a service: NODE SERVICE WANT REPLICA PID STATE ...
rows() { cl ps | awk -v s="$1" '$2 == s'; }
healthy() { [ "$(rows "$1" | awk '$6 == "healthy"' | wc -l)" = "$2" ] && [ "$(rows "$1" | wc -l)" = "$2" ]; }
pids() { rows greet | awk '{print $5}' | sort | tr '\n' ' '; }
# Exactly 3 greet replicas, all healthy and none on spec $1 (`ps` column 7).
rolled() { [ "$(rows greet | awk -v old="$1" '$6 == "healthy" && $7 != old' | wc -l)" = 3 ] && [ "$(rows greet | wc -l)" = 3 ]; }
all_answer() { [ "$(for _ in $(seq 15); do curl -fs "$URL"; done | grep -o 'from greet-[0-9]*' | sort -u | wc -l)" = 3 ]; }
not_on() { ! rows greet | grep -q "^$AT:$1 "; }
gone() { for p in "$@"; do kill -0 "$p" 2>/dev/null && return 1; done; return 0; }
replica_pids() { grep -o '"pid": [0-9]*' "node$1/forge/agent/state.json" | awk '{print $2}' | tail -n +2; }
wait_until() { local secs=$1; shift; for _ in $(seq $((secs * 2))); do "$@" && return 0; sleep 0.5; done; return 1; }
# Status of N requests: prints the number that failed.
failed_requests() {
  local n=$1 bad=0
  for _ in $(seq "$n"); do curl -fs -m 2 "$URL" >/dev/null || bad=$((bad + 1)); sleep 0.05; done
  echo "$bad"
}
# Requests in the background while a step runs; the count of failures lands in $1.
load_start() { (failed_requests "$2" > "$1") & load=$!; }
export work FORGE AT
export -f cl rows healthy pids rolled not_on gone
cleanup() {
  [ -n "$ctl" ] && kill "$ctl" 2>/dev/null && timeout 60 tail --pid="$ctl" -f /dev/null
  cl down >/dev/null 2>&1
  for p in "${agents[@]}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done
  sleep 0.5
  "$FORGE" unshare -- rm -rf "$work"
}
trap cleanup EXIT
trap "exit 130" INT TERM

echo "== setup: pull images once, start 3 agents and the controller"
for img in redis:alpine python:3-alpine; do
  grep -qsxF "$img" "$images"/forge/images/*/ref || XDG_DATA_HOME=$images "$FORGE" pull "$img" >/dev/null 2>&1
done
for i in 1 2 3; do start_agent $i; done
key() { sed -n 's/.*key = "\(sha256:[0-9a-f]*\)".*/\1/p' "agent$1.log" | head -1; }
sed -i "s/127.0.0.1:1780/$AT:1780/" nodes.toml
for i in 1 2 3; do
  wait_until 10 grep -q "for the nodes file" "agent$i.log"
  sed -i "s/sha256:key-of-agent-$i/$(key $i)/" nodes.toml
done
sed 's/"token"/"wrong-token"/' nodes.toml > wrong-token.toml
echo "not-the-token-of-these-agents" > wrong-token
check "agent rejects a wrong token" bash -c "cl ps --nodes wrong-token.toml | grep '17801 .*HTTP 401' >/dev/null"
check "other users can't read its state and logs" [ "$(stat -c %a node1/forge/agent node1/forge/agent/state.json | tr '\n' ' ')" = "700 600 " ]
check "its key is private" [ "$(stat -c %a node1/forge/agent/key.der)" = 600 ]
sed "s/$(key 1)/$(key 2)/" nodes.toml > wrong-key.toml
check "an agent with another key is refused" bash -c "cl ps --nodes wrong-key.toml | grep '17801 .*wrong key.*nothing was sent' >/dev/null"
check "and the controller doesn't start with it" bash -c "! timeout 20 env XDG_DATA_HOME=$work/ctl $FORGE cluster up --nodes wrong-key.toml 2> refused.log && grep -q 'wrong key' refused.log"
sed '/{ addr/s/{ addr = \(.*\), key.*/\1,/' nodes.toml > old.toml
check "a nodes file without keys says what to do" bash -c "! cl ps --nodes old.toml 2> old.log && grep -q 'has no key.*restart its agent' old.log"
start_ctl
check "3 greet replicas healthy" wait_until 120 healthy greet 3
check "store healthy (redis health check)" wait_until 30 healthy store 1
nodes=$(rows greet | awk '{print $1}' | sort -u | wc -l)
check "greet spread over 3 nodes (saw $nodes)" [ "$nodes" = 3 ]
# `ps` asks the agents; the controller polls them once a second, so a replica joins the port up to a second later.
check "published port answers from all 3 replicas" wait_until 5 all_answer
port=$(rows greet | awk '{print $8}' | sed 's/.*:\([0-9]*\)->.*/\1/' | head -1)
check "a replica's port is closed on its node's address" bash -c "! curl -s -m 2 http://$AT:$port/ && curl -fs -m 2 http://127.0.0.1:$port/ | grep -q hello"

echo "== node loss: kill -9 agent 2 and its replicas"
victims=$(replica_pids 2)
load_start bad1 500
kill -9 "${agents[2]}" $victims
check "controller marks node 2 lost" wait_until 60 grep -q "node $AT:17802 lost" ctl.log
check "its replicas are rescheduled onto nodes 1 and 3" wait_until 60 bash -c "healthy greet 3 && not_on 17802"
wait "$load"; bad=$(cat bad1)
check "requests answered throughout (failed: $bad)" [ "$bad" = 0 ]

echo "== node 2 comes back (its replicas died with it)"
start_agent 2
check "node 2 rejoins" wait_until 20 grep -q "node node2 ($AT:17802) is back" ctl.log
check "nothing duplicated: still 3 greet, 1 store" bash -c "sleep 3; healthy greet 3 && healthy store 1"

echo "== agent 3 dies alone, its replica outlives it and becomes surplus"
stray=$(replica_pids 3 | head -1)
kill -9 "${agents[3]}"
check "node 3 lost and its replica rescheduled" wait_until 60 bash -c "grep -q 'node $AT:17803 lost' ctl.log && healthy greet 3 && not_on 17803"
start_agent 3
check "restarted agent adopts its running replica" wait_until 10 grep -q "adopted .*(pid $stray)" agent3.log
check "controller adopts it and stops the surplus" wait_until 30 bash -c "grep -q 'adopted .*(pid $stray)' ctl.log && healthy greet 3"

echo "== quick agent restart: adopted, nothing rescheduled"
before=$(pids)
kill -9 "${agents[1]}"; sleep 1; start_agent 1
sleep 4
check "replicas keep running, same pids" [ "$(pids)" = "$before" ]
check "node 1 never lost" bash -c "! grep -q 'node $AT:17801 lost' ctl.log"

echo "== no agent answers for 12 s: nothing is stopped or started"
before=$(pids)
kill -STOP "${agents[@]:1}"; sleep 12; kill -CONT "${agents[@]:1}"
sleep 5
check "same greet pids" [ "$(pids)" = "$before" ]

echo "== controller restart adopts, no duplicates, no restarts"
before=$(pids)
kill "$ctl"; timeout 30 tail --pid="$ctl" -f /dev/null
check "a stopped controller leaves the replicas running" [ "$(pids)" = "$before" ]
start_ctl; sleep 3
kill -9 "$ctl"; wait "$ctl" 2>/dev/null
: > ctl.log
start_ctl
check "controller adopts the running replicas" wait_until 20 bash -c "[ \$(grep -c adopted ctl.log) -ge 4 ]"
check "proxy serves again" wait_until 20 bash -c "curl -fs $URL | grep -q hello"
sleep 3
check "same greet pids after restart (no restarts, no duplicates)" [ "$(pids)" = "$before" ]
check "still 1 store" healthy store 1

echo "== rolling update on a config edit"
old=$(rows greet | awk '{print $7}' | head -1)
load_start bad2 400
sed -i 's/GREETING = "hello"/GREETING = "hi"/' forge.toml
XDG_DATA_HOME=$work/ctl "$FORGE" apply > /dev/null
check "update rolls out to all 3 replicas" wait_until 120 rolled "$old"
wait "$load"; bad=$(cat bad2)
check "rolling update: 0 failed requests (got $bad)" [ "$bad" = 0 ]
check "update is live" bash -c "curl -fs $URL | grep -q '^hi from'"

echo "== an edit to a service with a volume keeps its data"
node=$(rows store | awk '{print $1}')
kept() { echo "$work/node${1: -1}/forge/volumes/$(basename "$work" | tr . _)/store/kept"; }
"$FORGE" unshare -- touch "$(kept "$node")" # the volume is its container user's
old=$(rows store | awk '{print $7}')
sed -i 's/^volumes = \["store:.*/&\nenv = { EDITED = "1" }/' forge.toml
XDG_DATA_HOME=$work/ctl "$FORGE" apply > /dev/null
edited() { healthy store 1 && [ "$(rows store | awk '{print $7}')" != "$old" ]; }
check "store replaced" wait_until 60 edited
check "on the same node, with its data" "$FORGE" unshare -- test -e "$(kept "$(rows store | awk '{print $1}')")"

echo "== cluster down"
procs=$(for i in 1 2 3; do replica_pids $i; done)
cl down >/dev/null
timeout 30 tail --pid="$ctl" -f /dev/null; ctl=""
check "no replicas left on any agent" bash -c "[ \$(cl ps | awk 'NR > 2' | wc -l) = 0 ]"
check "no replica processes left" gone $procs

echo
if [ "$fails" = 0 ]; then echo "ALL PASSED"; else echo "$fails FAILED (logs kept in $work)"; trap 'cl down >/dev/null 2>&1; for p in "${agents[@]}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done' EXIT; fi
exit "$fails"
