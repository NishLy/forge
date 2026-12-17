//! forge's own VM: Linux containers on Windows without WSL, for who chooses it (engine.rs). The first command that needs it starts a process that
//! holds the VM (`hold`); it ends when nothing has run for a minute. Commands talk to the agent in it (src/vm.rs of
//! the forge crate) over Hyper-V sockets, each connection starting with one line of JSON.

mod dns;
mod hcs;
mod link;
mod p9;

use crate::{engine, ports, wsl::ID};
use anyhow::{Context, Result, bail};
use std::{
    env,
    fs::{self, File},
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    mem::{ManuallyDrop, size_of},
    net::{Shutdown, TcpListener, TcpStream},
    os::windows::{io::{FromRawHandle, FromRawSocket}, process::CommandExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering::SeqCst}, mpsc},
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
        Networking::WinSock::{AF_HYPERV, INVALID_SOCKET, SOCK_STREAM, WSADATA, WSAStartup, connect as ws_connect, socket},
        Storage::FileSystem::GetDriveTypeW,
        System::{
            Console::*,
            Hypervisor::{HV_PROTOCOL_RAW, SOCKADDR_HV},
            Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, GetCurrentProcess, TerminateProcess},
        },
    },
    core::{BOOL, GUID},
};

static KERNEL: &[u8] = include_bytes!("../../windows/engine/kernel");
static INITRD: &[u8] = include_bytes!("../../windows/engine/initrd");
/// The agent's port, as Windows names it.
const SERVICE: GUID = GUID::from_u128(0x000000f0_facb_11e6_bd58_64006a7986d3);
/// The argument that makes this exe hold the VM.
pub const HOLD: &str = "--hold-vm";

fn dir() -> Result<PathBuf> {
    let dir = engine::dir()?.join("vm");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Connects to the agent and says what for. The socket is not TCP, but std's type does all we need with it.
fn connect(vm: &GUID, request: serde_json::Value) -> io::Result<TcpStream> {
    static WSA: OnceLock<()> = OnceLock::new();
    WSA.get_or_init(|| unsafe {
        WSAStartup(0x202, &mut std::mem::zeroed::<WSADATA>());
    });
    let mut s = unsafe {
        let s = socket(AF_HYPERV as i32, SOCK_STREAM, HV_PROTOCOL_RAW as i32);
        if s == INVALID_SOCKET {
            return Err(io::Error::last_os_error());
        }
        let s = TcpStream::from_raw_socket(s as _);
        let addr = SOCKADDR_HV { Family: AF_HYPERV, Reserved: 0, VmId: *vm, ServiceId: SERVICE };
        if ws_connect(std::os::windows::io::AsRawSocket::as_raw_socket(&s) as _, (&raw const addr).cast(), size_of::<SOCKADDR_HV>() as i32) != 0 {
            return Err(io::Error::last_os_error());
        }
        s
    };
    s.write_all(format!("{request}\n").as_bytes())?;
    Ok(s)
}

/// A frame is a type, a little-endian length and the data.
fn frame(conn: &mut TcpStream, kind: u8, data: &[u8]) -> io::Result<()> {
    let mut buf = vec![kind];
    buf.extend((data.len() as u32).to_le_bytes());
    buf.extend(data);
    conn.write_all(&buf)
}

fn read_frame(conn: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    conn.read_exact(&mut head)?;
    let mut data = vec![0; u32::from_le_bytes(head[1..].try_into().unwrap()) as usize];
    conn.read_exact(&mut data)?;
    Ok((head[0], data))
}

/// Is a process holding the VM? It has this file locked as long as it lives.
fn held(dir: &std::path::Path) -> bool {
    File::create(dir.join("running")).is_ok_and(|f| f.try_lock().is_err())
}

/// The running VM and the build of forge that started it.
fn running(dir: &std::path::Path) -> Option<(GUID, String)> {
    let id = fs::read_to_string(dir.join("id")).ok()?;
    let (vm, build) = id.split_once(' ')?;
    let vm = hcs::guid(vm)?;
    held(dir).then(|| (vm, build.to_string()))
}

/// The VM's id, after starting it if it doesn't run, and whether it is of this build.
fn ensure() -> Result<(GUID, bool)> {
    let dir = dir()?;
    if let Some((vm, build)) = running(&dir)
        && build == ID
    {
        return Ok((vm, true));
    }
    // The app starts several commands at once.
    let lock = File::create(dir.join("lock"))?;
    lock.lock()?;
    if let Some((vm, build)) = running(&dir) {
        // Another version's VM goes, unless it has projects.
        if build == ID || !retire(&dir, &vm) {
            return Ok((vm, build == ID));
        }
    }
    // One may be on its way out.
    wait(Duration::from_secs(20), || !held(&dir));
    eprintln!("forge: starting the Linux VM");
    let _ = fs::remove_file(dir.join("id"));
    let log = File::create(dir.join("vm.log"))?;
    // Who reads our output would otherwise wait for the holder too.
    for h in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe { SetHandleInformation(GetStdHandle(h), HANDLE_FLAG_INHERIT, 0) };
    }
    let mut holder = Command::new(env::current_exe()?)
        .arg(HOLD)
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some((vm, _)) = running(&dir) {
            return Ok((vm, true));
        }
        let ended = holder.try_wait()?.is_some();
        if ended || start.elapsed() > Duration::from_secs(60) {
            let _ = holder.kill();
            let log = String::from_utf8_lossy(&fs::read(dir.join("vm.log"))?).into_owned();
            let why = log.rsplit_once("Error: ").map_or(log.as_str(), |(_, e)| e);
            bail!("the Linux VM did not start: {}", why.trim());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Asks the VM to end if it has no projects. Did it?
fn retire(dir: &std::path::Path, vm: &GUID) -> bool {
    let mut said = String::new();
    let asked = connect(vm, serde_json::json!({ "do": "retire" })).and_then(|mut c| c.read_to_string(&mut said));
    if asked.is_ok() && said.starts_with("busy") {
        eprintln!("forge: projects still run on the version before; stop them to use this one for Linux containers");
        return false;
    }
    wait(Duration::from_secs(20), || !held(dir))
}

fn wait(most: Duration, done: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > most {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Asks the VM to run a command, and once more if it was just ending: it says when it takes one.
fn start(request: serde_json::Value) -> Result<TcpStream> {
    let dir = dir()?;
    let mut again = false;
    loop {
        let (vm, ours) = ensure()?;
        let taken = connect(&vm, request.clone()).and_then(|mut conn| {
            if ours {
                read_frame(&mut conn)?; // an older version's VM doesn't say it
            }
            Ok(conn)
        });
        if taken.is_err() && !again && wait(Duration::from_secs(20), || !held(&dir)) {
            again = true;
            continue;
        }
        return taken.context("connect to the Linux VM");
    }
}

/// Runs the Linux forge in the VM with these arguments; its exit code.
pub fn run(args: Vec<String>, cwd: String, vars: Vec<(&str, String)>) -> Result<i32> {
    let command = args.first().cloned().unwrap_or_default();
    let console = Console::new();
    let size = console.as_ref().map(|_| Console::size());
    let conn = start(serde_json::json!({ "do": "run", "args": args, "cwd": cwd, "env": vars, "tty": size }))?;

    static CONN: OnceLock<Mutex<TcpStream>> = OnceLock::new();
    let _ = CONN.set(Mutex::new(conn.try_clone()?));
    fn send(kind: u8, data: &[u8]) -> io::Result<()> {
        frame(&mut CONN.get().unwrap().lock().unwrap(), kind, data)
    }
    // Ctrl-C is for the command, which answers with its exit code. In a terminal it is input like any other.
    unsafe extern "system" fn on_event(event: u32) -> BOOL {
        let ours = event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT;
        if ours {
            let _ = send(2, &[]);
        }
        ours as BOOL
    }
    unsafe { SetConsoleCtrlHandler(Some(on_event), 1) };
    let tty = console.is_some();
    thread::spawn(move || {
        let mut buf = vec![0; 64 * 1024];
        let mut stdin = io::stdin().lock();
        loop {
            let n = match stdin.read(&mut buf) {
                // std takes Ctrl-Z for the end of a console's input; Linux programs have their own use for it.
                Ok(0) if tty => {
                    buf[0] = 0x1a;
                    1
                }
                Ok(n) => n,
                Err(_) => 0,
            };
            if send(0, &buf[..n]).is_err() || n == 0 {
                return;
            }
        }
    });
    if let Some(mut last) = size {
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(200));
                let now = Console::size();
                if now != last {
                    last = now;
                    let _ = send(1, &[now.0.to_le_bytes(), now.1.to_le_bytes()].concat());
                }
            }
        });
    }

    // The holder finds out that a port is taken; who started the container must know. `run` is only told of new ones.
    let dir = dir()?;
    let told = Arc::new(Mutex::new(if command == "run" { taken_ports(&dir) } else { vec![] }));
    let tell = move || {
        let mut told = told.lock().unwrap();
        for t in taken_ports(&dir) {
            if !told.contains(&t) {
                eprint!("forge: {t}{}", if tty { "\r\n" } else { "\n" });
                told.push(t);
            }
        }
    };
    let tells = matches!(&*command, "run" | "up" | "dev" | "ps");
    if tells {
        let tell = tell.clone();
        thread::spawn(move || {
            loop {
                tell();
                thread::sleep(Duration::from_millis(500));
            }
        });
    }

    // Not std's: in a console those refuse what isn't UTF-8.
    let std_file = |h| ManuallyDrop::new(unsafe { File::from_raw_handle(GetStdHandle(h)) });
    let (mut out, mut err) = (std_file(STD_OUTPUT_HANDLE), std_file(STD_ERROR_HANDLE));
    let mut conn = BufReader::with_capacity(64 * 1024, conn);
    loop {
        let (kind, data) = read_frame(&mut conn).context("the Linux VM ended")?;
        match kind {
            1 => out.write_all(&data)?,
            2 => err.write_all(&data)?,
            3 => {
                if command == "up" {
                    thread::sleep(Duration::from_millis(600)); // the VM looks at its ports four times a second
                }
                if tells {
                    tell();
                }
                return Ok(i32::from_le_bytes(data.try_into().ok().context("odd exit code")?));
            }
            _ => {}
        }
    }
}

/// A console given to the command as its terminal, until this is dropped.
struct Console {
    modes: (u32, u32),
    page: u32,
}

impl Console {
    /// None when input or output is a file or a pipe.
    fn new() -> Option<Console> {
        if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
            return None;
        }
        unsafe {
            let (i, o) = (GetStdHandle(STD_INPUT_HANDLE), GetStdHandle(STD_OUTPUT_HANDLE));
            let mut modes = (0, 0);
            if GetConsoleMode(i, &mut modes.0) == 0 || GetConsoleMode(o, &mut modes.1) == 0 {
                return None;
            }
            let page = GetConsoleOutputCP();
            SetConsoleOutputCP(65001);
            SetConsoleMode(i, ENABLE_VIRTUAL_TERMINAL_INPUT);
            SetConsoleMode(o, modes.1 | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN);
            Some(Console { modes, page })
        }
    }

    /// Rows and columns.
    fn size() -> (u16, u16) {
        unsafe {
            let mut i: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut i) == 0 {
                return (24, 80);
            }
            ((i.srWindow.Bottom - i.srWindow.Top + 1) as u16, (i.srWindow.Right - i.srWindow.Left + 1) as u16)
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        unsafe {
            SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), self.modes.0);
            SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), self.modes.1);
            SetConsoleOutputCP(self.page);
        }
    }
}

/// Starts the VM and stays until it ends. Its output goes to vm.log.
pub fn hold() -> ! {
    let done = hold_vm();
    if let Err(e) = &done {
        eprintln!("Error: {e:#}");
    }
    // Not exit: the network service's DLL can hang in it.
    unsafe { TerminateProcess(GetCurrentProcess(), done.is_err() as u32) };
    unreachable!()
}

fn hold_vm() -> Result<()> {
    let dir = dir()?;
    let running = File::create(dir.join("running"))?;
    // Others take the lock for a moment, to see whether we live.
    if !wait(Duration::from_secs(5), || running.try_lock().is_ok()) {
        bail!("the VM already runs");
    }
    let _ = fs::remove_file(dir.join("ports"));
    fs::write(dir.join("kernel"), KERNEL)?;
    fs::write(dir.join("initrd"), INITRD)?;
    let pipe = format!(r"\\.\pipe\forge-vm-{}", std::process::id());
    let (_vm, id) = hcs::start(&dir, &pipe)?;

    // Windows serves the pipe of the VM's serial port, and closes it when the VM ends.
    let start = Instant::now();
    let console = loop {
        match File::options().read(true).write(true).open(&pipe) {
            Ok(f) => break f,
            Err(e) if start.elapsed() > Duration::from_secs(10) => return Err(e).context("open the VM's console"),
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    };
    let (tx, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(console).split(b'\n').map_while(io::Result::ok) {
            let line = String::from_utf8_lossy(&line).trim().to_string();
            println!("{line}");
            let _ = tx.send(line);
        }
    });
    let until = |what: &str| -> Result<String> {
        loop {
            let line = lines.recv_timeout(Duration::from_secs(40)).map_err(|_| anyhow::anyhow!("the VM stopped answering while starting"))?;
            if let Some(e) = line.strip_prefix("forge-vm: error: ") {
                bail!("{e}");
            }
            if let Some(rest) = line.strip_prefix(what) {
                return Ok(rest.to_string());
            }
        }
    };
    until("forge-vm: ready")?;
    thread::spawn(move || {
        loop {
            let Err(e) = connect(&id, serde_json::json!({ "do": "dns" })).and_then(|c| dns::serve(c, hcs::dns()));
            println!("dns: {e}");
            thread::sleep(Duration::from_secs(1)); // the agent starts again if it ends
        }
    });
    until("forge-vm: dns")?;

    for letter in 'A'..='Z' {
        let root = format!(r"{letter}:\");
        if unsafe { GetDriveTypeW(hcs::wide(&root).as_ptr()) } != 3 {
            continue; // not a fixed disk
        }
        let at = format!("/mnt/{}", letter.to_ascii_lowercase());
        let conn = connect(&id, serde_json::json!({ "do": "mount", "at": at }))?;
        thread::spawn(move || {
            if let Err(e) = p9::serve(conn, root.into()) {
                println!("files: {e}");
            }
        });
        let status = until(&format!("forge-vm: {at} "))?;
        if status != "exit status: 0" {
            println!("no {letter}: in the VM ({status})");
        }
    }
    let folder = dir.clone();
    thread::spawn(move || {
        if let Err(e) = forward_ports(id, &folder) {
            println!("ports: {e}");
        }
    });
    // Under a new name first: readers must see all of it.
    fs::write(dir.join("id.new"), format!("{} {ID}", hcs::guid_text(&id)))?;
    fs::rename(dir.join("id.new"), dir.join("id"))?;
    while lines.recv().is_ok() {}
    let _ = fs::remove_file(dir.join("id"));
    Ok(())
}

/// Makes the ports that listen in the VM reachable on this PC's localhost, as WSL does. Those that this PC has no room
/// for are in the file `ports`, for the commands to tell.
fn forward_ports(vm: GUID, dir: &std::path::Path) -> io::Result<()> {
    let lines = BufReader::new(connect(&vm, serde_json::json!({ "do": "ports" }))?).lines();
    let (tx, changes) = mpsc::channel();
    thread::spawn(move || lines.for_each(|line| drop(tx.send(line.and_then(|l| Ok(serde_json::from_str::<Vec<u16>>(&l)?))))));
    let (mut open, mut wanted, mut told) = (ports::Open::<Arc<AtomicBool>>::new(), vec![], Vec::<String>::new());
    loop {
        match changes.recv_timeout(Duration::from_secs(2)) {
            Ok(ports) => wanted = ports?,
            Err(mpsc::RecvTimeoutError::Timeout) => {} // a taken port may be free now
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
        let close = |port, ip: &str, stop: Arc<AtomicBool>| {
            stop.store(true, SeqCst);
            let _ = TcpStream::connect((ip, port)); // wakes its accept
        };
        let taken = ports::sync(&mut open, &wanted, close, |port, ip| {
            let listener = TcpListener::bind((ip, port))?;
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            thread::spawn(move || forward(listener, port, vm, &stopped));
            Ok(stop)
        });
        if taken != told {
            taken.iter().filter(|t| !told.contains(t)).for_each(|t| println!("{t}"));
            fs::write(dir.join("ports.new"), taken.join("\n"))?; // readers must see all of it
            fs::rename(dir.join("ports.new"), dir.join("ports"))?;
            told = taken;
        }
    }
}

/// The lines about ports that this PC has no room for.
fn taken_ports(dir: &std::path::Path) -> Vec<String> {
    fs::read_to_string(dir.join("ports")).unwrap_or_default().lines().map(Into::into).collect()
}

fn forward(listener: TcpListener, port: u16, vm: GUID, stop: &AtomicBool) {
    for client in listener.incoming().flatten() {
        if stop.load(SeqCst) {
            return;
        }
        thread::spawn(move || -> io::Result<()> {
            let there = connect(&vm, serde_json::json!({ "do": "connect", "port": port }))?;
            let (mut a, mut b) = (client.try_clone()?, there.try_clone()?);
            thread::spawn(move || {
                let _ = io::copy(&mut a, &mut b);
                let _ = b.shutdown(Shutdown::Write);
            });
            let _ = io::copy(&mut &there, &mut &client);
            client.shutdown(Shutdown::Write)
        });
    }
}

pub fn allowed() -> bool {
    hcs::allowed()
}

/// The file that says that `set_up` made the user a Hyper-V administrator.
fn added() -> Result<PathBuf> {
    Ok(dir()?.join("added-to-hyper-v-administrators"))
}

/// Who made the user a Hyper-V administrator: `forge`, or `unknown` as versions before didn't write it down.
pub fn added_by() -> Option<&'static str> {
    if added().is_ok_and(|f| f.exists()) { Some("forge") } else { hcs::member(hcs::ADMINISTRATORS).then_some("unknown") }
}

/// Lets this user run the VM, once, as administrator: turns on Virtual Machine Platform and adds the user to
/// Hyper-V Administrators, which Windows sees after the next sign-in.
pub fn set_up() -> Result<()> {
    let script = format!(
        "$ErrorActionPreference='Stop'; \
         Enable-WindowsOptionalFeature -Online -NoRestart -FeatureName VirtualMachinePlatform | Out-Null; \
         try {{ Add-LocalGroupMember -SID {} -Member '{}' }} catch [Microsoft.PowerShell.Commands.MemberExistsException] {{ exit 3 }}",
        hcs::ADMINISTRATORS,
        hcs::user()?
    );
    match as_administrator(&script)? {
        Some(0) => Ok(fs::write(added()?, "")?),
        Some(3) => Ok(()), // not our doing
        Some(2) => bail!("Windows was not changed: setting up the VM needs an administrator's yes"),
        _ => bail!("Windows could not turn on Virtual Machine Platform or add you to Hyper-V Administrators"),
    }
}

/// Takes the user out of Hyper-V Administrators, from the next sign-in on. Virtual Machine Platform stays, as WSL
/// needs it, and so do the VM's files.
pub fn undo_set_up() -> Result<()> {
    let script = format!(
        "$ErrorActionPreference='Stop'; \
         try {{ Remove-LocalGroupMember -SID {} -Member '{}' }} catch [Microsoft.PowerShell.Commands.MemberNotFoundException] {{ }}",
        hcs::ADMINISTRATORS,
        hcs::user()?
    );
    match as_administrator(&script)? {
        Some(0) => {
            let _ = fs::remove_file(added()?); // it isn't there if an older version added the user
            Ok(())
        }
        Some(2) => bail!("Windows was not changed: this needs an administrator's yes"),
        _ => bail!("Windows could not take you out of Hyper-V Administrators"),
    }
}

/// Runs a PowerShell script after Windows asked for an administrator; its exit code, 2 if the answer was no.
fn as_administrator(script: &str) -> Result<Option<i32>> {
    // PowerShell's own encoding: UTF-16 in base64.
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let outer = format!("try {{ $p = Start-Process powershell -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ArgumentList '-NoProfile -EncodedCommand {}' -ErrorAction Stop }} catch {{ exit 2 }}; exit $p.ExitCode", base64(&bytes));
    Ok(Command::new("powershell").args(["-NoProfile", "-Command", &outer]).creation_flags(CREATE_NO_WINDOW).status()?.code())
}

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = c.iter().fold(0u32, |n, b| n << 8 | *b as u32) << (8 * (3 - c.len()));
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes_base64() {
        assert_eq!(["", "f", "fo", "foo", "foob"].map(|s| super::base64(s.as_bytes())), ["", "Zg==", "Zm8=", "Zm9v", "Zm9vYg=="]);
    }
}
