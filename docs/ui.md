# forge desktop app

`ui/` is a small Tauri 2 window over the `forge` command, for Linux. It lists projects, starts and stops
them, and manages their containers, images and volumes. It has no daemon and keeps no state of its own
beyond the list of `forge.toml` files you added and your settings.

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

The app turns off WebKit's GPU buffers, because it then starts faster and uses less memory. If scrolling is
slow on your machine, start it with `WEBKIT_DISABLE_DMABUF_RENDERER=0` to turn them on again.

## What it does

| Screen | Actions |
|---|---|
| Containers | Start and stop projects and single services, set replica counts, restart a container, open a published port in the browser, add a `forge.toml`. |
| A container | Logs, Exec (a real terminal), Files (browse, edit, import, export, delete), Stats, Volumes. |
| Images | Pull, build from a Dockerfile, run, delete. |
| Volumes | Browse and edit files, delete. |
| Docker Hub | Search, pull, run. |
| Settings | Theme, text size, versions. |

Every action is a `forge` command, so the same can be done in a shell: see `forge --help`.

## Good to know

- **Run** writes a small `forge.toml` for the image (`forge create`) and starts it. **Delete** stops it and
  removes that file; its image and volumes stay.
- **Build…** runs `forge build` on a folder with a Dockerfile and gives the image the name you choose. **Stage** builds
  an earlier stage than the last. Steps that
  didn't change are reused. The step it is at shows on the page and all output is in the Console. An image that
  a running container uses can't be replaced: stop the container first. A build can't be cancelled from the app.
- forge keeps replicas running. An image whose command ends, such as `hello-world`, is started again and
  again until you stop it. The log says "finished" for a normal end and "crashed" for any other. Under such a
  container the list shows how it ended and the last line it printed, and from the fifth time in a row the status
  is "crash loop". Stop and start the service to try again at once.
- **Run** checks the command and volumes before it creates anything: the program must be in the image, host paths must
  exist, and a lone shell or interpreter such as `python3` is refused, since it needs a terminal. A wrong argument
  only shows once the container runs.
- A service's replica count set here lasts until the project stops; then the file's count applies again.
- Changes to files in a container are lost when it is replaced, unless they are in a volume.
- Deleting a volume deletes its data for good. The app asks first, and forge refuses while the project runs.
- Logs show the last 500 lines, at most 16 KiB. A container has its own log when its project was started
  here, with `up -d`, or with output that isn't a terminal. Log files are not rotated; stopping a project
  deletes them.
- Memory is the sum of the processes' resident memory, or the cgroup's figure for services with limits.
- Containers of `forge dev` and `forge run` are not listed.
- A project you added, or stopped here, stays listed; **Remove** only takes it off the list.
- The bar at the bottom shows the CPU and memory of all running containers together; 100% CPU is one core.
- The **Console** shows what you asked forge to do and what it printed, such as the progress of a pull. It opens
  by itself when there is an error, keeps the last 1000 lines, and is emptied when the app closes. What
  containers print is on their Logs tab.
- **Settings** has the theme and the text size of logs, the file editor and the terminal, and shows which `forge`
  the app uses. File dialogs always follow the desktop, and the Exec terminal is always dark.
- Closing the window leaves projects running. If you close it while one is still starting, the error, if
  any, is lost.

`ui/dist/vendor` holds [xterm.js](https://xtermjs.org) (MIT), the terminal on the Exec tab.
