//! SQLite, also while an application writes to it.

use super::{Restore, Work};
use anyhow::{Context, Result, bail};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub path: PathBuf,
}

impl Config {
    fn open(&self) -> Result<Connection> {
        let connection = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("cannot open {}", self.path.display()))?;
        connection.busy_timeout(Duration::from_secs(30))?;
        Ok(connection)
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let source = self.open()?;
        // A plain copy of the file could be broken. This one is from one moment.
        let copy = tempfile::Builder::new()
            .prefix("pulih-")
            .tempfile_in(work.folder)?;
        let mut target = Connection::open(copy.path())?;
        {
            let backup = Backup::new(&source, &mut target)?;
            loop {
                use rusqlite::backup::StepResult::{Busy, Done, Locked, More};
                work.deadline.check()?;
                match backup.step(1000)? {
                    Done => break,
                    More => {}
                    Busy | Locked => std::thread::sleep(Duration::from_millis(50)),
                    _ => bail!("SQLite gave an unknown answer"),
                }
            }
        }
        target.close().map_err(|(_, e)| e)?;
        io::copy(&mut File::open(copy.path())?, out)?;
        Ok(Vec::new())
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        if self.path.exists() && !restore.overwrite {
            bail!(
                "{} already exists. Use --overwrite to replace it, and stop the application first",
                self.path.display()
            );
        }
        let folder = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::Builder::new()
            .prefix(".pulih-")
            .tempfile_in(folder)
            .with_context(|| format!("cannot write to {}", folder.display()))?;
        io::copy(input, &mut file)?;
        file.as_file().sync_all()?;
        let result: String = Connection::open(file.path())?
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .context("the backup is not a SQLite database")?;
        if result != "ok" {
            bail!("the database in the backup is damaged: {result}");
        }
        // Changes of the old database must not be applied to the new one.
        for end in ["-wal", "-shm", "-journal"] {
            let mut name = self.path.as_os_str().to_os_string();
            name.push(end);
            match fs::remove_file(&name) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        // The application should still be allowed to open it.
        if let Ok(old) = fs::metadata(&self.path) {
            file.as_file().set_permissions(old.permissions())?;
        }
        file.persist(&self.path)?;
        Ok(Vec::new())
    }

    pub fn test(&self) -> Result<String> {
        let pages: i64 = self
            .open()?
            .query_row("PRAGMA page_count", [], |r| r.get(0))?;
        Ok(format!("SQLite, {pages} pages"))
    }
}
