//! `forge up` in the background (`up -d`, MCP `forge_up`) and the log it writes.

use super::{own_project, read_state, state_dir};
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
/// A log that grows past this becomes `NAME.1`, in place of the one before.
const MAX_LOG: u64 = 10 << 20;

/// Where a detached controller's output goes; `forge down` removes it with the project state.
pub(super) fn log_path(file: &Path) -> Result<PathBuf> {
    let (_, project) = own_project(file)?;
    Ok(state_dir(&project).join("up.log"))
}

/// Start `forge up` for `file` (absolute) and its keeper in their own session; returns the keeper and the log.
pub fn spawn_up(file: &Path) -> Result<(Child, PathBuf)> {
    let log = log_path(file)?;
    fs::create_dir_all(log.parent().unwrap())?;
    // Append: if this project is already up, its log stays and `up` adds why it refused.
    let out = fs::OpenOptions::new().create(true).append(true).open(&log)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["up", "--keep", "--file"]).arg(file).stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out);
    // Its own session: neither a Ctrl-C meant for the caller nor the terminal's closing (SIGHUP) reaches it.
    unsafe { cmd.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }) };
    Ok((cmd.spawn()?, log))
}

/// `forge up -d`: return once the controller has written its state file. Until then its log, such as
/// the progress of a pull, is copied to stderr.
pub fn up_detached(file: &Path) -> Result<()> {
    let file = std::path::absolute(file)?;
    Config::load(&file)?; // a bad file fails here, before anything is created
    let (_, project) = own_project(&file)?;
    let before = fs::metadata(log_path(&file)?).map_or(0, |m| m.len());
    let (mut child, log) = spawn_up(&file)?;
    let mut log = File::open(&log)?;
    log.seek(SeekFrom::Start(before))?;
    // No timeout: it may be pulling images.
    let controller = loop {
        if let Some(st) = read_state(&project).filter(|st| st.keeper == Some(child.id())) {
            break st.controller;
        }
        if let Some(status) = child.try_wait()? {
            io::copy(&mut log, &mut io::stderr())?; // says why
            bail!("forge up exited ({status})");
        }
        let _ = io::copy(&mut log, &mut io::stderr());
        thread::sleep(Duration::from_millis(50));
    };
    let _ = io::copy(&mut log, &mut io::stderr());
    println!("forge: project {project} up in the background (controller pid {controller})");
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
        Some(r) => replica_log(&own_project(file)?.1, r),
        None => log_path(file)?,
    };
    if !log.exists() {
        bail!("no log at {}: start the project with `forge up -d` or forge_up first", log.display());
    }
    let text = tail(&log, lines)?;
    let (more, old) = (lines.saturating_sub(text.lines().count()), old(&log));
    Ok(if more > 0 && old.exists() { tail(&old, more)? + &text } else { text })
}

fn old(log: &Path) -> PathBuf {
    let mut p = log.as_os_str().to_owned();
    p.push(".1");
    p.into()
}

/// Start a log afresh once it is large. Its writers must append.
// shortcut: what they write between the copy and the cut is lost, as with logrotate's copytruncate; pipe the output through us if that matters.
pub(super) fn rotate(log: &Path) -> io::Result<bool> {
    if fs::metadata(log)?.len() <= MAX_LOG {
        return Ok(false);
    }
    let old = old(log);
    if let Err(e) = fs::copy(log, &old) {
        let _ = fs::remove_file(&old); // a full disk needs the cut all the more
        eprintln!("forge: {}: {e}; its old lines are gone", log.display());
    }
    File::options().write(true).open(log)?.set_len(0)?;
    Ok(true)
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

/// Copy what a replica appends to its log, open at `path`, to our stdout, until `done` hangs up.
pub fn follow(mut log: File, path: &Path, done: Receiver<()>) {
    loop {
        let more = done.recv_timeout(Duration::from_millis(200)) == Err(RecvTimeoutError::Timeout);
        let _ = io::copy(&mut log, &mut io::stdout().lock());
        if rotate(path).unwrap_or(false) {
            let _ = log.rewind();
        }
        if !more {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn rotates_large_logs() {
        let dir = std::env::temp_dir().join(format!("forge-rotate-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let mut w = File::options().create(true).append(true).open(&log).unwrap();
        w.write_all(&vec![b'x'; MAX_LOG as usize]).unwrap();
        assert!(!rotate(&log).unwrap());
        w.write_all(b"\nlast\n").unwrap();
        assert!(rotate(&log).unwrap());
        w.write_all(b"new\n").unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), "new\n", "goes on at the start");
        assert_eq!(tail(&old(&log), 1).unwrap(), "last\n");
        fs::remove_dir_all(dir).unwrap();
    }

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
