//! `forge vm-agent`: the Linux side of forge's own VM on Windows. It answers the host on a Hyper-V socket, each
//! connection starting with one line of JSON that says what it is for. ui/src/vm is the other side.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::mem::{size_of, zeroed};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub const PORT: u32 = 0xF0;
const IDLE: Duration = Duration::from_secs(60);
const TRIM: Duration = Duration::from_secs(120);

#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
enum Request {
    /// Run the engine with these arguments; then frames both ways.
    Run { args: Vec<String>, cwd: String, env: Vec<(String, String)>, tty: Option<(u16, u16)> },
    /// A published port: then its bytes both ways.
    Connect { port: u16 },
    /// Tells the ports that listen here, as a line of JSON for each change.
    Ports,
    /// Answer DNS queries: frames with a key and a DNS message go to the host, and come back with the answer.
    Dns,
    /// End the VM, unless projects run in it.
    Retire,
    /// Mount the 9p file system that the host serves on this connection.
    Mount { at: String },
}

/// Commands that run, and when the last one ended.
type Busy = (usize, Option<Instant>);
static BUSY: Mutex<Busy> = Mutex::new((0, None));

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

pub fn agent() -> Result<()> {
    BUSY.lock().unwrap().1 = Some(Instant::now());
    let sock = unsafe { OwnedFd::from_raw_fd(check(libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)).context("vsock")?) };
    let mut addr: libc::sockaddr_vm = unsafe { zeroed() };
    addr.svm_family = libc::AF_VSOCK as _;
    addr.svm_cid = libc::VMADDR_CID_ANY;
    addr.svm_port = PORT;
    let size = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
    check(unsafe { libc::bind(sock.as_raw_fd(), (&raw const addr).cast(), size) }).context("bind vsock")?;
    check(unsafe { libc::listen(sock.as_raw_fd(), 64) })?;
    thread::spawn(power_off_when_idle);
    println!("forge-vm: ready");
    loop {
        let mut from: libc::sockaddr_vm = unsafe { zeroed() };
        let mut len = size;
        let fd = unsafe { libc::accept4(sock.as_raw_fd(), (&raw mut from).cast(), &mut len, libc::SOCK_CLOEXEC) };
        if fd < 0 {
            continue;
        }
        // SAFETY: a new stream socket; the type only gives us read, write, shutdown and clone.
        let conn = unsafe { UnixStream::from_raw_fd(fd) };
        // Only the host: this runs commands as root.
        if from.svm_cid == libc::VMADDR_CID_HOST {
            thread::spawn(move || {
                if let Err(e) = answer(conn) {
                    println!("forge-vm: {e:#}");
                }
            });
        }
    }
}

fn answer(mut conn: UnixStream) -> Result<()> {
    let mut line = vec![];
    loop {
        let mut b = [0];
        conn.read_exact(&mut b)?; // one at a time: what follows the line is not ours to read
        match b[0] {
            b'\n' => break,
            b => line.push(b),
        }
        if line.len() > 1 << 20 {
            bail!("request too long");
        }
    }
    match serde_json::from_slice(&line)? {
        Request::Run { args, cwd, env, tty } => {
            BUSY.lock().unwrap().0 += 1; // waits for good when the VM is ending
            let _ = frame(&Mutex::new(conn.try_clone()?), 4, &[]); // a host that is gone ends the command, in `run`
            let code = run(&conn, &args, &cwd, env, tty);
            let mut busy = BUSY.lock().unwrap();
            *busy = (busy.0 - 1, Some(Instant::now()));
            drop(busy);
            let code = code.unwrap_or_else(|e| {
                let _ = frame(&Mutex::new(conn.try_clone().unwrap()), 2, format!("Error: {e:#}\n").as_bytes());
                1
            });
            frame(&Mutex::new(conn), 3, &code.to_le_bytes())?;
        }
        Request::Connect { port } => {
            let tcp = TcpStream::connect(("127.0.0.1", port))?;
            let (mut a, mut b) = (conn.try_clone()?, tcp.try_clone()?);
            let up = thread::spawn(move || {
                let _ = io::copy(&mut a, &mut b);
                let _ = b.shutdown(Shutdown::Write);
            });
            let _ = io::copy(&mut &tcp, &mut conn);
            let _ = conn.shutdown(Shutdown::Write);
            let _ = up.join();
        }
        Request::Ports => {
            let mut last = None;
            loop {
                let now = listening(&fs::read_to_string("/proc/net/tcp")?);
                if last.as_ref() != Some(&now) {
                    writeln!(conn, "{}", serde_json::to_string(&now)?)?;
                    last = Some(now);
                }
                thread::sleep(Duration::from_millis(250));
            }
        }
        Request::Dns => dns(conn)?,
        Request::Retire => {
            match unused(&BUSY, Duration::ZERO, projects) {
                Some(unused) => power_off(unused),
                None => writeln!(conn, "busy")?,
            }
        }
        Request::Mount { at } => {
            fs::create_dir_all(&at)?;
            // Ours from now on, so a mount doesn't end with this thread.
            let options = format!("trans=fd,rfdno={0},wfdno={0},version=9p2000.L,msize=262144,access=any,cache=mmap", conn.as_raw_fd());
            let status = Command::new("mount").args(["-t", "9p", "-o", &options, "host", &at]).inherit(&conn).status()?;
            println!("forge-vm: {at} {status}");
        }
    }
    Ok(())
}

trait Inherit {
    fn inherit(&mut self, fd: &impl AsRawFd) -> &mut Self;
}
impl Inherit for Command {
    /// Lets the child have `fd`, under the same number.
    fn inherit(&mut self, fd: &impl AsRawFd) -> &mut Self {
        let fd = fd.as_raw_fd();
        unsafe { self.pre_exec(move || check(libc::fcntl(fd, libc::F_SETFD, 0)).map(drop)) }
    }
}

/// A frame is a type, a little-endian length and the data. Types from us: 1 stdout, 2 stderr, 3 exit code, and 4 first:
/// the command is taken. Without that it never started, and the host may ask the next VM.
fn frame(conn: &Mutex<UnixStream>, kind: u8, data: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(data.len() + 5);
    buf.push(kind);
    buf.extend((data.len() as u32).to_le_bytes());
    buf.extend(data);
    conn.lock().unwrap().write_all(&buf)
}

/// Where a command runs. Not `/` instead: `-v .:/x` would then give a container the VM's own files.
fn folder(cwd: &str) -> Result<&str> {
    if !Path::new(cwd).is_dir() {
        bail!("{cwd} is not in the Linux VM, which has the disks that were in this PC when it started. Run forge in a folder on one of those");
    }
    Ok(cwd)
}

fn run(conn: &UnixStream, args: &[String], cwd: &str, env: Vec<(String, String)>, tty: Option<(u16, u16)>) -> Result<i32> {
    let mut cmd = Command::new("/usr/local/bin/engine");
    cmd.args(args).envs(env).current_dir(folder(cwd)?);
    let mut console = None;
    if let Some((rows, cols)) = tty {
        let (mut master, mut slave) = (0, 0);
        let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        check(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size) }).context("openpty")?;
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        check(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
        check(unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
        // The engine runs forge as another user, which opens its terminal by name.
        check(unsafe { libc::fchown(slave.as_raw_fd(), 1000, 1000) })?;
        cmd.stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
        unsafe { cmd.pre_exec(|| check(libc::setsid()).and_then(|_| check(libc::ioctl(0, libc::TIOCSCTTY as _, 0))).map(drop)) };
        console = Some(master);
    } else {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    }
    let mut child = cmd.spawn().context("start the engine")?;
    drop(cmd); // its end of the terminal
    let group = -(child.id() as i32);

    let out = Mutex::new(conn.try_clone()?);
    let copy = |mut from: Box<dyn Read + Send>, kind: u8| {
        let out = &out;
        move || {
            let mut buf = vec![0; 64 * 1024];
            // A terminal ends with an error.
            while let Ok(n @ 1..) = from.read(&mut buf) {
                if frame(out, kind, &buf[..n]).is_err() {
                    break;
                }
            }
        }
    };
    let mut from = conn.try_clone()?;
    let mut input: Option<Box<dyn Write + Send>> = match &console {
        Some(c) => Some(Box::new(c.try_clone()?)),
        None => Some(Box::new(child.stdin.take().unwrap())),
    };
    let size_of = console.as_ref().map(|c| c.try_clone()).transpose()?;
    // Not joined: it waits for the host, which closes the connection after the exit code.
    thread::spawn(move || {
        while let Ok((kind, data)) = read_frame(&mut from) {
            match (kind, &size_of) {
                (0, _) if data.is_empty() => input = None,
                (0, _) => {
                    if let Some(i) = &mut input
                        && i.write_all(&data).is_err()
                    {
                        input = None;
                    }
                }
                (1, Some(c)) if data.len() == 4 => {
                    let size = libc::winsize { ws_row: u16::from_le_bytes([data[0], data[1]]), ws_col: u16::from_le_bytes([data[2], data[3]]), ws_xpixel: 0, ws_ypixel: 0 };
                    unsafe { libc::ioctl(c.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
                }
                (2, _) => drop(unsafe { libc::kill(group, libc::SIGINT) }),
                _ => {}
            }
        }
        // The command on the host is gone: end this one, if it still runs.
        unsafe { libc::kill(group, libc::SIGHUP) };
    });
    let status = thread::scope(|s| {
        if let Some(c) = console {
            s.spawn(copy(Box::new(c), 1));
        } else {
            s.spawn(copy(Box::new(child.stdout.take().unwrap()), 1));
            s.spawn(copy(Box::new(child.stderr.take().unwrap()), 2));
        }
        child.wait()
    })?;
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// Types from the host: 0 input, or its end when empty; 1 the terminal's rows and columns; 2 Ctrl-C.
fn read_frame(from: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    from.read_exact(&mut head)?;
    let len = u32::from_le_bytes(head[1..].try_into().unwrap()) as usize;
    if len > 1 << 20 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    from.read_exact(&mut data)?;
    Ok((head[0], data))
}

type Waiting = Mutex<(u32, HashMap<u32, Box<dyn FnOnce(Vec<u8>) + Send>>)>;

fn dns(mut conn: UnixStream) -> Result<()> {
    let udp = Arc::new(UdpSocket::bind("0.0.0.0:53")?);
    let tcp = TcpListener::bind("0.0.0.0:53")?;
    let waiting: Arc<Waiting> = Arc::default();
    let out = Arc::new(Mutex::new(conn.try_clone()?));
    let ask = {
        let waiting = waiting.clone();
        move |query: &[u8], then: Box<dyn FnOnce(Vec<u8>) + Send>| {
            let mut w = waiting.lock().unwrap();
            w.0 = w.0.wrapping_add(1);
            let key = w.0;
            w.1.insert(key, then);
            drop(w);
            frame(&out, 0, &[&key.to_le_bytes(), query].concat())
        }
    };
    let ask_tcp = ask.clone();
    thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            let (query, udp) = (buf[..n].to_vec(), udp.clone());
            let room = room(&query);
            let _ = ask(&query, Box::new(move |a| drop(udp.send_to(&fit(a, room), from))));
        }
    });
    thread::spawn(move || {
        for mut c in tcp.incoming().flatten() {
            let ask = ask_tcp.clone();
            thread::spawn(move || -> io::Result<()> {
                c.set_read_timeout(Some(Duration::from_secs(30)))?;
                loop {
                    let mut len = [0; 2];
                    c.read_exact(&mut len)?;
                    let mut query = vec![0; u16::from_be_bytes(len) as usize];
                    c.read_exact(&mut query)?;
                    let (tx, rx) = mpsc::channel();
                    ask(&query, Box::new(move |a| drop(tx.send(a))))?;
                    let Ok(a) = rx.recv_timeout(Duration::from_secs(30)) else { return Ok(()) };
                    c.write_all(&[&(a.len() as u16).to_be_bytes(), &a[..]].concat())?;
                }
            });
        }
    });
    println!("forge-vm: dns");
    loop {
        let (_, data) = read_frame(&mut conn)?;
        let Some((key, answer)) = data.split_first_chunk::<4>() else { continue };
        let then = waiting.lock().unwrap().1.remove(&u32::from_le_bytes(*key));
        if let Some(then) = then {
            then(answer.to_vec());
        }
    }
}

/// Where the first question of a DNS message ends.
fn question_end(m: &[u8]) -> Option<usize> {
    let mut at = 12;
    loop {
        match *m.get(at)? as usize {
            0 => return Some(at + 5).filter(|e| *e <= m.len()),
            n => at += n + 1,
        }
    }
}

/// The largest answer by UDP that who sent `query` takes: 512 bytes, unless it says otherwise (EDNS).
fn room(query: &[u8]) -> usize {
    let opt = question_end(query).and_then(|e| query.get(e..e + 5));
    match opt {
        Some([0, 0, 41, hi, lo]) => u16::from_be_bytes([*hi, *lo]).max(512) as usize,
        _ => 512,
    }
}

/// An answer that is too large becomes "truncated", for which the program asks again by TCP.
fn fit(mut answer: Vec<u8>, room: usize) -> Vec<u8> {
    if answer.len() > room
        && let Some(end) = question_end(&answer)
    {
        answer.truncate(end);
        answer[2] |= 2;
        answer[6..12].fill(0);
    }
    answer
}

/// The ports in a /proc/net/tcp that listen for this VM's host. Those that programs let the kernel choose, as forge
/// does between its own processes, are not for it. Nor is 53, where the agent answers DNS.
fn listening(table: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = table
        .lines()
        .skip(1)
        .filter_map(|l| {
            let mut f = l.split_whitespace().skip(1);
            let (ip, port) = f.next()?.split_once(':')?;
            let port = u16::from_str_radix(port, 16).ok()?;
            (f.nth(1)? == "0A" && port != 53 && (ip == "00000000" || ip == "0100007F" && port < 32768)).then_some(port)
        })
        .collect();
    ports.sort();
    ports.dedup();
    ports
}

/// The VM costs memory, so it ends when no command and no project has run for a while. The next command starts it again.
fn power_off_when_idle() {
    let mut trimmed = Instant::now();
    let mut cache = (Instant::now(), 0);
    loop {
        thread::sleep(Duration::from_secs(5));
        if cache.0.elapsed() > Duration::from_secs(20) {
            cache = (Instant::now(), drop_cache(cache.1));
        }
        let since = BUSY.lock().unwrap().1;
        if trimmed.elapsed() > TRIM && since.is_some_and(|t| t > trimmed) {
            trimmed = Instant::now();
            trim();
        }
        if let Some(unused) = unused(&BUSY, IDLE, projects) {
            println!("forge-vm: idle");
            power_off(unused);
        }
    }
}

/// Whether nothing has used the VM for `idle`. No command can start as long as the answer is held.
fn unused(busy: &Mutex<Busy>, idle: Duration, projects: impl Fn() -> bool) -> Option<MutexGuard<'_, Busy>> {
    let mut busy = busy.lock().unwrap();
    if busy.0 > 0 || busy.1.is_none_or(|t| t.elapsed() < idle) {
        return None;
    }
    if projects() {
        busy.1 = Some(Instant::now());
        return None;
    }
    Some(busy)
}

/// Does a forge run here besides this one?
fn projects() -> bool {
    let me = std::process::id().to_string();
    fs::read_dir("/proc").into_iter().flatten().flatten().any(|e| e.file_name() != *me && e.file_name().to_string_lossy().parse::<u32>().is_ok() && fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c == "forge\n"))
}

/// Gives Windows the memory with files that forge itself read or wrote, as in a pull, once that is over: when they
/// are as many as `before`. Containers have cgroups of their own and keep theirs.
fn drop_cache(before: u64) -> u64 {
    let main = Path::new("/sys/fs/cgroup/forge-engine/main");
    let now = fs::read_to_string(main.join("memory.stat")).map_or(0, |s| file_cache(&s));
    if now > 32 << 20 && now <= before {
        let _ = fs::write(main.join("memory.reclaim"), now.to_string()); // fails if it can't free all of it
    }
    now
}

fn file_cache(stat: &str) -> u64 {
    stat.lines().find_map(|l| l.strip_prefix("file ")?.parse().ok()).unwrap_or(0)
}

/// Gives the space of deleted files back to Windows.
fn trim() {
    let _ = Command::new("fstrim").arg("/home/forge").status();
}

fn power_off(_unused: MutexGuard<Busy>) {
    trim();
    unsafe { libc::sync() };
    let _ = Command::new("umount").arg("/home/forge").status();
    unsafe { libc::reboot(libc::RB_POWER_OFF) };
}

#[cfg(test)]
mod tests {
    use std::{sync::Mutex, time::{Duration, Instant}};

    #[test]
    fn no_command_starts_while_the_vm_ends() {
        let old = Instant::now();
        let busy = Mutex::new((0, Some(old)));
        assert!(super::unused(&busy, Duration::from_secs(60), || false).is_none(), "just used");
        let ending = super::unused(&busy, Duration::ZERO, || false);
        assert!(ending.is_some() && busy.try_lock().is_err(), "a command waits");
        drop(ending);
        assert!(super::unused(&busy, Duration::ZERO, || true).is_none(), "a project runs");
        assert!(busy.lock().unwrap().1.unwrap() > old);
        busy.lock().unwrap().0 = 1;
        assert!(super::unused(&busy, Duration::ZERO, || false).is_none(), "a command runs");
    }

    #[test]
    fn refuses_a_folder_it_does_not_have() {
        assert_eq!(super::folder("/proc").unwrap(), "/proc");
        assert!(super::folder("/mnt/no-such-drive/app").unwrap_err().to_string().contains("/mnt/no-such-drive/app"));
    }

    #[test]
    fn finds_listening_ports() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue
   0: 00000000:1F90 00000000:0000 0A 00000000:00000000
   1: 0100007F:1388 00000000:0000 0A 00000000:00000000
   2: 0100007F:8825 00000000:0000 0A 00000000:00000000
   3: 0100007F:1F91 0100007F:8825 01 00000000:00000000
   4: 0100580A:0035 00000000:0000 0A 00000000:00000000
   5: 00000000:0035 00000000:0000 0A 00000000:00000000
";
        assert_eq!(super::listening(table), [5000, 8080]);
    }

    #[test]
    fn reads_the_file_cache() {
        assert_eq!(super::file_cache("anon 5\nfile_mapped 7\nfile 4096\n"), 4096);
        assert_eq!(super::file_cache("anon 5\n"), 0);
    }

    #[test]
    fn truncates_dns_answers() {
        let question = b"\x01a\x02bc\0\0\x01\0\x01";
        let query = [&[1, 2, 1, 0, 0, 1, 0, 0, 0, 0, 0, 1][..], question].concat();
        assert_eq!(super::room(&query), 512);
        assert_eq!(super::room(&[&query[..], b"\0\0\x29\x10\0\0\0\0\0\0\0"].concat()), 4096);
        assert_eq!(super::room(b"short"), 512);
        let answer = [&[1, 2, 0x81, 0x80, 0, 1, 0, 9, 0, 0, 0, 0][..], question, &[7; 600]].concat();
        assert_eq!(super::fit(answer.clone(), 4096), answer);
        assert_eq!(super::fit(answer, 512), [&[1, 2, 0x83, 0x80, 0, 1, 0, 0, 0, 0, 0, 0][..], question].concat());
    }
}
