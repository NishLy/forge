# forge

> [!WARNING]
> **Experimental.** forge is at version 0.1.0. Its commands and file formats may change, and its isolation isn't
> meant to contain hostile code (see [Limits](#limits)). The parts listed under [Experimental](#experimental) are
> less tested still.

A container runtime for Linux with no daemon and no root. One binary runs OCI images, builds
Dockerfiles, and runs multi-service projects from a `forge.toml`, with hot reload for development, and
replicas, health checks and rolling updates for running them.

Each container is a child of the command that started it. When nothing runs, forge uses no memory.

```sh
forge run alpine -- echo hi
```

## Speed

| | forge | Docker | podman |
|---|---|---|---|
| Start to first output, `echo hi` | 5.1 ms | 242 ms | 329 ms |
| Three-container demo up, all healthy | 523 ms | 2,738 ms | 2,067 ms |
| Cold build of a small Go service | 5.2 s | 6.5 s | 6.8 s |
| HTTP through a published port on localhost, 8 clients | 40,409 req/s | 27,804 req/s | 27,606 req/s |
| Memory always in use | 0 | 198 MiB | 0.6 MiB |

These are medians from one machine under WSL2 (one 10 s run for HTTP). Image pulls, disk speed and
container-to-container latency are about level. Part of Docker's "up" time is its health-check schedule,
and forge's build ran the host's Go instead of a Dockerfile. [docs/benchmark.md](docs/benchmark.md)
has the method, rootless Docker, Windows and the caveats.

## Install

There are no ready-made binaries yet, so you build forge from source. These steps start from a bare Ubuntu or
Debian, also one in WSL 2. Run them in one terminal, in this order.

1. Install the build tools, and the programs forge uses when it runs:

   ```sh
   sudo apt update
   sudo apt install -y build-essential curl git ca-certificates iproute2 nftables uidmap
   ```

2. Install Rust, and let this terminal find it (and later `forge`) at once. New terminals do so by themselves:

   ```sh
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   . "$HOME/.cargo/env"
   ```

3. Build and install forge:

   ```sh
   git clone https://github.com/NishLy/forge.git
   cd forge
   cargo install --locked --path .
   ```

4. Give your user a range of user ids, if it has none (root usually doesn't). Images that switch to another user,
   such as databases, need it:

   ```sh
   me=$(id -un)
   grep -q "^$me:" /etc/subuid || sudo usermod --add-subuids 300000-365535 "$me"
   grep -q "^$me:" /etc/subgid || sudo usermod --add-subgids 300000-365535 "$me"
   ```

5. Check it:

   ```sh
   forge run alpine -- echo it works
   ```

If a terminal that was already open says `forge: command not found`, run `. "$HOME/.cargo/env"` in it.

**Ubuntu 23.10 and later**, outside WSL, block unprivileged user namespaces until you add an AppArmor profile for
forge. The error shows how, and so does [the troubleshooting section](skills/forge/reference.md#troubleshooting).

On other distributions, install the same programs: a C compiler, `curl`, `git`, `ip` and `nft` (for `forge dev`,
`forge up` and `forge run -d`), and `newuidmap` and `newgidmap`. Optional: `pasta`, from the package `passt`, gives
services UDP and ping; without it they get TCP and DNS only.

## Run a container

```sh
forge run alpine -- sh
forge run -p 127.0.0.1:8080:8000 -v ./site:/site:ro python:3-alpine -- python -m http.server -d /site
```

The image is pulled on first use. In the foreground, a container can take connections on published ports but has no
outbound internet.

`-d` runs it in the background, as a project of its own named after `--name`. It then has internet access and is
restarted if it crashes. It prints how to read its log. `forge rm NAME` stops and deletes it. It doesn't take
`--cap-add` or `--pids`; a `forge.toml` has `cap_add` and `pids` for that.

`-v data:/path`, with no `/` before the colon, is a named volume. It belongs to that `--name` and is kept after
`forge rm`; `forge volume-rm NAME/data` deletes it. For a folder here, write `-v ./data:/path`.

### MariaDB in WSL, DBeaver on Windows

In the WSL terminal:

```sh
forge run -d --name mariadb11 -p 127.0.0.1:3306:3306 \
  -e MARIADB_ROOT_PASSWORD=root -e MARIADB_DATABASE=app \
  -e MARIADB_USER=app -e MARIADB_PASSWORD=secret \
  -v mariadb_data:/var/lib/mysql mariadb:11.4
```

The first start sets up the database, which takes a few seconds. Then, in DBeaver on Windows, make a new **MariaDB**
connection with host `127.0.0.1`, port `3306`, database `app`, user `app` and password `secret`.

- Keep a WSL terminal open: Windows stops WSL, and the database with it, soon after the last one closes.
- After that, or after a restart, start it again: `forge up -d -f ~/.local/share/forge/apps/mariadb11/forge.toml`.
- If MySQL or MariaDB already runs on Windows, use another port, such as `-p 127.0.0.1:3307:3306`, and 3307 in DBeaver.

`tests/mariadb.sh` checks all of this, also that Windows reaches the port.

## Run a project

```toml
# forge.toml
[services.cache]
image = "redis:alpine"
volumes = ["data:/data"]
health = { cmd = ["redis-cli", "ping"], interval_secs = 1, retries = 5 }
internet = false                      # project network only

[services.api]
build = "./api"                       # a folder with a Dockerfile
ports = ["127.0.0.1:8080:8080"]
env = { REDIS = "cache:6379" }        # services reach each other by name
depends_on = ["cache"]                # waits until cache is healthy
replicas = 2
memory_mb = 512
autoscale = { max = 6, cpu = 70, memory = 80 }  # more replicas, up to 6, under load
egress = ["api.github.com:443"]       # the only outside address it may reach
```

Each project has a network of its own. Files that share a `namespace`, wherever they are, reach each other's services
by name; another namespace reaches only what is exported, through `[links]`:

```toml
# ~/work/billing/forge.toml
namespace = "team-a"
[services.db]
image = "postgres:16-alpine"
export = true                         # other namespaces may link it

# ~/src/shop/forge.toml
namespace = "team-a"
[services.api]
env = { DB = "db:5432" }              # billing's db, by its name

# ~/other/forge.toml                  (no namespace: its own, "other")
[links]
db = "team-a/db"                      # every service here reaches db:5432
metrics = "team-a/statsd:8125/udp"    # TCP, and UDP to port 8125
```

Each connection goes to a healthy replica, whether `billing` runs with `up` or `dev`, and no port is published on the
host. See [namespaces and links](skills/forge/reference.md#namespaces-and-links).

With `autoscale`, `forge up` adds replicas, up to `max`, while the healthy ones average more than `cpu` percent of
their CPU, `memory` percent of `memory_mb`, or `pressure` percent of their time waiting for CPU, memory or I/O.
`memory` and `pressure` are optional, and the one that asks for most replicas wins. It removes replicas once fewer
would have done for a minute. `pressure` needs cgroup v2 delegation, as the limits do (see [Limits](#limits)).

| Command | What it does |
|---|---|
| `forge dev` | Runs every service in the foreground with merged logs. Saving a file rebuilds and restarts what depends on it. |
| `forge up -d` | Runs the project in the background and restarts crashed replicas. |
| `forge apply` | Rolls out your edits to `forge.toml` in a running project; saving the file alone changes nothing. An old replica stops only once its replacement has passed its health checks for `interval_secs` × `retries` (at least 5 s); a change whose replicas crash or never get healthy is dropped, and the old one keeps running. A service you remove from the file stops; its named volumes stay. |
| `forge enable` | Starts the project when the machine starts (Linux with systemd). `forge disable` undoes it. |
| `forge ps`, `forge logs` | Show the replicas and the log of a project started with `up -d`. |
| `forge exec -f forge.toml api-1 -- sh` | Opens a shell in a replica. For a `forge dev` service: `forge exec api -- sh`. |
| `forge down` | Stops the project and keeps its volumes. `--volumes` deletes them too. |

[examples/demo](examples/demo) is a working project to start from; it needs Go on the host.
[The reference](skills/forge/reference.md) covers every `forge.toml` field, and
[docs/dev.md](docs/dev.md) covers hot reload and debuggers.

## Build

```sh
forge build -t myapp .
forge run myapp
```

`forge build` uses the folder's `forge.build.toml`, else its `Dockerfile`, else the Cargo, npm, Python or Go
project it finds. Unchanged steps come from the cache. Only a Dockerfile gives an image.

- Dockerfile steps run in containers. Multi-stage builds, build args and cache mounts work; some
  instructions, such as `VOLUME` and `HEALTHCHECK`, stop the build with an error. See
  [what is supported](skills/forge/reference.md#dockerfile).
- `forge.build.toml` and detected steps run **on the host**, not in a container, so build only code you trust.
- `forge cache serve` shares a build cache between machines, and with `--exec` runs build steps too.
  It needs a `--token-file` to listen on anything but loopback.

## More

- **Desktop app:** a small window to manage projects, images and volumes. See [docs/ui.md](docs/ui.md).
- **Kubernetes:** `forge k8s deploy` applies a `forge.toml` to a cluster, and `forge k8s render` prints the manifests.
  It leaves objects alone that forge didn't make for this project, and stops.
- **AI assistants:** `forge mcp` serves forge's commands as MCP tools ([config](examples/mcp.json)), and
  [skills/forge](skills/forge) is a Claude skill. The tools take paths below the directory the server starts in; start
  it with `--allow-host-paths` for others. Build steps run on the host, and a `forge.toml` can mount any of your files.

`forge --help` lists every command.

### Experimental

These work in their own tests but get less attention than `run`, `build`, `dev` and `up`, and may change or go.

- **Several machines:** `forge agent` runs on each node and `forge cluster up` spreads the services over them,
  over TLS. Each agent prints its line for the nodes file, with the key that the controller knows it by.
  Replicas' ports are open on their node's loopback only: the controller reaches them through the agents.
  A service with named volumes stays on the node that has them. `forge apply` rolls out an edit, as with `up`.
  See [examples/cluster](examples/cluster).
- **Kubelet:** `forge cri` serves the Kubernetes CRI. Build with `--features cri`.
- **Windows:** `forge.exe` is the command and the desktop app in one file. It runs Linux images and projects in
  WSL 2, or in a small VM of its own if you choose that, and Windows programs from a folder in an AppContainer. See
  [how, and what doesn't work yet](docs/ui.md#windows).

## Limits

- **Isolation** comes from Linux namespaces, with container root mapped to your own user, and a seccomp filter
  that refuses [dangerous system calls](skills/forge/reference.md#system-call-filter). Root in a container has
  Docker's default capabilities, inside its namespace; `--cap-add` and `cap_add` add more. Don't rely on it to contain hostile code.
- **32-bit programs**: 32-bit x86 ones run on x86_64, and an image with no amd64 build is pulled as 386. 32-bit
  ARM programs on arm64 don't run: the seccomp filter refuses their system calls.
- **CPU and memory limits** apply in `forge up` only and need cgroup v2 delegation. Without it, forge warns and
  runs without limits. To get it: `systemd-run --user --scope -p Delegate=yes forge up`.
- **Process limits**: 4096 per container by default (`--pids`, `pids`). `forge run` sets it without `--net`, `forge up`
  with cgroup v2 delegation of `pids`. Containers of `forge dev`, and of `up` without delegation, have none.
- **Published ports** are TCP, or UDP with `/udp` at the end (`-p 5353:53/udp`). In cluster mode, TCP only.
- **Namespaces and links** carry TCP to any port, and UDP to the one port a link names. Projects on one machine
  only: `forge cluster` ignores them. `forge k8s` deploys to the file's `namespace` and refuses `[links]`.

Images, volumes and caches live in `~/.local/share/forge`, or `$XDG_DATA_HOME/forge` if that is set. Some
files there belong to other user ids; delete them with `forge unshare -- rm -rf PATH`. A container whose `forge run`
was killed with SIGKILL leaves its overlay in `containers/`: the next `forge run` or `forge down` removes it, and
on a cluster node its agent does.

## Architecture

forge is one binary and has no daemon. Every container is a `forge run` process, a child of whatever started it:
your shell, `forge dev`, the `forge up` controller or a cluster agent. The CRI server's are `forge cri --launch`
processes that run the same code. The front ends (desktop app, MCP server) run that same binary with arguments.
`dev`, `up`, `cluster` and `k8s` read `forge.toml` (`config.rs`). Dashed boxes are [experimental](#experimental).

```mermaid
flowchart TB
  subgraph ways["Ways in"]
    cli["forge CLI<br/>lib.rs"]
    app["Desktop app<br/>ui/"]
    mcp["forge mcp<br/>mcp.rs"]
    kubelet["kubelet"]
  end

  subgraph cmds["Commands"]
    build["forge build<br/>build/: adapters, Dockerfile, layers"]
    dev["forge dev<br/>dev/: watch, rebuild, merged logs"]
    up["forge up<br/>orch/up.rs, plan.rs: reconcile loop<br/>health, autoscale, rollouts"]
    keep["keeper for up -d<br/>orch/keep.rs"]
    cluster["forge cluster up<br/>orch/cluster.rs"]
    k8s["forge k8s<br/>k8s/: render, apply"]
    cri["forge cri<br/>cri.rs"]
  end

  subgraph runtime["Runtime"]
    run["forge run<br/>linux.rs: user, mount, pid, net namespaces<br/>seccomp.rs, caps.rs"]
    net["project network<br/>orch/net.rs: DNS, hosts, egress firewall,<br/>namespaces and links"]
    fwd["published ports, load balancer<br/>fwd.rs"]
    image["image pull and push<br/>image.rs, image/"]
  end

  ctr(["container process"])
  store[("~/.local/share/forge<br/>images, layers, build cache,<br/>volumes, project state")]
  registry["OCI registry"]
  cacheserve["forge cache serve<br/>other machine"]
  agent["forge agent<br/>each node, orch/agent.rs"]
  apiserver["Kubernetes API server"]

  app -- "runs forge with args" --> cli
  mcp -- "runs forge with args" --> cli
  cli --> build & dev & up & cluster & k8s & run
  kubelet -- "CRI gRPC" --> cri

  dev --> build
  dev --> run
  keep -- "restarts" --> up
  up --> run & net & fwd
  cluster -- "HTTP over TLS, link.rs" --> agent
  agent --> run
  cri --> run
  k8s -- "server-side apply" --> apiserver

  run --> image
  run --> ctr
  image <--> registry
  image --> store
  build <--> store
  build <-->|remote cache, exec| cacheserve

  classDef exp stroke-dasharray: 5 5
  class cluster,agent,cri,kubelet exp
```

On Windows, `forge.exe` is the command and the desktop app in one file. Linux images run in one of two engines
(`ui/src/engine.rs`), and Windows programs run natively:

```mermaid
flowchart LR
  exe["forge.exe<br/>command + desktop app"]
  wsl["WSL 2<br/>ui/src/wsl.rs: bundled distro"]
  vm["forge's own VM<br/>ui/src/vm/: HCS, 9P share, DNS"]
  vmagent["forge vm-agent<br/>vm.rs"]
  linux["Linux forge<br/>forge run, up, dev ..."]
  native["Windows program<br/>win_native.rs: AppContainer, Job Object"]

  exe --> wsl --> linux
  exe --> vm -- "Hyper-V socket" --> vmagent --> linux
  exe --> native

  classDef exp stroke-dasharray: 5 5
  class exe,wsl,vm,vmagent,linux,native exp
```

### Why it is built this way

- **No daemon.** A container lives exactly as long as the command that started it, and its output goes to that
  terminal. When nothing runs, nothing of forge runs. There is no root-owned socket for others to reach and no
  service to keep up. Where a project must outlive the terminal (`up -d`), a keeper per project does that job, and it
  does too little to fail.
- **No root.** Everything happens in user namespaces, with container root mapped to your own user and the image's
  other users to your `/etc/subuid` range. forge never asks for sudo, so a container can't get more than your user has.
- **One runtime.** `dev`, `up` and cluster agents start each replica as a `forge run` child, and the CRI server runs
  the same code (`linux::run`). The desktop app and the MCP server run forge commands too. So one code path starts
  every container, and each front end can do only what the command line can.
- **Desired state.** `forge up` doesn't run steps one after another. Each pass compares `forge.toml` with what runs
  and does the difference, so a crash, `forge apply` and a scale change all go through the same loop. The comparison
  (`orch/plan.rs`) has no side effects, which keeps it unit-tested, and `forge cluster up` uses it unchanged.
- **Cache by content.** A build step's key is a hash of everything it depends on, so the same step never runs twice, on
  this machine or on any machine that shares the cache.

### How `forge run` starts a container

1. **Image.** The image is pulled from its registry, each blob checked against its sha256, and its layers unpacked
   into one `rootfs/` under `images/` in the data folder (`image.rs`).
2. **Ports.** Published ports are bound while forge is still in the host's network namespace, so the sockets stay
   there.
3. **Namespaces.** forge enters new user, mount, pid, uts, ipc and network namespaces. `newuidmap` and `newgidmap`
   map your `/etc/subuid` and `/etc/subgid` ranges into the user namespace (`linux.rs`).
4. **Root filesystem.** The first child becomes PID 1. It mounts an overlay over the image's `rootfs/`, with its
   writes in `containers/`, then `/proc`, `/sys`, `/dev` and the volumes, and `pivot_root`s into it.
5. **Lockdown.** It installs the seccomp filter (`seccomp.rs`), limits capabilities (`caps.rs`), clears forge's
   environment and starts the command. PID 1 stays as a tiny init that passes on signals and reaps orphans.
6. **Port forwarding.** A second child, inside the container's network namespace, carries connections from the host
   sockets to the container's loopback with a few epoll loops (`fwd.rs`).
7. **Exit.** forge exits with the command's exit code and deletes the overlay. If forge itself is killed, the kernel
   kills PID 1, and with it the whole pid namespace.

### How `forge up` runs a project

1. **Network.** A `forge net` holder process owns the project's user and network namespaces. Each replica joins
   them with a veth pair of its own, so every packet, replica to replica too, passes the holder's nftables rules
   (`internet`, `egress`; never the host's own addresses, which its firewall would take for local traffic). The controller answers the replicas' DNS and keeps their `/etc/hosts` up to date, so
   services reach each other by name (`orch/net.rs`). A `[links]` name, or a service of another file with the
   same `namespace =`, leads to the controller too, which connects to the other project's replica with a socket
   that the other project's holder hands out.
2. **Reconcile.** At least once a second, and whenever a replica exits or a probe is due, `orch/plan.rs`
   compares the services file as last applied, the scale and autoscale with the live replicas. `orch/up.rs` starts,
   stops or replaces replicas to match.
3. **Replicas.** Each replica is a `forge run` child that joins the network. Health probes run inside it, joining its
   namespaces (`orch/health.rs`).
4. **Load balancing.** The controller listens on the published ports and spreads connections over the healthy
   replicas. A replica leaves that list 1 s before it gets SIGTERM, and is killed if it is still running 10 s later.
5. **Other shells.** The controller keeps a state file in `orch/<project>/` in the data folder, which `ps` and
   `down` read.
6. **Background.** With `up -d`, a keeper holds the listening sockets and starts a new controller if the old one dies
   (`orch/keep.rs`). The new one takes over the running replicas with the config last applied, and new connections
   wait in the sockets' queues meanwhile.

`forge cluster up` runs the same loop, but places replicas on nodes and starts them through each node's
`forge agent`, over TLS (`orch/cluster.rs`, `orch/link.rs`).

## Develop

```sh
cargo test
FORGE=$PWD/target/release/forge examples/demo/test.sh   # end to end, after cargo build --release
FORGE=$PWD/target/release/forge tests/mariadb.sh        # run -d, a named volume and, on WSL, a connection from Windows
FORGE=$PWD/target/release/forge tests/images.sh         # 20 popular images, pulls several GB
FORGE=$PWD/target/release/forge tests/namespace.sh      # files of one namespace reach each other by name
FORGE=$PWD/target/release/forge tests/link.sh           # [links] to another namespace, TCP and UDP
```

Tests that need a root filesystem or the network are skipped unless you set the variable named at the top of
each file in [tests](tests).

## License

[Apache 2.0](LICENSE)

A forge binary also has other people's code in it, whose licenses must travel with it:

- `forge.exe` shows them in Settings and with `forge.exe licenses`. It contains GPL programs, such as the Linux kernel:
  publish `ui/forge-sources.tar`, which `ui/build-windows.sh` makes with the exe, wherever you publish the exe.
- For a Linux build, publish the output of [ui/notices.py](ui/notices.py) with the binary.
