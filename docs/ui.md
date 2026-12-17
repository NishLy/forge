# forge desktop app

`ui/` is a small Tauri 2 window over the `forge` command, for Linux and [Windows](#windows). It lists projects, starts and stops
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

## Windows

On Windows the app and the `forge` command are one file. Build it with Docker, which is all it needs:

```sh
ui/build-windows.sh    # writes ui/forge.exe
```

`forge.exe` without arguments opens the window; with arguments it is the command, such as `forge.exe build .`.
The window needs the Microsoft Edge WebView2 Runtime, which Windows 11 has. A console window may flash when
you open the app from Explorer.

`run` of a folder of Windows programs, `build` without a Dockerfile and `cache serve` run on Windows itself.
Everything else runs in a Linux engine, which you choose in Settings (or with `FORGE_ENGINE=vm` or `wsl` for one
command). Each engine has its own images, volumes and projects.

**WSL 2** is the default. Without WSL, install it with `wsl --install --no-distribution` as administrator and
restart Windows; until then, commands that need Linux say so and change nothing. forge sets up its own distro,
`forge-engine`; `wsl --unregister forge-engine` deletes it with its images and volumes.

**forge VM**, only if you choose it, is a small virtual machine of forge's own for PCs without WSL. It was the default
before: a PC that has its disk goes on using it until you choose WSL 2, and nothing moves from one engine to the other.
It starts with the first command, in about a second, and ends when nothing has run in it for a minute; the open window
counts as use. It needs Windows 11 with virtualization on in the firmware, and the right to run virtual machines:
*Set up* in Settings turns on Virtual Machine Platform and adds you to the Hyper-V Administrators group, once, as
administrator. **Every program you run then has that right too, which is close to being an administrator**, until you
leave the group. Its files are in `%LOCALAPPDATA%\forge\vm`: `disk.vhdx` has the images and volumes, and `vm.log` says
what went wrong. The space of what you delete goes back to Windows within a few minutes. Names resolve as they do on
Windows, also those that only a VPN knows; on older builds of Windows, only Windows' first DNS server is asked.

To take the right back, also after changing to WSL 2, use *Leave the group* in Settings, or run this in PowerShell as
administrator, and sign out of Windows and in again:

```powershell
Remove-LocalGroupMember -SID S-1-5-32-578 -Member "$env:COMPUTERNAME\YOUR-USER-NAME"
```

The VM then doesn't start any more, but its disk stays; setting it up again brings everything back. forge notes when
it added you. An older version didn't, so the app asks you to be sure that no other program needs the group.

The VM is `Vmmem` in Task Manager. It takes memory as it needs it, up to half of the PC's and at most 8 GB;
`FORGE_VM_MEMORY=16` in your environment variables makes that 16 GB from its next start, and an empty VM a bit larger.

Logins for private registries: the engine reads `%USERPROFILE%\.docker\config.json` (or the folder in `DOCKER_CONFIG`),
if that file itself has one under `auths`. With `credsStore` in it, as Docker Desktop writes, the login is in Windows'
credential store, which forge doesn't read. To push you can also set `FORGE_REGISTRY_USER` and
`FORGE_REGISTRY_PASSWORD`; only commands that push pass them on.

Published ports are on this PC's `localhost` only. When another program has a port already, the forge VM can't use it:
`up`, `dev`, `run` and `ps` say so, and forge takes the port as soon as it is free. Not working on Windows:

- `build --remote-cache` and `--remote-exec` without a Dockerfile.
- `run -p` and `--net` for Windows programs, and `run` of a folder that holds a Linux root filesystem.
- `k8s deploy` and `status` don't find `%USERPROFILE%\.kube\config` by themselves: give it with `--kubeconfig`.
- Network drives and removable disks: the Linux engines can't reach them, so forge refuses to run Linux containers
  from a folder there. Work in a folder on a disk of the PC. The forge VM has the disks that were there when it started.
- In the forge VM, symbolic links that containers make in folders of `C:\` are Linux links, like WSL's: containers
  follow them, Windows programs can't.

`ui/windows/test-vm.sh` checks the VM's Linux side on a Linux machine with KVM.

`ui/windows/WebView2Loader.dll` is Microsoft's, from the `webview2-com-sys` crate. It is inside the exe, which
writes it to `%LOCALAPPDATA%\dev.forge.ui` when the window opens.

`ui/build-windows.sh` also makes `ui/forge-sources.tar`: the source of every Alpine package in the engine, kernel
included, with Alpine's recipes and patches. The GPL asks for it, so publish it next to each `forge.exe`, from the same
build. The first build downloads a few hundred MB for it; later ones only what changed.
`ui/notices.py` collects the license texts that go into the exe, and fails if a crate has none.

## What it does

| Screen | Actions |
|---|---|
| Containers | Start and stop projects and single services, set replica counts, restart a container, open a published port in the browser, add a `forge.toml`. |
| A container | Logs, Exec (a real terminal), Files (browse, edit, import, export, delete), Stats, Volumes. |
| Images | Pull, build from a Dockerfile, run, delete. |
| Volumes | Browse and edit files, delete. |
| Docker Hub | Search, pull, run. |
| Settings | Theme, text size, versions, and on Windows the engine and the licenses of the software in the exe. |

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
- A service's replica count set here lasts until the project stops; then the file's count applies again. With
  `autoscale` in the file, forge goes on from the count you set.
- Changes to files in a container are lost when it is replaced, unless they are in a volume.
- Deleting a volume deletes its data for good. The app asks first, and forge refuses while the project runs.
- Logs show the last 500 lines, at most 16 KiB. A container has its own log when its project was started
  here, with `up -d`, or with output that isn't a terminal. A log file that grows past 10 MB becomes `NAME.log.1` and starts afresh; stopping a project
  deletes them.
- Memory is the sum of the processes' resident memory, or the cgroup's figure for services with limits.
- Containers of `forge dev` and of `forge run` without `-d` are not listed.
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
