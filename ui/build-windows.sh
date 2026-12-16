#!/bin/sh
# Builds ui/forge.exe, the Windows app and command in one file, in containers: needs only Docker.
# Also ui/forge-sources.tar, the source of the GPL programs in it: always publish the two together.
set -e
cd "$(dirname "$0")/.."

# The engine that the exe carries: the Linux forge, the distro it runs in, and a kernel for running that in our own VM.
# `build-windows.sh engine` stops after this.
out=ui/windows/engine
mkdir -p $out
export DOCKER_BUILDKIT=0 # the classic builder, which needs no buildx
tar -c --exclude=ui/windows/engine Cargo.toml Cargo.lock build.rs src ui/windows | docker build -q -t forge-engine-bin --target out -f ui/windows/Dockerfile - >/dev/null
tar -c --exclude=ui/windows/engine Cargo.toml Cargo.lock build.rs src ui/windows | docker build -q -t forge-engine --target distro -f ui/windows/Dockerfile - >/dev/null
id=$(docker create forge-engine-bin x); docker cp -q "$id":/forge - | tar -xO | gzip -9n > $out/forge.gz; docker rm "$id" >/dev/null
id=$(docker create forge-engine); docker export "$id" | gzip -9n > $out/distro.tar.gz; docker rm "$id" >/dev/null
tar -c --exclude=ui/windows/engine Cargo.toml Cargo.lock build.rs src ui/windows | docker build -q -t forge-vm --target vm -f ui/windows/Dockerfile - >/dev/null
id=$(docker create forge-vm x); docker cp -q "$id":/kernel $out/kernel; docker cp -q "$id":/initrd $out/initrd
docker cp -q "$id":/installed $out/installed; docker cp -q "$id":/installed.kernel $out/installed.kernel; docker rm "$id" >/dev/null
cat $out/forge.gz $out/kernel $out/initrd | sha256sum | cut -c1-16 | tr -d '\n' > $out/id
[ "$1" != engine ] || exit 0

docker run --rm -v "$PWD/$out":/engine -v "$PWD/ui/windows/sources.sh":/sources.sh:ro alpine:3.22 sh -ec '
    trap "chown -R '"$(id -u):$(id -g)"' /engine/sources" EXIT
    sh /sources.sh'
tar -C $out --transform 's,^sources,forge-sources,' --exclude=.complete -cf ui/forge-sources.tar sources

docker run --rm -v "$PWD":/src -w /src/ui rust:1 sh -ec '
    trap "chown -R --reference=Cargo.toml target gen forge.exe 2>/dev/null || true" EXIT
    apt-get update -qq
    apt-get install -qq -y --no-install-recommends gcc-mingw-w64-x86-64 >/dev/null
    rustup target add x86_64-pc-windows-gnu
    (cd .. && python3 ui/notices.py --exe ui/Cargo.toml x86_64-pc-windows-gnu Cargo.toml x86_64-unknown-linux-musl) > windows/engine/notices.txt
    cargo build --locked --profile windows --target x86_64-pc-windows-gnu
    cp target/x86_64-pc-windows-gnu/windows/forge-ui.exe forge.exe
'
