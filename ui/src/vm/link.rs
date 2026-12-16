//! Linux symbolic links on NTFS, stored as WSL does: an empty file with a reparse point that holds the target. They
//! need no right, unlike Windows' own, but only Linux follows them.

use std::{
    fs::{self, File},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES},
    System::{
        IO::DeviceIoControl,
        Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT},
    },
};

const TAG: u32 = 0xA000_001D; // IO_REPARSE_TAG_LX_SYMLINK
const VERSION: u32 = 2;

pub fn create(path: &Path, target: &str) -> io::Result<()> {
    let file = File::options().write(true).create_new(true).open(path)?;
    let mut buf = TAG.to_le_bytes().to_vec();
    buf.extend((target.len() as u16 + 4).to_le_bytes());
    buf.extend([0; 2]);
    buf.extend(VERSION.to_le_bytes());
    buf.extend(target.as_bytes());
    let mut n = 0;
    let ok = unsafe { DeviceIoControl(file.as_raw_handle(), FSCTL_SET_REPARSE_POINT, buf.as_ptr().cast(), buf.len() as u32, null_mut(), 0, &mut n, null_mut()) };
    if ok == 0 {
        let e = io::Error::last_os_error();
        drop(file);
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

/// The target, if `path` is such a link.
pub fn read(path: &Path) -> Option<String> {
    let file = File::options().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).open(path).ok()?;
    let mut buf = vec![0u8; 16 * 1024];
    let mut n = 0;
    let ok = unsafe { DeviceIoControl(file.as_raw_handle(), FSCTL_GET_REPARSE_POINT, null(), 0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n, null_mut()) };
    let buf = buf.get(..n as usize).filter(|_| ok != 0)?;
    let field = |at: usize| Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().unwrap()));
    let len = field(4)? as usize & 0xffff;
    if field(0)? != TAG || field(8)? != VERSION {
        return None;
    }
    String::from_utf8(buf.get(12..8 + len)?.to_vec()).ok()
}
