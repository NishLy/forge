# What forge.exe runs Linux containers with, inside WSL 2: the Linux forge, and a small distro with the tools it uses.
FROM rust:1-alpine AS forge
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src src
RUN cargo build --release --locked && strip target/release/forge

FROM alpine:3.22 AS distro
RUN apk add --no-cache iproute2-minimal nftables shadow-subids passt setpriv \
    && adduser -D forge \
    && echo forge:100000:65536 | tee /etc/subuid > /etc/subgid
# Set-uid instead of Alpine's file capabilities, which an import into WSL or an initramfs may drop. chown clears those.
RUN cd /usr/bin && chown root:root newuidmap newgidmap && chmod 4755 newuidmap newgidmap
# No interop: a container must not be able to start Windows programs.
RUN printf '[user]\ndefault=forge\n[interop]\nenabled=false\nappendWindowsPath=false\n' > /etc/wsl.conf
COPY ui/windows/engine.sh /usr/local/bin/engine
# Not COPY --chmod: the classic builder has none, and a checkout may not keep the mode.
RUN chmod 755 /usr/local/bin/engine

FROM scratch AS out
COPY --from=forge /src/target/release/forge /forge

# The same for forge's own VM: Alpine's kernel, and the distro as an initramfs.
FROM alpine:3.22 AS kernel
RUN apk add --no-cache linux-virt
COPY ui/windows/modules /etc/forge-modules
# Only these modules and what they need.
RUN cd /lib/modules/* && v=$(basename "$PWD") && mkdir -p /out/lib/modules/$v \
    && for m in $(cat /etc/forge-modules); do modprobe -S $v --show-depends $m; done | awk '$1 == "insmod" { print $2 }' | sort -u | xargs -I{} cp --parents {} /out \
    && cp modules.builtin modules.order /out/lib/modules/$v/ && depmod -b /out $v

FROM distro AS guest
RUN apk add --no-cache e2fsprogs
COPY --from=kernel /out /
COPY --from=kernel /etc/forge-modules /etc/forge-modules
COPY --from=forge /src/target/release/forge /usr/local/bin/forge
COPY ui/windows/init /init
# The kernel opens /dev/console before init can mount /dev.
RUN chmod 755 /init && mkdir -p /out /pack/dev /pack/proc /pack/sys && mknod /pack/dev/console c 5 1 \
    && cp -a /bin /etc /home /init /lib /opt /root /sbin /srv /usr /var /pack/ && rm -rf /pack/var/cache/apk/* \
    && : > /pack/etc/resolv.conf \
    && cd /pack && find . | cpio -o -H newc 2>/dev/null | gzip -9n > /out/initrd

FROM scratch AS vm
COPY --from=kernel /boot/vmlinuz-virt /kernel
COPY --from=guest /out/initrd /initrd
# What is in them, for the license notices and the sources.
COPY --from=guest /lib/apk/db/installed /installed
COPY --from=kernel /lib/apk/db/installed /installed.kernel
