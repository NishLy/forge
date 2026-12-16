#!/bin/sh
# Boots forge.exe's own VM here with QEMU and checks the engine in it: pulls, a Dockerfile, a project with a port,
# exec and a memory limit. Needs KVM, the network, and `ui/build-windows.sh engine` first.
set -e
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/x/usr/local/bin"
cat > "$tmp/x/usr/local/bin/vm-test" <<'T'
#!/bin/sh
ip link set eth0 up && udhcpc -i eth0 -q -n >/dev/null 2>&1
fail=0
ok() { if eval "$2" >/tmp/out 2>&1; then echo "ok: $1"; else echo "FAILED: $1"; tail -8 /tmp/out; fail=1; fi; }
app=/mnt/c/app
mkdir -p $app && chown -R forge $app
printf '[services.web]\nimage = "nginx:alpine"\nports = ["8099:80"]\nmemory_mb = 64\n' > $app/forge.toml
printf 'FROM alpine:3.22\nRUN echo built > /x\nCMD cat /x\n' > $app/Dockerfile
ok 'run an image' 'engine run alpine:3.22 -- echo hi | grep -x hi'
ok 'build a Dockerfile' 'engine build --tag=t1 -- $app'
ok 'run what it built' 'engine run t1 | grep -x built'
ok 'up' 'engine up -d --file=$app/forge.toml'
ok 'published port' 'for i in 1 2 3 4 5 6 7 8 9 10; do wget -qO- http://127.0.0.1:8099 | grep nginx && break; sleep 1; done | grep -q nginx'
ok 'exec' 'engine exec --file=$app/forge.toml web-1 -- nginx -v'
ok 'memory limit' 'find /sys/fs/cgroup/forge-engine -name memory.max | xargs grep -x 67108864'
ok 'ps' 'engine ps --json | grep web-1'
ok 'k8s render' 'engine k8s render --file=$app/forge.toml | grep Deployment'
ok 'down' 'engine down --file=$app/forge.toml'
exit $fail
T
chmod 755 "$tmp/x/usr/local/bin/vm-test"
mkdir "$tmp/x/etc"
(cat modules; echo virtio_net; echo virtio_scsi) > "$tmp/x/etc/forge-modules"
truncate -s 20G "$tmp/disk"
# The kernel unpacks several initramfs archives one after another.
docker run --rm -v "$tmp":/t alpine:3.22 sh -ec '
    apk add -q linux-virt
    mkdir -p /t/x/lib && cp -a /lib/modules /t/x/lib/
    cd /t/x && find . | cpio -o -H newc 2>/dev/null | gzip -1 > /t/extra && rm -rf /t/x'
cat engine/initrd "$tmp/extra" > "$tmp/initrd"
qemu-system-x86_64 -accel kvm -cpu host -m 3072 -smp 2 -nographic -no-reboot -kernel engine/kernel -initrd "$tmp/initrd" \
    -append 'console=ttyS0 quiet panic=-1' -nic user,model=virtio-net-pci \
    -device virtio-scsi-pci -drive file="$tmp/disk",format=raw,if=none,id=d -device scsi-hd,drive=d </dev/null | tee "$tmp/log"
grep -q 'forge-vm: exit 0' "$tmp/log"
