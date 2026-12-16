#!/usr/bin/env bash
# Starts 20 popular images and checks that each one does its job, not only that it starts.
#   FORGE=/path/to/forge tests/images.sh [NAME...]      (default: forge on PATH, every image)
# Temp files go to $TMPDIR (default /tmp), which must not be NTFS/FAT (overlays need a Linux filesystem).
# Needs: Linux, a subuid range, internet access; pulls several GB, deleting each image after its check.
set -uo pipefail

FORGE=$(realpath "$(command -v "${FORGE:-forge}")")
work=$(mktemp -d "${TMPDIR:-/tmp}/forge-images.XXXXXX")
export XDG_DATA_HOME=$work
trap '"$FORGE" unshare -- rm -rf "$work"' EXIT
only=" $* " fails=0

result() { # NAME STATUS LOG
  if [ "$2" = 0 ]; then echo "PASS  $1"; else echo "FAIL  $1"; tail -15 "$3" | sed 's/^/      /'; fails=$((fails + 1)); fi
}
wanted() { [ "$only" = "  " ] || [[ $only == *" ${1%%:*} "* ]]; }
pull() {
  for _ in 1 2 3; do "$FORGE" pull "$1" > "$work/log" 2>&1 && return; sleep 5; done
  result "$1 (pull)" 1 "$work/log"
  return 1
}

# once IMAGE WANT CMD...: the command's output contains WANT.
once() {
  local image=$1 want=$2; shift 2
  wanted "$image" && pull "$image" || return
  timeout 120 "$FORGE" run "$image" -- "$@" > "$work/log" 2>&1 && grep -q -- "$want" "$work/log"
  result "$image" $? "$work/log"
  "$FORGE" rmi "$image"
}

# serves IMAGE "FORGE.TOML LINES" CHECK...: started by `up` with its own command, CHECK passes inside it within 2 minutes.
serves() {
  local image=$1 extra=$2 ok=1; shift 2
  wanted "$image" && pull "$image" || return
  mkdir -p "$work/app"
  printf '[services.app]\nimage = "%s"\n%s\n' "$image" "$extra" > "$work/app/forge.toml"
  "$FORGE" up -f "$work/app/forge.toml" > "$work/log" 2>&1 & local up=$!
  for _ in $(seq 60); do
    timeout 10 "$FORGE" exec -f "$work/app/forge.toml" app-1 -- "$@" > "$work/check" 2>&1 && { ok=0; break; }
    sleep 2
  done
  # It must also stay up: no crash and restart on the way.
  if [ $ok = 0 ] && grep -q crashed "$work/log"; then ok=1; fi
  cat "$work/check" >> "$work/log"
  result "$image" $ok "$work/log"
  "$FORGE" down -f "$work/app/forge.toml" --volumes > /dev/null 2>&1
  wait "$up"
  "$FORGE" rmi "$image"
}

once alpine:3 ok sh -c 'echo ok | tee /dev/stderr'
once busybox:1 ok sh -c 'echo ok > /dev/stdout'
once debian:stable-slim ok bash -c 'cat <(echo ok)'
once ubuntu:24.04 ok bash -c 'set -e; useradd u; su u -c "echo ok > /dev/shm/x"; cat /dev/shm/x'
once python:3-slim ok python3 -c 'import multiprocessing as m, os, pty; p = m.Pool(2); assert p.map(abs, [-1, 2]) == [1, 2]; os.openpty(); print("ok")'
once node:22-slim ok node -e 'require("child_process").execSync("true"); require("fs").readFile("/etc/passwd", () => console.log("ok"))'
once golang:1.26-alpine ok sh -c 'cd /tmp && printf "package main\nfunc main() { println(\"ok\") }\n" > m.go && go run m.go'
once eclipse-temurin:21 ok sh -c 'cd /tmp && echo "class A { public static void main(String[] a) { System.out.println(\"ok\"); } }" > A.java && java A.java'
once php:8-cli ok php -r '$p = proc_open("echo ok", [], $x); proc_close($p);'
once ruby:3-slim ok ruby -e 'require "pty"; PTY.spawn("echo ok") { |r, w, p| puts r.gets }'
serves nginx:1.27 '' curl -fsS -o /dev/null http://127.0.0.1/
serves httpd:2.4 '' bash -c 'exec 3<>/dev/tcp/127.0.0.1/80; printf "GET / HTTP/1.0\r\n\r\n" >&3; grep -q "It works" <&3'
serves redis:7 '' bash -c 'redis-cli set k v && redis-cli save | grep -q OK'
serves memcached:1.6 '' bash -c 'exec 3<>/dev/tcp/127.0.0.1/11211; printf "version\r\nquit\r\n" >&3; grep -q VERSION <&3'
serves postgres:17 'env = { POSTGRES_PASSWORD = "x" }' psql -h 127.0.0.1 -U postgres -c 'set max_parallel_workers_per_gather = 2; select count(*) from pg_class'
serves mysql:8.4 'env = { MYSQL_ROOT_PASSWORD = "x" }' mysql -h 127.0.0.1 -uroot -px -e 'select 1'
serves mariadb:11 'env = { MARIADB_ROOT_PASSWORD = "x" }' mariadb -h 127.0.0.1 -uroot -px -e 'select 1'
serves mongo:8 '' mongosh --quiet --eval 'db.t.insertOne({a: 1}).acknowledged || quit(1)'
serves rabbitmq:4 '' rabbitmq-diagnostics -q check_port_connectivity
serves traefik:v3 'cmd = ["--ping=true"]' traefik healthcheck --ping=true

echo
if [ "$fails" = 0 ]; then echo "ALL PASSED"; else echo "$fails FAILED"; fi
exit "$fails"
