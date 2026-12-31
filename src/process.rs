//! Runs client programs such as `pg_dump`. Passwords go through the environment, never through
//! arguments, which every user of the computer can see.

use crate::stop::Deadline;
use anyhow::{Context, Result, anyhow, bail};
use rustix::process::{Pid, Signal, kill_process_group};
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct Tool {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Run it with `docker exec` in this container.
    pub container: Option<String>,
    /// Never shown, even when the program prints them.
    pub secrets: Vec<String>,
}

impl Tool {
    pub fn new(program: &str) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<S: Into<String>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, name: &str, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }

    pub fn secret(mut self, secret: Option<&str>) -> Self {
        self.secrets.extend(secret.map(str::to_string));
        self
    }

    pub fn container(mut self, container: Option<&String>) -> Self {
        self.container = container.cloned();
        self
    }

    fn command(&self) -> Command {
        let mut command = match &self.container {
            None => Command::new(&self.program),
            Some(container) => {
                let mut docker = Command::new("docker");
                docker.args(["exec", "-i"]);
                // Only the name: docker takes the value from our environment.
                for (name, _) in &self.env {
                    docker.args(["-e", name]);
                }
                docker.arg(container).arg(&self.program);
                docker
            }
        };
        command
            .args(&self.args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            // A group of its own, so that children of the program are stopped too.
            .process_group(0);
        command
    }

    fn start(&self, stdin: Stdio, stdout: Stdio, deadline: Deadline) -> Result<Running> {
        let mut child = self
            .command()
            .stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.cannot_start(&e))?;
        let errors = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut tail = Vec::new();
                let mut buffer = [0; 8192];
                while let Ok(n @ 1..) = pipe.read(&mut buffer) {
                    tail.extend_from_slice(&buffer[..n]);
                    // Keep the end, where the reason is.
                    if tail.len() > 1 << 20 {
                        tail.drain(..1 << 19);
                    }
                }
                String::from_utf8_lossy(&tail).into_owned()
            })
        });
        let pid = Pid::from_child(&child);
        let done = Arc::new(AtomicBool::new(false));
        let reason = Arc::new(Mutex::new(None));
        let watchdog = {
            let (done, reason) = (done.clone(), reason.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    if let Err(e) = deadline.check() {
                        *reason.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                        let _ = kill_process_group(pid, Signal::KILL);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        Ok(Running {
            child,
            errors,
            done,
            reason,
            watchdog: Some(watchdog),
        })
    }

    fn cannot_start(&self, error: &io::Error) -> anyhow::Error {
        let program = self
            .container
            .as_ref()
            .map_or(self.program.as_str(), |_| "docker");
        if error.kind() == io::ErrorKind::NotFound {
            anyhow!("the program `{program}` is not installed here")
        } else {
            anyhow!("cannot start `{program}`: {error}")
        }
    }

    /// What the program wrote to its standard error, safe to show.
    fn failure(&self, status: ExitStatus, errors: &str) -> anyhow::Error {
        let errors = crate::text::clean(errors, &self.secrets);
        if errors.is_empty() {
            anyhow!("{} failed: {status}", self.program)
        } else {
            anyhow!("{} failed: {errors}", self.program)
        }
    }

    /// Runs it and copies its output. Returns what it wrote to its standard error.
    pub fn output_to(&self, out: &mut dyn Write, deadline: Deadline) -> Result<String> {
        let mut running = self.start(Stdio::null(), Stdio::piped(), deadline)?;
        let mut stdout = running.child.stdout.take().context("no output")?;
        let copied = io::copy(&mut stdout, out);
        if copied.is_err() {
            running.kill();
        }
        drop(stdout);
        let (status, errors) = running.finish()?;
        copied.context("cannot write the backup")?;
        if !status.success() {
            return Err(self.failure(status, &errors));
        }
        Ok(errors)
    }

    /// Runs it with this input. Returns what it wrote to its standard error.
    pub fn input_from(&self, input: &mut dyn Read, deadline: Deadline) -> Result<String> {
        self.feed(input, Stdio::null(), deadline)
    }

    /// Like `input_from`, and its output goes to `out`.
    pub fn feed(&self, input: &mut dyn Read, out: Stdio, deadline: Deadline) -> Result<String> {
        let mut running = self.start(Stdio::piped(), out, deadline)?;
        let mut stdin = running.child.stdin.take().context("no input")?;
        let mut buffer = vec![0; 1 << 16];
        let mut broken_input = None;
        loop {
            match input.read(&mut buffer) {
                Ok(0) => break,
                // When it stops reading, its own message says why.
                Ok(n) => {
                    if stdin.write_all(&buffer[..n]).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    // It must not take half a backup for a whole one.
                    running.kill();
                    broken_input = Some(e);
                    break;
                }
            }
        }
        drop(stdin);
        let (status, errors) = running.finish()?;
        if let Some(e) = broken_input {
            return Err(anyhow!(e).context("cannot read the backup"));
        }
        if !status.success() {
            return Err(self.failure(status, &errors));
        }
        Ok(errors)
    }

    /// Runs it and returns a short output.
    pub fn text(&self, deadline: Deadline) -> Result<String> {
        let mut out = Vec::new();
        self.output_to(&mut out, deadline)?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// Runs it and gives its output as it comes. When it fails, the end is an error.
    pub fn stream(self) -> Result<Stream> {
        let mut running = self.start(Stdio::null(), Stdio::piped(), Deadline::none())?;
        let stdout = running.child.stdout.take().context("no output")?;
        Ok(Stream {
            tool: self,
            stdout,
            running: Some(running),
        })
    }

    /// Whether the program can be started at all.
    pub fn exists(program: &str) -> bool {
        Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }
}

/// The output of a program that is still running. Dropping it stops the program.
pub struct Stream {
    tool: Tool,
    stdout: ChildStdout,
    running: Option<Running>,
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stdout.read(buf)?;
        if n == 0
            && !buf.is_empty()
            && let Some(running) = self.running.take()
        {
            let (status, errors) = running.finish().map_err(io::Error::other)?;
            if !status.success() {
                return Err(io::Error::other(self.tool.failure(status, &errors)));
            }
        }
        Ok(n)
    }
}

/// Runs a command from the configuration, such as a hook.
pub fn hook(command: &[String], deadline: Deadline) -> Result<()> {
    let [program, args @ ..] = command else {
        bail!("the command is empty");
    };
    Tool::new(program)
        .args(args.iter().cloned())
        .output_to(&mut io::sink(), deadline)
        .map(drop)
}

/// Runs a command that cleans up. It runs even while Pulih is being stopped.
pub fn hook_always(command: &[String], limit: Duration) -> Result<()> {
    hook(command, Deadline::only_time(limit))
}

struct Running {
    child: Child,
    errors: Option<JoinHandle<String>>,
    done: Arc<AtomicBool>,
    /// Why the watchdog stopped it.
    reason: Arc<Mutex<Option<io::Error>>>,
    watchdog: Option<JoinHandle<()>>,
}

impl Running {
    fn kill(&self) {
        let _ = kill_process_group(Pid::from_child(&self.child), Signal::KILL);
    }

    fn finish(mut self) -> Result<(ExitStatus, String)> {
        let status = self.child.wait()?;
        self.done.store(true, Ordering::SeqCst);
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
        let errors = self
            .errors
            .take()
            .and_then(|e| e.join().ok())
            .unwrap_or_default();
        let reason = self
            .reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match reason {
            Some(reason) => Err(reason.into()),
            None => Ok((status, errors)),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Only still running when something failed on the way.
        if !self.done.load(Ordering::SeqCst) {
            self.done.store(true, Ordering::SeqCst);
            self.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    fn sh(script: &str) -> Tool {
        Tool::new("sh").args(["-c", script])
    }

    #[test]
    fn output_and_failure() {
        assert_eq!(sh("echo hi").text(Deadline::none()).unwrap(), "hi");
        let tool = sh("echo partial; echo no $PW >&2; exit 3")
            .env("PW", "hunter2")
            .secret(Some("hunter2"));
        let error = tool.text(Deadline::none()).unwrap_err().to_string();
        assert_eq!(error, "sh failed: no ***");
        let error = Tool::new("no-such-program").text(Deadline::none());
        assert!(error.unwrap_err().to_string().contains("not installed"));
    }

    #[test]
    fn a_stream_ends_with_the_failure() {
        let read = |script: &str| {
            let mut text = String::new();
            let result = sh(script).stream().unwrap().read_to_string(&mut text);
            result.map(|_| text).map_err(|e| e.to_string())
        };
        assert_eq!(read("echo hi").unwrap(), "hi\n");
        let error = read("echo half; echo gone >&2; exit 1").unwrap_err();
        assert_eq!(error, "sh failed: gone");
    }

    #[test]
    fn a_hanging_program_and_its_children_are_stopped() {
        let start = std::time::Instant::now();
        let deadline = Deadline::after(Duration::from_millis(300));
        let error = sh("sleep 30 | sleep 30").text(deadline).unwrap_err();
        assert!(error.to_string().contains("timeout"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_broken_input_never_looks_complete() {
        struct Broken(bool);
        impl Read for Broken {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::other("damaged"));
                }
                self.0 = true;
                buf[0] = b'x';
                Ok(1)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("done");
        let tool = sh(&format!("cat >/dev/null; touch {}", file.display()));
        assert!(
            tool.input_from(&mut Broken(false), Deadline::none())
                .is_err()
        );
        assert!(!file.exists());
        tool.input_from(&mut &b"x"[..], Deadline::none()).unwrap();
        assert!(file.exists());
    }
}
