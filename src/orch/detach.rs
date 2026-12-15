//! `forge up` in the background (`up -d`, MCP `forge_up`) and the log it writes.

use super::{project, read_state, state_dir};
use crate::config::Config;
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

/// Log tails and MCP tool output are cut to their last this-many bytes.
pub const MAX_OUTPUT: usize = 16 * 1024;

/// Where a detached controller's output goes; `forge down` removes it with the project state.
fn log_path(file: &Path) -> Result<PathBuf> {
    let (_, project) = project(file)?;
    Ok(state_dir(&project).join("up.log"))
}

/// Start `forge up` for `file` (absolute) in its own session; returns it and its log.
pub fn spawn_up(file: &Path) -> Result<(Child, PathBuf)> {
    let log = log_path(file)?;
    fs::create_dir_all(log.parent().unwrap())?;
    // Append: if this project is already up, its log stays and `up` adds why it refused.
    let out = fs::OpenOptions::new().create(true).append(true).open(&log)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("up").arg("--file").arg(file).stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out);
    // Its own session: neither a Ctrl-C meant for the caller nor the terminal's closing (SIGHUP) reaches it.
    unsafe { cmd.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }) };
    Ok((cmd.spawn()?, log))
}

/// `forge up -d`: return once the controller has written its state file. Until then its log, such as
/// the progress of a pull, is copied to stderr.
pub fn up_detached(file: &Path) -> Result<()> {
    let file = std::path::absolute(file)?;
    Config::load(&file)?; // a bad file fails here, before anything is created
    let (_, project) = project(&file)?;
    let before = fs::metadata(log_path(&file)?).map_or(0, |m| m.len());
    let (mut child, log) = spawn_up(&file)?;
    let mut log = File::open(&log)?;
    log.seek(SeekFrom::Start(before))?;
    // No timeout: it may be pulling images.
    while read_state(&project).is_none_or(|st| st.controller != child.id()) {
        if let Some(status) = child.try_wait()? {
            io::copy(&mut log, &mut io::stderr())?; // says why
            bail!("forge up exited ({status})");
        }
        let _ = io::copy(&mut log, &mut io::stderr());
        thread::sleep(Duration::from_millis(50));
    }
    let _ = io::copy(&mut log, &mut io::stderr());
    println!("forge: project {project} up in the background (controller pid {})", child.id());
    Ok(())
}

/// A replica's own output, when `up` doesn't write to a terminal.
pub fn replica_log(project: &str, name: &str) -> PathBuf {
    state_dir(project).join("logs").join(format!("{name}.log"))
}

/// The last `lines` lines a detached project, or one of its replicas, logged.
pub fn logs(file: &Path, replica: Option<&str>, lines: usize) -> Result<String> {
    let log = match replica {
        Some(r) if r.contains('/') => bail!("bad replica name {r:?}"),
        Some(r) => replica_log(&project(file)?.1, r),
        None => log_path(file)?,
    };
    if !log.exists() {
        bail!("no log at {}: start the project with `forge up -d` or forge_up first", log.display());
    }
    tail(&log, lines)
}

/// Last `lines` lines of a file, capped at MAX_OUTPUT bytes.
pub fn tail(path: &Path, lines: usize) -> Result<String> {
    let read = || {
        let mut f = File::open(path)?;
        // One byte over the cap shows whether a line starts exactly at the cap.
        let from = f.metadata()?.len().saturating_sub(MAX_OUTPUT as u64 + 1);
        f.seek(SeekFrom::Start(from))?;
        let mut bytes = vec![];
        f.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut bytes)?;
        io::Result::Ok((from as usize, bytes))
    };
    let (from, bytes) = read().with_context(|| format!("read {}", path.display()))?;
    let start = bytes.iter().enumerate().rev().filter(|(_, b)| **b == b'\n').nth(lines).map(|(i, _)| i + 1);
    Ok(match start {
        Some(i) => cut(&bytes[i..], 0),
        None => cut(&bytes, from),
    })
}

/// The last MAX_OUTPUT bytes of `b`, noting how many were cut, including `before` bytes already left out ahead of it.
pub fn cut(b: &[u8], before: usize) -> String {
    match b.len().checked_sub(MAX_OUTPUT) {
        Some(over) if over > 0 => format!("[{} bytes cut]\n{}", before + over, String::from_utf8_lossy(&b[over..])),
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Copy what a replica appends to its log to our stdout, until `done` hangs up.
pub fn follow(mut log: File, done: Receiver<()>) {
    loop {
        let more = done.recv_timeout(Duration::from_millis(200)) == Err(RecvTimeoutError::Timeout);
        let _ = io::copy(&mut log, &mut io::stdout().lock());
        if !more {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tails_and_cuts() {
        let dir = std::env::temp_dir().join(format!("forge-tail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("log");
        let tail = |lines| tail(&f, lines).unwrap();
        fs::write(&f, "a\nb\nc\n").unwrap();
        assert_eq!(tail(2), "b\nc\n");
        assert_eq!(tail(9), "a\nb\nc\n");
        let big = vec![b'x'; MAX_OUTPUT + 5];
        assert!(cut(&big, 0).starts_with("[5 bytes cut]\n") && cut(&big, 0).len() == MAX_OUTPUT + 14);
        // Larger than the cap: the last lines are whole, and asking for more says how much is missing.
        let line = "0123456789abcde\n"; // 16 bytes
        fs::write(&f, line.repeat(MAX_OUTPUT / 16 * 3)).unwrap();
        assert_eq!(tail(2), line.repeat(2));
        assert_eq!(tail(MAX_OUTPUT / 16), line.repeat(MAX_OUTPUT / 16));
        assert_eq!(tail(MAX_OUTPUT / 16 + 1), format!("[{} bytes cut]\n{}", MAX_OUTPUT * 2, line.repeat(MAX_OUTPUT / 16)));
        fs::remove_dir_all(dir).unwrap();
    }
}
