//! Windows native backend: AppContainer (file/registry/network isolation, no admin) + Job Object
//! (kill-on-close, so the container never outlives forge: no daemon).
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::Path;

/// `canonicalize` returns `\\?\C:\dir` on Windows; cmd.exe rejects that as a working directory and runs in C:\Windows.
fn plain_path(p: &Path) -> &Path {
    match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(s) if s.as_bytes().get(1) == Some(&b':') => Path::new(s),
        _ => p,
    }
}

/// Quote one argument per the MSVC CommandLineToArgvW rules.
fn quote_arg(arg: &str, out: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
}

fn command_line(args: &[String]) -> String {
    let mut s = String::new();
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        quote_arg(a, &mut s);
    }
    s
}

#[cfg(windows)]
pub use imp::run;

#[cfg(windows)]
mod imp {
    use crate::RunSpec;
    use anyhow::{Result, bail};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Security::Authorization::*;
    use windows_sys::Win32::Security::Isolation::*;
    use windows_sys::Win32::Security::*;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::*;

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain([0]).collect()
    }

    fn check(ok: BOOL, what: &str) -> Result<()> {
        if ok == 0 {
            bail!("{what}: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Owns a handle so every early return closes it.
    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn run(spec: &RunSpec) -> Result<i32> {
        unsafe {
            let profile = wide(format!("forge.{}", spec.name));
            let mut sid: PSID = null_mut();
            let hr = CreateAppContainerProfile(profile.as_ptr(), profile.as_ptr(), profile.as_ptr(), null(), 0, &mut sid);
            if hr == 0x8007_00B7u32 as i32 { // HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)
                let hr = DeriveAppContainerSidFromAppContainerName(profile.as_ptr(), &mut sid);
                if hr < 0 {
                    bail!("DeriveAppContainerSidFromAppContainerName: 0x{hr:08x}");
                }
            } else if hr < 0 {
                bail!("CreateAppContainerProfile: 0x{hr:08x}");
            }
            let result = run_in(spec, sid);
            // shortcut: this also cuts off another running container with the same name, and a killed forge skips it; upgrade to a per-run profile.
            for dir in std::iter::once(&spec.root).chain(spec.volumes.iter().map(|v| &v.host)) {
                if let Err(e) = set_access(dir, sid, REVOKE_ACCESS, 0) {
                    eprintln!("warning: container {:?} keeps its access to {}: {e:#}", spec.name, dir.display());
                }
            }
            FreeSid(sid);
            result
        }
    }

    unsafe fn run_in(spec: &RunSpec, sid: PSID) -> Result<i32> {
        unsafe {
            if !spec.ports.is_empty() {
                // Windows blocks inbound loopback to AppContainers unless an admin adds an exemption.
                bail!("-p is not supported for Windows-native containers");
            }
            if spec.net.is_some() {
                bail!("--net is not supported for Windows-native containers");
            }
            // Set on forge itself, not passed as a block: CreateProcessW then still points TEMP at the AppContainer's own folder.
            for e in &spec.env {
                let Some((k, v)) = e.split_once('=').filter(|(k, _)| !k.is_empty()) else { bail!("env {e:?}: want KEY=VALUE") };
                std::env::set_var(k, v);
            }
            set_access(&spec.root, sid, SET_ACCESS, GENERIC_ALL)?;
            for v in &spec.volumes {
                set_access(&v.host, sid, SET_ACCESS, if v.ro { GENERIC_READ | GENERIC_EXECUTE } else { GENERIC_ALL })?;
            }

            // No capabilities: no network, no user libraries, nothing but what ACLs grant.
            let caps = SECURITY_CAPABILITIES { AppContainerSid: sid, Capabilities: null_mut(), CapabilityCount: 0, Reserved: 0 };
            let mut size = 0usize;
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
            let mut attrs = vec![0u8; size];
            let list = attrs.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            check(InitializeProcThreadAttributeList(list, 1, 0, &mut size), "InitializeProcThreadAttributeList")?;
            let updated = UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                &caps as *const _ as *const _,
                size_of::<SECURITY_CAPABILITIES>(),
                null_mut(),
                null(),
            );
            if updated == 0 {
                DeleteProcThreadAttributeList(list);
                bail!("UpdateProcThreadAttribute: {}", std::io::Error::last_os_error());
            }

            let mut si: STARTUPINFOEXW = std::mem::zeroed();
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.lpAttributeList = list;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let mut cmdline = wide(super::command_line(&spec.cmd));
            let cwd = wide(super::plain_path(&spec.root));
            let created = CreateProcessW(
                null(),
                cmdline.as_mut_ptr(),
                null(),
                null(),
                1, // inherit std handles so the console works
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
                null(),
                cwd.as_ptr(),
                &si.StartupInfo,
                &mut pi,
            );
            DeleteProcThreadAttributeList(list);
            check(created, &format!("CreateProcessW {}", spec.cmd[0]))?;
            let (process, thread) = (Handle(pi.hProcess), Handle(pi.hThread));

            let job = Handle(CreateJobObjectW(null(), null()));
            if job.0.is_null() {
                TerminateProcess(process.0, 1);
                bail!("CreateJobObjectW: {}", std::io::Error::last_os_error());
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
                && AssignProcessToJobObject(job.0, process.0) != 0;
            if !ok {
                let e = std::io::Error::last_os_error();
                TerminateProcess(process.0, 1);
                bail!("job object: {e}");
            }

            // Ctrl-C ends the container, not forge, which still has to remove the folder access. Set only now: children inherit it.
            SetConsoleCtrlHandler(None, 1);
            ResumeThread(thread.0);
            WaitForSingleObject(process.0, INFINITE);
            let mut code = 0u32;
            check(GetExitCodeProcess(process.0, &mut code), "GetExitCodeProcess")?;
            Ok(code as i32)
        }
    }

    /// Replace (SET_ACCESS) or remove (REVOKE_ACCESS) the AppContainer SID's inheritable ACE on a folder.
    unsafe fn set_access(root: &std::path::Path, sid: PSID, mode: ACCESS_MODE, access: u32) -> Result<()> {
        unsafe {
            let path = wide(root);
            let mut old: *mut ACL = null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = null_mut();
            let err = GetNamedSecurityInfoW(path.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, null_mut(), null_mut(), &mut old, null_mut(), &mut sd);
            if err != ERROR_SUCCESS {
                bail!("GetNamedSecurityInfoW {}: {}", root.display(), std::io::Error::from_raw_os_error(err as i32));
            }
            let ea = EXPLICIT_ACCESS_W {
                grfAccessPermissions: access,
                grfAccessMode: mode, // never GRANT_ACCESS: that keeps a killed run's write access when the folder is now `:ro`
                grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                    ptstrName: sid as *mut u16,
                },
            };
            let mut new: *mut ACL = null_mut();
            let err = SetEntriesInAclW(1, &ea, old, &mut new);
            LocalFree(sd as _);
            if err != ERROR_SUCCESS {
                bail!("SetEntriesInAclW: {}", std::io::Error::from_raw_os_error(err as i32));
            }
            let err = SetNamedSecurityInfoW(path.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, null_mut(), null_mut(), new, null());
            LocalFree(new as _);
            if err != ERROR_SUCCESS {
                bail!("SetNamedSecurityInfoW {}: {}", root.display(), std::io::Error::from_raw_os_error(err as i32));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn plain_path_strips_only_drive_prefixes() {
        for (p, want) in [(r"\\?\C:\a b", r"C:\a b"), (r"\\?\UNC\srv\share", r"\\?\UNC\srv\share"), (r"C:\a", r"C:\a"), ("/a", "/a")] {
            assert_eq!(super::plain_path(p.as_ref()), std::path::Path::new(want));
        }
    }

    #[test]
    fn quoting_round_trips_msvc_rules() {
        let args: Vec<String> = ["cmd", "/c", "a b", r#"say "hi""#, r"C:\my dir\", ""].map(String::from).into();
        assert_eq!(
            super::command_line(&args),
            r#"cmd /c "a b" "say \"hi\"" "C:\my dir\\" """#
        );
    }
}
