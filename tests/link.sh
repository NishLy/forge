#!/usr/bin/env bash
# Links between projects: a `[links]` name reaches an exported service of another running project, and nothing else.
# TCP to any port, and UDP to the port the link names.
#   FORGE=/path/to/forge tests/link.sh      (default: forge on PATH)
# Needs: Linux, nftables. First run pulls alpine.
set -uo pipefail

FORGE=${FORGE:-forge}
work=$(mktemp -d "${TMPDIR:-/tmp}/forge-link.XXXXXX")
# Project names are their directories' names: unlikely ones, so no real project is touched.
bill=$work/fl-bill-$$ shop=$work/fl-shop-$$
mkdir -p "$bill" "$shop"
cat > "$bill/forge.toml" <<'T'
[services.db]
image = "alpine"
cmd = ["sh", "-c", "nc -lk -p 7000 -e hostname & while true; do nc -lu -p 7001 -e hostname; done"]
health = { cmd = ["nc", "-z", "127.0.0.1", "7000"], interval_secs = 1 }
ingress = ["nobody"]
export = true

[services.secret]
image = "alpine"
cmd = ["nc", "-lk", "-p", "7000", "-e", "hostname"]
health = { cmd = ["nc", "-z", "127.0.0.1", "7000"], interval_secs = 1 }

[services.nobody]
image = "alpine"
cmd = ["sleep", "infinity"]
T
cat > "$shop/forge.toml" <<T
[links]
db = "$(basename "$bill")/db:7001/udp"
secret = "$(basename "$bill")/secret"

[services.web]
image = "alpine"
cmd = ["sleep", "infinity"]
internet = false
T
fails=0
check() { local what=$1; shift; if "$@"; then echo "PASS  $what"; else echo "FAIL  $what"; fails=$((fails + 1)); fi; }
until_() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -ge $end ] && return 1; sleep 0.2; done; }
healthy() { "$FORGE" ps -f "$1/forge.toml" | grep -q "^$2 .* healthy"; }
# What answers on port 7000 of a link name, from shop's web-1.
ask() { timeout 20 "$FORGE" exec -f "$shop/forge.toml" web-1 -- nc -w 3 "$1" 7000 </dev/null 2>/dev/null; }
answers() { [ "$(ask "$1")" = "$2" ]; }
# The same over UDP, to port 7001, always from the same port: one flow as the firewall sees it, as a client that keeps
# its socket has.
ask_udp() { timeout 20 "$FORGE" exec -f "$shop/forge.toml" web-1 -- sh -c "echo hi | nc -u -w 2 -p 40000 $1 7001" 2>/dev/null; }
answers_udp() { [ "$(ask_udp "$1")" = "$2" ]; }
# Refused at once, not timed out.
refused() { local t=$SECONDS; [ -z "$(ask "$1")" ] && [ $((SECONDS - t)) -le 3 ]; }
state=${XDG_DATA_HOME:-$HOME/.local/share}/forge/orch/$(basename "$shop")/state.json
controller() { grep -m1 '"controller"' "$state" | tr -dc 0-9; }
replaced() { local c; c=$(controller); [ -n "$c" ] && [ "$c" != "$1" ] && kill -0 "$c" 2>/dev/null; }
trap '"$FORGE" down -f "$shop/forge.toml" >/dev/null 2>&1; "$FORGE" down -f "$bill/forge.toml" >/dev/null 2>&1; rm -rf "$work"' EXIT

# shop first: the project it links needn't run yet.
"$FORGE" up -d -f "$shop/forge.toml" || exit 1
check "shop up" until_ 120 healthy "$shop" web
check "a link to a project that isn't running is refused" refused db

"$FORGE" up -d -f "$bill/forge.toml" || exit 1
check "billing up" until_ 120 eval 'healthy "$bill" db && healthy "$bill" secret'
check "the link reaches the exported service, past its ingress and with internet = false" until_ 20 answers db db-1
check "a service that isn't exported can't be linked" refused secret
check "UDP to the link's port reaches it too" until_ 20 answers_udp db db-1
check "no UDP through a link that names no UDP port" [ -z "$(ask_udp secret)" ]

"$FORGE" down -f "$bill/forge.toml" >/dev/null
check "with billing down, the link is refused" refused db
check "and its UDP gets no answer" [ -z "$(ask_udp db)" ]
"$FORGE" up -d -f "$bill/forge.toml" || exit 1
check "billing up again: the link works, shop untouched" until_ 120 answers db db-1
check "UDP too" until_ 20 answers_udp db db-1

c=$(controller); kill -9 "$c"
check "shop gets a new controller" until_ 20 replaced "$c"
check "the same UDP flow goes on through the new one" until_ 20 answers_udp db db-1

echo
[ "$fails" = 0 ] && echo "ALL PASSED" || echo "$fails FAILED"
exit "$fails"
