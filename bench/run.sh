#!/usr/bin/env bash
# fastcon vs Docker on this machine. Usage:
#   FASTCON=target/release/fastcon bench/run.sh [start pull mem http updown c2c build fs]   (default: all)
#   bench/run.sh clean      remove the scratch dir, the fastcon-bench-api image and images this script pulled
# Env: N (runs for start latency, default 30), R (runs for the slow benches, default 5), PULL_R (3),
#      BENCH_HOME (scratch + fastcon data, default ~/.cache/fastcon-bench; must not be ntfs/fuse: overlayfs
#      and device nodes need a real Linux filesystem).
# Results: one JSON object per line in bench/results/<bench>.jsonl, every line with the 1-minute load.
# Docker objects are all named or labelled fastcon-bench; cleanup removes only those.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")
FASTCON=$(realpath "${FASTCON:-$repo/target/release/fastcon}")
N=${N:-30} R=${R:-5} PULL_R=${PULL_R:-3}
BH=${BENCH_HOME:-$HOME/.cache/fastcon-bench}
export XDG_DATA_HOME=$BH/data # fastcon's images, containers, build cache: never the user's own store
res=$here/results
mkdir -p "$res" "$BH/bin" "$BH/work" "$XDG_DATA_HOME"
LABEL=(--label fastcon-bench=1)
TOOL=$BH/bin/benchtool
FC() { "$FASTCON" "$@"; }

load1() { cut -d' ' -f1 /proc/loadavg; }
# rec BENCH RUNTIME CASE JSON: one result line, tagged with where and when it was taken.
rec() {
  local line
  line=$(jq -c --arg b "$1" --arg r "$2" --arg c "$3" --argjson l "$(load1)" --argjson l0 "$L0" \
    '{bench:$b, runtime:$r, case:$c, load1_before_bench:$l0, load1:$l} + .' <<<"$4")
  echo "$line" >>"$res/$1.jsonl"
  echo "  $2 $3: $(jq -r 'if .p50_us then "p50 \(.p50_us/1000)ms p95 \(.p95_us/1000)ms" else "" end
    + (if .rps then " rps \(.rps|floor) p99 \(.p99_us/1000)ms err \(.errors)" else "" end)
    + (if .rss_kb then " rss \(.rss_kb)kB anon \(.anon_kb)kB" else "" end)
    + (if .ms then " \(.ms)ms" else "" end)
    + (if .mbps then " \(.mbps) MB/s" else "" end)' <<<"$line")"
}
# load1 on a result line is taken after the measurement (so includes our own load); L0 before the bench.
L0=0
header() { L0=$(load1); echo "== $1 (load1 $L0, $(date -Is))"; }
# Wait until a command succeeds (up to $2 seconds).
until_ok() { local t=$(($(date +%s) + $2)); until eval "$1" >/dev/null 2>&1; do [ "$(date +%s)" -lt $t ] || return 1; sleep 0.05; done; }
now() { date +%s%N; }
ms_since() { echo $((($(now) - $1) / 1000000)); }

# Kill what we started in the background, and only Docker objects we made.
bgpids=()
cleanup() {
  for p in "${bgpids[@]}"; do kill -TERM "$p" 2>/dev/null || true; done
  for p in "${bgpids[@]}"; do timeout 20 tail --pid="$p" -f /dev/null 2>/dev/null || kill -9 "$p" 2>/dev/null || true; done
  docker ps -aq --filter label=fastcon-bench=1 | xargs -r docker rm -f >/dev/null 2>&1 || true
  docker network rm fastcon-bench-net >/dev/null 2>&1 || true
  [ -f "$BH/work/compose.yml" ] && docker compose -p fastcon-bench -f "$BH/work/compose.yml" down -v >/dev/null 2>&1 || true
}
trap cleanup EXIT

setup() {
  (cd "$here/tool" && CGO_ENABLED=0 go build -o "$TOOL" .)
  FC pull alpine >/dev/null
  docker image inspect alpine:latest >/dev/null 2>&1 || { docker pull -q alpine:latest >/dev/null; echo alpine:latest >>"$BH/docker-pulled"; }
}

# 1. Start latency, image already local.
bench_start() {
  header start
  rec start fastcon true "$($TOOL time -n "$N" -warmup 3 -- "$FASTCON" run alpine -- /bin/true)"
  rec start docker true "$($TOOL time -n "$N" -warmup 3 -- docker run --rm "${LABEL[@]}" alpine /bin/true)"
  rec start fastcon first-output "$($TOOL time -n "$N" -warmup 3 -first -- "$FASTCON" run alpine -- echo hi)"
  rec start docker first-output "$($TOOL time -n "$N" -warmup 3 -first -- docker run --rm "${LABEL[@]}" alpine echo hi)"
}

# 2. Pull from an empty cache. Tags Docker has none of, so its pull is cold too (checked, else skipped).
bench_pull() {
  header pull
  local img d="$BH/pull-data"
  for img in alpine:3.20 redis:7.2-alpine3.20; do
    rec pull fastcon "$img" "$($TOOL time -n "$PULL_R" -warmup 0 \
      -before "'$FASTCON' unshare -- rm -rf '$d'" -- env XDG_DATA_HOME="$d" "$FASTCON" pull "$img")"
    if docker image inspect "$img" >/dev/null 2>&1; then
      echo "  docker $img: already present, not removed, skipped"; continue
    fi
    rec pull docker "$img" "$($TOOL time -n "$PULL_R" -warmup 0 \
      -before "docker rmi -f '$img' >/dev/null 2>&1; true" -- docker pull -q "$img")"
    docker rmi -f "$img" >/dev/null
  done
  FC unshare -- rm -rf "$d"
}

# Sum VmRSS / RssAnon (kB) of pids.
rss() { local p r=0 a=0 x y; for p in "$@"; do read -r x y < <(awk '/^VmRSS/{r=$2} /^RssAnon/{a=$2} END{print r+0, a+0}' "/proc/$p/status" 2>/dev/null || echo "0 0"); r=$((r + x)) a=$((a + y)); done; echo "{\"rss_kb\":$r,\"anon_kb\":$a,\"procs\":$#}"; }
descendants() { ps -e -o pid=,ppid= | awk -v root="$1" '{c[$2]=c[$2]" "$1} END{q[1]=root; n=1; for(i=1;i<=n;i++){print q[i]; split(c[q[i]],k," "); for(j in k) q[++n]=k[j]}}'; }

# 3. Runtime memory for one idle container with one published port.
bench_mem() {
  header mem
  local i pid tree run_pids
  for i in $(seq "$R"); do
    "$FASTCON" run -p 127.0.0.1:38201:8080 alpine -- sleep 3600 & pid=$!; bgpids+=("$pid")
    sleep 2
    tree=$(descendants "$pid")
    run_pids=$(for p in $tree; do [ "$(cat /proc/$p/comm 2>/dev/null)" = sleep ] || echo "$p"; done)
    rec mem fastcon runtime-tree "$(rss $run_pids)"
    kill -TERM "$pid"; wait "$pid" 2>/dev/null || true; bgpids=()

    docker run -d --name fastcon-bench-mem "${LABEL[@]}" -p 127.0.0.1:38202:8080 alpine sleep 3600 >/dev/null
    sleep 2
    pid=$(docker inspect -f '{{.State.Pid}}' fastcon-bench-mem)
    local shim proxy
    shim=$(ps -o ppid= -p "$pid" | tr -d ' ')
    proxy=$(pgrep -f 'docker-proxy .*-host-port 38202 ' || true)
    rec mem docker shim+proxy "$(rss $shim $proxy)"
    rec mem docker daemons "$(rss $(pgrep -x dockerd) $(pgrep -x containerd))"
    docker rm -f fastcon-bench-mem >/dev/null
  done
}

# 4. Published-port HTTP: the same Go server, host -> 127.0.0.1:PORT -> container.
bench_http() {
  header http
  local pid url
  "$TOOL" serve -addr 127.0.0.1:38212 & pid=$!; bgpids+=("$pid")
  "$FASTCON" run -v "$BH/bin:/b:ro" -p 127.0.0.1:38210:8080 alpine -- /b/benchtool serve & bgpids+=("$!")
  docker run -d --name fastcon-bench-http "${LABEL[@]}" -v "$BH/bin:/b:ro" -p 127.0.0.1:38211:8080 alpine /b/benchtool serve >/dev/null
  for url in 38212 38210 38211; do until_ok "curl -fs http://127.0.0.1:$url/" 20; done
  for rt in host:38212 fastcon:38210 docker:38211; do
    url=http://127.0.0.1:${rt#*:}/
    $TOOL http -url "$url" -c 8 -d 2s >/dev/null # warmup
    rec http "${rt%:*}" keepalive-c1 "$($TOOL http -url "$url" -c 1 -d 10s)"
    rec http "${rt%:*}" keepalive-c8 "$($TOOL http -url "$url" -c 8 -d 10s)"
    rec http "${rt%:*}" newconn-c8 "$($TOOL http -url "$url" -c 8 -d 10s -new)"
  done
  docker rm -f fastcon-bench-http >/dev/null
  cleanup; bgpids=()
}

# 5. examples/demo: time to all-healthy-and-serving, and time for down to finish.
bench_updown() {
  header updown
  local w=$BH/work/demo i t0 pid
  rm -rf "$w"; cp -r "$repo/examples/demo" "$w"
  sed -i 's/18090/38290/' "$w/fastcon.toml"   # never collide with a demo run elsewhere
  FC pull redis:alpine >/dev/null
  FC build "$w/api" >/dev/null
  # Docker equivalent: same redis health check, api waits for it, 2 api replicas on a port range.
  cp "$here/docker/Dockerfile.api" "$w/api/Dockerfile"
  docker build -q -t fastcon-bench-api "${LABEL[@]}" "$w/api" >/dev/null
  docker image inspect redis:alpine >/dev/null 2>&1 || { docker pull -q redis:alpine >/dev/null; echo redis:alpine >>"$BH/docker-pulled"; }
  cp "$here/docker/compose.yml" "$BH/work/compose.yml"
  for i in $(seq "$R"); do
    t0=$(now)
    (cd "$w" && exec "$FASTCON" up >"$w/up.log" 2>&1) & pid=$!; bgpids=("$pid")
    until_ok "[ \$(cd '$w' && '$FASTCON' ps | grep -c healthy) = 3 ] && curl -fs http://127.0.0.1:38290/" 120 || { cat "$w/up.log"; return 1; }
    rec updown fastcon up "{\"ms\":$(ms_since "$t0")}"
    t0=$(now)
    (cd "$w" && "$FASTCON" down >/dev/null); timeout 60 tail --pid="$pid" -f /dev/null
    rec updown fastcon down "{\"ms\":$(ms_since "$t0")}"
    bgpids=()

    t0=$(now)
    docker compose -p fastcon-bench -f "$BH/work/compose.yml" up -d --wait >/dev/null 2>&1
    until_ok "curl -fs http://127.0.0.1:38291/ && curl -fs http://127.0.0.1:38292/" 120
    rec updown docker up "{\"ms\":$(ms_since "$t0")}"
    t0=$(now)
    docker compose -p fastcon-bench -f "$BH/work/compose.yml" down >/dev/null 2>&1
    rec updown docker down "{\"ms\":$(ms_since "$t0")}"
  done
  (cd "$w" && "$FASTCON" down --volumes >/dev/null 2>&1) || true
  docker compose -p fastcon-bench -f "$BH/work/compose.yml" down -v >/dev/null 2>&1
}

# 6. Container to container: 1-byte TCP round trips, fastcon project network vs a docker user network.
bench_c2c() {
  header c2c
  local w=$BH/work/c2c pid i
  mkdir -p "$w"
  cat >"$w/fastcon.toml" <<EOF
[services.srv]
image = "alpine"
cmd = ["/b/benchtool", "echo", "-addr", ":9000"]
volumes = ["$BH/bin:/b:ro"]
[services.cli]
image = "alpine"
cmd = ["sh", "-c", "/b/benchtool rtt -addr srv:9000; sleep 3600"]
volumes = ["$BH/bin:/b:ro"]
depends_on = ["srv"]
EOF
  "$TOOL" echo -addr 127.0.0.1:38220 & bgpids+=("$!")
  docker network create "${LABEL[@]}" fastcon-bench-net >/dev/null
  docker run -d --name fastcon-bench-srv "${LABEL[@]}" --network fastcon-bench-net -v "$BH/bin:/b:ro" alpine /b/benchtool echo -addr :9000 >/dev/null
  for i in $(seq "$R"); do
    rec c2c host loopback "$($TOOL rtt -addr 127.0.0.1:38220)"
    (cd "$w" && exec "$FASTCON" dev --only cli >"$w/dev.log" 2>&1) & pid=$!
    until_ok "grep -q p50_us '$w/dev.log'" 60 || { cat "$w/dev.log"; return 1; }
    rec c2c fastcon project-net "$(grep -o '{.*p50_us.*}' "$w/dev.log")"
    kill -TERM "$pid"; timeout 30 tail --pid="$pid" -f /dev/null
    rec c2c docker user-net "$(docker run --rm "${LABEL[@]}" --network fastcon-bench-net -v "$BH/bin:/b:ro" alpine /b/benchtool rtt -addr fastcon-bench-srv:9000)"
  done
  docker rm -f fastcon-bench-srv >/dev/null; docker network rm fastcon-bench-net >/dev/null
  cleanup; bgpids=()
}

# 7. Build demo/api: cold, no-change rebuild, rebuild after a one-line edit.
bench_build() {
  header build
  local w=$BH/work/build i t0
  rm -rf "$w"; mkdir -p "$w"; cp -r "$repo/examples/demo/api" "$w/fc"; cp -r "$repo/examples/demo/api" "$w/dk"
  cp "$here/docker/Dockerfile.api" "$w/dk/Dockerfile"
  local gocache=$BH/gocache
  fcb() { (cd "$w/fc" && GOCACHE=$gocache "$FASTCON" build . >/dev/null); }
  dkb() { docker build -q "$@" -t fastcon-bench-api "${LABEL[@]}" "$w/dk" >/dev/null; }
  timed() { local t0; t0=$(now); "$@"; echo "{\"ms\":$(ms_since "$t0")}"; }
  for i in $(seq "$R"); do
    # cold: no fastcon build cache, no Go build cache, no output; docker: --no-cache (builder image is local)
    FC unshare -- rm -rf "$XDG_DATA_HOME/fastcon/cache" "$w/fc/rootfs"; rm -rf "$gocache"
    rec build fastcon cold "$(timed fcb)"
    rec build fastcon no-change "$(timed fcb)"
    sed -i "s/^const version = .*/const version = \"v$i$RANDOM\"/" "$w/fc/main.go"
    rec build fastcon one-line-edit "$(timed fcb)"

    rec build docker cold "$(timed dkb --no-cache)"
    rec build docker no-change "$(timed dkb)"
    sed -i "s/^const version = .*/const version = \"v$i$RANDOM\"/" "$w/dk/main.go"
    rec build docker one-line-edit "$(timed dkb)"
  done
  docker image prune -f --filter label=fastcon-bench=1 >/dev/null # the untagged old builds
}

# 8. Overlay write/read: 512 MB through the container's root filesystem.
bench_fs() {
  header fs
  local i out cmd='dd if=/dev/zero of=/f bs=1M count=512 conv=fsync 2>&1 | tail -1; dd if=/f of=/dev/null bs=1M 2>&1 | tail -1'
  # busybox dd: "N bytes (..) copied, S seconds, R" -> MB/s from N and S
  mbps() { awk -v want="$1" 'NR==want{for(i=1;i<=NF;i++) if($i=="seconds,") printf "%.0f", $1/$(i-1)/1e6}'; }
  for i in $(seq "$R"); do
    out=$(FC run alpine -- sh -c "$cmd")
    rec fs fastcon write-fsync "{\"mbps\":$(mbps 1 <<<"$out")}"; rec fs fastcon read-cached "{\"mbps\":$(mbps 2 <<<"$out")}"
    out=$(docker run --rm "${LABEL[@]}" alpine sh -c "$cmd")
    rec fs docker write-fsync "{\"mbps\":$(mbps 1 <<<"$out")}"; rec fs docker read-cached "{\"mbps\":$(mbps 2 <<<"$out")}"
  done
}

# Not in "all": remove the scratch dir (subuid-owned files need unshare), our image, and images we pulled.
bench_clean() {
  docker image rm -f fastcon-bench-api >/dev/null 2>&1 || true
  [ -f "$BH/docker-pulled" ] && sort -u "$BH/docker-pulled" | xargs -r docker image rm >/dev/null 2>&1 || true
  FC unshare -- rm -rf "$BH"
}

all=(start pull mem http updown c2c build fs)
[ "${1:-}" = clean ] && { bench_clean; exit; }
setup
echo "fastcon $(git -C "$repo" rev-parse --short HEAD) | docker $(docker version -f '{{.Server.Version}}') | $(nproc) cpus | load $(cut -d' ' -f1-3 /proc/loadavg)"
for b in "${@:-${all[@]}}"; do "bench_$b"; done
