//! Makes one backup: read, compress, encrypt, store everywhere, check, then delete old ones.

use crate::catalog::{self, Manifest};
use crate::config::{Backup, Config};
use crate::crypt::{Sealed, Sealer};
use crate::log;
use crate::process;
use crate::retention;
use crate::source::Work;
use crate::state::{Run, State, Status, private_folder};
use crate::stop::{self, Deadline};
use crate::storage::Storage;
use crate::text;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// A backup below this share of the previous one is suspicious.
const SHRUNK: f64 = 0.5;

/// Runs one backup and remembers the result. An error here means that nothing could even start.
pub fn run(config: &Config, name: &str) -> Result<Run> {
    let backup = config.backup(name)?;
    let state = State::open(&config.data_dir)?;
    let Some(_lock) = state.lock(name)? else {
        bail!("{name} is already running");
    };
    let mut run = Run {
        number: state.start(name)?,
        backup: name.into(),
        started_at: Utc::now(),
        finished_at: None,
        status: Status::Running,
        id: None,
        size: 0,
        original_size: 0,
        error: None,
        warnings: Vec::new(),
        stored_in: Vec::new(),
        phase: String::new(),
    };
    // Left over when an earlier run was killed.
    let folder = config.work_dir().join(name);
    let _ = fs::remove_dir_all(&folder);

    let mut sha256 = None;
    match make(config, name, backup, &state, &mut run, &folder) {
        Ok(hash) => sha256 = Some(hash),
        Err(e) => {
            run.status = Status::Failed;
            run.error = Some(format!("{e:#}"));
        }
    }
    let _ = fs::remove_dir_all(&folder);
    run.finished_at = Some(Utc::now());
    state.finish(&run, sha256.as_deref())?;
    Ok(run)
}

fn make(
    config: &Config,
    name: &str,
    backup: &Backup,
    state: &State,
    run: &mut Run,
    folder: &Path,
) -> Result<String> {
    // Checked before the long work, because a wrong key must never lead to an open backup.
    let recipients = config.encryption.recipients()?;
    private_folder(folder)?;
    let deadline = Deadline::after(config.timeout(backup)?);
    let previous = state.last_good(name)?;

    let mut manifest = Manifest::new(catalog::new_id(name, run.started_at), name);
    manifest.created_at = run.started_at;
    manifest.group = backup.group.clone();
    manifest.tags = backup.tags.clone();
    manifest.kind = backup.source.kind().into();
    manifest.extension = backup.source.extension().into();
    manifest.database = backup.source.database();
    manifest.encrypted = config.encryption.enabled;
    manifest.server = config.server.clone();

    let file = folder.join("backup");
    let attempts = config.retries(backup) + 1;
    let result = attempt(attempts, name, deadline, || {
        if let Some(before) = &backup.before {
            state.progress(run.number, "before", 0);
            process::hook(before, deadline).context("the `before` command")?;
        }
        let output = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&file)?;
        let mut meter = Meter {
            inner: Sealer::new(output, &recipients, config.compression(backup))?,
            size: 0,
            start: Vec::new(),
            reported: Instant::now(),
            report: &|size| state.progress(run.number, "reading", size),
            deadline,
        };
        let work = Work { deadline, folder };
        let warnings = backup.source.dump(&mut meter, &work)?;
        check_content(&manifest, meter.size, &meter.start)?;
        let size = meter.size;
        let (file, sealed) = meter.inner.finish()?;
        file.sync_all()?;
        Ok((warnings, size, sealed))
    });
    // The application may wait for this, so it comes before the upload.
    if let Some(after) = &backup.after {
        // It must also run after Ctrl-C or a timeout.
        let limit = Duration::from_secs(600);
        if let Err(e) = process::hook_always(after, limit).context("the `after` command") {
            run.warnings.push(format!("{e:#}"));
        }
    }
    let (warnings, original_size, Sealed { size, sha256 }) = result?;
    run.warnings.extend(warnings);

    let shrunk = previous.as_ref().is_some_and(|p| {
        p.original_size > 1 << 20 && (original_size as f64) < p.original_size as f64 * SHRUNK
    });
    if let (true, Some(previous)) = (shrunk, &previous) {
        run.warnings.push(format!(
            "only {} of data, after {} the time before. Is something missing? Old backups were \
             not deleted this time",
            text::size(original_size),
            text::size(previous.original_size)
        ));
    }
    manifest.size = size;
    manifest.original_size = original_size;
    manifest.sha256 = sha256.clone();
    manifest.warnings = run.warnings.clone();
    manifest.seconds = (Utc::now() - run.started_at).num_seconds().unsigned_abs();
    run.size = size;
    run.original_size = original_size;

    let description = folder.join("manifest.json");
    fs::write(&description, serde_json::to_vec_pretty(&manifest)?)?;
    let mut problems = Vec::new();
    for place in config.destinations(backup) {
        state.progress(run.number, &format!("to {place}"), original_size);
        let stored = attempt(attempts, &format!("{name} to {place}"), deadline, || {
            let storage = config.storage[place].open()?;
            store(storage.as_ref(), &manifest, &file, &description)?;
            Ok(storage)
        });
        match stored {
            Ok(storage) => {
                run.stored_in.push(place.into());
                if shrunk {
                    continue;
                }
                // Only where the new backup is safe.
                let keep = config.keep(backup, place);
                let pruned = plan(storage.as_ref(), name, &keep, config)
                    .and_then(|plan| plan.execute(storage.as_ref()));
                if let Err(e) = pruned {
                    run.warnings
                        .push(format!("cannot delete old backups in {place}: {e:#}"));
                }
            }
            Err(e) => problems.push(format!("{place}: {e:#}")),
        }
    }
    if run.stored_in.is_empty() {
        bail!("it could not be stored anywhere. {}", problems.join("; "));
    }
    run.id = Some(manifest.id);
    if problems.is_empty() {
        run.status = Status::Ok;
    } else {
        run.status = Status::Partial;
        run.error = Some(format!("not stored in {}", problems.join("; ")));
    }
    Ok(sha256)
}

/// Tries again after a failure, with a growing pause.
fn attempt<T>(
    times: u32,
    what: &str,
    deadline: Deadline,
    mut work: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut count = 1;
    loop {
        match work() {
            Err(e) if count < times && deadline.check().is_ok() => {
                let pause = Duration::from_secs(5 * 4_u64.pow(count.min(5) - 1));
                log!(
                    "{what}: {e:#}. Trying again in {}",
                    text::seconds(pause.as_secs())
                );
                stop::sleep(pause);
                count += 1;
            }
            result => return result,
        }
    }
}

/// Uploads the backup and then its description. Without the second, it does not count.
fn store(
    storage: &dyn Storage,
    manifest: &Manifest,
    file: &Path,
    description: &Path,
) -> Result<()> {
    storage.put(&manifest.key(), file)?;
    let name = manifest.file();
    let stored = storage
        .files(&manifest.backup)?
        .into_iter()
        .find(|f| f.name == name)
        .map(|f| f.size);
    if stored != Some(manifest.size) {
        bail!(
            "the uploaded file has {} bytes instead of {}",
            stored.unwrap_or(0),
            manifest.size
        );
    }
    storage.put(&manifest.manifest_key(), description)
}

/// A program can fail and still report success. This notices the worst cases.
pub fn check_content(manifest: &Manifest, size: u64, start: &[u8]) -> Result<()> {
    if size == 0 {
        bail!("the source gave no data at all");
    }
    let good = match (manifest.kind.as_str(), manifest.extension.as_str()) {
        ("postgres", "dump") => start.starts_with(b"PGDMP"),
        ("redis", _) => start.starts_with(b"REDIS") || start.starts_with(b"VALKEY"),
        ("mongodb", _) => start.starts_with(&[0x6d, 0xe2, 0x99, 0x81]),
        ("sqlite", _) => start.starts_with(b"SQLite format 3\0"),
        ("postgres" | "mysql", _) => !start.contains(&0),
        _ => true,
    };
    if !good {
        bail!("the data does not look like a backup of {}", manifest.kind);
    }
    Ok(())
}

/// Counts what goes in, and remembers how it started.
struct Meter<'a, W: Write> {
    inner: Sealer<W>,
    size: u64,
    start: Vec<u8>,
    reported: Instant,
    report: &'a dyn Fn(u64),
    deadline: Deadline,
}

impl<W: Write> Write for Meter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.deadline.check()?;
        let n = self.inner.write(buf)?;
        if self.start.len() < 16 {
            let missing = 16 - self.start.len();
            self.start.extend(&buf[..n.min(missing)]);
        }
        self.size += n as u64;
        if self.reported.elapsed() > Duration::from_secs(1) {
            (self.report)(self.size);
            self.reported = Instant::now();
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// What would be deleted from a storage.
pub struct Plan {
    pub keep: Vec<Manifest>,
    pub delete: Vec<Manifest>,
    /// Files of uploads that never finished.
    leftovers: Vec<String>,
}

pub fn plan(
    storage: &dyn Storage,
    backup: &str,
    keep: &retention::Keep,
    config: &Config,
) -> Result<Plan> {
    let listing = catalog::list(storage, backup)?;
    let times: Vec<DateTime<Utc>> = listing.manifests.iter().map(|m| m.created_at).collect();
    let decisions = retention::decide(&times, keep, config.zone()?, Utc::now());
    let (mut stay, mut delete) = (Vec::new(), Vec::new());
    for (manifest, stays) in listing.manifests.into_iter().zip(decisions) {
        if stays {
            stay.push(manifest);
        } else {
            delete.push(manifest);
        }
    }
    let described = |id: &str| listing.files.iter().any(|f| f.name == format!("{id}.json"));
    let leftovers = listing
        .files
        .iter()
        .filter(|f| {
            let Some((id, _)) = f.name.split_once('.') else {
                return false;
            };
            // Only our own files, and never one that another Pulih may be writing.
            catalog::parse_id(id).is_some_and(|(name, time)| {
                name == backup && Utc::now() - time > TimeDelta::days(2) && !described(id)
            })
        })
        .map(|f| format!("{backup}/{}", f.name))
        .collect();
    Ok(Plan {
        keep: stay,
        delete,
        leftovers,
    })
}

impl Plan {
    pub fn execute(&self, storage: &dyn Storage) -> Result<()> {
        for manifest in &self.delete {
            // The description first. Otherwise a failure in between leaves one without a backup.
            storage.delete(&manifest.manifest_key())?;
            storage.delete(&manifest.key())?;
        }
        for key in &self.leftovers {
            storage.delete(key)?;
        }
        Ok(())
    }
}
