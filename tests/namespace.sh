#!/usr/bin/env bash
# Namespaces: files of one namespace, wherever they are, reach each other's services by name; another namespace
# reaches only what is exported, through `[links]`.
#   FORGE=/path/to/forge tests/namespace.sh      (default: forge on PATH)
# Needs: Linux, nftables. First run pulls alpine.
set -uo pipefail

FORGE=${FORGE:-forge}
work=$(mktemp -d "${TMPDIR:-/tmp}/forge-ns.XXXXXX")
# Unlikely names, so no real project or namespace is touched.
ns=fn-$$
a=$work/fn-a-$$ b=$work/fn-b-$$ c=$work/fn-c-$$ d=$work/fn-d-$$ e=$work/fn-e-$$
mkdir -p "$a" "$b" "$c" "$d" "$e"
cat > "$a/forge.toml" <<T
namespace = "$ns"

[services.db]
image = "alpine"
cmd = ["nc", "-lk", "-p", "7000", "-e", "hostname"]
health = { cmd = ["nc", "-z", "127.0.0.1", "7000"], interval_secs = 1 }
T
cat > "$b/forge.toml" <<T
namespace = "$ns"

[services.web]
image = "alpine"
cmd = ["sleep", "infinity"]
internet = false
T
cat > "$c/forge.toml" <<T
namespace = "$ns"

[services.db]
image = "alpine"
cmd = ["sleep", "infinity"]
T
# Run with `forge dev`, not `up`. `forge exec` finds a dev service by its name alone: an unlikely one.
cache=fn-cache-$$
cat > "$e/forge.toml" <<T
namespace = "$ns"

[services.$cache]
image = "alpine"
cmd = ["nc", "-lk", "-p", "7000", "-e", "hostname"]
T
cat > "$d/forge.toml" <<T
[links]
x = "$ns/db"

[services.web]
image = "alpine"
cmd = ["sleep", "infinity"]
T
fails=0
check() { local what=$1; shift; if "$@"; then echo "PASS  $what"; else echo "FAIL  $what"; fails=$((fails + 1)); fi; }
until_() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -ge $end ] && return 1; sleep 0.2; done; }
healthy() { "$FORGE" ps -f "$1/forge.toml" | grep -q "^$2 .* healthy"; }
# What answers on port 7000 of a name, from web-1 of project $1.
ask() { timeout 20 "$FORGE" exec -f "$1/forge.toml" web-1 -- nc -w 3 "$2" 7000 </dev/null 2>/dev/null; }
answers() { [ "$(ask "$1" "$2")" = "$3" ]; }
# The same from dev service $1.
answers_from_dev() { [ "$(timeout 20 "$FORGE" exec "$1" -- nc -w 3 "$2" 7000 </dev/null 2>/dev/null)" = "$3" ]; }
# Refused at once, not timed out.
refused() { local t=$SECONDS; [ -z "$(ask "$1" "$2")" ] && [ $((SECONDS - t)) -le 3 ]; }
devpid=
trap '[ -n "$devpid" ] && kill -INT $devpid 2>/dev/null && wait $devpid; for p in "$a" "$b" "$c" "$d"; do "$FORGE" down -f "$p/forge.toml" >/dev/null 2>&1; done; rm -rf "$work" "${XDG_DATA_HOME:-$HOME/.local/share}/forge/orch/$(basename "$e")"' EXIT

"$FORGE" up -d -f "$b/forge.toml" || exit 1
check "b up" until_ 120 healthy "$b" web
"$FORGE" up -d -f "$a/forge.toml" || exit 1
check "a up" until_ 120 healthy "$a" db
check "b's web reaches a's db by name, with no [links] or export" until_ 20 answers "$b" db db-1
check "a's containers know b's web by name too" timeout 20 "$FORGE" exec -f "$a/forge.toml" db-1 -- grep -qw web /etc/hosts

out=$("$FORGE" up -d -f "$c/forge.toml" 2>&1)
check "a second db in the namespace is refused" [ $? -ne 0 ]
check "saying which project has it" grep -q "namespace $ns already has a service db, in project $(basename "$a")" <<<"$out"
check "and a keeps serving" answers "$b" db db-1

"$FORGE" up -d -f "$d/forge.toml" || exit 1
check "d up" until_ 120 healthy "$d" web
check "another namespace doesn't get db by name" [ -z "$(ask "$d" db)" ]
check "nor through a link while db isn't exported" refused "$d" x
sed -i 's/^\[services.db\]$/&\nexport = true/' "$a/forge.toml"
"$FORGE" apply -f "$a/forge.toml" >/dev/null || exit 1
check "exported, the link reaches it" until_ 20 answers "$d" x db-1

"$FORGE" down -f "$a/forge.toml" >/dev/null
check "with a down, b's db is refused" refused "$b" db
"$FORGE" up -d -f "$a/forge.toml" || exit 1
check "a up again: b reaches db, b untouched" until_ 120 answers "$b" db db-1

"$FORGE" dev -f "$e/forge.toml" >"$work/dev.log" 2>&1 & devpid=$!
check "a file under forge dev joins too: b reaches its service" until_ 120 answers "$b" "$cache" "$cache"
check "and that service reaches a's db by name" until_ 20 answers_from_dev "$cache" db db-1
kill -INT $devpid; wait $devpid; devpid=
check "with dev stopped, b's name for it is refused" refused "$b" "$cache"

[ $fails -eq 0 ] && echo "ALL PASSED" || echo "$fails FAILED"
exit $fails
