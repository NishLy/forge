#!/usr/bin/env bash
# End-to-end test of forge.toml's network rules, through `forge dev` and `forge exec`.
#   FORGE=/path/to/forge ./test.sh      (default: forge on PATH)
# Needs: Linux, nftables, iproute2, internet access to example.com. Pass FORGE_NO_PASTA=1 to test the
# built-in relay on a machine with pasta.
set -uo pipefail

FORGE=${FORGE:-forge}
cd "$(dirname "$0")"
fails=0
pass() { echo "PASS  $*"; }
fail() { echo "FAIL  $*"; fails=$((fails + 1)); }
yes_() { local what=$1; shift; if "$@" >/dev/null 2>&1; then pass "$what"; else fail "$what"; fi; }
no_() { local what=$1; shift; if "$@" >/dev/null 2>&1; then fail "$what"; else pass "$what"; fi; }
in_() { local svc=$1; shift; timeout 15 "$FORGE" exec "$svc" -- "$@"; }

log=$(mktemp "${TMPDIR:-/tmp}/forge-fw.XXXXXX")
"$FORGE" dev > "$log" 2>&1 & dev=$!
trap 'kill -INT $dev 2>/dev/null; timeout 30 tail --pid=$dev -f /dev/null; rm -f "$log"' EXIT
for _ in $(seq 240); do grep -q "started web" "$log" && break; sleep 0.5; done
sleep 1
grep -o "internet via .*" "$log"

echo "== internet"
yes_ "web reaches example.com" in_ web wget -q -T 5 -O /dev/null http://example.com
yes_ "locked reaches example.com:80" in_ locked wget -q -T 5 -O /dev/null http://example.com
no_ "locked can't use port 443" in_ locked wget -q -T 5 -O /dev/null https://example.com
no_ "locked can't reach another site" in_ locked wget -q -T 5 -O /dev/null http://neverssl.com
no_ "locked can't use a raw IP" in_ locked wget -q -T 5 -O /dev/null http://1.1.1.1
yes_ "denials are logged" grep -q "egress denied: locked -> 1.1.1.1:80" "$log"
# A DNS query can carry data in the name.
no_ "locked can't look up another name" in_ locked nslookup -type=a data.example.org
no_ "... nor ask another DNS server" in_ locked nslookup -type=a example.com 1.1.1.1
in_ locked nc -w 3 1.1.1.1 53 </dev/null >/dev/null 2>&1 # exits 0 when reset
yes_ "... nor over TCP" grep -q "egress denied: locked -> 1.1.1.1:53" "$log"
in_ locked nslookup -type=a data.example.org >/dev/null 2>&1
check_once() { [ "$(grep -c "egress denied: locked -> DNS for data.example.org" "$log")" = 1 ]; }
yes_ "a refused name is logged, once" check_once
no_ "offline can't resolve outside names" in_ offline nslookup example.com
no_ "offline can't reach an IP" in_ offline wget -q -T 5 -O /dev/null http://1.1.1.1

echo "== between services"
yes_ "services reach each other by name" in_ offline ping -c 1 -W 2 web
yes_ "web reaches db" bash -c "in_() { timeout 15 '$FORGE' exec \"\$@\"; }; in_ web -- nc -w 3 db 7000 | grep -q pong"
no_ "locked can't reach db" bash -c "timeout 15 '$FORGE' exec locked -- nc -w 3 db 7000 | grep -q pong"
# Forge web's address (which db trusts) on a UDP packet: no reply needed, so only the link guard can stop it.
in_ db sh -c 'nc -u -l -p 7001 > /tmp/got 2>&1 &'; sleep 0.5
webip=$(in_ web ip -4 -o addr show eth0 | awk '{print $4}' | cut -d/ -f1)
in_ locked sh -c "ip addr add $webip/32 dev eth0; echo forged | nc -u -w 1 -s $webip db 7001" >/dev/null 2>&1
in_ web sh -c "echo real | nc -u -w 1 db 7001" >/dev/null 2>&1; sleep 0.5
got=$(in_ db cat /tmp/got)
check_got() { [ "$got" = real ]; }
yes_ "a forged source address is dropped (db got: $(echo $got))" check_got

echo
if [ "$fails" = 0 ]; then echo "ALL PASSED"; else echo "$fails FAILED"; echo "--- dev log:"; tail -30 "$log"; fi
exit "$fails"
