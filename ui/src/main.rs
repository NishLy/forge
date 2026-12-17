use std::{
    env,
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Read},
    path::PathBuf,
    process::{Command, Output, Stdio},
};
#[cfg(target_os = "linux")]
use gtk::prelude::CssProviderExt;
use tauri::{async_runtime::spawn_blocking, ipc::Channel};

#[cfg_attr(windows, path = "term_windows.rs")]
mod term;
#[cfg(windows)]
mod windows;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod engine;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod ports;
#[cfg(windows)]
mod vm;
#[cfg(windows)]
mod wsl;

#[cfg(all(windows, panic = "abort"))]
compile_error!("the engine needs unwinding: build with --profile windows");

type Reply = Result<String, String>;

/// Text files up to this size can be shown and edited.
const MAX_TEXT: u64 = 256 * 1024;

/// The licenses of the software in this exe. Only an exe has it: `ui/build-windows.sh` writes the file.
#[cfg(windows)]
static NOTICES: &str = include_str!("../windows/engine/notices.txt");

/// The title bar in the logo's orange; it is GTK's, so the page's styles don't reach it.
#[cfg(target_os = "linux")]
const TITLE_BAR: &str = "
    .titlebar { background: #ff9a3c; border-color: #e07b1f; box-shadow: none; }
    .titlebar:backdrop { background: #e3a168; }
    .titlebar, .titlebar .title, .titlebar button { color: #241203; text-shadow: none; -gtk-icon-shadow: none; }
";

fn main() {
    #[cfg(windows)]
    if env::args_os().len() > 1 {
        let first = env::args_os().nth(1).unwrap_or_default();
        let done = if first == "licenses" {
            use std::io::Write;
            std::io::stdout().write_all(NOTICES.as_bytes()).map(|_| 0).map_err(Into::into)
        } else if first == vm::HOLD {
            vm::hold()
        } else if forge::needs_linux() {
            engine::run()
        } else {
            forge::main().map(|_| 0)
        };
        std::process::exit(done.unwrap_or_else(|e| {
            eprintln!("Error: {e:?}");
            1
        }));
    }
    #[cfg(windows)]
    windows::hide_console();
    // The commands we start inherit our folder, and would refuse one on a network drive. They get whole paths.
    #[cfg(windows)]
    let _ = engine::dir().and_then(|d| Ok(std::fs::create_dir_all(&d).and_then(|_| env::set_current_dir(d))?));
    // WebKit's GPU buffers add about half a second to the start and 30 MiB; =0 in the environment brings them back.
    #[cfg(target_os = "linux")]
    const DMABUF: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
    #[cfg(target_os = "linux")]
    if std::env::var_os(DMABUF).is_none() {
        // SAFETY: no other thread runs yet.
        unsafe { std::env::set_var(DMABUF, "1") };
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(term::Terminals::default())
        .invoke_handler(tauri::generate_handler![
            about, licenses, engine, choose_engine, set_up_vm, undo_set_up_vm, ps, up, down, scale, restart, create, remove, logs, stats, images, build, pull, rmi, search, volumes, volume_rm,
            open_port, files, file_read, file_write, file_delete, file_export, file_import,
            term::term_open, term::term_write, term::term_resize, term::term_close
        ])
        .setup(|_| {
            #[cfg(target_os = "linux")]
            {
                let css = gtk::CssProvider::new();
                css.load_from_data(TITLE_BAR.as_bytes())?;
                if let Some(screen) = gtk::gdk::Screen::default() {
                    gtk::StyleContext::add_provider_for_screen(&screen, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
                }
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("cannot start the window");
}

#[derive(serde::Serialize)]
struct About {
    app: &'static str,
    forge: String,
    path: PathBuf,
}

#[tauri::command]
async fn about() -> Result<About, String> {
    let version = forge(["--version"]).await?;
    Ok(About { app: env!("CARGO_PKG_VERSION"), forge: version.trim().trim_start_matches("forge ").into(), path: forge_path() })
}

/// The notices of the software in the app, where it has them.
#[tauri::command]
fn licenses() -> Option<&'static str> {
    #[cfg(windows)]
    return Some(NOTICES);
    #[cfg(not(windows))]
    None
}

/// Which Linux engine is used, whether this user may run the VM, and who made the user a Hyper-V administrator:
/// `forge`, `unknown` or nobody. None where there is no choice.
#[tauri::command]
fn engine() -> Option<(&'static str, bool, Option<&'static str>)> {
    #[cfg(windows)]
    return Some((engine::choice(), vm::allowed(), vm::added_by()));
    #[cfg(not(windows))]
    None
}

#[tauri::command]
fn choose_engine(engine: &str) -> Result<(), String> {
    #[cfg(windows)]
    return engine::choose(engine).map_err(|e| format!("{e:#}"));
    #[cfg(not(windows))]
    Err(format!("{engine}: there is no other engine here"))
}

#[tauri::command]
async fn set_up_vm() -> Reply {
    #[cfg(windows)]
    return blocking(|| vm::set_up().map(|_| String::new()).map_err(|e| format!("{e:#}"))).await;
    #[cfg(not(windows))]
    Err("only Windows needs this".into())
}

/// Takes the user out of Hyper-V Administrators again.
#[tauri::command]
async fn undo_set_up_vm() -> Reply {
    #[cfg(windows)]
    return blocking(|| vm::undo_set_up().map(|_| String::new()).map_err(|e| format!("{e:#}"))).await;
    #[cfg(not(windows))]
    Err("only Windows needs this".into())
}

#[tauri::command]
async fn ps() -> Reply {
    forge(["ps", "--json"]).await
}

#[tauri::command]
async fn up(file: String, console: Channel<String>) -> Reply {
    act(["up", "-d", &arg("file", &file)], console).await
}

#[tauri::command]
async fn down(file: String, console: Channel<String>) -> Reply {
    act(["down", &arg("file", &file)], console).await
}

#[tauri::command]
async fn scale(file: String, service: String, replicas: u32, console: Channel<String>) -> Reply {
    act(["scale", &arg("file", &file), "--", &service, &replicas.to_string()], console).await
}

#[tauri::command]
async fn restart(file: String, replica: String, console: Channel<String>) -> Reply {
    act(["restart", &arg("file", &file), "--", &replica], console).await
}

/// `forge create`: a project that runs one image. Returns its services file.
#[tauri::command]
#[allow(clippy::too_many_arguments)] // the form's fields
async fn create(name: String, image: String, ports: Vec<String>, volumes: Vec<String>, env: Vec<String>, cmd: Vec<String>, console: Channel<String>) -> Reply {
    let mut a = vec!["create".to_string()];
    a.extend(ports.iter().map(|v| arg("publish", v)));
    a.extend(volumes.iter().map(|v| arg("volume", v)));
    a.extend(env.iter().map(|v| arg("env", v)));
    if name.starts_with('-') || image.starts_with('-') {
        return Err("The name and the image cannot start with -.".into());
    }
    a.extend([name, image, "--".into()]);
    a.extend(cmd);
    Ok(act(a, console).await?.trim().to_string()) // it may pull the image first
}

#[tauri::command]
async fn remove(project: String, console: Channel<String>) -> Reply {
    act(["rm", "--", &project], console).await
}

#[tauri::command]
async fn logs(file: String, replica: Option<String>) -> Reply {
    let mut a = vec!["logs".to_string(), arg("file", &file), "-n".into(), "500".into()];
    a.extend(replica.map(|r| arg("replica", &r)));
    forge(a).await
}

#[tauri::command]
async fn stats() -> Reply {
    forge(["stats"]).await
}

#[tauri::command]
async fn images() -> Reply {
    forge(["images"]).await
}

/// `forge build` of a Dockerfile's folder. Everything it prints goes to the console, with its steps' output.
#[tauri::command]
async fn build(dir: PathBuf, image: String, stage: String, args: Vec<String>, fresh: bool, console: Channel<String>) -> Reply {
    if !dir.is_absolute() {
        return Err(if cfg!(windows) { "Give the folder's full path, such as C:\\app." } else { "Give the folder's full path, starting with /." }.into());
    }
    let mut a = vec!["build".to_string(), arg("tag", &image)];
    a.extend(args.iter().map(|v| arg("build-arg", v)));
    a.extend((!stage.is_empty()).then(|| arg("target", &stage)));
    a.extend(fresh.then(|| "--no-cache".into()));
    blocking(move || {
        // One pipe for both, so a step's output stays in order.
        let (read, write) = std::io::pipe().map_err(|e| e.to_string())?;
        let mut cmd = command();
        cmd.args(a).arg("--").arg(dir).stdin(Stdio::null()).stdout(write.try_clone().map_err(|e| e.to_string())?).stderr(write);
        let mut child = cmd.spawn().map_err(not_started)?;
        drop(cmd); // our ends of the pipe: reading would never finish
        let mut send = |line| drop(console.send(line));
        let error = read_build(BufReader::new(read), &mut send);
        let status = child.wait().map_err(|e| e.to_string())?;
        if status.success() {
            error.into_iter().for_each(send); // it was a step's after all
            return Ok(String::new());
        }
        reply("build", Output { status, stdout: vec![], stderr: error.join("\n").into_bytes() })
    })
    .await
}

/// Passes lines on, except the last error and what follows it. A step may print lines like that too, so only
/// when the output ends is it known which one is the build's own.
fn read_build(out: impl BufRead, mut send: impl FnMut(String)) -> Vec<String> {
    let mut error: Vec<String> = vec![];
    for line in out.split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line).into_owned();
        if line.starts_with("Error: ") {
            error.drain(..).for_each(&mut send);
            error.push(line);
        } else if error.is_empty() || error.len() >= 20 {
            // forge's own error is short; this was a step's.
            error.drain(..).for_each(&mut send);
            send(line);
        } else {
            error.push(line);
        }
    }
    error
}

#[tauri::command]
async fn pull(image: String, console: Channel<String>) -> Reply {
    act(["pull", "--", &image], console).await
}

#[tauri::command]
async fn rmi(image: String, console: Channel<String>) -> Reply {
    act(["rmi", "--", &image], console).await
}

#[tauri::command]
async fn search(term: String) -> Reply {
    forge(["search", "--", &term]).await
}

#[tauri::command]
async fn volumes() -> Reply {
    forge(["volumes"]).await
}

#[tauri::command]
async fn volume_rm(volume: String, console: Channel<String>) -> Reply {
    act(["volume-rm", "--", &volume], console).await
}

/// Open a published port in the browser.
#[tauri::command]
fn open_port(mut addr: std::net::SocketAddr) -> Result<(), String> {
    if addr.ip().is_unspecified() {
        addr.set_ip([127, 0, 0, 1].into());
    }
    let opener = if cfg!(windows) { "explorer" } else { "xdg-open" };
    let mut child = Command::new(opener).arg(format!("http://{addr}")).spawn().map_err(|e| format!("Cannot run {opener}: {e}"))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Where the file commands look: in a replica of a project, or in a named volume.
#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Place {
    Replica { file: String, name: String },
    Volume(String),
}

fn files_args(place: &Place, op: &[&str], path: &str) -> Vec<String> {
    let mut a = vec!["files".to_string()];
    match place {
        Place::Replica { file, name } => a.extend([arg("file", file), arg("replica", name)]),
        Place::Volume(v) => a.push(arg("volume", v)),
    }
    a.extend(op.iter().map(|s| s.to_string()));
    a.extend(["--".into(), path.into()]);
    a
}

#[tauri::command]
async fn files(place: Place, path: String) -> Reply {
    forge(files_args(&place, &[], &path)).await
}

/// A text file's content; an error says why it can't be shown, so a cut or garbled copy is never saved back.
#[tauri::command]
async fn file_read(place: Place, path: String) -> Reply {
    blocking(move || {
        let mut child = command()
            .args(files_args(&place, &["--cat"], &path))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(not_started)?;
        let mut buf = vec![];
        child.stdout.take().unwrap().take(MAX_TEXT + 1).read_to_end(&mut buf).map_err(|e| e.to_string())?;
        if buf.len() as u64 > MAX_TEXT {
            let _ = child.kill();
            let _ = child.wait();
            return Err("This file is too large to show. Export it instead.".into());
        }
        reply("files", child.wait_with_output().map_err(|e| e.to_string())?)?;
        String::from_utf8(buf).ok().filter(|t| !t.contains('\0')).ok_or_else(|| "This is not a text file. Export it instead.".into())
    })
    .await
}

#[tauri::command]
async fn file_write(place: Place, path: String, text: String) -> Reply {
    blocking(move || {
        let mut child = command()
            .args(files_args(&place, &["--write"], &path))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(not_started)?;
        // Closes stdin when done. If forge failed early, its message says more than our broken pipe.
        let sent = std::io::Write::write_all(&mut child.stdin.take().unwrap(), text.as_bytes());
        reply("files", child.wait_with_output().map_err(|e| e.to_string())?)?;
        sent.map(|_| String::new()).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
async fn file_delete(place: Place, path: String) -> Reply {
    forge(files_args(&place, &["--rm"], &path)).await
}

/// Copy a file out to `to`, a path the user chose in a save dialog.
#[tauri::command]
async fn file_export(place: Place, path: String, to: PathBuf) -> Reply {
    blocking(move || {
        // Through a temp file, so a failed export doesn't leave the chosen one empty.
        let tmp = to.with_file_name(format!(".{}.part", to.file_name().unwrap_or_default().to_string_lossy()));
        let out = File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let done = command().args(files_args(&place, &["--cat"], &path)).stdin(Stdio::null()).stdout(out).output();
        let done = done.map_err(not_started).and_then(|o| reply("files", o));
        let done = done.and_then(|_| std::fs::rename(&tmp, &to).map_err(|e| format!("{}: {e}", to.display())));
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        done.map(|_| String::new())
    })
    .await
}

/// Copy `from`, a path the user chose in an open dialog, to `path`.
#[tauri::command]
async fn file_import(place: Place, path: String, from: PathBuf) -> Reply {
    blocking(move || {
        let input = File::open(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        reply("files", command().args(files_args(&place, &["--write"], &path)).stdin(input).output().map_err(not_started)?)
    })
    .await
}

/// `--name=value`, which forge reads as one option whatever the value starts with.
fn arg(name: &str, value: &str) -> String {
    format!("--{name}={value}")
}

/// `forge exec` of the best shell the image has.
fn shell_args(file: &str, replica: &str) -> [String; 7] {
    ["exec", &arg("file", file), replica, "--", "sh", "-c", "command -v bash >/dev/null && exec bash; exec sh"].map(Into::into)
}

/// On Windows, this app itself.
#[cfg(windows)]
fn forge_path() -> PathBuf {
    env::current_exe().unwrap_or_else(|_| "forge".into())
}

/// The forge next to this app, else the one on PATH.
#[cfg(not(windows))]
fn forge_path() -> PathBuf {
    let next = env::current_exe().map(|e| e.with_file_name("forge")).ok().filter(|f| f.is_file());
    next.or_else(|| env::split_paths(&env::var_os("PATH")?).map(|d| d.join("forge")).find(|f| f.is_file())).unwrap_or_else(|| "forge".into())
}

fn command() -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(forge_path());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    cmd
}

fn not_started(e: std::io::Error) -> String {
    match e.kind() {
        ErrorKind::NotFound => "The forge command was not found. Put it next to this app or in a directory on PATH.".into(),
        _ => format!("Cannot run forge: {e}"),
    }
}

async fn blocking(f: impl FnOnce() -> Reply + Send + 'static) -> Reply {
    spawn_blocking(f).await.map_err(|e| e.to_string())?
}

/// Runs forge on a blocking thread: its stdout, or why it failed.
async fn forge(args: impl IntoIterator<Item = impl Into<String>>) -> Reply {
    let args: Vec<String> = args.into_iter().map(Into::into).collect();
    blocking(move || reply(&args[0], command().args(&args).stdin(Stdio::null()).output().map_err(not_started)?)).await
}

/// Like `forge`, but also sends what it prints on stderr to the console as it arrives, up to the error it ends with.
async fn act(args: impl IntoIterator<Item = impl Into<String>>, console: Channel<String>) -> Reply {
    let args: Vec<String> = args.into_iter().map(Into::into).collect();
    blocking(move || {
        let mut child = command().args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(not_started)?;
        let mut error = vec![];
        // Not lines(): it would stop at a container's output that isn't UTF-8.
        for line in BufReader::new(child.stderr.take().unwrap()).split(b'\n').map_while(Result::ok) {
            if !error.is_empty() || line.starts_with(b"Error: ") {
                error.extend(line);
                error.push(b'\n');
            } else {
                let _ = console.send(String::from_utf8_lossy(&line).into_owned());
            }
        }
        // These commands print a line or two on stdout, so it cannot fill up while we read stderr.
        let mut out = child.wait_with_output().map_err(|e| e.to_string())?;
        out.stderr = error;
        reply(&args[0], out)
    })
    .await
}

fn reply(name: &str, out: Output) -> Reply {
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let err = err.trim().trim_start_matches("Error: ").to_string();
    Err(if err.is_empty() { format!("forge {name} failed: {}", out.status) } else { err })
}

#[cfg(test)]
mod tests {
    #[test]
    fn tells_the_builds_error_from_a_steps() {
        let read = |text: &str| {
            let mut sent = vec![];
            let error = super::read_build(text.as_bytes(), |l| sent.push(l));
            (sent.join("|"), error.join("\n"))
        };
        assert_eq!(read("a\nError: npm\nb\nError: line 2\n\nCaused by:\n  x\n"), ("a|Error: npm|b".into(), "Error: line 2\n\nCaused by:\n  x".into()));
        let many = format!("Error: tsc\n{}", "line\n".repeat(30));
        assert_eq!(read(&many), (format!("Error: tsc{}", "|line".repeat(30)), String::new()));
    }
}
