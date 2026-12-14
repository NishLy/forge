# fastcon dev

`fastcon dev [-f fastcon.toml] [--only svc] [--debug svc]` runs every service in `fastcon.toml` in the
foreground. There is no daemon: each service is a child `fastcon run`, and Ctrl-C (or SIGTERM) stops
them all in reverse start order.

- **Order and health.** Services start in `depends_on` order. A dependent starts only when its
  dependencies are healthy: their `health.cmd` exits 0 inside the container (tried `retries` times,
  `interval_secs` apart), or, without a health check, the container is up and its first published port
  holds a TCP connection open.
- **Logs.** All stdout/stderr is merged, each line prefixed with `svc |` (colored on a terminal).
  `--only svc` shows one service's lines.
- **Hot reload.** Changes under a service's `watch` paths or `build` dir (ignoring `target/`, `.git/`,
  `node_modules/`) are debounced for 200 ms, then that service is rebuilt (if it has `build`) and it and
  everything that depends on it are restarted. Other services keep running. If the build fails, the old
  version keeps running.
- **Builds.** For now a `build` service runs `sh build.sh` in its build dir, which must leave a root
  filesystem in `<build>/rootfs`. This will become `fastcon build` (Phase 2).
- **env.** `env` is applied by running the command under `env K=V ...`, so the image needs an `env`
  binary.
- `replicas` is ignored: dev runs one container per service.

## Getting a shell or a debugger

`fastcon exec <svc> -- cmd` runs a command inside a running service: it joins the user, mount, pid,
uts, ipc and net namespaces of the service's PID 1 (found through
`$XDG_DATA_HOME/fastcon/dev/<svc>.pid`).

```sh
fastcon exec web -- sh
fastcon exec db -- redis-cli info
```

`--debug svc` keeps that service attached to your terminal with stdin, so interactive debuggers that
read the terminal work (`breakpoint()` in Python, for example). Its output is not prefixed.

To attach an IDE debugger, have the service listen for the debugger on a port and publish it.
Debug servers must listen on `0.0.0.0` or `127.0.0.1` inside the container; fastcon forwards the host
port to the container's loopback.

```toml
[services.web]
image = "python:3-alpine"
cmd = ["sh", "-c", "pip install debugpy && python -m debugpy --listen 0.0.0.0:5678 app.py"]
ports = ["8000:8000", "5678:5678"]   # app port first: it is the one health-gated
volumes = ["./web:/app"]
watch = ["web"]
```

Then attach your editor to `localhost:5678` (VS Code: a "Python: Remote Attach" configuration with
`pathMappings` from `${workspaceFolder}/web` to `/app`). The same works for `node --inspect=0.0.0.0:9229`,
`dlv --headless --listen=:2345` and `gdbserver :1234`. Each restart from hot reload drops the debugger
connection; reattach after it.
