# forge reference

## forge.toml

The file has one table per service: `[services.NAME]`, and optionally `namespace = "NAME"` and `[links]` (see
[Namespaces and links](#namespaces-and-links)). Unknown keys are errors.

| Field | Type | Default | Meaning |
|---|---|---|---|
| `image` | string | — | An OCI image reference, or a local rootfs directory. Set exactly one of `image` and `build`. If the image changes under its name, as with `forge pull`, `up` rolls it out the next time it loads the file: at `forge apply` or a fresh start. |
| `build` | string | — | A directory built with `forge build`. A `Dockerfile` there gives the image to run; its `CMD`, `ENV`, `USER` etc. apply, with `cmd` and `env` here on top. Steps must produce `DIR/rootfs`; each container gets a copy of it as its root, so writes are gone when it ends (keep data in a volume). |
| `cmd` | [string] | image CMD | Replaces the image's CMD. The ENTRYPOINT is kept. |
| `ports` | [string] | [] | `[IP:]HOST_PORT:CONTAINER_PORT`, TCP, or UDP with `/udp` at the end (not in cluster mode). A bare host port listens on all interfaces. In `up`, the controller owns the host port and balances it over the healthy replicas. |
| `volumes` | [string] | [] | `SRC:/ctr/path[:ro]`. If SRC has no `/` and isn't `.` or `..`, it is a named volume (letters, digits, `._-`). Otherwise it is a host path, relative to the forge.toml directory. |
| `env` | {string = string} | {} | Environment variables, added to the image's. |
| `depends_on` | [string] | [] | Services that must be healthy before this one starts. Cycles and unknown names are errors. |
| `replicas` | integer | 1 | Used by `up` only. `dev` runs one container per service. |
| `autoscale` | table | none | `{ max = 6, cpu = 70 }`: `up` runs from `replicas` to `max` replicas, as many as keep their average CPU use near `cpu` percent (default 70) of `cpus`, or of one core without it. Optional `memory = 80`: also keep memory use near 80% of `memory_mb`, which it needs. Optional `pressure = 20`: also keep the time their tasks wait for CPU, memory or I/O near 20%. See below. |
| `watch` | [string] | [] | `dev` only: paths whose changes rebuild (if `build` is set) and restart this service and its dependents. The `build` dir is always watched. `target/`, `.git/`, `node_modules/` and `__pycache__/` are ignored. |
| `health.cmd` | [string] | — | Runs inside the container. Exit 0 = healthy. |
| `health.interval_secs` | integer | 5 | Time between checks. |
| `health.retries` | integer | 3 | Consecutive failures before a replica counts as unhealthy (`up` replaces it). |
| `cpus` | float > 0 | none | CPU cores per replica. Used by `up` only, and needs cgroup v2 delegation. |
| `memory_mb` | integer | none | Memory limit per replica in MiB. Used by `up` only, and needs cgroup v2 delegation. |
| `pids` | integer > 0 | 4096 | Most processes and threads per replica. Used by `up` only, and needs cgroup v2 delegation of `pids`. |
| `cap_add` | [string] | [] | Capabilities for the containers' root on top of the default ones, e.g. `["NET_ADMIN"]`. `exec` and health checks have them too. See [Capabilities](#capabilities). |
| `internet` | bool | true | Outbound internet. `false` keeps the project network and refuses DNS for outside names. |
| `egress` | [string] | [] (all) | If set, the only outside destinations allowed. Needs `internet = true`. |
| `ingress` | [string] | [] (all) | If set, the only services whose containers may connect to this one. |
| `export` | bool | false | Other namespaces may connect to it through their `[links]`, whatever `ingress` says. |

**Health without `health.cmd`.** In `up`, a service with published ports is healthy once something
accepts connections on its first container port. A service without ports is healthy once it is
running. `dev` does the same, and waits for the port to hold a connection open. In `up`, a replica that
isn't healthy within 30s + interval × retries is replaced.

**`autoscale`.** Every 5 seconds `up` looks at the CPU that the service's healthy replicas used, their memory and,
if set, their pressure (the kernel's `some avg10` for CPU, memory and I/O, the most of the three), and runs as many as
the one that asks for most needs. Pressure needs cgroups (see `cpus`); without them it reads as none. It starts more at
once, and stops some only when fewer would have been enough for a minute. `forge scale SVC N` then sets the
count to go on from, within the limits; 0 still stops the service. New replicas get new connections only, so
a client that keeps one connection open stays on its replica. Give every service with `autoscale` a `cpus`, or one
replica can use several cores. `dev`, `cluster` and `k8s` don't autoscale.

**`egress` entries:**
- `host[:port]` matches that exact DNS name.
- `*.domain[:port]` matches subdomains only, not the domain itself.
- `ip[/prefix][:port]` matches an address or a range, e.g. `10.0.0.0/8` or `0.0.0.0/0:443`.

Leaving the port out allows every port. Name rules match the addresses that DNS returned to that
container for that name, so the container has to resolve the name through the project's DNS first. A
hard-coded IP never matches a name rule.

DNS for a service with `egress` answers only for names that a rule allows, and the project's own; other names,
reverse lookups included, are refused. A service with only IP rules can therefore not look up outside names,
unless a rule allows every address (`0.0.0.0/0`). This doesn't make a leak impossible: the labels under an allowed
wildcard domain can carry data to whoever runs that domain, an allowed server can pass data on, and so can another
service of the project without `egress`.

### Namespaces and links

A **namespace** is one or more forge.toml files, wherever they are, whose services reach each other by name. A file
without `namespace` is a namespace of its own, named after its directory (`billing` for `billing/forge.toml`, with
characters other than letters, digits and `-` made `_`).

```toml
# ~/work/billing/forge.toml
namespace = "team-a"
[services.db]
image = "postgres:16-alpine"

# ~/src/shop/forge.toml
namespace = "team-a"
[services.api]
env = { DB = "db:5432" }   # billing's db, by its name
```

Every service of `shop`, also one with `internet = false` or behind `ingress`, reaches `db:5432` while `billing` runs,
and `billing`'s services reach `api`. Each connection goes to a healthy replica, as a service's own name does. Files
may start in any order, with `up` or `dev`; a new one's names appear within a second. Within a namespace a service
name belongs to one file: a file with a service another running file of its namespace has is refused, and so is a
`forge apply` that adds one. Names from other files are TCP only: for UDP, link the service with its port (below).

To reach a service of **another namespace**, export it there and link it here:

```toml
# billing/forge.toml
[services.db]
image = "postgres:16-alpine"
export = true

# shop/forge.toml
[links]
db = "team-a/db"          # NAME = "NAMESPACE/SERVICE"
metrics = "team-a/statsd:8125/udp"  # TCP, and UDP to port 8125
```

TCP reaches any port. UDP needs its port in the link, `:PORT/udp`, one per link; each UDP client gets a replica,
and a new one after 60 s of quiet or once its replica is gone. A link may also name a service of its own namespace,
which needn't export it: that's how it gets UDP. A connection is refused, and the log says why, while no running
file of the namespace has the service, it isn't exported to another namespace, or no replica of it is healthy; a
datagram is dropped. The replica sees the connection come from its project's gateway, 10.88.0.1.

`forge k8s` deploys to the file's `namespace` unless `--namespace` says otherwise, so files of one namespace reach
each other's Services there too. It refuses a file with `[links]`.

## forge.build.toml

Steps are detected from Cargo.toml, package.json, pyproject.toml/requirements.txt and go.mod. A step
in `forge.build.toml` with the same name replaces the detected step; other names add new steps.
A detected Cargo, Go or Python step runs again after a change to any file in the project dir, except
outputs, `target/`, `.git/` and `.venv/`. Files outside the project dir (`../lib`) are not looked at.

```toml
[build.gen]
cmd = "./gen.sh > gen/out.txt"          # run with sh -c in the project dir, on the host
inputs = ["gen.sh", "templates/**/*.tmpl"]   # files, dirs or globs (*, ?, **); they form the cache key
outputs = ["gen/out.txt"]               # cached and restored on a hit
[build.app]
cmd = "make app"
inputs = ["src/**/*.c", "Makefile"]
outputs = ["app"]
deps = ["gen"]                          # steps that run first
env = { CC = "cc" }
```

For a `build` service, the steps must produce `rootfs/`. `examples/demo/api/forge.build.toml`
replaces the detected Go step to do that:

```toml
[build.go]
cmd = "mkdir -p rootfs && go build -o rootfs/api ."
inputs = ["go.mod", "*.go"]
outputs = ["rootfs"]
env = { CGO_ENABLED = "0" }
```

The local cache is in `$XDG_DATA_HOME/forge/cache`. `--remote-cache URL` reads from and writes to a
shared HTTP cache in the bazel-remote layout, with the bearer token in `FORGE_REMOTE_TOKEN`. If
`FORGE_REMOTE_TOKEN_URL` is set, only that URL gets the token. `forge mcp` needs it: without it,
`forge_build` sends the token nowhere, since the assistant picks the URL. A cached step's files, links and empty directories come back with
their modes, but setuid and setgid bits only from the local cache.

## Dockerfile

`forge build DIR` uses, in this order: `DIR/forge.build.toml`, `DIR/Dockerfile`, detected languages.
`--target` picks the stage to build, by its `AS` name or number from 0; the default is the last.
The image is named with `-t`, else `localhost/<dir>-<hash>:<id>` (the two newest of those are kept).

Supported: `FROM` (`AS`, `scratch`, an earlier stage, `--platform` of this machine), `RUN`
(`--mount=type=cache` with `target`, `id`, `sharing`), `COPY` (`--from`, `--chown`, `--chmod` octal,
`--link`), `ADD` of local files that aren't archives, `ENV`, `ARG`, `WORKDIR`, `USER`, `CMD`,
`ENTRYPOINT`, `EXPOSE`, `LABEL`, and `.dockerignore`. Anything else stops the build with an error:
`VOLUME`, `HEALTHCHECK`, `SHELL`, `STOPSIGNAL`, `ONBUILD`, heredocs, bind and secret mounts, `ADD` of a
URL or archive.

- A step runs again when it, a step before it, or a file it copies changed, or the base image was
  pulled anew (`forge pull`). File times don't count, contents and modes do.
- `RUN` has internet over TCP and DNS, and starts with umask 022.
- Every `RUN` gets `GOCACHE`, `npm_config_cache` and `PIP_CACHE_DIR` in a kept directory outside the
  image, unless the Dockerfile sets them. As root it also keeps Go's module downloads (if `GOPATH` or
  `GOMODCACHE` is set) and Cargo's registry (if `CARGO_HOME` is).
- These caches, and `--mount=type=cache` ones, are kept for the project's directory: its builds and stages share
  them, other projects don't, since a build can put anything in them. To share one, name it: every Dockerfile with
  the same `id=NAME` gets that cache, so use such names only among projects you trust. `sharing=locked` lets one
  build at a time use it. For the same reason a `RUN` step is reused only within its project.
- After a build, the least recently used layers and compiler caches go until they take at most 5 GB, or
  `FORGE_BUILD_CACHE_GB`. Images don't count; delete them with `forge rmi`.

## Where things live (`$XDG_DATA_HOME/forge`)

| Path | Contents |
|---|---|
| `images/<name>/` | Pulled and built images: a rootfs, config.json, and the reference in `ref`. `<name>` is the reference, such as `alpine`; one with `/`, `:`, `@` or `_` also gets a hash. |
| `containers/<name>-<pid>/` | The overlay of a running image container, removed when it exits. One whose `forge run` was SIGKILLed stays until the next `forge run` or `forge down`, or on a cluster node until its agent sees the replica end. |
| `volumes/<project>/<name>/` | Named volumes. |
| `orch/<project>/state.json` | The state of an `up` project, read by `ps`/`down`. `up.log` holds the log of a project started with `up -d` or `forge_up`, read by `logs`, and `logs/<replica>.log` each replica's own output (when `up` doesn't run in a terminal). A log that grows past 10 MB becomes `NAME.log.1`, in place of the one before. `scale.json` holds `forge scale` counts. `down` removes them all. |
| `apps/<name>/forge.toml` | A project made by `forge create`; `forge rm` deletes it. |
| `dev/<svc>.pid` | The pid of a `dev` service, used by `exec`. |
| `cache/` | The build cache of `forge.build.toml` and detected steps. |
| `layers/` | Dockerfile layers, and in `caches/` the compiler caches. |

Files under `images`, `layers`, `containers` and `volumes` can belong to subuids. Delete them with
`forge unshare -- rm -rf PATH`.

## Start with the machine

`forge enable` writes and enables the systemd user service `forge-<project>.service` (in `~/.config/systemd/user`) and turns
on lingering, so that it starts without a login. If the user may not do that, it says which `sudo loginctl` command to run.
The service keeps the paths of forge and of the services file, and `PATH`: run `forge enable` again after moving either. It
delegates cgroups, so `cpus` and `memory_mb` work. `forge up -d` and `systemctl --user start forge-<project>` both start
it now; only the second runs it under systemd, which then also restarts it if everything in it died. `forge down` stops it until the next start of the
machine. Windows has no equivalent.

## When parts of a project die

`forge up -d` is a small keeper process and the controller. The keeper holds the published ports and the project
network's sockets. If the controller dies, the keeper starts another at once, then after 1s, 2s, 4s … up to 30s if that keeps happening.
The new controller reads `state.json` and takes over the replicas, `forge scale` counts and DNS answers included. Connections
through a published port or the egress relay that were open are cut; new ones wait for the new controller, which serves
them with the healthy replicas it takes over before it builds or pulls anything. It
also loads the services file as last applied, so an edit not yet applied stays out (but a build dir's changes are
built). If that no longer loads, the replicas run on, but their ports answer again only once it is fixed and applied.

If the keeper dies, the project runs on without one. If both die, the replicas run on without their ports until
`forge up`, which stops them and starts new ones, or `forge down`. If the network's holder dies, all of it is started again.

## System call filter

Every container command, `RUN` step, `forge exec` and health check runs under a seccomp filter. These fail with
"Operation not permitted", for container root too: mounting, new or other namespaces (`unshare`, `setns`),
kernel modules, BPF, `perf`, io_uring, userfaultfd, kernel keyrings, setting the clock, swap, reboot, AF_ALG
and AF_VSOCK sockets, and typing into the terminal (`TIOCSTI`). `clone3`, every call of a 32-bit ARM program
and calls newer than Linux 7.0 fail with "Function not implemented". 32-bit x86 programs are filtered like 64-bit
ones, except that their sockets made through `socketcall` aren't checked for AF_ALG and AF_VSOCK. There is no switch to turn it off.

So containers in a container don't work, and Chromium needs `--no-sandbox`, as it does in Docker.

Each container has its own `/dev`: the usual device nodes, `/dev/pts`, and a 64 MiB `/dev/shm`. `/sys` is
read-only, and so are `/proc/sys` and the like when real root runs forge.

## Capabilities

Container root, also in `RUN` steps, `forge exec` and health checks, has Docker's default capabilities: CHOWN,
DAC_OVERRIDE, FOWNER, FSETID, KILL, SETGID, SETUID, SETPCAP, NET_BIND_SERVICE, NET_RAW, SYS_CHROOT, MKNOD,
AUDIT_WRITE and SETFCAP. They count inside the container's namespaces only. Another user has none. A program that
changes the container's network settings fails with "Operation not permitted" without
`forge run --cap-add NET_ADMIN`, or `cap_add` in forge.toml.

With SYS_PTRACE, or with every capability, container root can reach forge's own process, and through it change the
mode of the forge binary on the host if the user owns that. Add those only for code you trust.

Where the kernel has Landlock (Linux 5.13+, enabled by most distributions), container commands can run only files
inside the container, so not forge itself through `/proc/self/exe`. Commands from `forge exec` and health checks
and the container's own processes can't inspect each other: `strace -p` and `/proc/PID/environ` fail between them.

## Troubleshooting

**AppArmor blocks user namespaces** (Ubuntu 23.10+, `kernel.apparmor_restrict_unprivileged_userns=1`).
forge's error ends with a hint. The same forge can work in one terminal and fail in another, or in the
desktop app: a program with its own profile passes its permission on to what it starts. The fix is a
profile for the forge binary (needs root, once; use the real path to forge):

```sh
printf 'abi <abi/4.0>,\ninclude <tunables/global>\nprofile forge /path/to/forge flags=(unconfined) {\n  userns,\n}\n' \
  | sudo tee /etc/apparmor.d/forge && sudo apparmor_parser -r /etc/apparmor.d/forge
```

**No subuid range.** Without a line for the user in `/etc/subuid` and `/etc/subgid`, plus the setuid
`newuidmap`/`newgidmap`, forge falls back to a single-uid mapping: only uid 0 exists in the
container. Most images work. An image whose `User` is not root fails, and so does any command that
switches users. The fix needs root:
`sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 $USER` (and the uidmap package).
With a range but broken helpers, the error is `newuidmap/newgidmap failed`.

**cgroup limits.** `cpus`, `memory_mb` and `pids` need a cgroup v2 subtree delegated to the user, with the
`cpu`/`memory`/`pids` controllers. Without it, `up` warns once and runs the replicas without limits (no warning
for the default `pids`). `forge run` limits a container to 4096 processes (`--pids`) without a cgroup, but not with `--net`. Run it
in a delegated scope: `systemd-run --user --scope -p Delegate=yes forge up`.

**Internet path.** `dev`/`up` log `internet via pasta` or `internet via the built-in relay (TCP and DNS
only)`. With pasta, services without `egress` rules get full IP access. Services with `egress` rules
always go through the relay, which checks each connection. Without pasta, everything goes through the
relay: TCP and DNS only, so no UDP (other than DNS) and no ICMP/ping.

**Egress denials.** Each blocked connection is logged as `forge: egress denied: SVC -> IP:PORT`, and each refused
name once as `forge: egress denied: SVC -> DNS for NAME` (at most 50 per container).
Either add a rule, or check that the container resolved the name itself: a rule for `example.com`
does not cover an IP the app got some other way.

**Stale state.** `project X is already up` means a controller is running: see `forge ps`, and use
`forge down -f FILE` to stop it, which also ends a pull or build the controller is doing.

**`project X belongs to DIR`.** A project is named after its directory, so only one directory of a name can have a
project or volumes. Rename one of them, or, if you moved it, run the command in the error.
