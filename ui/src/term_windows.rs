//! Shells in containers on Windows: `forge exec` on a pseudo console, its output streamed to the page.

use crate::{Reply, blocking, forge_path, shell_args};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::{Arc, Mutex},
};
use tauri::{State, ipc::{Channel, InvokeResponseBody}};

struct Terminal {
    master: Box<dyn MasterPty + Send>,
    input: Arc<Mutex<Box<dyn Write + Send>>>,
}

#[derive(Default, Clone)]
pub struct Terminals(Arc<Mutex<HashMap<u32, Terminal>>>);

fn size(rows: u16, cols: u16) -> PtySize {
    PtySize { rows, cols, ..Default::default() }
}

/// Starts the best shell the image has. The id is its `forge exec` pid; an empty message means it ended.
#[tauri::command]
pub fn term_open(terms: State<Terminals>, file: String, replica: String, rows: u16, cols: u16, output: Channel<InvokeResponseBody>) -> Result<u32, String> {
    let fail = |e| format!("Cannot open a terminal: {e}");
    let pty = native_pty_system().openpty(size(rows, cols)).map_err(fail)?;
    let mut cmd = CommandBuilder::new(forge_path());
    cmd.args(shell_args(&file, &replica));
    cmd.env("TERM", "xterm-256color");
    if let Ok(dir) = std::env::current_dir() {
        cmd.cwd(dir); // else it is the user's folder, which may be on a network drive
    }
    let mut reader = pty.master.try_clone_reader().map_err(fail)?;
    let input = Arc::new(Mutex::new(pty.master.take_writer().map_err(fail)?));
    let mut child = pty.slave.spawn_command(cmd).map_err(fail)?;
    let id = child.process_id().unwrap_or_default();
    terms.0.lock().unwrap().insert(id, Terminal { master: pty.master, input });
    let terms = terms.inner().clone();
    // The console outlives the shell, and reading it ends only when it is closed.
    std::thread::spawn(move || {
        let _ = child.wait();
        let ended = terms.0.lock().unwrap().remove(&id);
        drop(ended);
    });
    std::thread::spawn(move || {
        let mut buf = [0; 16384];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            let _ = output.send(InvokeResponseBody::Raw(buf[..n].to_vec()));
        }
        let _ = output.send(InvokeResponseBody::Raw(vec![]));
    });
    Ok(id)
}

/// The page sends one write at a time, so input keeps its order.
#[tauri::command]
pub async fn term_write(terms: State<'_, Terminals>, id: u32, data: String) -> Reply {
    let Some(input) = terms.0.lock().unwrap().get(&id).map(|t| t.input.clone()) else { return Ok(String::new()) };
    blocking(move || input.lock().unwrap().write_all(data.as_bytes()).map(|_| String::new()).map_err(|e| e.to_string())).await
}

#[tauri::command]
pub fn term_resize(terms: State<Terminals>, id: u32, rows: u16, cols: u16) {
    if let Some(t) = terms.0.lock().unwrap().get(&id) {
        let _ = t.master.resize(size(rows, cols));
    }
}

/// Closing the console ends the programs in it.
#[tauri::command]
pub async fn term_close(terms: State<'_, Terminals>, id: u32) -> Reply {
    let closed = terms.0.lock().unwrap().remove(&id);
    blocking(move || {
        drop(closed);
        Ok(String::new())
    })
    .await
}
