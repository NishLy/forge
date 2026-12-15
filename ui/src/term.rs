//! Shells in containers: `forge exec` on a pseudo-terminal, its output streamed to the page.

use crate::{Reply, arg, blocking, command, not_started};
use std::{
    collections::HashMap,
    fs::File,
    io::{Error, Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::process::CommandExt,
    sync::{Arc, Mutex},
};
use tauri::{State, ipc::{Channel, InvokeResponseBody}};

#[derive(Default, Clone)]
pub struct Terminals(Arc<Mutex<HashMap<u32, File>>>);

/// Starts the best shell the image has. The id is its `forge exec` pid; an empty message means it ended.
#[tauri::command]
pub fn term_open(terms: State<Terminals>, file: String, replica: String, rows: u16, cols: u16, output: Channel<InvokeResponseBody>) -> Result<u32, String> {
    let (mut master, mut slave) = (0, 0);
    let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size) } != 0 {
        return Err(format!("Cannot open a terminal: {}", Error::last_os_error()));
    }
    let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // Other commands start in parallel; one that inherited either side would keep the terminal open.
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let dup = || slave.try_clone().map_err(|e| e.to_string());
    let mut cmd = command();
    cmd.args(["exec", &arg("file", &file), &replica, "--", "sh", "-c", "command -v bash >/dev/null && exec bash; exec sh"]);
    cmd.env("TERM", "xterm-256color").stdin(dup()?).stdout(dup()?).stderr(slave);
    unsafe {
        cmd.pre_exec(|| if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 { Err(Error::last_os_error()) } else { Ok(()) })
    };
    let mut child = cmd.spawn().map_err(not_started)?;
    drop(cmd); // holds the slave side, which would keep the terminal from ending
    let id = child.id();
    let mut reader = master.try_clone().map_err(|e| e.to_string())?;
    terms.0.lock().unwrap().insert(id, master);
    let terms = terms.inner().clone();
    std::thread::spawn(move || {
        let mut buf = [0; 16384];
        // A closed terminal reads as EIO.
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            let _ = output.send(InvokeResponseBody::Raw(buf[..n].to_vec()));
        }
        terms.0.lock().unwrap().remove(&id); // before wait(), while the pid is still ours
        let _ = child.wait();
        let _ = output.send(InvokeResponseBody::Raw(vec![]));
    });
    Ok(id)
}

/// The page sends one write at a time, so input keeps its order.
#[tauri::command]
pub async fn term_write(terms: State<'_, Terminals>, id: u32, data: String) -> Reply {
    let Some(mut tty) = terms.0.lock().unwrap().get(&id).and_then(|t| t.try_clone().ok()) else { return Ok(String::new()) };
    blocking(move || tty.write_all(data.as_bytes()).map(|_| String::new()).map_err(|e| e.to_string())).await
}

#[tauri::command]
pub fn term_resize(terms: State<Terminals>, id: u32, rows: u16, cols: u16) {
    if let Some(t) = terms.0.lock().unwrap().get(&id) {
        let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        unsafe { libc::ioctl(t.as_raw_fd(), libc::TIOCSWINSZ, &size) };
    }
}

/// Hang up: the session leader's death makes the kernel hang up the shell in the container too.
#[tauri::command]
pub fn term_close(terms: State<Terminals>, id: u32) {
    if terms.0.lock().unwrap().contains_key(&id) {
        unsafe { libc::kill(id as i32, libc::SIGHUP) };
    }
}
