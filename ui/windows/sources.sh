#!/bin/sh
# Fetches the source of every Alpine package in the engine, with Alpine's recipe and patches, as the GPL asks of who
# hands out the binaries. Runs in an alpine container: /engine has the package databases and gets sources/.
set -e
apk add -q abuild curl tar xz >/dev/null
printf 'retry = 5\nspeed-limit = 1000\nspeed-time = 60\n' > ~/.curlrc # abuild's too
mirror=https://distfiles.alpinelinux.org/distfiles/v3.22
cd /engine
mkdir -p sources
# The kernel's stage has more packages, which don't ship.
(cat installed; awk -v RS= '/(^|\n)P:linux-virt\n/' installed.kernel) |
    awk -F: '/^o:/ { o = $2 } /^c:/ { print o "-" substr($2, 1, 12), o, $2 }' | sort -u > sources/list
for d in sources/*/; do
    grep -q "^$(basename "$d") " sources/list || rm -rf "$d"
done
while read -r dir origin commit; do
    [ ! -e "sources/$dir/.complete" ] || continue
    echo "source of $origin"
    rm -rf "sources/$dir" /tmp/a && mkdir /tmp/a
    for repo in main community; do
        curl -sf -o /tmp/a.tgz "https://gitlab.alpinelinux.org/alpine/aports/-/archive/$commit/aports.tar.gz?path=$repo/$origin" || continue
        tar -xzf /tmp/a.tgz -C /tmp/a --strip-components=1
        mv "/tmp/a/$repo/$origin" "sources/$dir"
        break
    done
    [ -e "sources/$dir/APKBUILD" ] || { echo "cannot get Alpine's recipe for $origin at $commit" >&2; exit 1; }
    # From where the recipe says, else from Alpine's copy, which can be slow. `verify` compares the recipe's checksums.
    (cd "sources/$dir" && export SRCDEST=$PWD && { abuild -F fetch verify || DISTFILES_MIRROR=$mirror abuild -F fetch verify; }) > /tmp/log 2>&1 </dev/null ||
        { tail -20 /tmp/log; exit 1; }
    rm -rf "sources/$dir/src"
    touch "sources/$dir/.complete"
done < sources/list
