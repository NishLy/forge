# forge desktop app

`ui/` is a small Tauri 2 window over the `forge` command, for Linux. It lists projects, starts and stops
them, and shows their replicas and log. It has no daemon and keeps no state of its own beyond the list
of `forge.toml` files you added.

## Build

```sh
sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev libdbus-1-dev
cd ui && cargo build --release
node check.mjs    # checks the frontend's helpers
```

The frontend is plain files in `ui/dist`, embedded in the binary. The Tauri CLI and npm are not needed.

## Run

```sh
ui/target/release/forge-ui
```

The app runs the `forge` in its own directory, else the one on `PATH`. An app started from a desktop
launcher may have a shorter `PATH` than your shell (often without `~/.cargo/bin`), so keeping the two
binaries together is the safe choice.

## Behavior

- **Add project** picks a `forge.toml`. Its × button removes it from the list, and only from the list. The
  button is there while forge has no recorded state for the project.
- A project you start or stop here stays listed, so you can start it again.
- **Start** is `forge up -d`, **Stop** is `forge down`. The app never passes `--volumes`, so it cannot
  delete volumes.
- Closing the window leaves projects running. If you close it while a project is still starting, that
  `forge up -d` is no longer watched and its error, if any, is lost.
- The log is the last 200 lines. It follows new output unless you scroll up.
