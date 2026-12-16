#!/usr/bin/env bash
# Runs MariaDB with `forge run -d` and a named volume, and connects to it: inside, from this machine and, on WSL, from Windows.
#   FORGE=/path/to/forge tests/mariadb.sh            (default: forge on PATH) cleans up after itself
#   FORGE=/path/to/forge tests/mariadb.sh --keep     leaves it running in your own forge data, to connect DBeaver to
# PORT (default 3306) is the port on 127.0.0.1. Temp files go to $TMPDIR (default /tmp), which must not be NTFS/FAT.
# Needs: Linux, a subuid range, nft and ip, internet access.
set -euo pipefail

FORGE=$(realpath "$(command -v "${FORGE:-forge}")")
PORT=${PORT:-3306} name=mariadb11 keep=${1:-}
[[ $keep = "" || $keep = --keep ]] || { echo "usage: $0 [--keep]" >&2; exit 2; }

if [ -z "$keep" ]; then
  XDG_DATA_HOME=$(mktemp -d "${TMPDIR:-/tmp}/forge-mariadb.XXXXXX"); export XDG_DATA_HOME
  trap '"$FORGE" rm $name > /dev/null 2>&1 || true; "$FORGE" unshare -- rm -rf "$XDG_DATA_HOME"' EXIT
fi
file=${XDG_DATA_HOME:-$HOME/.local/share}/forge/apps/$name/forge.toml

fail() { echo "FAIL  $1"; "$FORGE" logs -f "$file" -n 30 || true; exit 1; }
start() {
  "$FORGE" run -d --name $name -p "127.0.0.1:$PORT:3306" \
    -e MARIADB_ROOT_PASSWORD=root -e MARIADB_DATABASE=app -e MARIADB_USER=app -e MARIADB_PASSWORD=secret \
    -v mariadb_data:/var/lib/mysql mariadb:11.4 || { echo "FAIL  forge run -d"; exit 1; }
  # Over TCP: the server that sets up a new database only listens on a socket.
  # forge opens the published port a moment later, once its health check passes.
  for _ in $(seq 60); do sql 'select 1' > /dev/null 2>&1 && port && return; sleep 2; done
  fail "MariaDB does not answer, inside or on port $PORT"
}
# A server greets first, with its version.
port() { timeout 10 bash -c "exec 3<>/dev/tcp/127.0.0.1/$PORT; head -c 40 <&3" 2> /dev/null | grep -aq MariaDB; }
sql() { timeout 10 "$FORGE" exec -f "$file" $name-1 -- mariadb -h 127.0.0.1 -uapp -psecret app -Ne "$1"; }

start
echo "PASS  forge run -d, port $PORT on this machine"
sql 'create table if not exists forge_test (id int primary key); replace into forge_test values (42)' || fail "write"

if grep -qi microsoft /proc/version && command -v powershell.exe > /dev/null; then
  ps="\$c = New-Object Net.Sockets.TcpClient('127.0.0.1', $PORT); \$c.ReceiveTimeout = 10000; \$b = New-Object byte[] 40; \$n = \$c.GetStream().Read(\$b, 0, 40); [Text.Encoding]::ASCII.GetString(\$b, 0, \$n)"
  timeout 60 powershell.exe -NoProfile -Command "$ps" < /dev/null | grep -aq MariaDB || fail "port $PORT from Windows"
  echo "PASS  port $PORT from Windows"
else
  echo "SKIP  port $PORT from Windows: not on WSL, or powershell.exe is not on PATH"
fi

"$FORGE" rm $name > /dev/null
start
[ "$(sql 'select id from forge_test')" = 42 ] || fail "the named volume kept the data"
sql 'drop table forge_test'
echo "PASS  the named volume kept the data"

if [ -n "$keep" ]; then
  echo
  echo "Still running. In DBeaver: MariaDB, host 127.0.0.1, port $PORT, database app, user app, password secret"
  echo "Stop it, keeping its data: forge rm $name"
fi
