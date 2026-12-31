//! Google Drive, OneDrive, Dropbox and everything else that the program `rclone` can reach. It
//! signs in, and keeps its logins in its own configuration.

use super::sftp::Session;
use super::{Entry, Storage};
use crate::process::{Stream, Tool};
use crate::retention::Keep;
use crate::stop::Deadline;
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// A remote from the configuration of rclone and a folder in it, such as `gdrive:backups`.
    pub remote: String,
    /// The configuration of rclone. The default is the one that rclone finds.
    pub config_file: Option<PathBuf>,
    pub keep: Option<Keep>,
}

impl Config {
    pub fn check(&self) -> Result<()> {
        let Some((name, _)) = self.remote.split_once(':') else {
            bail!(
                "`remote` needs the name of a remote and a colon, such as `gdrive:backups`. For a \
                 folder here, use `type: local`"
            );
        };
        // rclone also takes settings and passwords here. Every user of the computer could see
        // them in the list of programs.
        let safe = |c: char| c.is_alphanumeric() || "_-.+@ ".contains(c);
        if name.is_empty() || name.starts_with(['-', ' ']) || !name.chars().all(safe) {
            bail!(
                "`remote` must start with a name that `rclone config` made. Settings belong into \
                 the configuration of rclone"
            );
        }
        Ok(())
    }

    fn args(&self) -> Vec<String> {
        let mut args = [
            // Nobody is there to type a password.
            "--ask-password=false",
            "--log-format=",
            // Pulih itself tries again after a failure. Within one attempt, rclone still repeats
            // requests, because Google Drive often refuses the first ones.
            "--retries=1",
            "--contimeout=20s",
        ]
        .map(String::from)
        .to_vec();
        if let Some(file) = &self.config_file {
            args.push(format!("--config={}", file.display()));
        }
        args
    }
}

pub struct Rclone {
    config: Config,
    /// One rclone for all small files. Starting one takes a second or more in some clouds.
    session: Mutex<Option<Session>>,
}

impl Rclone {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
            session: Mutex::new(None),
        }
    }

    fn path(&self, key: &str) -> String {
        let remote = &self.config.remote;
        if remote.ends_with([':', '/']) {
            format!("{remote}{key}")
        } else {
            format!("{remote}/{key}")
        }
    }

    fn tool(&self, command: &str) -> Tool {
        Tool::new("rclone").arg(command).args(self.config.args())
    }

    /// A missing folder is empty.
    fn list(&self, folder: &str, only: &str) -> Result<Vec<Entry>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Item {
            name: String,
            size: i64,
        }
        let mut json = Vec::new();
        let listed = self
            .tool("lsjson")
            .args([only, "--no-modtime", "--no-mimetype"])
            .arg(self.path(folder))
            .output_to(&mut json, Deadline::none());
        if let Err(e) = listed {
            let reason = short(&format!("{e:#}"));
            if reason.ends_with("directory not found") {
                return Ok(Vec::new());
            }
            return Err(anyhow!(reason).context(format!("cannot list {}", self.path(folder))));
        }
        let items: Vec<Item> =
            serde_json::from_slice(&json).context("rclone gave an unexpected list")?;
        Ok(items
            .into_iter()
            .map(|i| Entry {
                name: i.name,
                // Unknown sizes are negative.
                size: i.size.try_into().unwrap_or(0),
            })
            .collect())
    }

    /// Reads a small file with the rclone that is already running.
    fn quick(&self, key: &str) -> Result<Vec<u8>> {
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let mut session = match guard.take() {
            Some(session) => session,
            None => {
                let mut command = Command::new("rclone");
                command
                    .args(["serve", "sftp", "--stdio", "--read-only", "--quiet"])
                    .args(self.config.args())
                    .arg(&self.config.remote);
                Session::start(command)?
            }
        };
        let data = session.read_small(&format!("/{key}"))?;
        *guard = Some(session);
        Ok(data)
    }
}

impl Storage for Rclone {
    /// rclone itself uploads under another name first, where the cloud would show half a file.
    fn put(&self, key: &str, file: &Path) -> Result<()> {
        self.tool("copyto")
            // Otherwise a file with the same size and time counts as the same one.
            .arg("--ignore-times")
            .arg(file.display().to_string())
            .arg(self.path(key))
            .text(Deadline::none())
            .map_err(|e| anyhow!(short(&format!("{e:#}"))))
            .with_context(|| format!("cannot write {}", self.path(key)))
            .map(drop)
    }

    fn read(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>> {
        let stream = self
            .tool("cat")
            .arg(format!("--offset={offset}"))
            .arg(self.path(key))
            .stream()?;
        Ok(Box::new(Download(stream)))
    }

    fn text(&self, key: &str) -> Result<String> {
        let data = match self.quick(key) {
            Ok(data) => data,
            // Slower, but it says what is wrong.
            Err(_) => {
                let mut data = Vec::new();
                self.read(key, 0)?
                    .take(super::MAX_TEXT)
                    .read_to_end(&mut data)?;
                data
            }
        };
        Ok(String::from_utf8(data)?)
    }

    fn files(&self, folder: &str) -> Result<Vec<Entry>> {
        self.list(folder, "--files-only")
    }

    fn folders(&self) -> Result<Vec<String>> {
        let all = self.list("", "--dirs-only")?;
        Ok(all.into_iter().map(|e| e.name).collect())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.tool("deletefile")
            .arg(self.path(key))
            .text(Deadline::none())
            .map_err(|e| anyhow!(short(&format!("{e:#}"))))
            .with_context(|| format!("cannot delete {}", self.path(key)))
            .map(drop)
    }

    fn describe(&self, key: &str) -> String {
        self.path(key)
    }
}

struct Download(Stream);

impl Read for Download {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0
            .read(buf)
            .map_err(|e| io::Error::other(short(&e.to_string())))
    }
}

/// The last message of rclone has the reason. The ones before are hints, and the same once more.
fn short(error: &str) -> String {
    let message = |line: &str| {
        let line = line.strip_prefix("rclone failed: ").unwrap_or(line);
        ["CRITICAL: ", "ERROR : ", "NOTICE: "]
            .iter()
            .find_map(|level| line.strip_prefix(level).map(str::to_string))
    };
    let last = error.lines().last().unwrap_or_default();
    let Some(reason) = error.lines().rev().find_map(message) else {
        return last.to_string();
    };
    // Google sends pages of details in between.
    let end = if last.starts_with(", ") { last } else { "" };
    let hint = if end.contains("rateLimitExceeded") {
        ". A client ID of your own helps, see the documentation of Pulih"
    } else {
        ""
    };
    format!("rclone: {reason}{end}{hint}")
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    fn config(remote: &str) -> Config {
        Config {
            remote: remote.into(),
            config_file: None,
            keep: None,
        }
    }

    #[test]
    fn remotes() {
        for good in ["gdrive:", "gdrive:a/b", "my drive:x", "büro@1.a+b_c-d:/x:y"] {
            config(good).check().unwrap();
        }
        for bad in [
            "",
            "backups",
            "/mnt/x",
            ":x",
            "--config=x:y",
            " a:b",
            ":s3,access_key_id=a:b",
            "gdrive,token=secret:b",
        ] {
            assert!(config(bad).check().is_err(), "{bad}");
        }
        let error = config("mnt").check().unwrap_err().to_string();
        assert!(error.contains("type: local"), "{error}");
    }

    #[test]
    fn paths() {
        for (remote, path) in [
            ("g:", "g:a/x"),
            ("g:/", "g:/a/x"),
            ("g:b", "g:b/a/x"),
            ("g:b/", "g:b/a/x"),
        ] {
            assert_eq!(Rclone::new(&config(remote)).path("a/x"), path);
        }
    }

    #[test]
    fn reasons() {
        let error = "rclone failed: NOTICE: a hint\nERROR : Attempt 1/1 failed\nNOTICE: Failed to \
                     copyto: no space";
        assert_eq!(short(error), "rclone: Failed to copyto: no space");
        assert_eq!(
            short("rclone failed: CRITICAL: no login"),
            "rclone: no login"
        );
        let google = "rclone failed: NOTICE: g: a hint\nCRITICAL: Error 403: Quota exceeded.\n\
                      Details:\n[\n  {}\n]\n, rateLimitExceeded";
        let error = short(google);
        assert!(
            error.starts_with("rclone: Error 403: Quota exceeded., rateLimitExceeded. A client ID"),
            "{error}"
        );
        let other = "the program `rclone` is not installed here";
        assert_eq!(short(other), other);
    }
}
