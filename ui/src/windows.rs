//! What one exe needs to be both a console command and a desktop app.

use std::ptr::null_mut;
use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};

/// Closes the console Windows opened for us, as on a double click; a terminal has its shell in the list too.
pub fn hide_console() {
    let mut pids = [0; 2];
    unsafe {
        if GetConsoleProcessList(pids.as_mut_ptr(), 2) == 1 {
            FreeConsole();
            // They still name the closed console, and no program we start could inherit them.
            for h in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                SetStdHandle(h, null_mut());
            }
        }
    }
}

/// MSVC builds link Microsoft's WebView2 loader statically. GNU builds would need WebView2Loader.dll next to the exe,
/// so these take the place of its two functions that wry calls, and load the DLL from a copy inside the exe.
#[cfg(target_env = "gnu")]
mod loader {
    use std::{env, ffi::{CStr, c_void}, fs, io, mem::transmute, os::windows::ffi::OsStrExt, path::PathBuf, sync::OnceLock};
    use windows_sys::Win32::Foundation::E_FAIL;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    /// x64, from the webview2-com-sys crate.
    static DLL: &[u8] = include_bytes!("../windows/WebView2Loader.dll");

    fn load() -> io::Result<usize> {
        let dir = PathBuf::from(env::var_os("LOCALAPPDATA").ok_or(io::ErrorKind::NotFound)?).join("dev.forge.ui");
        let path = dir.join("WebView2Loader.dll");
        if fs::read(&path).ok().as_deref() != Some(DLL) {
            fs::create_dir_all(&dir)?;
            let tmp = dir.join(format!("WebView2Loader.{}.tmp", std::process::id()));
            fs::write(&tmp, DLL)?;
            fs::rename(&tmp, &path)?; // whole, if another window starts now
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() { Err(io::Error::last_os_error()) } else { Ok(module as usize) }
    }

    fn find(name: &CStr) -> Option<unsafe extern "system" fn() -> isize> {
        static MODULE: OnceLock<Option<usize>> = OnceLock::new();
        let module = (*MODULE.get_or_init(|| load().inspect_err(|e| eprintln!("WebView2Loader.dll: {e}")).ok()))?;
        unsafe { GetProcAddress(module as _, name.as_ptr().cast()) }
    }

    #[unsafe(no_mangle)]
    unsafe extern "system" fn CreateCoreWebView2EnvironmentWithOptions(browser: *const u16, data: *const u16, options: *mut c_void, done: *mut c_void) -> i32 {
        type F = unsafe extern "system" fn(*const u16, *const u16, *mut c_void, *mut c_void) -> i32;
        let Some(f) = find(c"CreateCoreWebView2EnvironmentWithOptions") else { return E_FAIL };
        unsafe { transmute::<_, F>(f)(browser, data, options, done) }
    }

    #[unsafe(no_mangle)]
    unsafe extern "system" fn GetAvailableCoreWebView2BrowserVersionString(browser: *const u16, version: *mut *mut u16) -> i32 {
        type F = unsafe extern "system" fn(*const u16, *mut *mut u16) -> i32;
        let Some(f) = find(c"GetAvailableCoreWebView2BrowserVersionString") else { return E_FAIL };
        unsafe { transmute::<_, F>(f)(browser, version) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Console::{AllocConsole, GetStdHandle};

    #[test]
    fn starts_programs_after_a_double_click() {
        let all = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        let before = all.map(|h| unsafe { GetStdHandle(h) });
        unsafe {
            FreeConsole();
            all.map(|h| SetStdHandle(h, null_mut()));
            assert!(AllocConsole() != 0);
        }
        hide_console();
        let started = std::process::Command::new("cmd").args(["/c", "exit"]).status();
        for (h, was) in all.into_iter().zip(before) {
            unsafe { SetStdHandle(h, was) };
        }
        assert!(started.unwrap().success());
    }
}
