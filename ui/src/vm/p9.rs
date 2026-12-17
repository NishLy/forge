//! Serves a Windows folder to the VM as 9P2000.L, the file protocol that Linux mounts. It runs as the user, so the
//! VM reaches what the user can. Files have no owners or modes there: all belong to forge and are 777, as in WSL.

use super::link;
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{self, File, FileTimes, Metadata},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, ErrorKind, Read, Write},
    os::windows::{ffi::OsStrExt, fs::{FileExt, FileTypeExt}, io::{AsRawHandle, FromRawHandle}},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceExW, ReOpenFile},
};

const MAX_MESSAGE: u32 = 256 * 1024;
const NOT_PERMITTED: i32 = 1;
const NOT_SUPPORTED: i32 = 95;
const INVALID: i32 = 22;
const BAD_FID: i32 = 9;

/// An error is a Linux errno.
type Reply = Result<Vec<u8>, i32>;

#[derive(Default)]
struct Fid {
    /// Names below the root, each checked by `name`.
    path: Vec<String>,
    file: Option<File>,
    entries: Vec<(String, Stat)>,
}

struct Server {
    root: PathBuf,
    fids: HashMap<u32, Fid>,
    max: u32,
}

/// Until the VM ends the connection.
pub fn serve(mut conn: impl Read + Write, root: PathBuf) -> io::Result<()> {
    let mut s = Server { root, fids: HashMap::new(), max: MAX_MESSAGE };
    let mut msg = vec![];
    loop {
        let mut head = [0; 7];
        conn.read_exact(&mut head)?;
        let size = u32::from_le_bytes(head[..4].try_into().unwrap());
        if !(7..=MAX_MESSAGE).contains(&size) {
            return Err(ErrorKind::InvalidData.into());
        }
        msg.resize(size as usize - 7, 0);
        conn.read_exact(&mut msg)?;
        let (kind, body) = match s.answer(head[4], &mut In(&msg)) {
            Ok(body) => (head[4] + 1, body),
            Err(errno) => (7, (errno as u32).to_le_bytes().to_vec()),
        };
        let mut out = Vec::with_capacity(body.len() + 7);
        out.extend((body.len() as u32 + 7).to_le_bytes());
        out.push(kind);
        out.extend(&head[5..]); // the tag
        out.extend(body);
        conn.write_all(&out)?;
    }
}

/// Reads a message's fields.
struct In<'a>(&'a [u8]);

impl<'a> In<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], i32> {
        let (a, b) = self.0.split_at_checked(n).ok_or(INVALID)?;
        self.0 = b;
        Ok(a)
    }
    fn u16(&mut self) -> Result<u16, i32> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, i32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, i32> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn str(&mut self) -> Result<&'a str, i32> {
        let n = self.u16()?;
        str::from_utf8(self.bytes(n as usize)?).map_err(|_| INVALID)
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend((s.len() as u16).to_le_bytes());
    out.extend(s.as_bytes());
}

fn errno(e: io::Error) -> i32 {
    match e.kind() {
        ErrorKind::NotFound => 2,
        ErrorKind::PermissionDenied => 13,
        ErrorKind::AlreadyExists => 17,
        ErrorKind::NotADirectory => 20,
        ErrorKind::IsADirectory => 21,
        ErrorKind::InvalidInput | ErrorKind::InvalidFilename => INVALID,
        ErrorKind::StorageFull => 28,
        ErrorKind::ReadOnlyFilesystem => 30,
        ErrorKind::DirectoryNotEmpty => 39,
        _ if matches!(e.raw_os_error(), Some(32 | 33)) => 16, // another program has it open
        _ => 5,
    }
}

/// A name of one file in a folder. What Windows reads otherwise must not pass: `..\x`, `C:`, a stream such as
/// `a:b`, a device such as `NUL`, and `a.` or `a `, which are `a`.
fn name(n: &str) -> Result<String, i32> {
    let odd = |c: char| c < ' ' || r#"\/:*?"<>|"#.contains(c);
    let stem = n.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|d| d.chars().count() == 1 && "0123456789¹²³".contains(d));
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str()) || numbered("COM") || numbered("LPT");
    if n.is_empty() || n.contains(odd) || n.ends_with(['.', ' ']) || device { Err(INVALID) } else { Ok(n.to_string()) }
}

/// Windows' own links are followed: the VM sees what they lead to. Linux' are for Linux to follow.
struct Stat {
    meta: Metadata,
    link: Option<String>,
}

impl Stat {
    fn new(path: &Path) -> io::Result<Stat> {
        let meta = path.symlink_metadata()?;
        if !meta.file_type().is_symlink() {
            return Ok(Stat { meta, link: None });
        }
        let link = link::read(path);
        Ok(Stat { meta: if link.is_some() { meta } else { fs::metadata(path)? }, link })
    }

    fn len(&self) -> u64 {
        self.link.as_ref().map_or(self.meta.len(), |l| l.len() as u64)
    }
}

fn is_dir_itself(path: &Path) -> io::Result<bool> {
    let t = path.symlink_metadata()?.file_type();
    Ok(t.is_dir() || t.is_symlink_dir())
}

fn qid(path: &Path, stat: &Stat) -> [u8; 13] {
    let mut h = DefaultHasher::new();
    path.to_string_lossy().to_lowercase().hash(&mut h);
    let mut q = [0; 13];
    q[0] = if stat.link.is_some() { 2 } else if stat.meta.is_dir() { 0x80 } else { 0 };
    q[5..].copy_from_slice(&h.finish().to_le_bytes());
    q
}

impl Server {
    fn fid(&self, id: u32) -> Result<&Fid, i32> {
        self.fids.get(&id).ok_or(BAD_FID)
    }

    fn full(&self, path: &[String]) -> PathBuf {
        self.root.join(path.join("\\"))
    }

    fn path(&self, id: u32) -> Result<PathBuf, i32> {
        Ok(self.full(&self.fid(id)?.path))
    }

    /// The path of a name in a message, in the folder `id`.
    fn child(&self, id: u32, n: &str) -> Result<PathBuf, i32> {
        Ok(self.path(id)?.join(name(n)?))
    }

    fn file(&self, id: u32) -> Result<&File, i32> {
        self.fid(id)?.file.as_ref().ok_or(BAD_FID)
    }

    /// Changes the file that `id` has open, which its path may no longer name; else the one at its path.
    fn change(&self, id: u32, f: impl Fn(&File) -> io::Result<()>) -> Result<(), i32> {
        let Some(file) = &self.fid(id)?.file else {
            return File::options().write(true).open(self.path(id)?).and_then(|file| f(&file)).map_err(errno);
        };
        match f(file) {
            // It is open for reading only.
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                let h = unsafe { ReOpenFile(file.as_raw_handle(), GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, 0) };
                if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { f(&unsafe { File::from_raw_handle(h) }) }
            }
            done => done,
        }
        .map_err(errno)
    }

    fn qid_of(&self, path: &Path) -> Result<[u8; 13], i32> {
        Ok(qid(path, &Stat::new(path).map_err(errno)?))
    }

    fn answer(&mut self, kind: u8, m: &mut In) -> Reply {
        let mut out = vec![];
        match kind {
            // version
            100 => {
                self.max = m.u32()?.clamp(4096, MAX_MESSAGE);
                self.fids.clear();
                out.extend(self.max.to_le_bytes());
                put_str(&mut out, if m.str()? == "9P2000.L" { "9P2000.L" } else { "unknown" });
            }
            // attach
            104 => {
                let id = m.u32()?;
                out.extend(self.qid_of(&self.root)?);
                self.fids.insert(id, Fid::default());
            }
            // flush: each message is answered before the next is read
            108 => {}
            // walk
            110 => {
                let (id, new, n) = (m.u32()?, m.u32()?, m.u16()?);
                let mut path = self.fid(id)?.path.clone();
                let mut qids = vec![];
                for i in 0..n {
                    let n = m.str()?;
                    let found = if n == ".." {
                        path.pop();
                        self.qid_of(&self.full(&path))
                    } else {
                        // A name that Windows can't have isn't there.
                        name(n).map_err(|_| 2).and_then(|n| {
                            path.push(n);
                            self.qid_of(&self.full(&path))
                        })
                    };
                    match found {
                        Ok(q) => qids.push(q),
                        Err(e) if i == 0 => return Err(e),
                        Err(_) => break,
                    }
                }
                if qids.len() == n as usize {
                    self.fids.insert(new, Fid { path, ..Default::default() });
                }
                out.extend((qids.len() as u16).to_le_bytes());
                out.extend(qids.concat());
            }
            // lopen
            12 => {
                let (id, flags) = (m.u32()?, m.u32()?);
                let path = self.path(id)?;
                let stat = Stat::new(&path).map_err(errno)?;
                if !stat.meta.is_dir() {
                    let file = open(flags).create(flags & 0o100 != 0).open(&path).map_err(errno)?;
                    self.fids.get_mut(&id).unwrap().file = Some(file);
                }
                out.extend(qid(&path, &stat));
                out.extend([0; 4]);
            }
            // lcreate: the folder's fid becomes the file's
            14 => {
                let (id, n, flags) = (m.u32()?, m.str()?, m.u32()?);
                let path = self.child(id, n)?;
                let mut o = open(flags);
                o.write(true); // creating needs it
                let file = if flags & 0o200 != 0 { o.create_new(true) } else { o.create(true) }.open(&path).map_err(errno)?;
                out.extend(self.qid_of(&path)?);
                out.extend([0; 4]);
                let fid = self.fids.get_mut(&id).unwrap();
                fid.path.push(n.to_string());
                fid.file = Some(file);
            }
            // getattr
            24 => {
                let id = m.u32()?;
                let path = self.path(id)?;
                let stat = match &self.fid(id)?.file {
                    Some(f) => f.metadata().map(|meta| Stat { meta, link: None }),
                    None => Stat::new(&path),
                }
                .map_err(errno)?;
                let meta = &stat.meta;
                out.extend(0x7ffu64.to_le_bytes()); // everything up to the sizes and times
                out.extend(qid(&path, &stat));
                out.extend((if stat.link.is_some() { 0o120777u32 } else if meta.is_dir() { 0o040777 } else { 0o100777 }).to_le_bytes());
                out.extend(1000u32.to_le_bytes());
                out.extend(1000u32.to_le_bytes());
                for n in [1, 0, stat.len(), 4096, stat.len().div_ceil(512)] {
                    out.extend(n.to_le_bytes());
                }
                let changed = meta.modified();
                for t in [meta.accessed(), changed, meta.modified(), meta.created()] {
                    let t = t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
                    out.extend(t.as_secs().to_le_bytes());
                    out.extend((t.subsec_nanos() as u64).to_le_bytes());
                }
                out.extend([0; 16]);
            }
            // setattr: owners and modes are taken and forgotten
            26 => {
                let (id, valid) = (m.u32()?, m.u32()?);
                m.bytes(12)?;
                let size = m.u64()?;
                let mut time = |set: bool, given: bool| -> Result<Option<SystemTime>, i32> {
                    let t = UNIX_EPOCH.checked_add(Duration::new(m.u64()?, (m.u64()? % 1_000_000_000) as u32)).ok_or(INVALID)?;
                    Ok(set.then(|| if given { t } else { SystemTime::now() }))
                };
                let accessed = time(valid & 0x10 != 0, valid & 0x80 != 0)?;
                let modified = time(valid & 0x20 != 0, valid & 0x100 != 0)?;
                if valid & 8 != 0 {
                    self.change(id, |f| f.set_len(size))?;
                }
                if accessed.or(modified).is_some() && (self.fid(id)?.file.is_some() || self.path(id)?.is_file()) {
                    let mut times = FileTimes::new();
                    if let Some(t) = accessed {
                        times = times.set_accessed(t);
                    }
                    if let Some(t) = modified {
                        times = times.set_modified(t);
                    }
                    self.change(id, |f| f.set_times(times))?;
                }
            }
            // readdir
            40 => {
                let (id, offset, count) = (m.u32()?, m.u64()?, m.u32()?.min(self.max - 11) as usize);
                let dir = self.path(id)?;
                if offset == 0 {
                    let mut entries = vec![];
                    for n in [".", ".."] {
                        entries.push((n.to_string(), Stat::new(&dir).map_err(errno)?));
                    }
                    for e in fs::read_dir(&dir).map_err(errno)?.flatten() {
                        // Windows gives a listing's metadata for free, but a link's is not its target's.
                        let Ok(meta) = e.metadata() else { continue };
                        let stat = if meta.file_type().is_symlink() { Stat::new(&e.path()) } else { Ok(Stat { meta, link: None }) };
                        if let (Ok(n), Ok(stat)) = (e.file_name().into_string(), stat) {
                            entries.push((n, stat));
                        }
                    }
                    self.fids.get_mut(&id).unwrap().entries = entries;
                }
                let mut data = vec![];
                for (i, (n, stat)) in self.fid(id)?.entries.iter().enumerate().skip(offset as usize) {
                    if data.len() + 24 + n.len() > count {
                        break;
                    }
                    data.extend(qid(&if n.starts_with('.') && n.trim_matches('.').is_empty() { dir.clone() } else { dir.join(n) }, stat));
                    data.extend((i as u64 + 1).to_le_bytes());
                    data.push(if stat.link.is_some() { 10 } else if stat.meta.is_dir() { 4 } else { 8 });
                    put_str(&mut data, n);
                }
                out.extend((data.len() as u32).to_le_bytes());
                out.extend(data);
            }
            // read
            116 => {
                let (id, offset, count) = (m.u32()?, m.u64()?, m.u32()?.min(self.max - 11) as usize);
                out.resize(4 + count, 0);
                let n = self.file(id)?.seek_read(&mut out[4..], offset).map_err(errno)?;
                out.truncate(4 + n);
                out[..4].copy_from_slice(&(n as u32).to_le_bytes());
            }
            // write
            118 => {
                let (id, offset, count) = (m.u32()?, m.u64()?, m.u32()?);
                let n = self.file(id)?.seek_write(m.bytes(count as usize)?, offset).map_err(errno)?;
                out.extend((n as u32).to_le_bytes());
            }
            // clunk
            120 => drop(self.fids.remove(&m.u32()?).ok_or(BAD_FID)?),
            // fsync
            50 => {
                if let Some(f) = &self.fid(m.u32()?)?.file {
                    // A file that is only open for reading can't be flushed, and needn't be.
                    f.sync_all().or_else(|e| if e.kind() == ErrorKind::PermissionDenied { Ok(()) } else { Err(e) }).map_err(errno)?;
                }
            }
            // lock: programs in the VM see each other's, Windows' don't
            52 => out.push(0),
            // getlock
            54 => {
                m.u32()?;
                m.bytes(1)?;
                out.push(2); // free
                out.extend(m.0);
            }
            // mkdir
            72 => {
                let path = self.child(m.u32()?, m.str()?)?;
                fs::create_dir(&path).map_err(errno)?;
                out.extend(self.qid_of(&path)?);
            }
            // link
            70 => {
                let (dir, id, n) = (m.u32()?, m.u32()?, m.str()?);
                fs::hard_link(self.path(id)?, self.child(dir, n)?).map_err(errno)?;
            }
            // rename, renameat
            20 | 74 => {
                let (from, dir) = if kind == 20 {
                    (self.fid(m.u32()?)?.path.clone(), m.u32()?)
                } else {
                    let mut from = self.fid(m.u32()?)?.path.clone();
                    from.push(name(m.str()?)?);
                    (from, m.u32()?)
                };
                let mut to = self.fid(dir)?.path.clone();
                to.push(name(m.str()?)?);
                fs::rename(self.full(&from), self.full(&to)).map_err(errno)?;
                // Linux goes on using what it opened before.
                for fid in self.fids.values_mut().filter(|f| f.path.starts_with(&from)) {
                    fid.path.splice(..from.len(), to.iter().cloned());
                }
            }
            // unlinkat, remove
            76 | 122 => {
                let path = if kind == 76 {
                    self.child(m.u32()?, m.str()?)?
                } else {
                    let fid = self.fids.remove(&m.u32()?).ok_or(BAD_FID)?;
                    if fid.path.is_empty() {
                        return Err(NOT_PERMITTED);
                    }
                    self.full(&fid.path)
                };
                if is_dir_itself(&path).map_err(errno)? { fs::remove_dir(&path) } else { fs::remove_file(&path) }.map_err(errno)?;
            }
            // statfs
            8 => {
                let wide: Vec<u16> = OsStr::new(&self.root).encode_wide().chain([0]).collect();
                let (mut ours, mut total, mut free) = (0, 0, 0);
                if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut ours, &mut total, &mut free) } == 0 {
                    return Err(errno(io::Error::last_os_error()));
                }
                out.extend(0x0102_1997u32.to_le_bytes());
                out.extend(4096u32.to_le_bytes());
                for n in [total / 4096, free / 4096, ours / 4096, 1 << 20, 1 << 20, 0] {
                    out.extend(n.to_le_bytes());
                }
                out.extend(255u32.to_le_bytes());
            }
            // symlink
            16 => {
                let (id, n, target) = (m.u32()?, m.str()?, m.str()?);
                let path = self.child(id, n)?;
                link::create(&path, target).map_err(errno)?;
                out.extend(self.qid_of(&path)?);
            }
            // readlink
            22 => put_str(&mut out, &link::read(&self.path(m.u32()?)?).ok_or(INVALID)?),
            // mknod
            18 => return Err(NOT_PERMITTED),
            _ => return Err(NOT_SUPPORTED),
        }
        Ok(out)
    }
}

/// Windows' equivalent of open(2)'s flags, without those that create.
fn open(flags: u32) -> fs::OpenOptions {
    let mut o = File::options();
    // Linux may read around what it writes, and it sends appended data with its place.
    o.read(true).write(flags & 3 != 0).truncate(flags & 0o1000 != 0 && flags & 3 != 0);
    o
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_open_file_stays_the_same_when_another_takes_its_name() {
        let dir = std::env::temp_dir().join(format!("forge-open-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut s = super::Server { root: dir.clone(), fids: Default::default(), max: super::MAX_MESSAGE };
        let mut ask = |kind: u8, parts: &[&[u8]]| s.answer(kind, &mut super::In(&parts.concat())).unwrap();
        let n = |n: u32| n.to_le_bytes();
        // setattr's fields: which to set, mode and owners, size, times.
        let set = |valid: u32, size: u64| [&valid.to_le_bytes()[..], &[0; 12], &size.to_le_bytes(), &[0; 32]].concat();
        ask(104, &[&n(0)]);
        for (fid, flags) in [(1, 0u32), (2, 2)] {
            std::fs::write(dir.join("a"), "old one").unwrap();
            std::fs::write(dir.join("b"), "new").unwrap();
            ask(110, &[&n(0), &n(fid), &1u16.to_le_bytes(), &1u16.to_le_bytes(), b"a"]);
            ask(12, &[&n(fid), &n(flags)]);
            std::fs::rename(dir.join("a"), dir.join("gone")).unwrap();
            std::fs::rename(dir.join("b"), dir.join("a")).unwrap();
            let size = |stat: Vec<u8>| u64::from_le_bytes(stat[49..57].try_into().unwrap());
            assert_eq!(size(ask(24, &[&n(fid), &[0; 8]])), 7);
            ask(26, &[&n(fid), &set(8, 3)]);
            ask(26, &[&n(fid), &set(0x10 | 0x80 | 0x20 | 0x100, 0)]);
            assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"new");
            assert!(dir.join("a").metadata().unwrap().modified().unwrap() > std::time::UNIX_EPOCH);
            assert_eq!(std::fs::read(dir.join("gone")).unwrap(), b"old");
            assert_eq!(size(ask(24, &[&n(fid), &[0; 8]])), 3);
            assert_eq!(dir.join("gone").metadata().unwrap().modified().unwrap(), std::time::UNIX_EPOCH);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn links_keep_their_target() {
        let dir = std::env::temp_dir().join(format!("forge-link-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let (file, link) = (dir.join("file"), dir.join("link"));
        std::fs::write(&file, "x").unwrap();
        super::link::create(&link, "../é/target").unwrap();
        assert_eq!(super::link::read(&link).as_deref(), Some("../é/target"));
        assert_eq!(super::link::read(&file), None);
        assert_eq!(super::Stat::new(&link).unwrap().len(), 12);
        assert!(super::link::create(&file, "x").is_err(), "replaces nothing");
        std::fs::remove_file(&link).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names_stay_in_their_folder() {
        for bad in ["", "..", ".", r"..\x", "a/b", "C:", "a:b", "a.", "a ", "NUL", "nul.txt", "com1", "LPT9.x", "a*", "a\0", "CON .txt"] {
            assert!(super::name(bad).is_err(), "{bad:?}");
        }
        for good in ["a", ".git", "a b.txt", "console", "com10", "é", "..a"] {
            assert!(super::name(good).is_ok(), "{good:?}");
        }
    }
}
