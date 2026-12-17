//! The connection between `forge cluster`'s controller and its agents: HTTP/1.1, one request each, over TLS 1.3.
//!
//! An agent has a key of its own ([`identity`]) and no certificate: it shows the bare public key (RFC 7250), and
//! nodes.toml says which one to expect. The caller checks that before it sends anything, the token first of all.

use super::up::write_private;
use anyhow::{Context, Result, anyhow, bail};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::AlwaysResolvesServerRawPublicKeys;
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, ServerConfig, ServerConnection, SignatureScheme, StreamOwned};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use nix::sys::socket::{setsockopt, sockopt};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

const NO_TLS: &str = "it doesn't speak TLS: it was started with --insecure-http or by an older forge. Restart it with this version, or say `insecure_http = true` for it in the nodes file";

/// What controllers and agents say to each other; raised when an older one could not follow.
pub const API: u32 = 2;
/// Every request carries it, with `API`.
pub const API_HEADER: &str = "Forge-Cluster";
const MAX_HEAD: usize = 16 << 10;
const MAX_REPLY: u64 = 16 << 20;

/// An agent, as nodes.toml names it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub addr: SocketAddr,
    /// `sha256:` and the hex digest of its public key, as `forge agent` prints it.
    pub key: Option<String>,
    /// Plain HTTP, for an agent started with `--insecure-http`.
    #[serde(default)]
    pub insecure_http: bool,
}

/// A socket whose reads and writes all end by `until`.
pub struct Timed {
    sock: TcpStream,
    until: Option<Instant>,
}

impl Timed {
    fn left(&self) -> io::Result<Option<Duration>> {
        let Some(t) = self.until else { return Ok(None) };
        let left = t.saturating_duration_since(Instant::now());
        if left.is_zero() { Err(io::ErrorKind::TimedOut.into()) } else { Ok(Some(left)) }
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.sock.set_read_timeout(self.left()?)?;
        self.sock.read(buf)
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.sock.set_write_timeout(self.left()?)?;
        self.sock.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub enum Link {
    Plain(Timed),
    Client(Box<StreamOwned<ClientConnection, Timed>>),
    Server(Box<StreamOwned<ServerConnection, Timed>>),
}

impl Read for Link {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Link::Plain(s) => s.read(buf),
            Link::Client(s) => s.read(buf),
            Link::Server(s) => s.read(buf),
        }
    }
}

impl Write for Link {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Link::Plain(s) => s.write(buf),
            Link::Client(s) => s.write(buf),
            Link::Server(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Link::Plain(s) => s.flush(),
            Link::Client(s) => s.flush(),
            Link::Server(s) => s.flush(),
        }
    }
}

/// The lines of a request or an answer before its body.
pub struct Head(Vec<String>);

impl Head {
    /// Byte by byte, so that what follows stays in the link.
    fn read(link: &mut impl Read) -> io::Result<Head> {
        let mut buf = vec![];
        let mut b = [0u8];
        while !buf.ends_with(b"\r\n\r\n") {
            if buf.len() == MAX_HEAD {
                return Err(io::Error::other("the head is too long"));
            }
            link.read_exact(&mut b)?;
            buf.push(b[0]);
        }
        Ok(Head(String::from_utf8_lossy(&buf).lines().map(String::from).collect()))
    }

    /// The `i`th word of the first line.
    pub fn word(&self, i: usize) -> &str {
        self.0[0].split(' ').nth(i).unwrap_or("")
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0[1..].iter().filter_map(|l| l.split_once(':')).find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim())
    }

    pub fn body(&self, link: &mut impl Read, max: u64) -> io::Result<Vec<u8>> {
        let n: u64 = self.get("Content-Length").map_or(Ok(0), str::parse).map_err(io::Error::other)?;
        if n > max {
            return Err(io::Error::other("the body is too long"));
        }
        let mut body = vec![];
        if link.take(n).read_to_end(&mut body)? as u64 != n {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(body)
    }
}

/// The caller's side: the token, and a TLS setup for each key it has met.
pub struct Client {
    token: String,
    tls: Mutex<HashMap<String, Arc<ClientConfig>>>,
}

impl Client {
    pub fn new(token: String) -> Client {
        Client { token, tls: Mutex::default() }
    }

    /// A link to the agent that `node` means and to no other.
    fn open(&self, node: &Node, until: Instant) -> Result<Link> {
        let sock = TcpStream::connect_timeout(&node.addr, until.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)))?;
        let _ = sock.set_nodelay(true);
        let mut sock = Timed { sock, until: Some(until) };
        let Some(key) = &node.key else {
            if !node.insecure_http {
                bail!("no key to know it by");
            }
            return Ok(Link::Plain(sock));
        };
        let config = self.tls.lock().unwrap().entry(key.clone()).or_insert_with(|| Arc::new(client_config(key))).clone();
        let mut conn = ClientConnection::new(config, ServerName::from(node.addr.ip()))?;
        while conn.is_handshaking() {
            conn.complete_io(&mut sock).map_err(|e| match e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()) {
                Some(rustls::Error::General(m)) => anyhow!("{m}; nothing was sent to it"),
                Some(rustls::Error::InvalidMessage(_)) => anyhow!(NO_TLS),
                // An older agent waits for the rest of what it takes for a request.
                _ if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) && speaks_http(&node.addr) => anyhow!(NO_TLS),
                _ => anyhow!(e).context("TLS"),
            })?;
        }
        Ok(Link::Client(Box::new(StreamOwned::new(conn, sock))))
    }

    /// One request; the status, and the link with the body still in it.
    fn send(&self, node: &Node, method: &str, path: &str, body: &[u8], timeout: Duration) -> Result<(Head, Link)> {
        let mut link = self.open(node, Instant::now() + timeout)?;
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n{API_HEADER}: {API}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            node.addr,
            self.token,
            body.len()
        );
        link.write_all(&[head.as_bytes(), body].concat())?;
        link.flush()?;
        Ok((Head::read(&mut link)?, link))
    }

    pub fn call<T: DeserializeOwned>(&self, node: &Node, method: &str, path: &str, body: Option<&impl Serialize>, timeout: Duration) -> Result<T> {
        let body = body.map(serde_json::to_vec).transpose()?.unwrap_or_default();
        let what = || format!("{method} {}{path}", node.addr);
        let (head, mut link) = self.send(node, method, path, &body, timeout).with_context(what)?;
        let text = head.body(&mut link, MAX_REPLY).with_context(what)?;
        if !head.word(1).starts_with('2') {
            bail!("{}: HTTP {}: {}", what(), head.word(1), String::from_utf8_lossy(&text));
        }
        Ok(serde_json::from_slice(&text)?)
    }

    /// A connection to `port` of one of the agent's replicas, through the agent.
    pub fn tunnel(&self, node: &Node, port: u16) -> Result<Link> {
        let (head, mut link) = self.send(node, "CONNECT", &format!("/port/{port}"), &[], Duration::from_secs(5))?;
        if head.word(1) != "200" {
            let text = head.body(&mut link, MAX_REPLY)?;
            bail!("{}: HTTP {}: {}", node.addr, head.word(1), String::from_utf8_lossy(&text));
        }
        Ok(link)
    }
}

/// Does it answer a request without a token in clear?
fn speaks_http(addr: &SocketAddr) -> bool {
    let ask = || -> io::Result<bool> {
        let sock = TcpStream::connect_timeout(addr, Duration::from_millis(500))?;
        let mut sock = Timed { sock, until: Some(Instant::now() + Duration::from_millis(500)) };
        sock.write_all(b"GET /node HTTP/1.1\r\nHost: agent\r\n\r\n")?;
        let mut b = [0; 5];
        sock.read_exact(&mut b)?;
        Ok(b == *b"HTTP/")
    };
    ask().unwrap_or(false)
}

/// The agent's side.
pub struct Server(Option<Arc<ServerConfig>>);

impl Server {
    /// `None`: plain HTTP. Else with the key that `identity` gave.
    pub fn new(key: Option<CertifiedKey>) -> Result<Server> {
        let tls = |key| -> Result<_> {
            let config = ServerConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS13])?;
            Ok(Arc::new(config.with_no_client_auth().with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(Arc::new(key))))))
        };
        Ok(Server(key.map(tls).transpose()?))
    }

    /// The request on a new connection. All of it, and the answer, has to come within `timeout`.
    pub fn accept(&self, sock: TcpStream, timeout: Duration) -> Result<(Head, Link)> {
        let _ = sock.set_nodelay(true);
        let mut sock = Timed { sock, until: Some(Instant::now() + timeout) };
        let mut link = match &self.0 {
            None => Link::Plain(sock),
            Some(config) => {
                sock.sock.set_read_timeout(sock.left()?)?;
                let mut first = [0u8];
                // A TLS handshake starts with 22, a method with a letter.
                if sock.sock.peek(&mut first)? == 1 && first[0] != 22 {
                    let head = Head::read(&mut sock)?;
                    let _ = head.body(&mut sock, MAX_REPLY);
                    let say = "this agent speaks TLS only: use this forge version for `forge cluster` too, and give the node's `key` in its nodes file";
                    reply(&mut Link::Plain(sock), 400, &serde_json::json!({ "error": say }).to_string())?;
                    bail!("a plain HTTP request");
                }
                Link::Server(Box::new(StreamOwned::new(ServerConnection::new(config.clone())?, sock)))
            }
        };
        Ok((Head::read(&mut link)?, link))
    }
}

/// Answer, and end the link.
pub fn reply(link: &mut Link, code: u16, json: &str) -> io::Result<()> {
    // The request may have taken long, as with an image to pull.
    let until = Some(Instant::now() + Duration::from_secs(10));
    match link {
        Link::Plain(s) => s.until = until,
        Link::Client(s) => s.sock.until = until,
        Link::Server(s) => {
            s.sock.until = until;
        }
    }
    let head = format!("HTTP/1.1 {code} \r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", json.len());
    link.write_all(&[head.as_bytes(), json.as_bytes()].concat())?;
    if let Link::Server(s) = link {
        s.conn.send_close_notify();
    }
    link.flush()
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(aws_lc_rs::default_provider())
}

fn fingerprint(public: &[u8]) -> String {
    format!("sha256:{}", Sha256::digest(public).iter().map(|b| format!("{b:02x}")).collect::<String>())
}

pub fn valid_key(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// This agent's key, made on its first start, and what nodes.toml calls it.
pub fn identity(dir: &Path) -> Result<(CertifiedKey, String)> {
    let path = dir.join("key.der");
    let der = match fs::read(&path) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            use ::aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
            let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &::aws_lc_rs::rand::SystemRandom::new()).map_err(|_| anyhow!("make a key"))?;
            let tmp = dir.join("key.der.tmp");
            write_private(&tmp, key.as_ref()).and_then(|_| fs::rename(&tmp, &path)).with_context(|| format!("write {}", path.display()))?;
            key.as_ref().to_vec()
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let key = aws_lc_rs::sign::any_ecdsa_type(&PrivatePkcs8KeyDer::from(der).into()).with_context(|| format!("{} is damaged; delete it for a new key", path.display()))?;
    let public = key.public_key().context("no public key")?.to_vec();
    let name = fingerprint(&public);
    Ok((CertifiedKey::new(vec![CertificateDer::from(public)], key), name))
}

/// Takes the one public key with this fingerprint.
#[derive(Debug)]
struct Pinned(String, Arc<CryptoProvider>);

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(&self, key: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        match fingerprint(key) {
            f if f == self.0 => Ok(ServerCertVerified::assertion()),
            f => Err(rustls::Error::General(format!("wrong key: the nodes file expects {}, but what answers there has {f}", self.0))),
        }
    }

    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }

    fn verify_tls13_signature(&self, msg: &[u8], key: &CertificateDer<'_>, sig: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature_with_raw_key(msg, &SubjectPublicKeyInfoDer::from(key.as_ref()), sig, &self.1.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

fn client_config(key: &str) -> ClientConfig {
    let p = provider();
    let config = ClientConfig::builder_with_provider(p.clone()).with_protocol_versions(&[&rustls::version::TLS13]).expect("the provider has TLS 1.3");
    config.dangerous().with_custom_certificate_verifier(Arc::new(Pinned(key.into(), p))).with_no_client_auth()
}

/// Move bytes both ways between `link` and `plain` until both directions have ended, passing each half-close on.
/// No time limit: a connection may stay quiet for long.
pub fn pump(link: Link, plain: TcpStream) -> io::Result<()> {
    let (mut tls, sock): (Option<rustls::Connection>, TcpStream) = match link {
        Link::Plain(t) => (None, t.sock),
        Link::Client(s) => (Some(s.conn.into()), s.sock.sock),
        Link::Server(s) => (Some(s.conn.into()), s.sock.sock),
    };
    for s in [&sock, &plain] {
        s.set_nonblocking(true)?;
        let _ = (setsockopt(s, sockopt::KeepAlive, &true), setsockopt(s, sockopt::TcpKeepIdle, &60));
    }
    let block = |r: io::Result<usize>| match r {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        r => r.map(Some),
    };
    let mut buf = vec![0u8; 16 << 10];
    // Bytes on their way to `plain`, and (without TLS) to `sock`.
    let (mut to_plain, mut to_sock) = (vec![], vec![]);
    // Nothing more comes from `sock` / from `plain`; the write side of `plain` / of `sock` is shut.
    let (mut sock_eof, mut plain_eof, mut plain_shut, mut sock_shut) = (false, false, false, false);
    loop {
        let mut moved = false;
        let before = (to_plain.len(), to_sock.len(), sock_eof, plain_eof);
        if to_plain.is_empty() && !sock_eof {
            match &mut tls {
                Some(c) => match block(c.reader().read(&mut buf))? {
                    Some(0) => sock_eof = true,
                    Some(n) => to_plain.extend_from_slice(&buf[..n]),
                    None => match block(c.read_tls(&mut &sock))? {
                        Some(0) => sock_eof = true,
                        Some(_) => moved = c.process_new_packets().map_err(io::Error::other).map(|_| true)?,
                        None => {}
                    },
                },
                None => match block((&sock).read(&mut buf))? {
                    Some(0) => sock_eof = true,
                    Some(n) => to_plain.extend_from_slice(&buf[..n]),
                    None => {}
                },
            }
        }
        // Not with nothing to write: even that fails once the write side is shut.
        if !to_plain.is_empty()
            && let Some(n) = block((&plain).write(&to_plain))?
        {
            to_plain.drain(..n);
        }
        if sock_eof && to_plain.is_empty() && !plain_shut {
            plain_shut = true;
            let _ = plain.shutdown(std::net::Shutdown::Write);
        }
        let sock_busy = tls.as_ref().map_or(!to_sock.is_empty(), |c| c.wants_write());
        if !sock_busy && !plain_eof {
            match block((&plain).read(&mut buf))? {
                Some(0) => {
                    plain_eof = true;
                    if let Some(c) = &mut tls {
                        c.send_close_notify();
                    }
                }
                Some(n) => match &mut tls {
                    Some(c) => c.writer().write_all(&buf[..n])?,
                    None => to_sock.extend_from_slice(&buf[..n]),
                },
                None => {}
            }
        }
        match &mut tls {
            Some(c) => {
                while c.wants_write() && block(c.write_tls(&mut &sock))?.is_some() {}
            }
            None => {
                if !to_sock.is_empty()
                    && let Some(n) = block((&sock).write(&to_sock))?
                {
                    to_sock.drain(..n);
                }
            }
        }
        let sock_busy = tls.as_ref().map_or(!to_sock.is_empty(), |c| c.wants_write());
        if plain_eof && !sock_busy && !sock_shut {
            sock_shut = true;
            let _ = sock.shutdown(std::net::Shutdown::Write);
        }
        if plain_shut && sock_shut {
            return Ok(());
        }
        if moved || (to_plain.len(), to_sock.len(), sock_eof, plain_eof) != before {
            continue;
        }
        // Nothing moved: wait for one side. A socket that waits on nothing is left out, or a hang-up would wake us again and again.
        let want = |fd: &TcpStream, read: bool, write: bool| {
            let events = if read { libc::POLLIN } else { 0 } | if write { libc::POLLOUT } else { 0 };
            libc::pollfd { fd: if events == 0 { -1 } else { fd.as_raw_fd() }, events, revents: 0 }
        };
        let mut fds = [want(&sock, !sock_eof && to_plain.is_empty(), sock_busy), want(&plain, !plain_eof && !sock_busy, !to_plain.is_empty())];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error());
        }
    }
}

/// A thread per connection: they mostly wait, and need little stack. Drops `f`, and with it the connection, when there is no room for one.
pub fn spawn(f: impl FnOnce() + Send + 'static) {
    if let Err(e) = thread::Builder::new().stack_size(512 << 10).spawn(f) {
        eprintln!("forge: dropped a connection: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const TOKEN: &str = "0123456789abcdef";

    /// Serves one request and gives everything that came in clear.
    fn agent(dir: &Path) -> (SocketAddr, String, thread::JoinHandle<Result<String>>) {
        fs::create_dir_all(dir).unwrap();
        let (key, name) = identity(dir).unwrap();
        assert_eq!(identity(dir).unwrap().1, name, "the key stays");
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = thread::spawn(move || {
            let (head, mut link) = Server::new(Some(key))?.accept(l.accept()?.0, Duration::from_secs(5))?;
            let body = head.body(&mut link, 100)?;
            reply(&mut link, 200, "true")?;
            Ok(format!("{} {} {} {}", head.word(0), head.word(1), head.get("authorization").unwrap_or("-"), String::from_utf8(body)?))
        });
        (addr, name, t)
    }

    #[test]
    fn only_the_right_agent_gets_the_token() {
        let dir = std::env::temp_dir().join(format!("forge-link-{}", std::process::id()));
        let node = |addr, key: &str| Node { addr, key: Some(key.into()), insecure_http: false };
        let call = |n: &Node| Client::new(TOKEN.into()).call::<bool>(n, "POST", "/x", Some(&7), Duration::from_secs(5));

        let (addr, name, t) = agent(&dir);
        assert!(valid_key(&name), "{name}");
        assert!(call(&node(addr, &name)).unwrap());
        assert_eq!(t.join().unwrap().unwrap(), format!("POST /x Bearer {TOKEN} 7"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(dir.join("key.der")).unwrap().permissions().mode() & 0o777, 0o600);

        // Another key: refused, and no request arrives.
        let (addr, _, t) = agent(&dir);
        let e = format!("{:#}", call(&node(addr, &fingerprint(b"other"))).unwrap_err());
        assert!(e.contains("wrong key") && e.contains(&name), "{e}");
        assert!(t.join().unwrap().is_err());

        // Plain HTTP on the port of an agent that was pinned: it sees no token.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = thread::spawn(move || {
            let mut s = l.accept().unwrap().0;
            let mut got = vec![0; 4096];
            let n = s.read(&mut got).unwrap();
            s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").unwrap();
            let _ = s.read_to_end(&mut got);
            got.truncate(n.max(got.len()));
            got
        });
        let e = format!("{:#}", call(&node(addr, &name)).unwrap_err());
        assert!(e.contains("doesn't speak TLS"), "{e}");
        assert!(!t.join().unwrap().windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()));

        // And a controller without TLS is told so.
        let (addr, _, t) = agent(&dir);
        let e = format!("{:#}", call(&Node { addr, key: None, insecure_http: true }).unwrap_err());
        assert!(e.contains("speaks TLS only"), "{e}");
        assert!(t.join().unwrap().is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A backend that reads to EOF, then sends it all back and closes.
    fn echo() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                thread::spawn(move || {
                    let mut v = vec![];
                    s.read_to_end(&mut v).unwrap();
                    s.write_all(&v).unwrap();
                });
            }
        });
        a
    }

    #[test]
    fn tunnels_both_ways_with_half_close() {
        let dir = std::env::temp_dir().join(format!("forge-tunnel-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (key, name) = identity(&dir).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        let backend = echo();
        for tls in [true, false] {
            // The agent's side: one CONNECT, then the link goes to the backend.
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let node = Node { addr: l.local_addr().unwrap(), key: tls.then(|| name.clone()), insecure_http: !tls };
            let server = Server::new(tls.then(|| key.clone())).unwrap();
            thread::spawn(move || {
                let (head, mut link) = server.accept(l.accept().unwrap().0, Duration::from_secs(5)).unwrap();
                assert_eq!((head.word(0), head.word(1)), ("CONNECT", "/port/1"));
                link.write_all(b"HTTP/1.1 200 \r\n\r\n").unwrap();
                pump(link, TcpStream::connect(backend).unwrap()).unwrap();
            });
            // The controller's side: a user's connection into the tunnel.
            let link = Client::new(TOKEN.into()).tunnel(&node, 1).unwrap();
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut user = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let theirs = l.accept().unwrap().0;
            let t = thread::spawn(move || pump(link, theirs).unwrap());
            // Far more than the buffers hold, so both directions wait on each other.
            let data: Vec<u8> = (0..4 << 20).map(|i: u32| (i * 7 % 251) as u8).collect();
            let writer = {
                let (mut s, data) = (user.try_clone().unwrap(), data.clone());
                thread::spawn(move || {
                    s.write_all(&data).unwrap();
                    s.shutdown(std::net::Shutdown::Write).unwrap(); // the half-close must reach the backend
                })
            };
            let mut back = vec![];
            user.read_to_end(&mut back).unwrap();
            writer.join().unwrap();
            assert!(back == data, "tls {tls}: {} of {} bytes", back.len(), data.len());
            t.join().unwrap();
        }
    }
}
