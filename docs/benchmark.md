# forge vs Docker, rootless Docker and podman: benchmark

Same images and same workloads on every engine, all on one machine. forge is rootless and
daemonless: every container is a child of the command that started it. Docker runs a root daemon
(dockerd, plus containerd and a shim per container), rootless Docker runs the same daemon as a normal
user, and podman is rootless without a daemon.

forge's native Windows mode runs Windows programs, not Linux images, so it has its own section.
hyperbutler and Docker Desktop were not measured.

> These numbers were measured before containers got a seccomp filter and their own `/dev` (2026-12-16), which
> add work to every start. They have not been measured again yet.

## How to run it

```sh
cargo build --release
FORGE=target/release/forge bench/run.sh            # forge and docker, everything
ENGINES="docker docker-rootless podman" FORGE=target/release/forge bench/run.sh    # all engines
FORGE=target/release/forge bench/run.sh start mem  # some
bench/run.sh conform                               # pass/fail checks only
bench/summary.sh                                   # markdown table from bench/results/*.jsonl
bench/run.sh clean                                 # scratch dir, forge-bench-api image, images it pulled
```

The Windows suite is part of the same tool. Build it with
`GOOS=windows CGO_ENABLED=0 go build -o benchtool.exe .` in `bench/tool`, then on Windows:

```bat
benchtool.exe windows -forge forge.exe -dir F:\scratch -out results -api examples\demo\api
```

`benchtool engine` runs the Linux-image checks from Windows against any Docker-compatible CLI. It
compiles but has not been used yet.

Each benchmark appends one JSON line per measurement to `bench/results/<bench>.jsonl`. Results are
gitignored. Each line records the 1-minute load average and, for timed runs, every sample in run order.

`N` is the number of runs for start latency (default 30, plus 3 warmup runs). `R` is the number of
repeats of the slow benchmarks (default 5). `PULL_R` is the number of cold pulls (default 3).

The measuring side is `bench/tool`, one static Go binary. It is mounted read-only into alpine
containers on both runtimes, so the HTTP server, the echo server and the RTT client are identical code.

forge's images, containers and build cache go to `BENCH_HOME` (default `~/.cache/forge-bench`),
never the user's own store. It can't be on an ntfs3 mount: forge's overlay fails there. Engine
objects are all named or labelled `forge-bench`, and cleanup removes only those.

## Machine and method

| | |
|---|---|
| CPU | Intel Core i5-12400F, 6 cores / 12 threads |
| OS | Windows 11; the Linux engines run in one WSL2 distro: Ubuntu 24.04, kernel 6.6.87.2, 31 GiB RAM |
| Disk | ext4 in a virtual disk on an SSD |
| Docker | 29.1.3 (runc), Compose 2.40.3, buildx 0.30.1. Rootless: the same version with rootlesskit and slirp4netns |
| podman | 4.9.3, rootless, netavark |
| forge | commit `0e6aad8`, `cargo build --release` |
| Go | 1.26.8; `golang:1.26-alpine` in the Dockerfile |
| Date | 2026-12-15 |

Nothing else was running in the distro, and the 1-minute load was below 1 before every benchmark. WSL's
clock was sampled all the way through and never jumped.

This is WSL2, not a bare-metal Linux server. Every engine had the same kernel and disk, so the
comparison holds, but absolute numbers will differ elsewhere.

## Results

Median of the runs; n=30 for start, 5 for up/down, build, memory, RTT and disk, 3 for pull, one 10 s
run for each HTTP case. Bold is the best in the row where the gap is clear.

| Benchmark | forge | Docker | Docker rootless | podman |
|---|---|---|---|---|
| Start to first output, `echo hi` | **4.7 ms** | 204 ms | 213 ms | 132 ms |
| Start to exit, `/bin/true` | **7.6 ms** | 435 ms | 415 ms | 291 ms |
| `examples/demo` up, all healthy | **409 ms** | 2,659 ms | 2,650 ms | 868 ms |
| `examples/demo` down | **210 ms** | 1,072 ms | 1,056 ms | 1,240 ms |
| Build `demo/api`, cold | **5.2 s** | 6.5 s | 6.5 s | 6.8 s |
| Build, no change | **3 ms** | 349 ms | 332 ms | 364 ms |
| Build after a one-line edit (see below) | **253 ms** | 6.5 s | 6.4 s | 6.8 s |
| HTTP, keep-alive, 1 client | **6,223 req/s** | 5,027 | 3,588 | 5,319 |
| HTTP, keep-alive, 8 clients | **39,624 req/s** | 27,503 | 19,302 | 28,522 |
| HTTP, new connection per request, 8 clients | **16,439 req/s** | 12,908 | 7,629 | 10,026 |
| Memory per idle container, RSS | **10.2 MiB** | 13.8 MiB | 13.9 MiB | 17.4 MiB |
| Memory always in use, RSS | **0** | 164 MiB | 179 MiB | 0.6 MiB |
| Container-to-container round trip, p50 | 41 µs | 44 µs | 47 µs | 45 µs |
| Pull `alpine:3.20` (1 layer) | 4.3 s | 5.5 s | 4.6 s | 5.1 s |
| Pull `redis:7.2-alpine3.20` (8 layers) | 8.1 s | 5.4 s | 6.4 s | **5.0 s** |
| Disk write, 512 MB + fsync | 2,495 MB/s | 2,501 MB/s | 2,500 MB/s | 2,163 MB/s |
| Disk read, cached | 13.5 GB/s | 13.5 GB/s | 13.7 GB/s | 13.3 GB/s |

On the host itself, with no container: 7,985, 54,388 and 21,401 req/s for the three HTTP cases, and a
41 µs round trip.

### Do they behave the same?

17 checks per engine: exit codes, signals, environment, arguments, stdin and stderr, large output,
volumes, read-only volumes, file ownership, published ports and 20 containers started at once.

| forge | Docker | Docker rootless | podman |
|---|---|---|---|
| 17 of 17 | 16 of 17 | 17 of 17 | 17 of 17 |

Docker's miss is by design: files a container creates in your folder belong to root, not to you.

### How to read these numbers

- **The one-line edit is not a fair fight, so don't quote it alone.** forge runs the host's `go build`,
  which keeps Go's compile cache. The Dockerfile recompiles everything in a fresh layer. Adding
  `RUN --mount=type=cache` to the Dockerfile would recover most of that gap; this wasn't measured. The
  cold build is the fairer comparison.
- **Most of Docker's 2.7 s "up" is its health-check schedule.** With `interval: 1s`, the first check runs
  a second after start. Compose's `start_interval` would shorten it.
- **podman's up and down use podman's own commands,** not a compose file: Docker Compose on podman 4.9's
  socket always reported redis as unhealthy. One of its 5 "up" runs took 2.0 s.
- **Pulls measure Docker Hub and a home connection as much as the engine.** Alpine is too close to call.
- **Round trip and disk are ties.**

### Pulls: where forge lost, and the fix

forge used to download layers one at a time, so it was slowest on the 8-layer redis image. Since commit
`8b94401` it downloads 3 at once. The main table was measured before that. Eight rounds per
image, with all five taking turns in every round and a different one going first each time:

| | `redis:7.2-alpine3.20`, median (range) | `alpine:3.20`, median (range) |
|---|---|---|
| forge before (`0e6aad8`) | 8.6 s (7.1–10.2) | 5.5 s (3.3–8.7) |
| forge with parallel downloads (`8b94401`) | 5.6 s (4.6–10.1) | 4.1 s (3.6–6.1) |
| Docker | 6.5 s (5.6–7.0) | 5.1 s (4.6–6.8) |
| Docker rootless | 6.0 s (5.0–6.6) | 4.8 s (4.7–5.1) |
| podman | 5.7 s (5.5–8.1) | 4.8 s (3.7–5.2) |

On redis, parallel downloads beat the old version in 7 of 8 rounds, by about a third. That makes forge
level with the others, not ahead: the ranges overlap. Alpine has one layer, so parallel downloads can't
help it, and the differences there are mostly network noise.

These medians differ a little from the main table, whose pulls were 3 per engine in separate runs. Use
this table to compare pulls.

## forge on Windows

`forge.exe` from commit `a83d401` (the Windows code is the same in `0e6aad8`), run directly on Windows
without admin rights. No WSL, no VM. These are Windows programs in an AppContainer, so don't compare the
numbers with the Linux table.

| Benchmark | forge | the same program without forge |
|---|---|---|
| Start to first output | 24.8 ms | 8.5 ms |
| Start to exit | 30.1 ms | 10.1 ms |
| Start to exit, container folder with 10,000 files | 631 ms | |
| Memory per container (forge's own process) | 7.1 MiB | |
| Build `demo/api`: cold / no change / one-line edit | 9.4 s / 9 ms / 1.2 s | |

Windows applies a permission change to every file in a folder, which is why a large folder starts slowly.
Two runs of the suite 10 minutes apart differed by about 15%.

All 40 checks pass, including Ctrl-C and Ctrl-Break, read-only folders, blocked network access and killing
forge. The first run found three bugs in how forge grants and removes folder access, fixed since in
`ac0894e`:

- Ctrl-Break stopped the container but left its access to the folder behind.
- 20 containers started at once on the same folder could leave access behind.
- Two containers with the same name: the first to finish cut off the other's access.

The table above was measured before the fix. Run in turns with the old version (fixed, old, fixed), the
fixed one takes 27.0 and 27.1 ms from start to exit, against 25.4 ms.

Not covered: closing the console window, logging off and shutting down Windows while a container runs.

## What each benchmark does

1. **Start.** `benchtool time` forks the command and stops the clock at exit, or at the first stdout
   byte. The image is already local. The commands are `forge run alpine -- …` and
   `docker run --rm alpine …`.
2. **Pull.** forge pulls into a fresh `XDG_DATA_HOME` for every run. Docker pulls with `docker rmi`
   before each run, and podman the same way.
   These are anonymous Docker Hub pulls on a home connection: the number measures the network as much
   as the runtime.
3. **Memory.** `sleep 3600` runs with `-p 127.0.0.1:PORT:8080` on both runtimes. The numbers are
   `VmRSS` and `RssAnon` from `/proc/*/status`.
   - forge: the whole process tree of `forge run`, minus `sleep`. That is the `forge run`
     process, its in-namespace child (init) and the port forwarder.
   - Docker: the container's `containerd-shim-runc-v2` and its `docker-proxy`.
   - podman: the container's `conmon` and its port and network helpers.
   - Always on: `dockerd` and `containerd`, plus rootlesskit and slirp4netns for rootless Docker. They
     are there whether or not any container runs.
4. **HTTP.** `benchtool serve`, a Go `net/http` server answering `ok\n`, runs in an alpine container.
   It is published on `127.0.0.1`. `benchtool http` loads it for 10 s after a 2 s warmup. Loopback
   traffic to a Docker-published `127.0.0.1` port goes through `docker-proxy`, because
   `route_localnet=0`, so this compares forge's forwarder with docker-proxy.
5. **Up/down.** A copy of `examples/demo` (redis with a `redis-cli ping` health check every 1 s, and 2
   replicas of the Go api that wait for it), started with `forge up`. The Docker side is
   `bench/docker/compose.yml`: the same redis health check, and `depends_on: service_healthy`. Its
   `api1`/`api2` services each get their own host port, because compose can't put 2 replicas behind
   one port, and `replicas: 2` with a port range raced on bind here. The api image was prebuilt with
   the Dockerfile from item 7, and forge's build was also done before timing.
   - "Up" ends when every service is healthy and the api answers HTTP 200. For forge, that is
     `forge ps` showing 3 healthy replicas plus a successful curl. For Docker, it is
     `compose up -d --wait`, then a successful curl on both ports.
   - "Down" is `forge down` until the `up` process exits, against `docker compose down`. Volumes are
     kept on both sides.
6. **Container to container.** An echo server and an RTT client, both `benchtool` in alpine.
   - forge: two services in a `forge.toml` under `forge dev`, on the project network, with the
     client dialling `srv:9000`.
   - Docker: a user network `forge-bench-net`.
   - Each run is 20,000 measured 1-byte round trips over one `TCP_NODELAY` connection, after 2,000
     warmup round trips.
7. **Build.** A copy of `examples/demo/api`.
   - forge: `forge build .` with its `forge.build.toml`, which runs the host `go build` with
     `CGO_ENABLED=0` into `rootfs/`. A cold run wipes forge's build cache, `rootfs/` and a dedicated
     `GOCACHE`.
   - Docker: `bench/docker/Dockerfile.api` builds in `golang:1.26-alpine` (already local) and copies
     to `scratch`. A cold run is `--no-cache`.
   - The edit rewrites `const version` in `main.go`.
8. **Filesystem.** busybox `dd` inside the container, writing 512 MB to `/f` with `conv=fsync`, then
   reading it back. Both runtimes use kernel overlayfs on the same ext4 filesystem.

The two sections below are history: they record fixes made earlier, measured on a different machine (an
AMD Ryzen 5 6600H laptop with other work running). Compare their numbers only with each other.

## Fixed: the port forwarder started two threads per connection

Before this fix, the forwarder behind `forge run -p` (and `up`'s load balancer in front of it)
spawned one OS thread for every accepted connection. That thread connected to the backend and then
spawned a second thread for the other direction (`serve` and `splice` in `src/linux.rs`). With
keep-alive this cost was paid once and didn't show, but with a new connection per request forge
was 7% behind docker-proxy.

`src/fwd.rs` replaces it with 4 epoll loops (fewer on smaller machines) over nonblocking sockets.
- **Accepting:** every loop has the listeners in its epoll with `EPOLLEXCLUSIVE`, so a new
  connection wakes only one loop.
- **Connecting:** the connect to the backend is nonblocking too. `up` still falls back to the next
  replica if one refuses.
- **Buffering:** bytes the receiver can't take yet wait in a per-connection buffer, and reading from
  the sender pauses until that buffer drains. A connection with nothing pending holds no buffer.
- **Half-close:** a half-close is passed on once the data before it is through.

A first version with a single loop was slower, because one thread now carried every connection:
47.9k req/s with keep-alive and 8 clients, and 10.5k with new connections. So 4 loops it is.

Old and new binaries, run alternately (old, new, old, new) with Docker as the control:

| HTTP via published port, 8 clients | before (2 runs) | after (2 runs) | Docker in the same runs |
|---|---|---|---|
| new connection per request | 11,510 / 11,523 req/s, p99 1.45 ms | **16,010 / 16,584 req/s**, p99 1.04–1.23 ms | 11,279–12,555 req/s |
| keep-alive | 54,088 / 54,873 req/s | 52,012 / 55,386 req/s | 37,316–41,614 req/s |

New connections are 40% faster and p50 dropped from 0.65 to 0.44 ms. Keep-alive is unchanged: the
dip to 52,012 req/s was in a round where Docker dipped too. The table above uses the second "after"
round, whose load before the bench was 9.25. Its Docker numbers match the quiet runs, so the
other work on the machine doesn't seem to have skewed it.

`up`'s internet relay (`serve_relay` in `src/orch/net.rs`) still uses the thread pair. Its connects
go out to the internet after an egress check, and it isn't on a published port's path.

Tests: 4 new unit tests in `src/fwd.rs` cover 8 MB each way with backpressure and half-close, 64
connections at once, skipping a refusing backend, and closing the client when nothing accepts. The
20 checks in `examples/demo/test.sh` pass, including no failed requests while a replica dies and
during a rolling update.

## Fixed: `forge up` and `down` waited on 1-second ticks

The first run found this; it is fixed in the commit after `b81cef4`. A timestamped trace of
`forge up` on the demo before the fix (ms since start):

```
  115ms forge: project demo up; Ctrl-C (or `forge down`) stops it
 1112ms forge: cache-1 starting            <- ~1 s before the first container starts
 1427ms redis: Ready to accept connections
 2174ms forge: cache-1 healthy             <- ~750 ms after redis was ready
 2178ms forge: api-1 starting / api-2 starting
 2193ms api v1 listening on :8080
 3240ms forge: api-1 healthy               <- ~1 s after the api was listening
         (`forge down` run here, at ~3250ms)
 4242ms forge: stopping project demo       <- ~1 s after the SIGTERM
 4348ms forge: cache-1 stopped             <- the actual stop took ~100 ms
```

There are three causes, all in `src/orch/up.rs`:

1. The controller loop calls `rx.recv_timeout(Duration::from_secs(1))` *before* its first
   `reconcile()`, so nothing starts for the first second.
2. A new replica gets `next_probe: now + Duration::from_secs(1)`, and while it is `Starting` it is
   re-probed only every 1 s (`r.next_probe = now + … Duration::from_secs(1)`). So each dependency
   level costs up to a second after the service is actually ready.
3. SIGTERM only sets `STOP`, which the loop checks after `recv_timeout` returns: up to 1 s of latency
   before `shutdown()` starts. That is most of `down`'s 1.2 s.

About 0.4 s of the 3.2 s `up` was real work; the rest was ticks. The fix, in `src/orch/up.rs`:

- The loop runs a pass *before* it waits, then sleeps only until the next probe is due (at most 1 s),
  or until an event arrives.
- A starting replica is probed after 100 ms, then at an interval equal to its age, capped at 1 s.
  That gives 100, 200, 400 and 800 ms. Failed probes while starting don't count toward `retries`, so
  probing faster can't mark a replica unhealthy any earlier.
- The signal handler writes to a self-pipe. A thread turns that into an event on the controller's
  channel, so SIGTERM wakes the loop right away.
- The 200 ms pause at shutdown, which lets processes leave their cgroups, now happens only when
  there are cgroups to remove.

After the fix, the demo is healthy in about 345 ms. That is redis's own startup plus one probe
round per dependency level. `down` takes 115–220 ms, depending on where `forge down`'s 100 ms poll
lands. The controller still idles: 1 CPU tick in 5 s once everything is healthy. `examples/demo/test.sh`
(20 checks, including self-healing and the zero-failure rolling update) and `examples/firewall/test.sh`
pass.
