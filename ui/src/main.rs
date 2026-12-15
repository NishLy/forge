use std::{env, io::ErrorKind, path::PathBuf, process::Command};

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![ps, up, down, logs])
        .run(tauri::generate_context!())
        .expect("cannot start the window");
}

#[tauri::command]
async fn ps() -> Result<String, String> {
    forge(vec!["ps".into(), "--json".into()]).await
}

#[tauri::command]
async fn up(file: String) -> Result<String, String> {
    forge(vec!["up".into(), "-d".into(), format!("--file={file}")]).await
}

/// Never passes `--volumes`: the UI must not be able to delete data.
#[tauri::command]
async fn down(file: String) -> Result<String, String> {
    forge(vec!["down".into(), format!("--file={file}")]).await
}

#[tauri::command]
async fn logs(file: String) -> Result<String, String> {
    forge(vec!["logs".into(), format!("--file={file}"), "-n".into(), "200".into()]).await
}

/// Runs forge on a blocking thread: its stdout, or why it failed.
async fn forge(args: Vec<String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || run(&args)).await.map_err(|e| e.to_string())?
}

fn run(args: &[String]) -> Result<String, String> {
    let exe = env::current_exe()
        .map(|e| e.with_file_name("forge"))
        .ok()
        .filter(|f| f.is_file())
        .unwrap_or_else(|| PathBuf::from("forge"));
    let out = Command::new(&exe).args(args).output().map_err(|e| match e.kind() {
        ErrorKind::NotFound => {
            "The forge command was not found. Put it next to this app or in a directory on PATH.".into()
        }
        _ => format!("Cannot run {}: {e}", exe.display()),
    })?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if err.is_empty() { format!("forge {} failed: {}", args[0], out.status) } else { err })
}
