# forge dev

`forge dev [-f forge.toml] [--only svc] [--debug svc]` runs every service in `forge.toml` in the
foreground. There is no daemon: each service is a child `forge run`, and Ctrl-C (or SIGTERM) stops
them all in reverse start order.

- **Order and health.** Services start in `depends_on` order. A dependent starts only when its
  dependencies are healthy: their `health.cmd` exits 0 inside the container (tried `retries` times,
  `interval_secs` apart), or, without a health check, the container is up and its first published port
  holds a TCP connection open.
- **Logs.** All stdout/stderr is merged, each line prefixed with `svc |` (colored on a terminal).
  `--only svc` shows one service's lines.
- **Hot reload.** Changes under a service's `watch` paths or `build` dir (ignoring `target/`, `.git/`,
  `node_modules/`, `__pycache__/`) are debounced for 200 ms, then that service is rebuilt (if it has `build`) and it and
  everything that depends on it are restarted. Other services keep running. If the build fails, the old
  version keeps running. A file saved during a build or restart causes another one. On Windows, files on `C:\` and other drives are checked every half second or more,
  depending on how many there are.
- **Builds.** A `build` service's dir is built with `forge build` (steps from its
  `forge.build.toml`, else its `Dockerfile`, else a detected Cargo/npm/Python/Go project). A Dockerfile
  gives the image to run; steps must produce a `rootfs` directory there. Each container gets a
  copy of it as its root, so what it writes there is gone when it ends: keep data in a volume. Unchanged sources are cache hits.
- `replicas` is ignored: dev runs one container per service.

## Getting a shell or a debugger

`forge exec <svc> -- cmd` runs a command inside a running service: it joins the user, mount, pid,
uts, ipc and net namespaces of the service's PID 1 (found through
`$XDG_DATA_HOME/forge/dev/<svc>.pid`).

```sh
forge exec web -- sh
forge exec db -- redis-cli info
```

`--debug svc` keeps that service attached to your terminal with stdin, so interactive debuggers that
read the terminal work (`breakpoint()` in Python, for example). Its output is not prefixed.

To attach an IDE debugger, have the service listen for the debugger on a port and publish it.
Debug servers must listen on `0.0.0.0` or `127.0.0.1` inside the container; forge forwards the host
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
