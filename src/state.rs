//! What happened on this computer: a small SQLite database with the history of all runs. It is
//! only for `status`, schedules and extra checks. Restoring never needs it.

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use std::fs::{self, File, TryLockError};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Runs are forgotten after this time, but never the last ones of a backup.
const REMEMBER_DAYS: i64 = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Ok,
    /// Stored, but not everywhere.
    Partial,
    Failed,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Partial => "partial",
            Self::Failed => "failed",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "running" => Self::Running,
            "ok" => Self::Ok,
            "partial" => Self::Partial,
            _ => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Run {
    #[serde(skip)]
    pub number: i64,
    pub backup: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: Status,
    /// The backup that was made, if any.
    pub id: Option<String>,
    pub size: u64,
    pub original_size: u64,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub stored_in: Vec<String>,
    /// What it is doing while it runs.
    pub phase: String,
}

pub struct State {
    connection: Connection,
    folder: PathBuf,
}

/// Held while a backup runs, so that it never runs twice at once.
pub struct Lock(#[expect(dead_code, reason = "dropping it unlocks the file")] File);

impl State {
    pub fn open(folder: &Path) -> Result<Self> {
        private_folder(&folder.join("locks"))?;
        let path = folder.join("pulih.db");
        let connection =
            Connection::open(&path).with_context(|| format!("cannot open {}", path.display()))?;
        connection.busy_timeout(Duration::from_secs(20))?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS runs (
                 number INTEGER PRIMARY KEY,
                 backup TEXT NOT NULL,
                 started INTEGER NOT NULL,
                 finished INTEGER,
                 status TEXT NOT NULL,
                 id TEXT,
                 size INTEGER NOT NULL DEFAULT 0,
                 original_size INTEGER NOT NULL DEFAULT 0,
                 sha256 TEXT,
                 error TEXT,
                 warnings TEXT NOT NULL DEFAULT '[]',
                 stored_in TEXT NOT NULL DEFAULT '[]',
                 phase TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX IF NOT EXISTS runs_backup ON runs (backup, number);
             CREATE INDEX IF NOT EXISTS runs_id ON runs (id);
             CREATE TABLE IF NOT EXISTS notes (name TEXT PRIMARY KEY, at INTEGER NOT NULL);",
        )?;
        Ok(Self {
            connection,
            folder: folder.to_path_buf(),
        })
    }

    /// `None` when another process has it.
    pub fn lock(&self, backup: &str) -> Result<Option<Lock>> {
        let path = self.folder.join("locks").join(format!("{backup}.lock"));
        let file =
            File::create(&path).with_context(|| format!("cannot write {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e).context("cannot lock"),
        }
    }

    /// Starts a run. The caller holds the lock, so an older one that still "runs" was killed.
    pub fn start(&self, backup: &str) -> Result<i64> {
        let now = Utc::now().timestamp();
        self.connection.execute(
            "UPDATE runs SET status = 'failed', finished = ?2, phase = '',
                 error = 'interrupted: Pulih or the computer was stopped'
             WHERE backup = ?1 AND status = 'running'",
            params![backup, now],
        )?;
        self.connection.execute(
            "DELETE FROM runs WHERE backup = ?1 AND started < ?2 AND number NOT IN
                 (SELECT number FROM runs WHERE backup = ?1 ORDER BY number DESC LIMIT 30)",
            params![backup, now - REMEMBER_DAYS * 86400],
        )?;
        self.connection.execute(
            "INSERT INTO runs (backup, started, status) VALUES (?1, ?2, 'running')",
            params![backup, now],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    /// Only for people who watch, so errors do not matter.
    pub fn progress(&self, number: i64, phase: &str, bytes: u64) {
        let _ = self.connection.execute(
            "UPDATE runs SET phase = ?2, original_size = ?3 WHERE number = ?1",
            params![number, phase, bytes as i64],
        );
    }

    pub fn finish(&self, run: &Run, sha256: Option<&str>) -> Result<()> {
        self.connection.execute(
            "UPDATE runs SET finished = ?2, status = ?3, id = ?4, size = ?5, original_size = ?6,
                 sha256 = ?7, error = ?8, warnings = ?9, stored_in = ?10, phase = ''
             WHERE number = ?1",
            params![
                run.number,
                run.finished_at.unwrap_or_else(Utc::now).timestamp(),
                run.status.name(),
                run.id,
                run.size as i64,
                run.original_size as i64,
                sha256,
                run.error,
                serde_json::to_string(&run.warnings)?,
                serde_json::to_string(&run.stored_in)?,
            ],
        )?;
        Ok(())
    }

    /// The last runs of a backup, newest first.
    pub fn runs(&self, backup: &str, count: usize) -> Result<Vec<Run>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT number, backup, started, finished, status, id, size, original_size, error,
                 warnings, stored_in, phase
             FROM runs WHERE backup = ?1 ORDER BY number DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![backup, count as i64], run)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The runs of a backup that started at or after `since`, newest first.
    pub fn runs_since(&self, backup: &str, since: DateTime<Utc>) -> Result<Vec<Run>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT number, backup, started, finished, status, id, size, original_size, error,
                 warnings, stored_in, phase
             FROM runs WHERE backup = ?1 AND started >= ?2 AND status != 'running'
             ORDER BY number DESC",
        )?;
        let rows = statement.query_map(params![backup, since.timestamp()], run)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The last run that made a backup.
    pub fn last_good(&self, backup: &str) -> Result<Option<Run>> {
        Ok(self
            .connection
            .query_row(
                "SELECT number, backup, started, finished, status, id, size, original_size, error,
                     warnings, stored_in, phase
                 FROM runs WHERE backup = ?1 AND status IN ('ok', 'partial')
                 ORDER BY number DESC LIMIT 1",
                [backup],
                run,
            )
            .optional()?)
    }

    /// The checksum from when the backup was made here.
    pub fn sha256(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "SELECT sha256 FROM runs WHERE id = ?1 AND sha256 IS NOT NULL",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Writes down that something happened now.
    pub fn note(&self, name: &str) -> Result<()> {
        self.connection.execute(
            "INSERT INTO notes (name, at) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET at = excluded.at",
            params![name, Utc::now().timestamp()],
        )?;
        Ok(())
    }

    pub fn noted(&self, name: &str) -> Result<Option<DateTime<Utc>>> {
        let at: Option<i64> = self
            .connection
            .query_row("SELECT at FROM notes WHERE name = ?1", [name], |r| r.get(0))
            .optional()?;
        Ok(at.and_then(|t| DateTime::from_timestamp(t, 0)))
    }

    /// Whether `pulih watch` works at the moment.
    pub fn watching(&self) -> Result<bool> {
        let alive = |at: DateTime<Utc>| Utc::now() - at < TimeDelta::minutes(3);
        Ok(self.noted("heartbeat")?.is_some_and(alive))
    }
}

fn run(row: &Row) -> rusqlite::Result<Run> {
    let time = |t: i64| DateTime::from_timestamp(t, 0).unwrap_or_default();
    let list = |text: String| serde_json::from_str(&text).unwrap_or_default();
    Ok(Run {
        number: row.get(0)?,
        backup: row.get(1)?,
        started_at: time(row.get(2)?),
        finished_at: row.get::<_, Option<i64>>(3)?.map(time),
        status: Status::parse(&row.get::<_, String>(4)?),
        id: row.get(5)?,
        size: row.get::<_, i64>(6)?.unsigned_abs(),
        original_size: row.get::<_, i64>(7)?.unsigned_abs(),
        error: row.get(8)?,
        warnings: list(row.get(9)?),
        stored_in: list(row.get(10)?),
        phase: row.get(11)?,
    })
}

/// Creates a folder that only its owner can open.
pub fn private_folder(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn history_and_locks() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        let lock = state.lock("a").unwrap();
        assert!(lock.is_some());
        assert!(state.lock("a").unwrap().is_none());
        assert!(state.lock("b").unwrap().is_some());
        drop(lock);
        // Another test may start a program at this moment. Until it runs, that copy of this
        // process holds the lock too.
        let free = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            state.lock("a").unwrap().is_some()
        });
        assert!(free);

        let killed = state.start("a").unwrap();
        state.progress(killed, "reading", 5);
        assert_eq!(state.runs("a", 1).unwrap()[0].original_size, 5);
        state.start("a").unwrap();
        let mut run = state.runs("a", 10).unwrap().remove(0);
        assert_eq!(state.runs("a", 10).unwrap()[1].status, Status::Failed);
        run.status = Status::Ok;
        run.id = Some("a-1".into());
        run.stored_in = vec!["disk".into()];
        state.finish(&run, Some("abc")).unwrap();
        assert_eq!(state.last_good("a").unwrap().unwrap().stored_in, ["disk"]);
        assert_eq!(state.sha256("a-1").unwrap().unwrap(), "abc");
        assert!(state.sha256("other").unwrap().is_none());

        assert!(!state.watching().unwrap());
        state.note("heartbeat").unwrap();
        assert!(state.watching().unwrap());
    }
}
