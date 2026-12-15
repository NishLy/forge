#!/usr/bin/env bash
# forge vs other container engines on this machine. Usage:
#   FORGE=target/release/forge bench/run.sh [start pull mem http updown c2c build fs conform]   (default: all)
#   bench/run.sh clean      remove the scratch dir, the forge-bench-api image and images this script pulled
# ENGINES: what to compare with, from "docker", "docker-rootless" and "podman" (default docker).
#   docker-rootless: dockerd --rootless listening on $ROOTLESS_HOST (default unix://$XDG_RUNTIME_DIR/docker.sock).
#   podman: rootless, with docker.io in unqualified-search-registries. Its up/down uses podman's own
#   commands: with Docker Compose 2.40 on podman 4.9's API socket, redis's health check always fails.
# Env: N (runs for start latency, default 30), R (runs for the slow benches, default 5), PULL_R (3),
#      BENCH_HOME (scratch + forge data, default ~/.cache/forge-bench; must not be ntfs/fuse: overlayfs
#      and device nodes need a real Linux filesystem).
# Results: one JSON object per line in bench/results/<bench>.jsonl, every line with the 1-minute load.
# The other engines' objects are all named or labelled forge-bench; cleanup removes only those.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")
FORGE=$(realpath "${FORGE:-$repo/target/release/forge}")
N=${N:-30} R=${R:-5} PULL_R=${PULL_R:-3}
BH=${BENCH_HOME:-$HOME/.cache/forge-bench}
export XDG_DATA_HOME=$BH/data # forge's images, containers, build cache: never the user's own store
res=$here/results
mkdir -p "$res" "$BH/bin" "$BH/work" "$XDG_DATA_HOME"
LABEL=(--label forge-bench=1)
TOOL=$BH/bin/benchtool
FC() { "$FORGE" "$@"; }
read -ra engines <<<"${ENGINES:-docker}"
ROOTLESS_HOST=${ROOTLESS_HOST:-unix://${XDG_RUNTIME_DIR:-}/docker.sock}
# cli ENGINE: set CLI to the command that talks to it (an array, so benchtool can time it directly).
cli() {
  case $1 in
    docker) CLI=(docker) ;;
    docker-rootless) CLI=(docker -H "$ROOTLESS_HOST") ;;
    podman) CLI=(env -u XDG_DATA_HOME podman) ;; # its health-check timers don't get our XDG_DATA_HOME, and would miss the container
    *) echo "unknown engine $1" >&2; exit 2 ;;
  esac
}
E() { local CLI; cli "$1"; shift; "${CLI[@]}" "$@"; }
# port BASE ENGINE: a host port of its own for each engine.
port() { local i; for i in "${!engines[@]}"; do if [ "${engines[$i]}" = "$2" ]; then echo $(($1 + i)); fi; done; }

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

# compose ENGINE up|down|down-v: bench/docker/compose.yml, or the same project in podman's own commands.
compose() {
  local h=() op=$2
  if [ "$1" != podman ]; then
    [ "$1" = docker ] || h=(-H "$ROOTLESS_HOST")
    case $op in up) op="up -d --wait" ;; down-v) op="down -v" ;; esac
    docker "${h[@]}" compose -p forge-bench -f "$BH/work/compose.yml" $op
    return
  fi
  local CLI; cli podman
  local run=("${CLI[@]}" run -d "${LABEL[@]}" --network forge-bench_default) n
  if [ "$op" = up ]; then
    E podman network create "${LABEL[@]}" forge-bench_default
    "${run[@]}" --name forge-bench-cache --network-alias cache -v forge-bench_cache:/data \
      --health-cmd '["redis-cli","ping"]' --health-interval 1s --health-retries 5 redis:alpine redis-server --appendonly yes
    until_ok "[ \$(${CLI[*]} inspect -f '{{.State.Health.Status}}' forge-bench-cache) = healthy ]" 60
    for n in 1 2; do "${run[@]}" --name "forge-bench-api$n" -e GREETING=hello -p "127.0.0.1:3829$n:8080" forge-bench-api; done
  else
    E podman rm -f -i forge-bench-api1 forge-bench-api2; E podman rm -f -i forge-bench-cache
    E podman network rm -f forge-bench_default
    [ "$op" = down ] || E podman volume rm -f forge-bench_cache
  fi
}

# Kill what we started in the background, and only engine objects we made.
bgpids=()
cleanup() {
  for p in "${bgpids[@]}"; do kill -TERM "$p" 2>/dev/null || true; done
  for p in "${bgpids[@]}"; do timeout 20 tail --pid="$p" -f /dev/null 2>/dev/null || kill -9 "$p" 2>/dev/null || true; done
  local e
  for e in "${engines[@]}"; do
    E "$e" ps -aq --filter label=forge-bench=1 | while read -r c; do E "$e" rm -f "$c" >/dev/null 2>&1 </dev/null || true; done
    E "$e" network rm forge-bench-net >/dev/null 2>&1 || true
    [ -f "$BH/work/compose.yml" ] && compose "$e" down-v >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

# have ENGINE IMAGE: pull it if missing, and note that for `clean`.
have() { E "$1" image inspect "$2" >/dev/null 2>&1 || { E "$1" pull -q "$2" >/dev/null; echo "$2" >>"$BH/$1-pulled"; }; }
setup() {
  (cd "$here/tool" && CGO_ENABLED=0 go build -o "$TOOL" .)
  FC pull alpine >/dev/null
  local e
  for e in "${engines[@]}"; do have "$e" alpine:latest; done
}

# 1. Start latency, image already local.
bench_start() {
  header start
  local e CLI
  rec start forge true "$($TOOL time -n "$N" -warmup 3 -- "$FORGE" run alpine -- /bin/true)"
  rec start forge first-output "$($TOOL time -n "$N" -warmup 3 -first -- "$FORGE" run alpine -- echo hi)"
  for e in "${engines[@]}"; do
    cli "$e"
    rec start "$e" true "$($TOOL time -n "$N" -warmup 3 -- "${CLI[@]}" run --rm "${LABEL[@]}" alpine /bin/true)"
    rec start "$e" first-output "$($TOOL time -n "$N" -warmup 3 -first -- "${CLI[@]}" run --rm "${LABEL[@]}" alpine echo hi)"
  done
}

# 2. Pull from an empty cache. Tags the engines don't have, so their pull is cold too (checked, else skipped).
bench_pull() {
  header pull
  local img e CLI d="$BH/pull-data"
  for img in alpine:3.20 redis:7.2-alpine3.20; do
    rec pull forge "$img" "$($TOOL time -n "$PULL_R" -warmup 0 \
      -before "'$FORGE' unshare -- rm -rf '$d'" -- env XDG_DATA_HOME="$d" "$FORGE" pull "$img")"
    for e in "${engines[@]}"; do
      cli "$e"
      if E "$e" image inspect "$img" >/dev/null 2>&1; then
        echo "  $e $img: already present, not removed, skipped"; continue
      fi
      rec pull "$e" "$img" "$($TOOL time -n "$PULL_R" -warmup 0 \
        -before "${CLI[*]} rmi -f '$img' >/dev/null 2>&1; true" -- "${CLI[@]}" pull -q "$img")"
      E "$e" rmi -f "$img" >/dev/null
    done
  done
  FC unshare -- rm -rf "$d"
}

# Sum VmRSS / RssAnon (kB) of pids.
rss() { local p r=0 a=0 x y; for p in "$@"; do read -r x y < <(awk '/^VmRSS/{r=$2} /^RssAnon/{a=$2} END{print r+0, a+0}' "/proc/$p/status" 2>/dev/null || echo "0 0"); r=$((r + x)) a=$((a + y)); done; echo "{\"rss_kb\":$r,\"anon_kb\":$a,\"procs\":$#}"; }
descendants() { ps -e -o pid=,ppid= | awk -v root="$1" '{c[$2]=c[$2]" "$1} END{q[1]=root; n=1; for(i=1;i<=n;i++){print q[i]; split(c[q[i]],k," "); for(j in k) q[++n]=k[j]}}'; }

# The engine's own processes that run whether or not a container does.
always_on() {
  case $1 in
    docker) pgrep -u root -x dockerd; pgrep -u root -x containerd ;;
    docker-rootless) local p; for p in $(pgrep -u "$(id -u)" -xo rootlesskit); do descendants "$p"; done ;;
    podman) pgrep -u "$(id -u)" -x 'podman|podman pause|catatonit' ;;
  esac || true
}
all_pids() { ps -e -o pid= | tr -d ' ' | sort; }

# 3. Runtime memory for one idle container with one published port.
bench_mem() {
  header mem
  local i e pid tree run_pids before
  for e in "${engines[@]}"; do E "$e" run --rm "${LABEL[@]}" alpine true; done # podman's pause process starts with its first container
  for i in $(seq "$R"); do
    "$FORGE" run -p 127.0.0.1:38201:8080 alpine -- sleep 3600 & pid=$!; bgpids+=("$pid")
    sleep 2
    tree=$(descendants "$pid")
    run_pids=$(for p in $tree; do [ "$(cat /proc/$p/comm 2>/dev/null)" = sleep ] || echo "$p"; done)
    rec mem forge per-container "$(rss $run_pids)"
    kill -TERM "$pid"; wait "$pid" 2>/dev/null || true; bgpids=()

    for e in "${engines[@]}"; do
      rec mem "$e" always-on "$(rss $(always_on "$e"))"
      before=$(all_pids)
      E "$e" run -d --name forge-bench-mem "${LABEL[@]}" -p "127.0.0.1:$(port 38202 "$e"):8080" alpine sleep 3600 >/dev/null
      sleep 2
      # Whatever user-space helpers appeared with the container (shim, conmon, proxies), minus its own process.
      run_pids=$(comm -13 <(echo "$before") <(all_pids) | while read -r p; do
        case $(cat "/proc/$p/comm" 2>/dev/null) in containerd-shim*|conmon|docker-proxy|rootlesskit*|rootlessport*|slirp4netns|pasta*|aardvark-dns|exe) echo "$p" ;; esac
      done)
      rec mem "$e" per-container "$(rss $run_pids)"
      E "$e" rm -f -t 0 forge-bench-mem >/dev/null 2>&1 || E "$e" rm -f forge-bench-mem >/dev/null
    done
  done
}

# 4. Published-port HTTP: the same Go server, host -> 127.0.0.1:PORT -> container.
bench_http() {
  header http
  local pid url e rt targets=(host:38212 forge:38210)
  "$TOOL" serve -addr 127.0.0.1:38212 & pid=$!; bgpids+=("$pid")
  "$FORGE" run -v "$BH/bin:/b:ro" -p 127.0.0.1:38210:8080 alpine -- /b/benchtool serve & bgpids+=("$!")
  for e in "${engines[@]}"; do
    E "$e" run -d --name forge-bench-http "${LABEL[@]}" -v "$BH/bin:/b:ro" -p "127.0.0.1:$(port 38213 "$e"):8080" alpine /b/benchtool serve >/dev/null
    targets+=("$e:$(port 38213 "$e")")
  done
  for rt in "${targets[@]}"; do until_ok "curl -fs http://127.0.0.1:${rt#*:}/" 20; done
  for rt in "${targets[@]}"; do
    url=http://127.0.0.1:${rt#*:}/
    $TOOL http -url "$url" -c 8 -d 2s >/dev/null # warmup
    rec http "${rt%:*}" keepalive-c1 "$($TOOL http -url "$url" -c 1 -d 10s)"
    rec http "${rt%:*}" keepalive-c8 "$($TOOL http -url "$url" -c 8 -d 10s)"
    rec http "${rt%:*}" newconn-c8 "$($TOOL http -url "$url" -c 8 -d 10s -new)"
  done
  cleanup; bgpids=()
}

# 5. examples/demo: time to all-healthy-and-serving, and time for down to finish.
bench_updown() {
  header updown
  local w=$BH/work/demo i t0 pid e
  rm -rf "$w"; cp -r "$repo/examples/demo" "$w"
  sed -i 's/18090/38290/' "$w/forge.toml"   # never collide with a demo run elsewhere
  FC pull redis:alpine >/dev/null
  FC build "$w/api" >/dev/null
  # The other engines: same redis health check, api waits for it, 2 api replicas on a port range.
  cp "$here/docker/Dockerfile.api" "$w/api/Dockerfile"
  for e in "${engines[@]}"; do
    E "$e" build -q -t forge-bench-api "${LABEL[@]}" "$w/api" >/dev/null
    have "$e" redis:alpine
  done
  cp "$here/docker/compose.yml" "$BH/work/compose.yml"
  for i in $(seq "$R"); do
    t0=$(now)
    (cd "$w" && exec "$FORGE" up >"$w/up.log" 2>&1) & pid=$!; bgpids=("$pid")
    until_ok "[ \$(cd '$w' && '$FORGE' ps | grep -c healthy) = 3 ] && curl -fs http://127.0.0.1:38290/" 120 || { cat "$w/up.log"; return 1; }
    rec updown forge up "{\"ms\":$(ms_since "$t0")}"
    t0=$(now)
    (cd "$w" && "$FORGE" down >/dev/null); timeout 60 tail --pid="$pid" -f /dev/null
    rec updown forge down "{\"ms\":$(ms_since "$t0")}"
    bgpids=()

    for e in "${engines[@]}"; do
      t0=$(now)
      compose "$e" up >"$BH/work/compose.log" 2>&1 || { echo "  $e: compose up failed"; tail -5 "$BH/work/compose.log"; compose "$e" down >/dev/null 2>&1 || true; continue; }
      until_ok "curl -fs http://127.0.0.1:38291/ && curl -fs http://127.0.0.1:38292/" 120
      rec updown "$e" up "{\"ms\":$(ms_since "$t0")}"
      t0=$(now)
      compose "$e" down >/dev/null 2>&1
      rec updown "$e" down "{\"ms\":$(ms_since "$t0")}"
    done
  done
  (cd "$w" && "$FORGE" down --volumes >/dev/null 2>&1) || true
  for e in "${engines[@]}"; do compose "$e" down-v >/dev/null 2>&1 || true; done
}

# 6. Container to container: 1-byte TCP round trips, forge project network vs a user network.
bench_c2c() {
  header c2c
  local w=$BH/work/c2c pid i e
  mkdir -p "$w"
  cat >"$w/forge.toml" <<EOF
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
  for e in "${engines[@]}"; do
    E "$e" network create "${LABEL[@]}" forge-bench-net >/dev/null
    E "$e" run -d --name forge-bench-srv "${LABEL[@]}" --network forge-bench-net -v "$BH/bin:/b:ro" alpine /b/benchtool echo -addr :9000 >/dev/null
  done
  for i in $(seq "$R"); do
    rec c2c host loopback "$($TOOL rtt -addr 127.0.0.1:38220)"
    (cd "$w" && exec "$FORGE" dev --only cli >"$w/dev.log" 2>&1) & pid=$!
    until_ok "grep -q p50_us '$w/dev.log'" 60 || { cat "$w/dev.log"; return 1; }
    rec c2c forge project-net "$(grep -o '{.*p50_us.*}' "$w/dev.log")"
    kill -TERM "$pid"; timeout 30 tail --pid="$pid" -f /dev/null
    for e in "${engines[@]}"; do
      rec c2c "$e" user-net "$(E "$e" run --rm "${LABEL[@]}" --network forge-bench-net -v "$BH/bin:/b:ro" alpine /b/benchtool rtt -addr forge-bench-srv:9000)"
    done
  done
  cleanup; bgpids=()
}

# 7. Build demo/api: cold, no-change rebuild, rebuild after a one-line edit.
bench_build() {
  header build
  local w=$BH/work/build i t0 e
  rm -rf "$w"; mkdir -p "$w"; cp -r "$repo/examples/demo/api" "$w/fc"; cp -r "$repo/examples/demo/api" "$w/dk"
  cp "$here/docker/Dockerfile.api" "$w/dk/Dockerfile"
  local gocache=$BH/gocache
  fcb() { (cd "$w/fc" && GOCACHE=$gocache "$FORGE" build . >/dev/null); }
  for e in "${engines[@]}"; do have "$e" golang:1.26-alpine; done
  dkb() { E "$e" build -q "$@" -t forge-bench-api "${LABEL[@]}" "$w/dk" >/dev/null; }
  timed() { local t0; t0=$(now); "$@"; echo "{\"ms\":$(ms_since "$t0")}"; }
  for i in $(seq "$R"); do
    # cold: no forge build cache, no Go build cache, no output; docker: --no-cache (builder image is local)
    FC unshare -- rm -rf "$XDG_DATA_HOME/forge/cache" "$w/fc/rootfs"; rm -rf "$gocache"
    rec build forge cold "$(timed fcb)"
    rec build forge no-change "$(timed fcb)"
    sed -i "s/^const version = .*/const version = \"v$i$RANDOM\"/" "$w/fc/main.go"
    rec build forge one-line-edit "$(timed fcb)"

    for e in "${engines[@]}"; do
      rec build "$e" cold "$(timed dkb --no-cache)"
      dkb # untimed: podman doesn't cache what a --no-cache build made
      rec build "$e" no-change "$(timed dkb)"
      sed -i "s/^const version = .*/const version = \"v$i$RANDOM\"/" "$w/dk/main.go"
      rec build "$e" one-line-edit "$(timed dkb)"
    done
  done
  for e in "${engines[@]}"; do E "$e" image prune -f --filter label=forge-bench=1 >/dev/null; done # the untagged old builds
}

# 8. Overlay write/read: 512 MB through the container's root filesystem.
bench_fs() {
  header fs
  local i e out cmd='dd if=/dev/zero of=/f bs=1M count=512 conv=fsync 2>&1 | tail -1; dd if=/f of=/dev/null bs=1M 2>&1 | tail -1'
  # busybox dd: "N bytes (..) copied, S seconds, R" -> MB/s from N and S
  mbps() { awk -v want="$1" 'NR==want{for(i=1;i<=NF;i++) if($i=="seconds,") printf "%.0f", $1/$(i-1)/1e6}'; }
  for i in $(seq "$R"); do
    out=$(FC run alpine -- sh -c "$cmd")
    rec fs forge write-fsync "{\"mbps\":$(mbps 1 <<<"$out")}"; rec fs forge read-cached "{\"mbps\":$(mbps 2 <<<"$out")}"
    for e in "${engines[@]}"; do
      out=$(E "$e" run --rm "${LABEL[@]}" alpine sh -c "$cmd")
      rec fs "$e" write-fsync "{\"mbps\":$(mbps 1 <<<"$out")}"; rec fs "$e" read-cached "{\"mbps\":$(mbps 2 <<<"$out")}"
    done
  done
}

# 9. Pass/fail checks of what a container engine must get right, the same for all of them.
bench_conform() {
  header conform
  local rt d=$BH/work/conform out pid p i V
  rm -rf "$d"; mkdir -p "$d"; echo from-host >"$d/in"
  # argv ENGINE FLAGS... -- CMD...: set V to the command that runs CMD in alpine. c: run it.
  argv() {
    local rt=$1 f=() CLI; shift
    while [ "$1" != -- ]; do f+=("$1"); shift; done; shift
    if [ "$rt" = forge ]; then V=("$FORGE" run "${f[@]}" alpine -- "$@"); else cli "$rt"; V=("${CLI[@]}" run --rm -i "${LABEL[@]}" "${f[@]}" alpine "$@"); fi
  }
  c() { local V; argv "$@"; "${V[@]}"; }
  code() { local r=0; "$@" >/dev/null 2>&1 </dev/null || r=$?; echo "$r"; }
  t() { # t CASE GOT WANT
    local ok=false; [ "$2" = "$3" ] && ok=true
    jq -nc --arg r "$rt" --arg c "$1" --argjson ok "$ok" --arg got "${2:0:200}" '{bench:"conform",runtime:$r,case:$c,pass:$ok,got:$got}' >>"$res/conform.jsonl"
    $ok && echo "  $rt $1: pass" || echo "  $rt $1: FAIL (got '${2:0:200}', want '$3')"
  }
  for rt in forge "${engines[@]}"; do
    t exit-code "$(code c "$rt" -- sh -c 'exit 7')" 7
    t killed-by-signal "$(code c "$rt" -- sh -c 'sh -c "kill -9 \$\$"; exit $?')" 137
    t missing-command "$(code c "$rt" -- /no/such/cmd)" 127
    t env "$(c "$rt" -e 'A=b c' -- sh -c 'echo "$A"' </dev/null)" "b c"
    t args-kept "$(c "$rt" -- printf '%s|' 'a b' '"q"' '' '$x' </dev/null)" 'a b|"q"||$x|'
    t stdin "$(echo hello | c "$rt" -- cat)" hello
    t stderr-separate "$(c "$rt" -- sh -c 'echo out; echo err >&2' </dev/null 2>/dev/null)" out
    t large-output "$(c "$rt" -- head -c 20000000 /dev/zero </dev/null | wc -c)" 20000000
    t own-pid-namespace "$(c "$rt" -- sh -c '[ "$(ls -d /proc/[0-9]* | wc -l)" -lt 6 ] && echo yes' </dev/null)" yes
    c "$rt" -- touch /marker </dev/null || true
    t fresh-root-each-run "$(c "$rt" -- sh -c '[ -e /marker ] || echo clean' </dev/null)" clean
    t volume-read "$(c "$rt" -v "$d:/v" -- cat /v/in </dev/null)" from-host
    c "$rt" -v "$d:/v" -- sh -c "echo x > /v/out-$rt" </dev/null || true
    t volume-write "$(cat "$d/out-$rt" 2>/dev/null)" x
    t volume-file-owner-is-caller "$(stat -c %u "$d/out-$rt" 2>/dev/null)" "$(id -u)"
    c "$rt" -v "$d:/v:ro" -- sh -c "echo x > /v/ro-$rt" </dev/null >/dev/null 2>&1 || true
    t volume-ro-blocks-write "$([ -e "$d/ro-$rt" ] && echo written || echo blocked)" blocked

    p=38240; [ "$rt" = forge ] || p=$(port 38241 "$rt")
    argv "$rt" -v "$BH/bin:/b:ro" -p "127.0.0.1:$p:8080" -- /b/benchtool serve
    "${V[@]}" </dev/null >/dev/null 2>&1 & pid=$!; bgpids=("$pid")
    until_ok "curl -fs http://127.0.0.1:$p/" 10 || true
    t published-port "$(curl -fs "http://127.0.0.1:$p/" || true)" ok
    kill -TERM "$pid"; wait "$pid" 2>/dev/null || true; bgpids=()

    : >"$d/ready"
    argv "$rt" -v "$d:/v" -- sh -c 'trap "exit 5" TERM; echo up > /v/ready; while :; do sleep 0.1; done'
    "${V[@]}" </dev/null >/dev/null 2>&1 & pid=$!; bgpids=("$pid")
    until_ok "[ -s '$d/ready' ]" 10 || true
    kill -TERM "$pid"; i=0; wait "$pid" 2>/dev/null || i=$?; bgpids=()
    t sigterm-reaches-command "$i" 5

    out=$(for i in $(seq 20); do c "$rt" -- echo ok </dev/null 2>/dev/null & done; wait)
    t 20-starts-at-once "$(grep -c '^ok$' <<<"$out")" 20
  done
}

# Not in "all": remove the scratch dir (subuid-owned files need unshare), our image, and images we pulled.
bench_clean() {
  local e
  for e in "${engines[@]}"; do
    E "$e" image rm -f forge-bench-api >/dev/null 2>&1 || true
    [ -f "$BH/$e-pulled" ] && sort -u "$BH/$e-pulled" | while read -r i; do E "$e" image rm "$i" >/dev/null 2>&1 || true; done
  done
  FC unshare -- rm -rf "$BH"
}

all=(start pull mem http updown c2c build fs conform)
[ "${1:-}" = clean ] && { bench_clean; exit; }
setup
echo "forge $(git -C "$repo" rev-parse --short HEAD) | $(for e in "${engines[@]}"; do echo "$e $(E "$e" version -f '{{.Server.Version}}' 2>/dev/null || E "$e" -v)"; done | paste -sd' ') | $(nproc) cpus | load $(cut -d' ' -f1-3 /proc/loadavg)"
for b in "${@:-${all[@]}}"; do "bench_$b"; done
