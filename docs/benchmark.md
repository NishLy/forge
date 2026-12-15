# fastcon vs Docker: benchmark

These are measurements of fastcon and Docker on one developer machine, using the same images and the
same workloads on both sides. fastcon is rootless and daemonless: every container is a child of the
command that started it. Docker runs a root daemon (dockerd, plus containerd and a shim per container).
Rootless Docker is not installed on this machine, so it was not measured, and neither was podman.

## How to run it

```sh
cargo build --release
FASTCON=target/release/fastcon bench/run.sh            # all: start pull mem http updown c2c build fs
FASTCON=target/release/fastcon bench/run.sh start mem  # some
bench/summary.sh                                       # markdown table from bench/results/*.jsonl
bench/run.sh clean                                     # scratch dir, fastcon-bench-api image, images it pulled
```

Each benchmark appends one JSON line per measurement to `bench/results/<bench>.jsonl`. Results are
gitignored. Each line records the 1-minute load average and, for timed runs, every sample in run order.

`N` is the number of runs for start latency (default 30, plus 3 warmup runs). `R` is the number of
repeats of the slow benchmarks (default 5). `PULL_R` is the number of cold pulls (default 3).

The measuring side is `bench/tool`, one static Go binary. It is mounted read-only into alpine
containers on both runtimes, so the HTTP server, the echo server and the RTT client are identical code.

fastcon's images, containers and build cache go to `BENCH_HOME` (default `~/.cache/fastcon-bench`),
never the user's own store. This directory can't live in this worktree: the worktree is on an ntfs3
mount, and fastcon's overlay fails there (`create …/merged/dev/null: Operation not permitted`). Docker
objects are all named or labelled `fastcon-bench`, and cleanup removes only those.

## Machine and method

| | |
|---|---|
| CPU | AMD Ryzen 5 6600H, 6 cores / 12 threads, `performance` governor |
| RAM | 14 GiB (15 GiB swap, mostly used by other work) |
| OS | Ubuntu 26.04.1 LTS, kernel 7.0.0-44-generic, cgroup v2 |
| Disk | NVMe, ext4 for `/var/lib/docker` and for fastcon's data dir |
| Docker | 29.1.3, containerd snapshotter (overlayfs), runc. Compose 2.40.3. No buildx, so `docker build` uses the legacy builder |
| fastcon | commit `4081713`, `cargo build --release`. Up/down was re-measured after the fix below (commit after `b81cef4`) |
| Go | 1.26.8 on the host; `golang:1.26-alpine` in the Dockerfile |
| Date | 2026-12-15 |

Other work was running on the machine: five worktrees compiling Rust, another session's fastcon
cluster test, and 4 unrelated Docker containers. Each benchmark began only when the 1-minute load
average was below 3:

| bench | load before | bench | load before |
|---|---|---|---|
| start | 1.75 | updown | 1.79 |
| pull | 2.93 | c2c | 1.77 |
| mem | 1.60 | build | 1.67 |
| http | 1.84 | fs | **5.16** (taken under load) |

A first full run had updown, c2c, build and fs under load 4–9. Those four were re-run at the loads
shown above. The earlier numbers pointed the same way, except that Docker's up and down were slower
under load (3.1 s / 1.2 s).

## Results

Median of the runs; p95 or p99 where stated.

| # | Benchmark | fastcon | Docker | Ratio |
|---|---|---|---|---|
| 1 | Start `run alpine -- /bin/true`, p50 / p95 (n=30) | **10.0 / 11.5 ms** | 303.7 / 315.9 ms | 30× faster |
| 1 | Time to first output of `echo hi`, p50 / p95 (n=30) | **7.6 / 8.1 ms** | 173.1 / 289.8 ms | 23× faster |
| 2 | Cold pull `alpine:3.20`, p50 (n=3) | **5.2 s** | 8.4 s | network-bound |
| 2 | Cold pull `redis:7.2-alpine3.20`, p50 (n=3) | 15.4 s | **14.8 s** (spread 11.0–21.7 s) | network-bound |
| 3 | Runtime RSS for 1 idle container with 1 published port | **10.1 MiB** (1.4 MiB anon), 3 processes (9.6 / 1.1 MiB before the forwarder fix) | 15.1 MiB (4.2 MiB anon): shim + docker-proxy | |
| 3 | Always-on daemon RSS | **0** | 169 MiB (117 MiB anon): dockerd + containerd | |
| 4 | HTTP via published port, keep-alive, 1 client | **12,400 req/s**, p99 0.12 ms | 10,556 req/s, p99 0.13 ms | +17% |
| 4 | HTTP via published port, keep-alive, 8 clients | **55,386 req/s**, p99 0.35 ms | 41,166 req/s, p99 0.42 ms | +35% |
| 4 | HTTP via published port, new connection per request, 8 clients | **16,584 req/s**, p99 1.04 ms (11,892 / 1.49 ms before the forwarder fix) | 12,477 req/s, p99 1.27 ms | +33% |
| 5 | `examples/demo` up: all healthy and serving | **383 ms** (3,218 ms before the fix) | 2,563 ms | 6.7× faster |
| 5 | `examples/demo` down: everything stopped | **216 ms** (1,216 ms before the fix) | 703 ms | 3.3× faster |
| 6 | Container-to-container TCP RTT, 1 byte, p50 / p99 | **22.9 / 35.8 µs** | 26.6 / 41.2 µs | −14% |
| 7 | Build `demo/api`, cold | **6.2 s** | 12.6 s | 2× faster |
| 7 | Build, no change | **7 ms** | 251 ms | 36× faster |
| 7 | Build after a one-line edit | **315 ms** | 11.9 s | 38× faster |
| 8 | Overlay write of 512 MB + fsync (under load 5) | 1,313 MB/s | 1,141 MB/s | noise |
| 8 | Overlay read, page cache warm (under load 5) | 15.5 GB/s | 15.5 GB/s | equal |

References on the host itself: HTTP straight to the same server on loopback did 16,198 req/s (1
client), 74,870 req/s (8 clients) and 23,763 req/s (new connections). Loopback TCP RTT was 21.6 µs p50.

### What each benchmark does

1. **Start.** `benchtool time` forks the command and stops the clock at exit, or at the first stdout
   byte. The image is already local. The commands are `fastcon run alpine -- …` and
   `docker run --rm alpine …`.
2. **Pull.** fastcon pulls into a fresh `XDG_DATA_HOME` for every run. Docker pulls with `docker rmi`
   before each run. Both use tags that Docker didn't have locally, so its pull was cold too. The
   `alpine:latest` already on the machine, and the other `redis:*-alpine` images, were not touched.
   These are anonymous Docker Hub pulls on a home connection: the number measures the network as much
   as the runtime.
3. **Memory.** `sleep 3600` runs with `-p 127.0.0.1:PORT:8080` on both runtimes. The numbers are
   `VmRSS` and `RssAnon` from `/proc/*/status`.
   - fastcon: the whole process tree of `fastcon run`, minus `sleep`. That is the `fastcon run`
     process, its in-namespace child (init) and the port forwarder.
   - Docker: the container's `containerd-shim-runc-v2` and its `docker-proxy`.
   - Daemons: `dockerd` and `containerd` in total, with 4 other containers running. They are there
     whether or not any container runs.
4. **HTTP.** `benchtool serve`, a Go `net/http` server answering `ok\n`, runs in an alpine container.
   It is published on `127.0.0.1`. `benchtool http` loads it for 10 s after a 2 s warmup. Loopback
   traffic to a Docker-published `127.0.0.1` port goes through `docker-proxy`, because
   `route_localnet=0`, so this compares fastcon's forwarder with docker-proxy.
5. **Up/down.** A copy of `examples/demo` (redis with a `redis-cli ping` health check every 1 s, and 2
   replicas of the Go api that wait for it), started with `fastcon up`. The Docker side is
   `bench/docker/compose.yml`: the same redis health check, and `depends_on: service_healthy`. Its
   `api1`/`api2` services each get their own host port, because compose can't put 2 replicas behind
   one port, and `replicas: 2` with a port range raced on bind here. The api image was prebuilt with
   the Dockerfile from item 7, and fastcon's build was also done before timing.
   - "Up" ends when every service is healthy and the api answers HTTP 200. For fastcon, that is
     `fastcon ps` showing 3 healthy replicas plus a successful curl. For Docker, it is
     `compose up -d --wait`, then a successful curl on both ports.
   - "Down" is `fastcon down` until the `up` process exits, against `docker compose down`. Volumes are
     kept on both sides.
6. **Container to container.** An echo server and an RTT client, both `benchtool` in alpine.
   - fastcon: two services in a `fastcon.toml` under `fastcon dev`, on the project network, with the
     client dialling `srv:9000`.
   - Docker: a user network `fastcon-bench-net`.
   - Each run is 20,000 measured 1-byte round trips over one `TCP_NODELAY` connection, after 2,000
     warmup round trips.
7. **Build.** A copy of `examples/demo/api`.
   - fastcon: `fastcon build .` with its `fastcon.build.toml`, which runs the host `go build` with
     `CGO_ENABLED=0` into `rootfs/`. A cold run wipes fastcon's build cache, `rootfs/` and a dedicated
     `GOCACHE`.
   - Docker: `bench/docker/Dockerfile.api` builds in `golang:1.26-alpine` (already local) and copies
     to `scratch`. A cold run is `--no-cache`.
   - The edit rewrites `const version` in `main.go`.
8. **Filesystem.** busybox `dd` inside the container, writing 512 MB to `/f` with `conv=fsync`, then
   reading it back. Both runtimes use kernel overlayfs on the same ext4 filesystem.

## Analysis

### Where fastcon wins

- **Start latency, by 30×.** `fastcon run` is a fork, namespace setup, an overlay mount and an exec,
  about 10 ms in total. `docker run` makes a round trip from the CLI to dockerd, then containerd, then a
  new shim, then runc. It also creates and deletes container records, a network namespace with a veth
  on the bridge, and iptables rules. That chain costs about 300 ms on this machine, and 170 ms before
  the first output. This is the most solid result here: the spread is tight on both sides.
- **Memory.** There is no daemon. The per-container cost is 1.4 MiB of anonymous memory, 0.3 MiB more
  since the forwarder runs 4 event loops. The rest of the 10.1 MiB RSS is fastcon's own binary pages,
  shared between its 3 processes and counted 3 times.
  Docker pays 4.2 MiB anon per container (shim and proxy), plus about 117 MiB anon of daemons that
  stay resident.
- **Port forwarding: 17–35% more throughput, with lower p99, after the forwarder fix below.**
  fastcon's forwarder is a process in the container's network namespace. It accepts on the host
  socket and connects to `127.0.0.1:port` inside, a plain user-space copy. docker-proxy is also a
  user-space copy, but it also dials across the bridge to the container's IP. Neither comes near
  direct loopback (74.9k req/s).
- **Container-to-container latency, by 14%.** fastcon is within 1.3 µs of plain loopback. Docker's
  bridge path is about 5 µs slower; it likely pays for the netfilter hooks Docker installs on the
  bridge. That cause wasn't profiled.
- **Builds.** The no-change rebuild is a cache lookup: 7 ms against Docker's 251 ms. The one-line edit
  is where the gap is biggest, 315 ms against 11.9 s. This isn't magic, and it isn't all fastcon's
  doing: fastcon runs the host's `go build`, which keeps Go's compile cache between builds. The
  Dockerfile recompiles all of `net/http` in a fresh layer every time. With BuildKit and
  `RUN --mount=type=cache,target=/root/.cache/go-build`, Docker would recover most of that gap. But
  buildx isn't installed here, and the legacy builder doesn't support cache mounts. The cold build
  (6.2 s against 12.6 s) is the fairer comparison: both compile everything from nothing, and Docker
  adds per-step containers, layer commits and the scratch export.
- **Multi-service up and down, after the fix below.** Before the fix, fastcon was 25% and 80% slower
  than compose, because it waited on 1-second timers. Now it is 6.7× faster up and 3.3× faster down.
  To be fair to compose: most of its 2.6 s is its own health-check schedule. With `interval: 1s`, the
  first `redis-cli ping` runs 1 s after start. Compose's `start_interval` would shorten that, but the
  benchmark mirrors the demo's config literally.

### Where fastcon loses

- **Pull: no clear winner.** fastcon was faster on the small image (5.2 s against 8.4 s) and about
  equal on redis (15.4 s against 14.8 s), where Docker's spread was large (11.0–21.7 s). Both are
  dominated by Docker Hub and the network. fastcon fetches layers one at a time (`layer 1/7 …`), while
  Docker downloads them in parallel. On a faster link with many layers, that should favour Docker.
  This wasn't isolated here.

### Not a difference

- **Filesystem.** Both runtimes are kernel overlayfs on the same disk, so read throughput is
  identical. The fsync write numbers moved by 2× from run to run under load 5 on both sides: the
  first fastcon run was 543 MB/s, later runs 1.3–1.5 GB/s. Treat them as equal.

## Fixed: the port forwarder started two threads per connection

Before this fix, the forwarder behind `fastcon run -p` (and `up`'s load balancer in front of it)
spawned one OS thread for every accepted connection. That thread connected to the backend and then
spawned a second thread for the other direction (`serve` and `splice` in `src/linux.rs`). With
keep-alive this cost was paid once and didn't show, but with a new connection per request fastcon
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

## Fixed: `fastcon up` and `down` waited on 1-second ticks

The first run found this; it is fixed in the commit after `b81cef4`. A timestamped trace of
`fastcon up` on the demo before the fix (ms since start):

```
  115ms fastcon: project demo up; Ctrl-C (or `fastcon down`) stops it
 1112ms fastcon: cache-1 starting            <- ~1 s before the first container starts
 1427ms redis: Ready to accept connections
 2174ms fastcon: cache-1 healthy             <- ~750 ms after redis was ready
 2178ms fastcon: api-1 starting / api-2 starting
 2193ms api v1 listening on :8080
 3240ms fastcon: api-1 healthy               <- ~1 s after the api was listening
         (`fastcon down` run here, at ~3250ms)
 4242ms fastcon: stopping project demo       <- ~1 s after the SIGTERM
 4348ms fastcon: cache-1 stopped             <- the actual stop took ~100 ms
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
round per dependency level. `down` takes 115–220 ms, depending on where `fastcon down`'s 100 ms poll
lands. The controller still idles: 1 CPU tick in 5 s once everything is healthy. `examples/demo/test.sh`
(20 checks, including self-healing and the zero-failure rolling update) and `examples/firewall/test.sh`
pass.

## Caveats

- This is one machine, with other work running on it; see the load table above. Start latency, memory,
  RTT and build times were stable from run to run. Pull, HTTP with new connections, and fs were not.
- `docker build` uses the legacy builder, because buildx isn't installed. BuildKit has a different
  cold-build profile and supports Go cache mounts.
- The compose file runs the api replicas as 2 services on 2 ports, while fastcon runs 2 replicas
  behind one port. The health gating is the same.
- Docker's daemon RSS includes the state of 4 unrelated containers running at the time.
- Rootless Docker and podman weren't measured. Both would be closer to fastcon's security model, and
  both would replace docker-proxy with slirp4netns, pasta or rootlesskit, which usually costs
  network throughput.
