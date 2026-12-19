<p align="center"><img src="ui/dist/logo.svg" width="112" alt=""></p>

# forge

A container runtime for Linux with no daemon and no root. One binary runs OCI images, builds
Dockerfiles, and runs multi-service projects from a `forge.toml`, with hot reload for development, and
replicas, health checks and rolling updates for running them.

Each container is a child of the command that started it. When nothing runs, forge uses no memory.

```sh
forge run alpine -- echo hi
```

forge is at version 0.1.0, and its commands and file formats may still change.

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

With `autoscale`, `forge up` adds replicas, up to `max`, while the healthy ones average more than `cpu` percent of
their CPU, `memory` percent of `memory_mb`, or `pressure` percent of their time waiting for CPU, memory or I/O.
`memory` and `pressure` are optional, and the one that asks for most replicas wins. It removes replicas once fewer
would have done for a minute. `pressure` needs cgroup v2 delegation, as the limits do (see [Limits](#limits)).

| Command | What it does |
|---|---|
| `forge dev` | Runs every service in the foreground with merged logs. Saving a file rebuilds and restarts what depends on it. |
| `forge up -d` | Runs the project in the background. Restarts crashed replicas, and rolls out changes when you save `forge.toml`. An old replica stops only once its replacement has passed its health checks for `interval_secs` × `retries` (at least 5 s); a change whose replicas crash or never get healthy is dropped, and the old one keeps running. |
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
  A service with named volumes stays on the node that has them. See [examples/cluster](examples/cluster).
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

Images, volumes and caches live in `~/.local/share/forge`, or `$XDG_DATA_HOME/forge` if that is set. Some
files there belong to other user ids; delete them with `forge unshare -- rm -rf PATH`. A container whose `forge run`
was killed with SIGKILL leaves its overlay in `containers/`: the next `forge run` or `forge down` removes it, and
on a cluster node its agent does.

## Develop

```sh
cargo test
FORGE=$PWD/target/release/forge examples/demo/test.sh   # end to end, after cargo build --release
FORGE=$PWD/target/release/forge tests/mariadb.sh        # run -d, a named volume and, on WSL, a connection from Windows
FORGE=$PWD/target/release/forge tests/images.sh         # 20 popular images, pulls several GB
```

Tests that need a root filesystem or the network are skipped unless you set the variable named at the top of
each file in [tests](tests).

## License

[Apache 2.0](LICENSE)

A forge binary also has other people's code in it, whose licenses must travel with it:

- `forge.exe` shows them in Settings and with `forge.exe licenses`. It contains GPL programs, such as the Linux kernel:
  publish `ui/forge-sources.tar`, which `ui/build-windows.sh` makes with the exe, wherever you publish the exe.
- For a Linux build, publish the output of [ui/notices.py](ui/notices.py) with the binary.
