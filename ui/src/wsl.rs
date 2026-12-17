//! Linux containers on Windows: the exe carries the Linux forge and a small distro for it, and runs the commands
//! that need Linux there, in WSL 2.

use anyhow::{Context, Result, bail};
use std::{
    env,
    fs::{self, File},
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};
use windows_sys::{Win32::System::Console::SetConsoleCtrlHandler, core::BOOL};

const DISTRO: &str = "forge-engine";
/// Both from build-windows.sh. shortcut: an update replaces only forge, so a changed distro reaches new installs only;
/// when that matters, send its files the same way.
static ROOTFS: &[u8] = include_bytes!("../windows/engine/distro.tar.gz");
static FORGE: &[u8] = include_bytes!("../windows/engine/forge.gz");
pub const ID: &str = include_str!("../windows/engine/id");

fn wsl() -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.env("WSL_UTF8", "1");
    cmd
}

/// Runs the Linux forge with these arguments; its exit code.
pub fn run(args: Vec<String>, vars: Vec<(&str, String)>) -> Result<i32> {
    install()?;
    // Ctrl-C is for the Linux side, which answers with its exit code. A handler, as ignoring would be inherited.
    unsafe extern "system" fn ignore(_: u32) -> BOOL {
        1
    }
    unsafe { SetConsoleCtrlHandler(Some(ignore), 1) };
    let status = wsl()
        .args(["-d", DISTRO, "-u", "root", "--exec", "/usr/local/bin/engine"])
        .args(args)
        .env("WSLENV", vars.iter().map(|(k, _)| format!("{k}/u")).collect::<Vec<_>>().join(":"))
        .envs(vars)
        .status()
        .context("start wsl.exe")?;
    Ok(status.code().unwrap_or(1))
}

/// Creates the distro, or updates the forge in it, if this exe hasn't yet.
fn install() -> Result<()> {
    let dir = PathBuf::from(env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?).join("forge").join("wsl");
    let (disk, id) = (dir.join("ext4.vhdx"), dir.join("id"));
    let ready = || disk.exists() && fs::read_to_string(&id).is_ok_and(|i| i == ID);
    if ready() {
        return Ok(());
    }
    fs::create_dir_all(&dir)?;
    // The app starts several commands at once.
    let lock = File::create(dir.join("lock"))?;
    lock.lock()?;
    if ready() {
        return Ok(());
    }
    if !disk.exists() {
        eprintln!("forge: setting up the Linux engine (once)");
        let tar = dir.join("distro.tar.gz");
        fs::write(&tar, ROOTFS)?;
        let out = wsl().args(["--import", DISTRO]).arg(&dir).arg(&tar).args(["--version", "2"]).stdin(Stdio::null()).output();
        let _ = fs::remove_file(&tar);
        let failed = match out {
            Ok(out) if out.status.success() => None,
            Ok(out) => Some(String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).trim().to_string()),
            Err(e) => Some(format!("wsl.exe: {e}")),
        };
        if let Some(said) = failed {
            bail!(
                "Linux containers need WSL 2, which is missing or doesn't work here. To install it, run `wsl --install --no-distribution` in a terminal as administrator and restart Windows. Where WSL can't be used, choose the forge VM in the app's Settings, which says what right it needs.\n{said}"
            );
        }
    }
    // Under a new name first: containers may be running the old one.
    let put = "cd /usr/local/bin && gzip -dc > forge.new && chmod 755 forge.new && mv -f forge.new forge";
    let mut child = wsl().args(["-d", DISTRO, "-u", "root", "--cd", "/", "--exec", "sh", "-c", put]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().context("start wsl.exe")?;
    let sent = child.stdin.take().unwrap().write_all(FORGE);
    let status = child.wait()?;
    if !status.success() {
        bail!("cannot put the Linux forge into WSL ({status})");
    }
    sent?;
    fs::write(&id, ID)?;
    Ok(())
}
