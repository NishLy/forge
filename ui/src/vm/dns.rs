//! Answers the VM's DNS queries with Windows' own resolver, so names that only a VPN or the hosts file knows work there.

use super::{frame, read_frame};
use std::{
    convert::Infallible,
    ffi::c_void,
    io,
    mem::{transmute, zeroed},
    net::{TcpStream, UdpSocket},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    NetworkManagement::Dns::*,
    System::LibraryLoader::{GetProcAddress, LoadLibraryW},
};

type Query = unsafe extern "system" fn(*const DNS_QUERY_RAW_REQUEST, *mut DNS_QUERY_RAW_CANCEL) -> i32;
type Free = unsafe extern "system" fn(*const DNS_QUERY_RAW_RESULT);

const PENDING: i32 = 9506; // DNS_REQUEST_PENDING

/// A query under way; Windows has pointers into it until it answers.
struct Asked {
    key: [u8; 4],
    query: Vec<u8>,
    cancel: DNS_QUERY_RAW_CANCEL,
    conn: Arc<Mutex<TcpStream>>,
    free: Free,
}

/// Frames both ways: a key and a DNS message. `servers` are for an older Windows, without DnsQueryRaw.
pub fn serve(mut conn: TcpStream, servers: Vec<String>) -> io::Result<Infallible> {
    let out = Arc::new(Mutex::new(conn.try_clone()?));
    let api = unsafe {
        let dll = LoadLibraryW(super::hcs::wide("dnsapi.dll").as_ptr());
        let find = |name: &std::ffi::CStr| if dll.is_null() { None } else { GetProcAddress(dll, name.as_ptr().cast()) };
        find(c"DnsQueryRaw").zip(find(c"DnsQueryRawResultFree")).map(|(q, f)| (transmute::<_, Query>(q), transmute::<_, Free>(f)))
    };
    loop {
        let (_, data) = read_frame(&mut conn)?;
        let Some((key, query)) = data.split_first_chunk::<4>() else { continue };
        let (key, query) = (*key, query.to_vec());
        if query.len() < 12 {
            continue;
        }
        if let Some((ask, free)) = api {
            let asked = Box::into_raw(Box::new(Asked { key, query, cancel: unsafe { zeroed() }, conn: out.clone(), free }));
            unsafe {
                let mut r: DNS_QUERY_RAW_REQUEST = zeroed();
                r.version = DNS_QUERY_RAW_REQUEST_VERSION1 as _;
                r.resultsVersion = DNS_QUERY_RAW_RESULTS_VERSION1 as _;
                r.dnsQueryRawSize = (*asked).query.len() as u32;
                r.dnsQueryRaw = (*asked).query.as_mut_ptr();
                r.queryCompletionCallback = Some(answered);
                r.queryContext = asked.cast();
                r.protocol = DNS_PROTOCOL_UDP;
                if ask(&r, &raw mut (*asked).cancel) != PENDING {
                    let asked = Box::from_raw(asked); // it won't call back
                    reply(&asked.conn, asked.key, &failure(&asked.query));
                }
            }
        } else {
            let (out, server) = (out.clone(), servers.first().cloned());
            thread::spawn(move || {
                let answer = server.ok_or(io::ErrorKind::NotFound.into()).and_then(|s| forward(&query, &s));
                reply(&out, key, &answer.unwrap_or_else(|_| failure(&query)));
            });
        }
    }
}

unsafe extern "system" fn answered(context: *const c_void, result: *const DNS_QUERY_RAW_RESULT) {
    unsafe {
        let asked = Box::from_raw(context.cast_mut().cast::<Asked>());
        let mut answer = vec![];
        if let Some(r) = result.as_ref() {
            if !r.queryRawResponse.is_null() {
                answer = std::slice::from_raw_parts(r.queryRawResponse, r.queryRawResponseSize as usize).to_vec();
            }
            (asked.free)(result);
        }
        if answer.len() < 12 {
            answer = failure(&asked.query);
        }
        answer[..2].copy_from_slice(&asked.query[..2]); // the id it was asked with
        reply(&asked.conn, asked.key, &answer);
    }
}

fn reply(conn: &Mutex<TcpStream>, key: [u8; 4], answer: &[u8]) {
    let _ = frame(&mut conn.lock().unwrap(), 0, &[&key, answer].concat()); // the VM may have ended
}

fn forward(query: &[u8], server: &str) -> io::Result<Vec<u8>> {
    let s = UdpSocket::bind("0.0.0.0:0")?;
    s.connect((server, 53))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.send(query)?;
    let mut buf = vec![0; 65536];
    let n = s.recv(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// "Server failure", so the program asks again or gives up now rather than after a timeout.
fn failure(query: &[u8]) -> Vec<u8> {
    let mut a = query.to_vec();
    a[2] |= 0x80;
    a[3] = 0x82;
    a
}
