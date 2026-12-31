//! Where backups are kept. Every place has the same few operations, on keys such as
//! `shop-db/shop-db-20261217T020000Z.dump.zst.age`.

pub mod local;
pub mod rclone;
pub mod s3;
mod sftp;

use crate::retention::Keep;
use anyhow::Result;
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The storage is not trusted, so it cannot fill the memory.
const MAX_TEXT: u64 = 1 << 20;

pub struct Entry {
    pub name: String,
    pub size: u64,
}

pub trait Storage: Send + Sync {
    /// Stores a file. It must never be visible under its name while it is incomplete.
    fn put(&self, key: &str, file: &Path) -> Result<()>;
    /// Reads from `offset` to the end.
    fn read(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>>;
    /// A small text file. It must not need a new connection for each.
    fn text(&self, key: &str) -> Result<String> {
        let mut text = String::new();
        self.read(key, 0)?
            .take(MAX_TEXT)
            .read_to_string(&mut text)?;
        Ok(text)
    }
    /// The files directly inside a folder. A missing folder is empty.
    fn files(&self, folder: &str) -> Result<Vec<Entry>>;
    /// The names of the folders at the top.
    fn folders(&self) -> Result<Vec<String>>;
    fn delete(&self, key: &str) -> Result<()>;
    /// A link that works without Pulih, if this kind of storage has them.
    fn link(&self, _key: &str, _valid: Duration) -> Option<Result<String>> {
        None
    }
    /// Where a key is, for people.
    fn describe(&self, key: &str) -> String;
}

/// An entry of `storage` in the configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Destination {
    Local(local::Config),
    S3(s3::Config),
    Sftp(sftp::Config),
    Rclone(rclone::Config),
}

impl Destination {
    pub fn keep(&self) -> Option<&Keep> {
        match self {
            Self::Local(c) => c.keep.as_ref(),
            Self::S3(c) => c.keep.as_ref(),
            Self::Sftp(c) => c.keep.as_ref(),
            Self::Rclone(c) => c.keep.as_ref(),
        }
    }

    /// Paths that may be relative to the configuration file.
    pub fn paths(&mut self) -> Vec<&mut PathBuf> {
        match self {
            Self::Local(c) => vec![&mut c.path],
            Self::S3(_) => vec![],
            Self::Sftp(c) => c
                .identity_file
                .iter_mut()
                .chain(&mut c.known_hosts)
                .collect(),
            Self::Rclone(c) => c.config_file.iter_mut().collect(),
        }
    }

    pub fn check(&self) -> Result<()> {
        match self {
            Self::Local(_) => Ok(()),
            Self::S3(c) => {
                if !c.prefixes.is_empty() || !c.exclude.is_empty() || c.newer_than.is_some() {
                    anyhow::bail!("prefixes, exclude and newer_than belong to a backup's `source`");
                }
                c.check()
            }
            Self::Sftp(c) => c.check(),
            Self::Rclone(c) => c.check(),
        }
    }

    pub fn open(&self) -> Result<Box<dyn Storage>> {
        Ok(match self {
            Self::Local(c) => Box::new(local::Local::new(c)),
            Self::S3(c) => Box::new(s3::S3::new(c)?),
            Self::Sftp(c) => Box::new(sftp::Sftp::new(c)),
            Self::Rclone(c) => Box::new(rclone::Rclone::new(c)),
        })
    }
}

/// Joins a prefix and a key with one slash, unless the prefix is empty.
fn join(prefix: &str, key: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}/{key}")
    }
}
