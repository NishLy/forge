//! Merged service logs: every line gets a colored, aligned `svc | ` prefix.

use std::io::{BufRead, BufReader, IsTerminal, Read, Write};

/// `name | ` padded to `width`; colored by service index when `color` is set.
pub fn prefix(name: &str, width: usize, color: Option<usize>) -> String {
    match color {
        Some(i) => format!("\x1b[{}m{name:<width$} |\x1b[0m ", 31 + i % 6),
        None => format!("{name:<width$} | "),
    }
}

pub fn color_for(i: usize) -> Option<usize> {
    std::io::stdout().is_terminal().then_some(i)
}

/// Forward `src` to stdout line by line. Hidden services (`--only`) are still drained so their pipe never fills.
pub fn pump(src: impl Read + Send + 'static, prefix: String, show: bool) {
    std::thread::spawn(move || {
        copy_prefixed(src, &prefix, |l| {
            if show {
                // One locked write per line keeps lines from different services whole.
                let _ = std::io::stdout().lock().write_all(l);
            }
        })
    });
}

fn copy_prefixed(src: impl Read, prefix: &str, mut sink: impl FnMut(&[u8])) {
    let mut r = BufReader::new(src);
    let mut line = Vec::new();
    while r.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
        let mut out = prefix.as_bytes().to_vec();
        out.extend_from_slice(&line);
        sink(&out);
        line.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_and_aligns() {
        assert_eq!(prefix("db", 5, None), "db    | ");
        assert_eq!(prefix("web", 3, Some(1)), "\x1b[32mweb |\x1b[0m ");
        assert_eq!(prefix("a", 1, Some(7)), "\x1b[32ma |\x1b[0m "); // colors wrap around
        let mut got = Vec::new();
        copy_prefixed(&b"one\ntwo"[..], "db | ", |l| got.push(String::from_utf8(l.to_vec()).unwrap()));
        assert_eq!(got, ["db | one\n", "db | two\n"]);
    }
}
