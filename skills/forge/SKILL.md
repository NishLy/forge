---
name: forge
description: Use forge, a daemonless rootless container runtime for Linux. Use when running containers without root or Docker, writing or fixing a forge.toml, running services with `forge dev` (hot reload) or `forge up`/`ps`/`logs`/`down`, setting per-service network rules (internet, egress, ingress), using `forge build` caching or forge.build.toml steps, or debugging forge errors (user namespaces, AppArmor, subuid, cgroups, egress denials).
---

# forge

A daemonless, rootless container runtime. Every container is a `forge run` process; `dev` and `up`
are foreground controllers that start those processes. The data (images, build cache, volumes, state)
lives in `$XDG_DATA_HOME/forge` (default `~/.local/share/forge`). Everything except `run` on a
rootfs dir and `build` is Linux only.

## Prefer the MCP tools when they're available

If `forge_*` tools are available (`forge mcp`), use them instead of the shell:

- `forge_up` starts the project detached and waits for it to be healthy. Running `forge up` in a
  shell blocks until Ctrl-C; `forge up -d` doesn't, but returns before the replicas are healthy.
- `forge_run` is for one-shot commands only, with a timeout.
- Volumes, rootfs directories, projects and services files must be below the directory the server was started in,
  unless the user started it as `forge mcp --allow-host-paths`. Build steps and a forge.toml's volumes aren't limited.
- `forge_validate_config` checks a forge.toml before you start anything.
- `forge_logs` reads the log of a project that `forge_up` or `forge up -d` started.
- `forge_down` with `volumes: true` deletes data. Use it only when the user asked for that.

## Commands

| Command | What it does |
|---|---|
| `forge run [--name N] [-v HOST:CTR[:ro]] [-p [IP:]HOST:CTR] [-e K=V] IMAGE\|ROOTFS -- cmd...` | Run one container in the foreground. Pulls the image if it isn't cached. The cmd replaces the image CMD and keeps the ENTRYPOINT. Exit code = the command's. A HOST without a `/` is a named volume, kept for the next run with that `--name`. |
| `forge run -d --name N ... IMAGE [-- cmd...]` | The same in the background: `forge create` and `forge up -d` in one, so it is the project N. `forge rm N` stops and deletes it; its named volumes stay. |
| `forge pull IMAGE` | Download or refresh an image (`alpine`, `redis:alpine`, `ghcr.io/org/app:tag`). |
| `forge build [DIR] [-j N] [--remote-cache URL]` | Incremental, content-addressed build: `forge.build.toml` steps, else the `Dockerfile`, else detected Cargo/npm/Python/Go. |
| `forge build [DIR] [-t NAME] [--build-arg K=V] [--no-cache]` | With a Dockerfile: makes a local image that `forge run NAME` and `forge.toml` take. The last line is `image NAME`. |
| `forge cache prune` | Delete the build cache: steps, Dockerfile layers, compiler caches. Images and containers stay. |
| `forge dev [-f FILE] [--only SVC] [--debug SVC]` | Run all services in the foreground, merged logs, hot reload on file changes. |
| `forge exec SVC -- cmd...` | Run a command inside a service started by `forge dev`. |
| `forge exec -f FILE REPLICA -- cmd...` | The same in a replica started by `forge up`, e.g. `api-1`. |
| `forge up [-f FILE] [-d]` | Run the services with replicas, health checks and rolling updates. Foreground until Ctrl-C or `forge down`; `-d` runs it in the background and returns once it has started (images pulled, services built), or fails with the end of the log. |
| `forge apply [-f FILE]` | Have a running `up` or `cluster up` load the file again and roll out what changed. Saving the file alone changes nothing. |
| `forge ps [-f FILE]` | Show the replicas of an `up` project, from any shell. |
| `forge ps --json` | Every project's replicas as a JSON array (no `-f`). |
| `forge enable [-f FILE]` | Start the project when the machine starts, with a systemd user service `forge-<project>`. `forge disable` undoes it. Neither starts or stops it now. |
| `forge logs [-f FILE] [-n LINES]` | The end of the log (default 100 lines, at most 16 KiB) of a project started with `up -d` or `forge_up`. |
| `forge logs --replica api-1` | Only that replica's output. |
| `forge scale [-f FILE] SVC N` | Run N replicas until the project stops; 0 stops the service. With `autoscale`, the count to go on from. |
| `forge restart [-f FILE] REPLICA` | Restart one replica. |
| `forge create NAME IMAGE [-p] [-v] [-e] [-- cmd]` | Write a one-image project and print its file for `up -d -f`. `forge rm NAME` stops and deletes it. |
| `forge images`, `forge volumes`, `forge stats`, `forge search TERM` | JSON lists: images, named volumes, live counters, Docker Hub results. |
| `forge rmi IMAGE`, `forge volume-rm PROJECT/NAME` | Delete an image or a volume that is not in use. |
| `forge files --replica R \| --volume P/N [--cat \| --write \| --rm] PATH` | List a directory, or read, write (from stdin) or delete a file. |
| `forge down [-f FILE] [--volumes]` | Stop an `up` project. `--volumes` also **deletes** its named volumes. |
| `forge unshare -- cmd...` | Run a host command as root of forge's user namespace, e.g. to delete subuid-owned files. |
| `forge mcp [--allow-host-paths]` | Serve the commands above as MCP tools over stdio. |

`-f` defaults to `forge.toml`. The project name is the name of that file's directory.

## forge.toml in brief

```toml
[services.db]
image = "redis:alpine"                      # or build = "./dir" (exactly one of the two)
cmd = ["redis-server", "--appendonly", "yes"]
volumes = ["data:/data"]                    # name:/path is a named volume; ./x:/path or /abs:/path is a bind mount
health = { cmd = ["redis-cli", "ping"], interval_secs = 1, retries = 5 }
internet = false                            # project network only

[services.api]
build = "./api"                             # a Dockerfile, or steps that produce ./api/rootfs
cmd = ["/api"]
ports = ["127.0.0.1:8080:8080"]
env = { DB = "db:6379" }                    # services reach each other by name
depends_on = ["db"]
replicas = 2                                # `up` only; `dev` runs one
watch = ["api"]                             # `dev`: changes here rebuild and restart
egress = ["api.github.com:443"]             # the only internet destinations allowed
cpus = 0.5                                  # `up` only, needs cgroup delegation
memory_mb = 256
```

[reference.md](reference.md) documents every field, the defaults, the rules and forge.build.toml.
Run `forge_validate_config` (or `forge up`, which validates first) after you edit the file.
Unknown keys are errors.

## Workflows

**Develop with hot reload.** Run `forge dev`. Services start in `depends_on` order, and each waits
until its dependencies are healthy. A change under a service's `watch` paths or `build` dir rebuilds
that service, then restarts it and everything that depends on it. If the build fails, the old version
keeps running. Use `--only api` to filter the logs. `forge exec api -- sh` opens a shell inside a
service. `--debug api` attaches stdin, for `breakpoint()`-style debuggers.

**Run like production.** `forge up` (in its own terminal, with `-d`, or with `forge_up`), then `forge ps`
from another shell, then `forge down`.
- Replicas sit behind the published port. The controller listens on it and spreads connections over
  the healthy replicas.
- A replica that crashes or finishes (exit status 0) is restarted with backoff (1s, 2s, 4s … up to 30s). One that fails its health
  check `retries` times in a row is replaced.
- **Crash loops:** `forge ps` says why a service's replicas keep ending (exit status, last line of output) and calls it
  `crash loop` from the fifth failure in a row; `forge_up` returns then instead of waiting. forge keeps
  retrying. Applying an edit to the service, or `forge scale` to 0 and back, starts it at once. A minute of healthy
  running clears the count.
- **If the controller dies** under `up -d`, forge starts a new one, which takes over the running replicas. Open connections
  are cut; new ones wait for it. A foreground `forge up` has no such help: the next `up` stops what it left and starts anew.
- **Checked before starting:** `up` refuses a command that isn't in the image and a volume that can't be
  mounted. On a running project such an edit is logged when applied, and the old config stays.
- **Rolling update:** edit forge.toml while `up` runs, then run `forge apply`. It reloads the file, and each service
  whose spec changed (image, cmd, env, ports, volumes, limits, build output) is replaced one replica at
  a time. An old replica stops only after its replacement has passed every check for `interval_secs` ×
  `retries` (15 seconds by default, at least 5), as long as its checks need to call it unhealthy. If a new
  replica crashes or never gets healthy before the last old one is gone, the update is aborted and forge goes on
  with the old spec until an applied edit changes the service. `cluster up` does the same, but counts only the
  time, as its agents don't report a single failed check.
- `up` builds `build` services when it starts and whenever forge.toml changes, but not when a source
  file changes. Use `dev` for that, or touch forge.toml.

**Named volumes.** `volumes = ["pgdata:/var/lib/postgresql/data"]`. The data lives in
`$XDG_DATA_HOME/forge/volumes/<project>/pgdata`. Replicas share it, and it survives `down`. Only
`down --volumes` deletes it.

**Project network.** In `dev` and `up`, every service is on 10.88.0.0/16 and reachable by its service
name (`redis://cache:6379`). In `up` that name is one fixed address, and each new connection to it goes to the next
healthy replica (per connection, not per request: an HTTP/2 client stays on one); `cache-1` names one replica. `ingress = ["web"]` lets only `web` connect to a service.
`internet = false` cuts a service off from outside, but it stays on the project network. `egress`
allow-lists outside destinations.

**Build caching.** `forge build DIR` hashes each step's inputs and restores the outputs of unchanged
steps from the cache. `--remote-cache http://host:port` shares that cache (bazel-remote layout). A
`forge.build.toml` adds steps or overrides detected ones (see the reference).

**Dockerfiles.** Each step is a cached layer, run in a container; stages the last one doesn't need are
skipped. `--target STAGE` builds an earlier stage instead of the last. Go's compile cache and Go, Cargo, npm and pip downloads are kept between builds without asking;
for others, and for Cargo's `target`, use `RUN --mount=type=cache,target=…`. Each project has its own; `id=NAME` shares one between projects. Unsupported instructions and
flags fail the build; the reference lists what works.

## Troubleshooting (details in reference.md)

- **`unshare: EPERM`, or `uid_map` errors with an AppArmor hint**: Ubuntu 23.10+ restricts
  unprivileged user namespaces. The error prints a one-time AppArmor profile command. It needs root,
  so ask the user to run it.
- **`setuid ... (needs a /etc/subuid range)`**: the user has no `/etc/subuid`/`/etc/subgid` range, so
  only uid 0 exists in containers, and images that switch user fail. Add a range and install
  `newuidmap` (the uidmap package).
- **Permission denied deleting files under `~/.local/share/forge`**: subuids own them. Use
  `forge unshare -- rm -rf PATH`.
- **`warning: cpu limits need cgroup v2 delegation`**: `cpus`/`memory_mb` were skipped. Run
  `systemd-run --user --scope -p Delegate=yes forge up`.
- **Internet works for TCP but not ping or UDP**: the log says `internet via the built-in relay (TCP
  and DNS only)`. Install `pasta` (the passt package) for full internet.
- **A connection fails and the log says `forge: egress denied: SVC -> IP:PORT`**: add the
  destination to that service's `egress`. Name rules only match addresses that the container got from
  DNS for that name.
- **`project X is already up`**: run
  `forge down -f FILE` first.
- **`X is not running under forge dev`**: pass `-f FILE` and a replica name (`api-1`) for a project started with `up`.
