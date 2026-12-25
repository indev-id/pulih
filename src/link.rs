//! Gives a backup to somebody in the same network: a small web server with one secret address
//! that stops working by itself. It sends the file as it is stored, so still encrypted.

use crate::catalog::Found;
use crate::log;
use crate::stop;
use anyhow::{Context, Result};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CONNECTIONS: usize = 16;

pub struct Server {
    listener: TcpListener,
    path: String,
    valid: Duration,
    /// Stop after this many complete downloads.
    downloads: Option<u32>,
}

/// The address of this computer in its network. Nothing is sent to find it.
fn own_address() -> IpAddr {
    let find = || -> io::Result<IpAddr> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        // Reserved for documentation, so it is nobody's.
        socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
        Ok(socket.local_addr()?.ip())
    };
    find().unwrap_or(Ipv4Addr::LOCALHOST.into())
}

impl Server {
    pub fn new(
        listen: SocketAddr,
        file: &str,
        valid: Duration,
        downloads: Option<u32>,
    ) -> Result<Self> {
        let mut secret = [0; 24];
        getrandom::fill(&mut secret)?;
        Ok(Self {
            listener: TcpListener::bind(listen)
                .with_context(|| format!("cannot listen on {listen}"))?,
            path: format!("/{}/{file}", crate::text::hex(&secret)),
            valid,
            downloads,
        })
    }

    /// `host` is how others reach this computer, when it is not its own address.
    pub fn url(&self, host: Option<&str>) -> Result<String> {
        let address = self.listener.local_addr()?;
        let host = match host {
            Some(host) => host.to_string(),
            None if address.ip().is_unspecified() => match own_address() {
                IpAddr::V6(ip) => format!("[{ip}]"),
                ip => ip.to_string(),
            },
            None => match address.ip() {
                IpAddr::V6(ip) => format!("[{ip}]"),
                ip => ip.to_string(),
            },
        };
        let host = if host.contains(':') && !host.ends_with(']') {
            host // has its own port
        } else {
            format!("{host}:{}", address.port())
        };
        Ok(format!("http://{host}{}", self.path))
    }

    /// Serves until the time is over, or the last download is done.
    pub fn run(&self, found: &Found) -> Result<()> {
        self.listener.set_nonblocking(true)?;
        let end = Instant::now() + self.valid;
        let (active, done) = (AtomicUsize::new(0), AtomicU32::new(0));
        let finished = || {
            let enough = self
                .downloads
                .is_some_and(|max| done.load(Ordering::SeqCst) >= max);
            enough || stop::stopped() || Instant::now() >= end
        };
        thread::scope(|scope| {
            while !finished() {
                let (stream, peer) = match self.listener.accept() {
                    Ok(connection) => connection,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    continue;
                }
                active.fetch_add(1, Ordering::SeqCst);
                let (active, done) = (&active, &done);
                scope.spawn(move || {
                    match self.answer(stream, found) {
                        Ok(true) => {
                            done.fetch_add(1, Ordering::SeqCst);
                            log!("{} downloaded it", peer.ip());
                        }
                        Ok(false) => {}
                        Err(e) => log!("{}: {e:#}", peer.ip()),
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Ok(())
    }

    /// Returns whether the whole file, up to its end, was sent.
    fn answer(&self, mut stream: TcpStream, found: &Found) -> Result<bool> {
        stream.set_nonblocking(false)?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        // Small and soon enough that nobody can fill the memory, or block the others for long.
        let request = Hurry {
            stream: &stream,
            end: Instant::now() + Duration::from_secs(10),
        };
        let mut lines = BufReader::new(request.take(16 << 10)).lines();
        let first = lines.next().context("an empty request")??;
        let mut range = None;
        for line in lines {
            let line = line?;
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("range") {
                range = parse_range(value.trim());
            }
        }
        let mut words = first.split(' ');
        let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        let head = |status: &str, more: &str| {
            format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nCache-Control: no-store\r\n{more}\r\n"
            )
        };
        if !same(path.as_bytes(), self.path.as_bytes()) {
            let reply = head("404 Not Found", "Content-Length: 0\r\n");
            stream.write_all(reply.as_bytes())?;
            return Ok(false);
        }
        if method != "GET" && method != "HEAD" {
            let reply = head("405 Method Not Allowed", "Content-Length: 0\r\n");
            stream.write_all(reply.as_bytes())?;
            return Ok(false);
        }
        let size = found.manifest.size;
        let (offset, last) = range.unwrap_or((0, None));
        let end = last.map_or(size, |last| last.saturating_add(1).min(size));
        if offset >= end {
            let more = format!("Content-Range: bytes */{size}\r\nContent-Length: 0\r\n");
            stream.write_all(head("416 Range Not Satisfiable", &more).as_bytes())?;
            return Ok(false);
        }
        let mut more = format!(
            "Content-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\n\
             Content-Disposition: attachment; filename=\"{}\"\r\nContent-Length: {}\r\n",
            found.manifest.file(),
            end - offset
        );
        let status = if range.is_some() {
            more.push_str(&format!(
                "Content-Range: bytes {offset}-{}/{size}\r\n",
                end - 1
            ));
            "206 Partial Content"
        } else {
            "200 OK"
        };
        // Opened before the answer starts, so that a problem does not look like success.
        let file = match method {
            "HEAD" => None,
            _ => Some(found.storage.read(&found.manifest.key(), offset)),
        };
        if let Some(Err(e)) = file {
            let reply = head("502 Bad Gateway", "Content-Length: 0\r\n");
            stream.write_all(reply.as_bytes())?;
            return Err(e);
        }
        stream.write_all(head(status, &more).as_bytes())?;
        let Some(Ok(file)) = file else {
            return Ok(false);
        };
        let sent = io::copy(&mut file.take(end - offset), &mut stream)?;
        stream.flush()?;
        Ok(end == size && sent == end - offset)
    }
}

/// Gives the other side a limited time for everything, not for each byte.
struct Hurry<'a> {
    stream: &'a TcpStream,
    end: Instant,
}

impl Read for Hurry<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

/// Understands `bytes=100-`, which continues a download, and `bytes=0-99`. Anything else is
/// ignored, which is allowed.
fn parse_range(value: &str) -> Option<(u64, Option<u64>)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    let start = start.parse().ok()?;
    match end {
        "" => Some((start, None)),
        end => end
            .parse()
            .ok()
            .filter(|e| *e >= start)
            .map(|e| (start, Some(e))),
    }
}

/// Compares without telling through its speed how much was right.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |all, (x, y)| all | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(parse_range("bytes=100-"), Some((100, None)));
        assert_eq!(parse_range("bytes=1-5"), Some((1, Some(5))));
        for other in ["bytes=-5", "bytes=5-1", "bytes=1-2,4-5", "lines=1-"] {
            assert_eq!(parse_range(other), None, "{other}");
        }
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"a", b"ab"));
    }

    #[test]
    fn addresses() {
        let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let server = Server::new(local, "f", Duration::from_secs(1), None).unwrap();
        let port = server.listener.local_addr().unwrap().port();
        let url = server.url(None).unwrap();
        assert!(url.starts_with(&format!("http://127.0.0.1:{port}/")));
        assert!(url.ends_with("/f") && url.len() > 70);
        let url = server.url(Some("backup.lan:8080")).unwrap();
        assert!(url.starts_with("http://backup.lan:8080/"));
        let url = server.url(Some("backup.lan")).unwrap();
        assert!(url.starts_with(&format!("http://backup.lan:{port}/")));
    }
}
