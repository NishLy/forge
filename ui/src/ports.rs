//! Which ports that listen in the VM this PC's localhost has too, apart from the sockets themselves.

use std::{collections::HashMap, io::{self, ErrorKind}};

/// Listeners by port and address.
pub type Open<T> = HashMap<(u16, &'static str), T>;

/// Closes and opens listeners until they are those for `wanted`, as far as this PC lets us. A line for each port that
/// it doesn't; the next call tries those again.
pub fn sync<T>(open: &mut Open<T>, wanted: &[u16], mut close: impl FnMut(u16, &str, T), mut bind: impl FnMut(u16, &'static str) -> io::Result<T>) -> Vec<String> {
    for ((port, ip), listener) in open.extract_if(|(port, _), _| !wanted.contains(port)) {
        close(port, ip, listener);
    }
    let mut taken = vec![];
    for &port in wanted {
        let mut why = None;
        for ip in ["127.0.0.1", "::1"] {
            if open.contains_key(&(port, ip)) {
                continue;
            }
            match bind(port, ip) {
                Ok(listener) => drop(open.insert((port, ip), listener)),
                // A PC without IPv6 misses nothing.
                Err(e) if ip == "::1" && !matches!(e.kind(), ErrorKind::AddrInUse | ErrorKind::PermissionDenied) => {}
                Err(e) => why = why.or(Some(e)),
            }
        }
        taken.extend(why.map(|e| format!("port {port} is taken on this PC, by another program or by Windows: localhost:{port} doesn't lead to the container until it is free ({e})")));
    }
    taken
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_a_taken_port_and_gets_it_once_free() {
        let (mut open, mut closed) = (Open::new(), vec![]);
        let mut sync = |wanted: &[u16], taken: &[(u16, &str, ErrorKind)]| {
            sync(&mut open, wanted, |port, ip, _| closed.push((port, ip.to_string())), |port, ip| match taken.iter().find(|t| (t.0, t.1) == (port, ip)) {
                Some(t) => Err(t.2.into()),
                None => Ok(()),
            })
        };
        assert_eq!(sync(&[80, 81], &[(80, "::1", ErrorKind::AddrNotAvailable)]), [""; 0]);
        let both = [(8080, "127.0.0.1", ErrorKind::AddrInUse), (8080, "::1", ErrorKind::AddrInUse)];
        let said = sync(&[80, 8080], &both);
        assert!(said.len() == 1 && said[0].starts_with("port 8080 is taken"), "{said:?}");
        assert_eq!(sync(&[80, 8080], &both), said);
        assert_eq!(sync(&[80, 8080], &both[1..]).len(), 1, "a browser tries ::1 too");
        assert_eq!(sync(&[80, 8080], &[]), [""; 0]);
        closed.sort();
        assert_eq!(closed, [(81, "127.0.0.1".into()), (81, "::1".into())]);
        assert_eq!(open.len(), 4);
    }
}
