//! Another server, over SSH. The system's `ssh` makes the connection, so its keys, known hosts
//! and settings apply. Only SFTP is spoken over it, so accounts without a shell work too.

use super::{Entry, Storage, join};
use crate::retention::Keep;
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, PoisonError};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// A folder on the server. It must exist.
    pub path: String,
    pub identity_file: Option<PathBuf>,
    /// Where the key of the server is written down. The default is the file of `ssh`.
    pub known_hosts: Option<PathBuf>,
    pub keep: Option<Keep>,
}

impl Config {
    pub fn check(&self) -> Result<()> {
        // These become arguments of ssh, and one with a dash would be an option.
        for value in [Some(&self.host), self.user.as_ref()].into_iter().flatten() {
            let safe = |c: char| c.is_ascii_alphanumeric() || "._-:".contains(c);
            if value.is_empty() || value.starts_with('-') || !value.chars().all(safe) {
                bail!("`{value}` is not a valid host or user");
            }
        }
        if self.path.is_empty() {
            bail!("path is empty; `.` is the home folder");
        }
        Ok(())
    }
}

pub struct Sftp {
    config: Config,
    /// One connection for all short operations.
    session: Mutex<Option<Session>>,
}

impl Sftp {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
            session: Mutex::new(None),
        }
    }

    fn path(&self, key: &str) -> String {
        if self.config.path == "/" {
            return format!("/{key}");
        }
        join(&self.config.path, key)
    }

    fn connect(&self) -> Result<Session> {
        Session::open(&self.config)
            .with_context(|| format!("cannot connect to {}", self.config.host))
    }

    fn with<T>(&self, work: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let mut session = match guard.take() {
            Some(session) => session,
            None => self.connect()?,
        };
        let result = work(&mut session);
        // After a failure the connection may be broken, so the next one starts fresh.
        if result.is_ok() {
            *guard = Some(session);
        }
        result
    }

    fn children(&self, path: &str) -> Result<Vec<(String, Attributes)>> {
        self.with(|s| s.read_folder(path))
    }
}

impl Storage for Sftp {
    fn put(&self, key: &str, file: &Path) -> Result<()> {
        let target = self.path(key);
        let partial = format!("{target}.partial");
        self.with(|s| {
            s.stat(&self.config.path)?.with_context(|| {
                format!(
                    "the folder {} does not exist on the server",
                    self.config.path
                )
            })?;
            if let Some((folder, _)) = target.rsplit_once('/')
                && s.stat(folder)?.is_none()
            {
                s.make_folder(folder)?;
            }
            s.upload(file, &partial)?;
            // An older attempt would be in the way of the new name.
            if s.stat(&target)?.is_some() {
                s.remove(&target)?;
            }
            s.rename(&partial, &target)
        })
    }

    fn read(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>> {
        let session = self.connect()?;
        Ok(Box::new(Download::start(session, &self.path(key), offset)?))
    }

    fn text(&self, key: &str) -> Result<String> {
        let path = self.path(key);
        self.with(|s| s.read_small(&path))
            .and_then(|data| Ok(String::from_utf8(data)?))
    }

    fn files(&self, folder: &str) -> Result<Vec<Entry>> {
        let all = self.children(&self.path(folder))?;
        Ok(all
            .into_iter()
            .filter(|(_, a)| !a.is_folder())
            .map(|(name, a)| Entry { name, size: a.size })
            .collect())
    }

    fn folders(&self) -> Result<Vec<String>> {
        let all = self.children(&self.config.path)?;
        Ok(all
            .into_iter()
            .filter(|(_, a)| a.is_folder())
            .map(|(name, _)| name)
            .collect())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.with(|s| s.remove(&self.path(key)))
    }

    fn describe(&self, key: &str) -> String {
        format!(
            "sftp://{}/{}",
            self.config.host,
            self.path(key).trim_start_matches('/')
        )
    }
}

// The protocol: version 3 of SFTP, which every server speaks.
const INIT: u8 = 1;
const VERSION: u8 = 2;
const OPEN: u8 = 3;
const CLOSE: u8 = 4;
const READ: u8 = 5;
const WRITE: u8 = 6;
const OPENDIR: u8 = 11;
const READDIR: u8 = 12;
const REMOVE: u8 = 13;
const MKDIR: u8 = 14;
const STAT: u8 = 17;
const RENAME: u8 = 18;
const STATUS: u8 = 101;
const HANDLE: u8 = 102;
const DATA: u8 = 103;
const NAME: u8 = 104;
const ATTRS: u8 = 105;

const OK: u32 = 0;
const EOF: u32 = 1;
const NO_SUCH_FILE: u32 = 2;

/// What every server accepts in one message.
const CHUNK: usize = 32 * 1024;
/// Messages on the way at once. One at a time would be slow over long distances.
const WINDOW: usize = 64;

#[derive(Default)]
struct Attributes {
    size: u64,
    mode: u32,
}

impl Attributes {
    fn is_folder(&self) -> bool {
        self.mode & 0o170_000 == 0o040_000
    }
}

pub(super) struct Session {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u32,
}

/// Builds a message.
struct Packet(Vec<u8>);

impl Packet {
    fn new(kind: u8, id: u32) -> Self {
        let mut data = vec![0, 0, 0, 0, kind];
        data.extend(id.to_be_bytes());
        Self(data)
    }
    fn u32(mut self, value: u32) -> Self {
        self.0.extend(value.to_be_bytes());
        self
    }
    fn u64(mut self, value: u64) -> Self {
        self.0.extend(value.to_be_bytes());
        self
    }
    fn bytes(self, value: &[u8]) -> Self {
        // Always far below 4 GB: names and chunks.
        let mut packet = self.u32(value.len() as u32);
        packet.0.extend(value);
        packet
    }
}

/// Reads a message. The server is not trusted, so every length is checked.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let (head, tail) = self
            .0
            .split_at_checked(count)
            .context("the server sent a broken message")?;
        self.0 = tail;
        Ok(head)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into()?))
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let length = self.u32()? as usize;
        self.take(length)
    }
    fn attributes(&mut self) -> Result<Attributes> {
        let flags = self.u32()?;
        let mut result = Attributes::default();
        if flags & 1 != 0 {
            result.size = self.u64()?;
        }
        if flags & 2 != 0 {
            self.take(8)?; // user and group
        }
        if flags & 4 != 0 {
            result.mode = self.u32()?;
        }
        if flags & 8 != 0 {
            self.take(8)?; // times
        }
        if flags & 0x8000_0000 != 0 {
            for _ in 0..self.u32()? {
                self.bytes()?;
                self.bytes()?;
            }
        }
        Ok(result)
    }
}

struct Reply {
    kind: u8,
    id: u32,
    data: Vec<u8>,
}

impl Reply {
    fn fields(&self) -> Fields<'_> {
        Fields(&self.data)
    }

    /// The code and message of a status reply.
    fn status(&self) -> Result<(u32, String)> {
        if self.kind != STATUS {
            bail!("the server sent an unexpected message");
        }
        let mut fields = self.fields();
        let code = fields.u32()?;
        let message = fields.bytes().unwrap_or_default();
        let message = crate::text::clean(&String::from_utf8_lossy(message), &[]);
        Ok((code, message))
    }

    fn done(&self) -> Result<()> {
        match self.status()? {
            (OK, _) => Ok(()),
            (_, message) => bail!("the server answered: {message}"),
        }
    }
}

impl Session {
    fn open(config: &Config) -> Result<Self> {
        let mut command = Command::new("ssh");
        command.args([
            // Never ask anything: nobody is there to answer.
            "-oBatchMode=yes",
            // An unknown server could be an attacker in between.
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=20",
            "-oServerAliveInterval=15",
            "-oServerAliveCountMax=4",
            "-oForwardAgent=no",
            "-oClearAllForwardings=yes",
        ]);
        if let Some(port) = config.port {
            command.arg(format!("-p{port}"));
        }
        if let Some(user) = &config.user {
            command.arg(format!("-l{user}"));
        }
        if let Some(file) = &config.identity_file {
            command.arg("-oIdentitiesOnly=yes").arg("-i").arg(file);
        }
        if let Some(file) = &config.known_hosts {
            command.arg(format!("-oUserKnownHostsFile={}", file.display()));
        }
        command.args(["-s", "--", &config.host, "sftp"]);
        Self::start(command)
    }

    /// Runs a program that speaks SFTP over its input and output.
    pub(super) fn start(mut command: Command) -> Result<Self> {
        let program = command.get_program().display().to_string();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => anyhow!("the program `{program}` is not installed here"),
                _ => anyhow!("cannot start {program}: {e}"),
            })?;
        let input = child.stdin.take().context("no input")?;
        let output = BufReader::with_capacity(1 << 16, child.stdout.take().context("no output")?);
        let mut session = Self {
            child,
            input,
            output,
            next_id: 0,
        };
        // The first message has the version where others have their number.
        let hello = session
            .send(Packet::new(INIT, 3))
            .and_then(|()| session.receive());
        match hello {
            Ok(reply) if reply.kind == VERSION => Ok(session),
            Ok(_) => bail!("the server does not speak SFTP"),
            Err(_) => Err(session.reason()),
        }
    }

    /// Why ssh gave up, in its own words.
    fn reason(&mut self) -> anyhow::Error {
        let _ = self.child.kill();
        let mut text = String::new();
        if let Some(errors) = self.child.stderr.take() {
            let _ = errors.take(1 << 16).read_to_string(&mut text);
        }
        let text = crate::text::clean(&text, &[]);
        if text.contains("Host key verification failed") {
            return anyhow!(
                "the key of the server is not known. Compare it with `ssh-keyscan HOST`, and add \
                 it to the known_hosts file"
            );
        }
        if text.is_empty() {
            return anyhow!("ssh ended without a message");
        }
        anyhow!("{text}")
    }

    fn send(&mut self, packet: Packet) -> Result<()> {
        let mut data = packet.0;
        let length = (data.len() - 4) as u32;
        data[..4].copy_from_slice(&length.to_be_bytes());
        self.input.write_all(&data).context("the connection broke")
    }

    fn receive(&mut self) -> Result<Reply> {
        let mut head = [0; 9];
        self.output
            .read_exact(&mut head)
            .context("the connection broke")?;
        let length = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if !(5..=1 << 20).contains(&length) {
            bail!("the server sent a broken message");
        }
        let mut data = vec![0; length - 5];
        self.output
            .read_exact(&mut data)
            .context("the connection broke")?;
        Ok(Reply {
            kind: head[4],
            id: u32::from_be_bytes([head[5], head[6], head[7], head[8]]),
            data,
        })
    }

    fn id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    /// Sends one message and waits for its answer.
    fn ask(&mut self, kind: u8, build: impl FnOnce(Packet) -> Packet) -> Result<Reply> {
        let id = self.id();
        self.send(build(Packet::new(kind, id)))?;
        let reply = self.receive()?;
        if reply.id != id {
            bail!("the server sent an unexpected message");
        }
        Ok(reply)
    }

    /// `None` when it does not exist.
    fn stat(&mut self, path: &str) -> Result<Option<Attributes>> {
        let reply = self.ask(STAT, |p| p.bytes(path.as_bytes()))?;
        if reply.kind == ATTRS {
            return reply.fields().attributes().map(Some);
        }
        match reply.status()? {
            (NO_SUCH_FILE, _) => Ok(None),
            (_, message) => bail!("cannot read {path}: {message}"),
        }
    }

    fn make_folder(&mut self, path: &str) -> Result<()> {
        // Flag 4: only the permissions follow.
        self.ask(MKDIR, |p| p.bytes(path.as_bytes()).u32(4).u32(0o700))?
            .done()
            .with_context(|| format!("cannot create {path}"))
    }

    fn remove(&mut self, path: &str) -> Result<()> {
        self.ask(REMOVE, |p| p.bytes(path.as_bytes()))?
            .done()
            .with_context(|| format!("cannot delete {path}"))
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.ask(RENAME, |p| p.bytes(from.as_bytes()).bytes(to.as_bytes()))?
            .done()
            .with_context(|| format!("cannot rename {from}"))
    }

    fn handle(reply: &Reply) -> Result<Vec<u8>> {
        if reply.kind == HANDLE {
            return Ok(reply.fields().bytes()?.to_vec());
        }
        let (_, message) = reply.status()?;
        bail!("the server answered: {message}")
    }

    /// A missing folder is empty.
    fn read_folder(&mut self, path: &str) -> Result<Vec<(String, Attributes)>> {
        if self.stat(path)?.is_none() {
            return Ok(Vec::new());
        }
        let reply = self.ask(OPENDIR, |p| p.bytes(path.as_bytes()))?;
        let handle = Self::handle(&reply).with_context(|| format!("cannot read {path}"))?;
        let mut all = Vec::new();
        loop {
            let reply = self.ask(READDIR, |p| p.bytes(&handle))?;
            if reply.kind != NAME {
                match reply.status()? {
                    (EOF, _) => break,
                    (_, message) => bail!("cannot read {path}: {message}"),
                }
            }
            let mut fields = reply.fields();
            for _ in 0..fields.u32()? {
                let name = String::from_utf8_lossy(fields.bytes()?).into_owned();
                fields.bytes()?; // the same as a line of `ls -l`
                let attributes = fields.attributes()?;
                if name != "." && name != ".." {
                    all.push((name, attributes));
                }
            }
        }
        self.ask(CLOSE, |p| p.bytes(&handle))?.done()?;
        Ok(all)
    }

    pub(super) fn read_small(&mut self, path: &str) -> Result<Vec<u8>> {
        let reply = self.ask(OPEN, |p| p.bytes(path.as_bytes()).u32(1).u32(0))?;
        let handle = Self::handle(&reply).with_context(|| format!("cannot read {path}"))?;
        let mut data = Vec::new();
        while (data.len() as u64) < super::MAX_TEXT {
            let offset = data.len() as u64;
            let reply = self.ask(READ, |p| p.bytes(&handle).u64(offset).u32(CHUNK as u32))?;
            if reply.kind == DATA {
                let piece = reply.fields().bytes()?;
                data.extend(piece);
                // Asking once more for the end would cost another round trip.
                if piece.len() < CHUNK {
                    break;
                }
                continue;
            }
            match reply.status()? {
                (EOF, _) => break,
                (_, message) => bail!("cannot read {path}: {message}"),
            }
        }
        self.ask(CLOSE, |p| p.bytes(&handle))?.done()?;
        Ok(data)
    }

    fn upload(&mut self, file: &Path, path: &str) -> Result<()> {
        let mut file = File::open(file)?;
        // Write, create and truncate, readable only by the owner.
        let reply = self.ask(OPEN, |p| {
            p.bytes(path.as_bytes()).u32(2 | 8 | 16).u32(4).u32(0o600)
        })?;
        let handle = Self::handle(&reply).with_context(|| format!("cannot write {path}"))?;
        let mut buffer = vec![0; CHUNK];
        let (mut offset, mut waiting, mut end) = (0, 0, false);
        while !end || waiting > 0 {
            while !end && waiting < WINDOW {
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    end = true;
                    break;
                }
                let id = self.id();
                self.send(
                    Packet::new(WRITE, id)
                        .bytes(&handle)
                        .u64(offset)
                        .bytes(&buffer[..n]),
                )?;
                offset += n as u64;
                waiting += 1;
            }
            if waiting > 0 {
                self.receive()?
                    .done()
                    .with_context(|| format!("cannot write {path}"))?;
                waiting -= 1;
            }
            if crate::stop::stopped() {
                bail!("stopped");
            }
        }
        self.ask(CLOSE, |p| p.bytes(&handle))?
            .done()
            .with_context(|| format!("cannot write {path}"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Asks for several pieces ahead and hands them out in order.
struct Download {
    session: Session,
    handle: Vec<u8>,
    /// The place in the file that is asked for next.
    ahead: u64,
    size: u64,
    /// The numbers of the questions, in order.
    asked: std::collections::VecDeque<(u32, usize)>,
    early: HashMap<u32, Reply>,
    current: Vec<u8>,
    position: usize,
}

impl Download {
    fn start(mut session: Session, path: &str, offset: u64) -> Result<Self> {
        let size = session
            .stat(path)?
            .with_context(|| format!("{path} does not exist"))?
            .size;
        let reply = session.ask(OPEN, |p| p.bytes(path.as_bytes()).u32(1).u32(0))?;
        let handle = Session::handle(&reply).with_context(|| format!("cannot read {path}"))?;
        Ok(Self {
            session,
            handle,
            ahead: offset,
            size,
            asked: std::collections::VecDeque::new(),
            early: HashMap::new(),
            current: Vec::new(),
            position: 0,
        })
    }

    /// Gets the next piece. An empty one is the end.
    fn advance(&mut self) -> Result<()> {
        while self.asked.len() < WINDOW / 2 && self.ahead < self.size {
            let length = (self.size - self.ahead).min(CHUNK as u64) as usize;
            let id = self.session.id();
            self.session.send(
                Packet::new(READ, id)
                    .bytes(&self.handle)
                    .u64(self.ahead)
                    .u32(length as u32),
            )?;
            self.asked.push_back((id, length));
            self.ahead += length as u64;
        }
        self.current.clear();
        self.position = 0;
        let Some((id, length)) = self.asked.pop_front() else {
            return Ok(());
        };
        let reply = loop {
            if let Some(reply) = self.early.remove(&id) {
                break reply;
            }
            let reply = self.session.receive()?;
            self.early.insert(reply.id, reply);
        };
        if reply.kind != DATA {
            let (_, message) = reply.status()?;
            bail!("the server answered: {message}");
        }
        self.current = reply.fields().bytes()?.to_vec();
        // Allowed by the protocol, but no server does it for files of this size.
        if self.current.len() != length {
            bail!("the server sent less than was asked for");
        }
        Ok(())
    }
}

impl Read for Download {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position == self.current.len() {
            self.advance()
                .map_err(|e| io::Error::other(format!("{e:#}")))?;
        }
        let n = buf.len().min(self.current.len() - self.position);
        buf[..n].copy_from_slice(&self.current[self.position..self.position + n]);
        self.position += n;
        Ok(n)
    }
}
