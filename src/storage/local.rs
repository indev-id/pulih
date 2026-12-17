//! A folder: on this computer, or on a disk or network share that is mounted here.

use super::{Entry, Storage};
use crate::retention::Keep;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub path: PathBuf,
    pub keep: Option<Keep>,
}

pub struct Local {
    root: PathBuf,
}

impl Local {
    pub fn new(config: &Config) -> Self {
        Self {
            root: config.path.clone(),
        }
    }

    /// The folder is never created. When a disk is not mounted, backups would otherwise
    /// quietly go to the wrong disk.
    fn root(&self) -> Result<&Path> {
        if !self.root.is_dir() {
            bail!(
                "the folder {} does not exist. Is the disk mounted? Otherwise create it",
                self.root.display()
            );
        }
        Ok(&self.root)
    }
}

impl Storage for Local {
    fn put(&self, key: &str, file: &Path) -> Result<()> {
        let target = self.root()?.join(key);
        let folder = target.parent().context("no folder")?;
        // Only for the owner, even though the content is encrypted.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)
            .with_context(|| format!("cannot create {}", folder.display()))?;
        let mut name = target.file_name().context("no name")?.to_os_string();
        name.push(".partial");
        let partial = folder.join(name);
        let copy = || -> io::Result<()> {
            let mut out = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&partial)?;
            io::copy(&mut File::open(file)?, &mut out)?;
            // Some network shares have no permissions.
            let _ = out.set_permissions(Permissions::from_mode(0o600));
            out.sync_all()?;
            fs::rename(&partial, &target)?;
            // Makes the new name survive a power cut.
            File::open(folder)?.sync_all().or(Ok(()))
        };
        copy().map_err(|e| {
            let _ = fs::remove_file(&partial);
            anyhow::Error::new(e).context(format!("cannot write {}", target.display()))
        })
    }

    fn read(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>> {
        let path = self.root()?.join(key);
        let mut file =
            File::open(&path).with_context(|| format!("cannot read {}", path.display()))?;
        file.seek(SeekFrom::Start(offset))?;
        Ok(Box::new(file))
    }

    fn files(&self, folder: &str) -> Result<Vec<Entry>> {
        let path = self.root()?.join(folder);
        let mut files = Vec::new();
        for (name, metadata) in children(&path)? {
            if metadata.is_file() {
                files.push(Entry {
                    name,
                    size: metadata.len(),
                });
            }
        }
        Ok(files)
    }

    fn folders(&self) -> Result<Vec<String>> {
        Ok(children(self.root()?)?
            .into_iter()
            .filter(|(_, m)| m.is_dir())
            .map(|(name, _)| name)
            .collect())
    }

    fn delete(&self, key: &str) -> Result<()> {
        let path = self.root()?.join(key);
        fs::remove_file(&path).with_context(|| format!("cannot delete {}", path.display()))
    }

    fn describe(&self, key: &str) -> String {
        self.root.join(key).display().to_string()
    }
}

fn children(path: &Path) -> Result<Vec<(String, fs::Metadata)>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut all = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let (Ok(name), Ok(metadata)) = (entry.file_name().into_string(), entry.metadata()) {
            all.push((name, metadata));
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn stores_reads_lists_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("source");
        fs::write(&file, "hello").unwrap();
        let root = dir.path().join("backups");
        let local = Local { root: root.clone() };

        let error = local.put("a/x", &file).unwrap_err().to_string();
        assert!(error.contains("mounted"), "{error}");
        fs::create_dir(&root).unwrap();
        assert!(local.files("a").unwrap().is_empty());
        local.put("a/x", &file).unwrap();
        let files = local.files("a").unwrap();
        assert_eq!(
            (files.len(), files[0].name.as_str(), files[0].size),
            (1, "x", 5)
        );
        assert_eq!(local.folders().unwrap(), ["a"]);
        let mode = fs::metadata(root.join("a/x")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let mut text = String::new();
        local
            .read("a/x", 2)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "llo");
        local.delete("a/x").unwrap();
        assert!(local.files("a").unwrap().is_empty());
    }
}
