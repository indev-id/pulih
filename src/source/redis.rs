//! Redis and Valkey, without any client program. The backup asks for a snapshot in the same way
//! as a replica does.

use super::rdb::{self, Item};
use super::{Address, Restore, Work};
use anyhow::{Context, Result, anyhow, bail};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_platform_verifier::ConfigVerifierExt;
use serde::Deserialize;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const SCHEMES: [&str; 4] = ["redis", "rediss", "valkey", "valkeys"];

/// Send this much before reading the answers.
const BATCH: usize = 4 << 20;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// `rediss://` is encrypted.
    pub url: String,
}

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

struct Client {
    stream: BufReader<Box<dyn Stream>>,
    secrets: Vec<String>,
}

enum Reply {
    Bytes(Vec<u8>),
    /// A short text, a number or nothing.
    Other,
}

impl Client {
    fn connect(config: &Config) -> Result<Self> {
        let address = config.address()?;
        let host = address.host.context("url has no host")?;
        let port = address.port.unwrap_or(6379);
        let connect = || -> io::Result<TcpStream> {
            let mut last = io::Error::other("the host was not found");
            for place in (host.as_str(), port).to_socket_addrs()? {
                match TcpStream::connect_timeout(&place, Duration::from_secs(20)) {
                    Ok(stream) => return Ok(stream),
                    Err(e) => last = e,
                }
            }
            Err(last)
        };
        let tcp = connect().with_context(|| format!("cannot connect to {host}:{port}"))?;
        // While it prepares a snapshot, the server sends a sign of life every few seconds.
        tcp.set_read_timeout(Some(Duration::from_secs(120)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(120)))?;
        let stream: Box<dyn Stream> = if config.encrypted() {
            let tls = Arc::new(ClientConfig::with_platform_verifier()?);
            let name = ServerName::try_from(host)?;
            Box::new(StreamOwned::new(ClientConnection::new(tls, name)?, tcp))
        } else {
            Box::new(tcp)
        };
        let mut client = Self {
            stream: BufReader::with_capacity(1 << 16, stream),
            secrets: address.password.iter().cloned().collect(),
        };
        if let Some(password) = &address.password {
            let mut command = vec!["AUTH"];
            command.extend(address.user.as_deref());
            command.push(password);
            client.ask(&command)?;
        }
        client.ask(&["PING"])?;
        Ok(client)
    }

    fn send(&mut self, parts: &[&[u8]]) -> Result<()> {
        let mut message = format!("*{}\r\n", parts.len()).into_bytes();
        for part in parts {
            message.extend(format!("${}\r\n", part.len()).bytes());
            message.extend(*part);
            message.extend(b"\r\n");
        }
        self.stream
            .get_mut()
            .write_all(&message)
            .context("the connection to Redis broke")
    }

    fn line(&mut self) -> Result<String> {
        let mut line = Vec::new();
        (&mut self.stream)
            .take(1 << 16)
            .read_until(b'\n', &mut line)
            .context("the connection to Redis broke")?;
        if line.pop() != Some(b'\n') {
            bail!("the connection to Redis broke");
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Ok(String::from_utf8_lossy(&line).into_owned())
    }

    fn receive(&mut self) -> Result<Reply> {
        let line = self.line()?;
        let Some((kind, rest)) = line.split_at_checked(1) else {
            bail!("Redis sent something unexpected");
        };
        Ok(match kind {
            "-" => return Err(self.error(rest)),
            "+" | ":" => Reply::Other,
            "$" if rest == "-1" => Reply::Other,
            "$" => {
                let size: usize = rest.parse()?;
                let mut data = Vec::new();
                (&mut self.stream)
                    .take(size as u64 + 2)
                    .read_to_end(&mut data)?;
                data.truncate(size);
                Reply::Bytes(data)
            }
            _ => bail!("Redis sent something unexpected"),
        })
    }

    fn error(&self, text: &str) -> anyhow::Error {
        anyhow!(
            "Redis answered: {}",
            crate::text::clean(text, &self.secrets)
        )
    }

    fn ask(&mut self, parts: &[&str]) -> Result<Reply> {
        let parts: Vec<&[u8]> = parts.iter().map(|p| p.as_bytes()).collect();
        self.send(&parts)?;
        self.receive()
    }

    fn info(&mut self, section: &str) -> Result<String> {
        match self.ask(&["INFO", section])? {
            Reply::Bytes(text) => Ok(String::from_utf8_lossy(&text).into_owned()),
            _ => bail!("Redis sent something unexpected"),
        }
    }
}

impl Config {
    pub fn at(url: &str) -> Self {
        Self { url: url.into() }
    }

    pub fn address(&self) -> Result<Address> {
        Address::parse(&self.url, &SCHEMES)
    }

    pub fn encrypted(&self) -> bool {
        self.url.starts_with("rediss:") || self.url.starts_with("valkeys:")
    }

    pub fn check(&self) -> Result<()> {
        if self.address()?.host.is_none() {
            bail!("url has no host");
        }
        Ok(())
    }

    /// The snapshot always has all databases of the server.
    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let mut client = Client::connect(self)?;
        // Optional: we can take it without a file on the server, and need no later changes.
        for wish in [["REPLCONF", "capa", "eof"], ["REPLCONF", "rdb-only", "1"]] {
            let _ = client.ask(&wish);
        }
        client.send(&[b"SYNC"])?;
        let line = loop {
            work.deadline.check()?;
            let line = client.line()?;
            // Empty lines say that it is still working.
            if !line.is_empty() {
                break line;
            }
        };
        if let Some(error) = line.strip_prefix('-') {
            return Err(client.error(error).context(
                "Redis did not give a snapshot. The user needs the right to run SYNC, and many \
                 hosted services do not allow it",
            ));
        }
        if let Some(marker) = line.strip_prefix("$EOF:") {
            return until_marker(&mut client.stream, marker.as_bytes(), out, work);
        }
        let size: u64 = line
            .strip_prefix('$')
            .and_then(|n| n.parse().ok())
            .context("Redis sent something unexpected")?;
        let mut left = size;
        let mut buffer = vec![0; 1 << 16];
        while left > 0 {
            work.deadline.check()?;
            let want = buffer
                .len()
                .min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = client.stream.read(&mut buffer[..want])?;
            if n == 0 {
                bail!("the connection to Redis broke");
            }
            out.write_all(&buffer[..n])?;
            left -= n as u64;
        }
        Ok(Vec::new())
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        // A problem in the middle would be too late: the old keys are gone by then.
        rdb::read((restore.again)()?, |_| Ok(restore.work.deadline.check()?))?;
        let mut client = Client::connect(self)?;
        let keyspace = client.info("keyspace")?;
        if keyspace.lines().any(|l| l.starts_with("db")) {
            if !restore.overwrite {
                bail!(
                    "this Redis already has keys, and nothing was changed. Use --overwrite to \
                     delete ALL its keys first"
                );
            }
            client.ask(&["FLUSHALL"])?;
        }
        let (mut count, mut size) = (0_usize, 0);
        let mut current = 0;
        // A cluster has only one database, and refuses to choose another.
        client.ask(&["SELECT", "0"])?;
        let finish = |client: &mut Client, count: &mut usize| -> Result<()> {
            for _ in 0..std::mem::take(count) {
                client
                    .receive()
                    .context("a key was refused, so only a part was restored")?;
            }
            Ok(())
        };
        rdb::read(input, |item| {
            restore.work.deadline.check()?;
            match item {
                Item::Functions(code) => {
                    client.send(&[b"FUNCTION", b"LOAD", b"REPLACE", &code])?;
                }
                Item::Key(key) => {
                    if key.database != current {
                        current = key.database;
                        client.send(&[b"SELECT", current.to_string().as_bytes()])?;
                        count += 1;
                    }
                    size += key.payload.len();
                    client.send(&[
                        b"RESTORE",
                        &key.name,
                        key.expires.to_string().as_bytes(),
                        &key.payload,
                        b"ABSTTL",
                    ])?;
                }
            }
            count += 1;
            if count >= 500 || size > BATCH {
                size = 0;
                finish(&mut client, &mut count)?;
            }
            Ok(())
        })?;
        finish(&mut client, &mut count)?;
        Ok(Vec::new())
    }

    pub fn test(&self, _work: &Work) -> Result<String> {
        let info = Client::connect(self)?.info("server")?;
        let value = |name: &str| info.lines().find_map(|l| l.strip_prefix(name));
        Ok(match value("valkey_version:") {
            Some(version) => format!("Valkey {version}"),
            None => format!("Redis {}", value("redis_version:").unwrap_or("answers")),
        })
    }
}

/// Copies until the marker, which the server announced before and sends after the snapshot.
fn until_marker(
    input: &mut impl Read,
    marker: &[u8],
    out: &mut dyn Write,
    work: &Work,
) -> Result<Vec<String>> {
    if marker.len() != 40 {
        bail!("Redis sent something unexpected");
    }
    // The last 40 bytes are held back, because they may be the marker.
    let mut held: Vec<u8> = Vec::new();
    let mut buffer = vec![0; 1 << 16];
    while !held.ends_with(marker) {
        work.deadline.check()?;
        let n = input.read(&mut buffer)?;
        if n == 0 {
            bail!("the connection to Redis broke");
        }
        held.extend_from_slice(&buffer[..n]);
        let ready = held.len().saturating_sub(marker.len());
        out.write_all(&held[..ready])?;
        held.drain(..ready);
    }
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;
    use crate::stop::Deadline;

    #[test]
    fn stops_at_the_marker() {
        struct Slow<'a>(&'a [u8]);
        impl Read for Slow<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.0.len().min(7);
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let work = Work {
            deadline: Deadline::none(),
            folder: std::path::Path::new("."),
        };
        let marker: Vec<u8> = (b'A'..).take(40).collect();
        for data in ["REDIS data ABC", "A", ""] {
            let all = [data.as_bytes(), &marker].concat();
            let mut out = Vec::new();
            until_marker(&mut Slow(&all), &marker, &mut out, &work).unwrap();
            assert_eq!(out, data.as_bytes());
            let cut = &all[..all.len() - 1];
            assert!(until_marker(&mut Slow(cut), &marker, &mut Vec::new(), &work).is_err());
        }
    }
}
