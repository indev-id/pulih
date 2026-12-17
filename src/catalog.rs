//! The list of backups. Next to every backup lies a small JSON file that describes it, so a new
//! computer needs only the configuration and the key to find and restore everything.

use crate::config::{Config, check_name};
use crate::storage::Storage;
use crate::text::clean;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::thread;

const FORMAT: u32 = 1;
const TIME: &str = "%Y%m%dT%H%M%SZ";
/// Descriptions that are read at the same time. Each is a request, and there can be hundreds.
const TOGETHER: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The name of the backup and its time, such as `shop-db-20261217T020000Z`.
    pub id: String,
    pub backup: String,
    pub group: Option<String>,
    pub tags: Vec<String>,
    pub kind: String,
    pub extension: String,
    pub database: Option<String>,
    pub created_at: DateTime<Utc>,
    pub seconds: u64,
    /// Of the stored file.
    pub size: u64,
    /// Before compression and encryption.
    pub original_size: u64,
    /// Of the stored file.
    pub sha256: String,
    pub encrypted: bool,
    pub server: String,
    pub pulih_version: String,
    pub warnings: Vec<String>,
}

pub fn new_id(backup: &str, at: DateTime<Utc>) -> String {
    format!("{backup}-{}", at.format(TIME))
}

/// Splits an ID into the name of the backup and its time.
pub fn parse_id(id: &str) -> Option<(&str, DateTime<Utc>)> {
    let (backup, time) = id.rsplit_once('-')?;
    check_name(backup).ok()?;
    let time = NaiveDateTime::parse_from_str(time, TIME).ok()?;
    Some((backup, time.and_utc()))
}

impl Manifest {
    pub fn new(id: String, backup: &str) -> Self {
        Self {
            format: FORMAT,
            id,
            backup: backup.into(),
            group: None,
            tags: Vec::new(),
            kind: String::new(),
            extension: String::new(),
            database: None,
            created_at: Utc::now(),
            seconds: 0,
            size: 0,
            original_size: 0,
            sha256: String::new(),
            encrypted: true,
            server: String::new(),
            pulih_version: env!("CARGO_PKG_VERSION").into(),
            warnings: Vec::new(),
        }
    }

    pub fn file(&self) -> String {
        let end = if self.encrypted { ".age" } else { "" };
        format!("{}.{}.zst{end}", self.id, self.extension)
    }

    /// Where the backup is inside a storage.
    pub fn key(&self) -> String {
        format!("{}/{}", self.backup, self.file())
    }

    /// Where this description is inside a storage.
    pub fn manifest_key(&self) -> String {
        format!("{}/{}.json", self.backup, self.id)
    }

    /// The storage is not trusted: its values become paths, and text on a terminal.
    fn checked(mut self, backup: &str, name: &str) -> Result<Self> {
        if self.format != FORMAT {
            bail!("made by a newer version of Pulih");
        }
        let time = parse_id(&self.id).filter(|(b, _)| *b == backup);
        // A wrong time could make retention delete the real backups.
        let right = time.is_some_and(|(_, t)| t.timestamp() == self.created_at.timestamp());
        if !right || self.backup != backup || format!("{}.json", self.id) != name {
            bail!("its content does not match its name");
        }
        if self.extension.is_empty() || !self.extension.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("it has an invalid extension");
        }
        for text in self.warnings.iter_mut().chain(&mut self.tags) {
            *text = clean(text, &[]);
        }
        for text in [&mut self.server, &mut self.kind, &mut self.pulih_version] {
            *text = clean(text, &[]);
        }
        self.group = self.group.map(|g| clean(&g, &[]));
        self.database = self.database.map(|d| clean(&d, &[]));
        Ok(self)
    }
}

pub fn read(storage: &dyn Storage, backup: &str, name: &str) -> Result<Manifest> {
    let key = format!("{backup}/{name}");
    let work = || -> Result<Manifest> {
        serde_json::from_str::<Manifest>(&storage.text(&key)?)?.checked(backup, name)
    };
    work().with_context(|| format!("cannot read {}", storage.describe(&key)))
}

/// What a storage has of one backup, newest first.
pub struct Listing {
    pub manifests: Vec<Manifest>,
    /// Descriptions that could not be read.
    pub broken: Vec<anyhow::Error>,
}

pub fn list(storage: &dyn Storage, backup: &str) -> Result<Listing> {
    let files = storage.files(backup)?;
    let (mut manifests, mut broken) = (Vec::new(), Vec::new());
    let names: Vec<&str> = files
        .iter()
        .map(|f| f.name.as_str())
        .filter(|n| n.ends_with(".json"))
        .collect();
    for group in names.chunks(TOGETHER) {
        let results = thread::scope(|scope| {
            let tasks: Vec<_> = group
                .iter()
                .map(|name| scope.spawn(|| read(storage, backup, name)))
                .collect();
            tasks
                .into_iter()
                .map(|t| t.join().unwrap_or_else(|_| bail!("cannot read {backup}")))
                .collect::<Vec<_>>()
        });
        for result in results {
            match result {
                Ok(manifest) => manifests.push(manifest),
                Err(e) => broken.push(e),
            }
        }
    }
    manifests.sort_by_key(|m| std::cmp::Reverse(m.created_at));
    Ok(Listing { manifests, broken })
}

/// A backup, and one place where it is.
pub struct Found {
    pub manifest: Manifest,
    pub storage_name: String,
    pub storage: Box<dyn Storage>,
}

/// Finds a backup by its ID, or the newest one by its name. The first storage that has it wins,
/// in the order of the configuration of the backup.
pub fn find(config: &Config, reference: &str, only: Option<&str>) -> Result<Found> {
    let (name, id) = match parse_id(reference) {
        Some((name, _)) if !config.backups.contains_key(reference) => (name, Some(reference)),
        _ => (reference, None),
    };
    check_name(name)?;
    let names: Vec<&str> = match (only, config.backups.get(name)) {
        (Some(only), _) => {
            if !config.storage.contains_key(only) {
                bail!("there is no storage `{only}` in the configuration");
            }
            vec![only]
        }
        (None, Some(backup)) => config.destinations(backup),
        // Perhaps it was removed from the configuration.
        (None, None) => config.storage.keys().map(String::as_str).collect(),
    };
    let mut best: Option<Found> = None;
    let mut problems = Vec::new();
    for storage_name in names {
        let open = || -> Result<Option<Found>> {
            let storage = config.storage[storage_name].open()?;
            let manifest = match id {
                Some(id) => {
                    let file = format!("{id}.json");
                    if !storage.files(name)?.iter().any(|f| f.name == file) {
                        return Ok(None);
                    }
                    Some(read(storage.as_ref(), name, &file)?)
                }
                None => {
                    let mut files: Vec<String> = storage
                        .files(name)?
                        .into_iter()
                        .map(|f| f.name)
                        .filter(|f| {
                            f.strip_suffix(".json")
                                .is_some_and(|i| parse_id(i).is_some())
                        })
                        .collect();
                    // The time in the name sorts like text.
                    files.sort();
                    let newest = files.last();
                    newest
                        .map(|f| read(storage.as_ref(), name, f))
                        .transpose()?
                }
            };
            Ok(manifest.map(|manifest| Found {
                manifest,
                storage_name: storage_name.into(),
                storage,
            }))
        };
        match open() {
            // Only newer, so that an equal one further on does not win.
            Ok(Some(found))
                if best
                    .as_ref()
                    .is_none_or(|b| found.manifest.created_at > b.manifest.created_at) =>
            {
                best = Some(found);
                if id.is_some() {
                    break;
                }
            }
            Ok(_) => {}
            Err(e) => problems.push(format!("{storage_name}: {e:#}")),
        }
    }
    if let Some(found) = best {
        // A place that is down may have had a newer one.
        for problem in problems {
            eprintln!("warning: {problem}");
        }
        return Ok(found);
    }
    if problems.is_empty() {
        bail!("there is no backup `{reference}`. `pulih list` shows what there is")
    }
    bail!("cannot find `{reference}`: {}", problems.join("; "))
}

/// Everything in all storages: for each backup, by ID, the description and the places.
pub type Overview = BTreeMap<String, BTreeMap<String, (Manifest, Vec<String>)>>;

pub fn overview(
    config: &Config,
    wanted: impl Fn(&str) -> bool,
    only: Option<&str>,
) -> (Overview, Vec<String>) {
    let (mut all, mut problems) = (Overview::new(), Vec::new());
    for (storage_name, destination) in &config.storage {
        if only.is_some_and(|o| o != storage_name) {
            continue;
        }
        let mut read = || -> Result<()> {
            let storage = destination.open()?;
            for backup in storage.folders()? {
                if check_name(&backup).is_err() || !wanted(&backup) {
                    continue;
                }
                let listing = list(storage.as_ref(), &backup)?;
                problems.extend(
                    listing
                        .broken
                        .iter()
                        .map(|e| format!("{storage_name}: {e:#}")),
                );
                for manifest in listing.manifests {
                    all.entry(backup.clone())
                        .or_default()
                        .entry(manifest.id.clone())
                        .or_insert_with(|| (manifest, Vec::new()))
                        .1
                        .push(storage_name.clone());
                }
            }
            Ok(())
        };
        if let Err(e) = read() {
            problems.push(format!("{storage_name}: {e:#}"));
        }
    }
    (all, problems)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn ids() {
        let at = "2026-12-17T02:00:00Z".parse().unwrap();
        let id = new_id("shop-db", at);
        assert_eq!(id, "shop-db-20261217T020000Z");
        assert_eq!(parse_id(&id), Some(("shop-db", at)));
        for wrong in [
            "shop-db",
            "../x-20261217T020000Z",
            "-20261217T020000Z",
            "x-2026",
        ] {
            assert_eq!(parse_id(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn descriptions_are_not_trusted() {
        let id = "a-20261217T020000Z";
        let name = format!("{id}.json");
        let good = || {
            let mut m = Manifest::new(id.into(), "a");
            m.extension = "dump".into();
            m.created_at = "2026-12-17T02:00:00.5Z".parse().unwrap();
            m
        };
        assert_eq!(
            good().checked("a", &name).unwrap().key(),
            format!("a/{id}.dump.zst.age")
        );
        let mut bad = good();
        bad.extension = "x/../../y".into();
        assert!(bad.checked("a", &name).is_err());
        assert!(good().checked("b", &name).is_err());
        assert!(good().checked("a", "other.json").is_err());
        let mut moved = good();
        moved.created_at = "2036-12-17T02:00:00Z".parse().unwrap();
        assert!(moved.checked("a", &name).is_err());
        let mut newer = good();
        newer.format = 2;
        assert!(newer.checked("a", &name).is_err());
        let mut escape = good();
        escape.server = "x\x1b[2J".into();
        assert_eq!(escape.checked("a", &name).unwrap().server, "x [2J");
    }
}
