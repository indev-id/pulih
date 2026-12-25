//! Brings a backup back.

use crate::catalog::Found;
use crate::config::Config;
use crate::crypt::{self, Keys};
use crate::source::{Restore, Source, Work};
use crate::state::{State, private_folder};
use crate::stop::Deadline;
use crate::verify;
use anyhow::{Context, Result, bail};
use std::fs::File;

pub struct Options<'a> {
    pub to: Option<&'a str>,
    pub overwrite: bool,
    pub extra: &'a [String],
}

/// Where this backup would be restored to.
pub fn target(config: &Config, found: &Found, to: Option<&str>) -> Result<Source> {
    let configured = config
        .backups
        .get(&found.manifest.backup)
        .map(|b| &b.source)
        // The name may have been used again for something else.
        .filter(|s| s.kind() == found.manifest.kind);
    Source::at(&found.manifest.kind, configured, to, &config.storage)
}

pub fn run(
    config: &Config,
    found: &Found,
    keys: &Keys,
    target: &Source,
    options: &Options,
) -> Result<Vec<String>> {
    let manifest = &found.manifest;
    if manifest.encrypted && keys.is_empty() {
        bail!(
            "the backup is encrypted, and there is no private key here. Use --key FILE, or set \
             `encryption.key_file`"
        );
    }
    let state = State::open(&config.data_dir)?;
    verify::check_origin(found, config, &state)?;

    // Downloaded and checked as a whole first, still encrypted. The target must never get the
    // first half of a damaged backup.
    let work_dir = config.work_dir();
    private_folder(&work_dir)?;
    let folder = tempfile::Builder::new()
        .prefix("restore-")
        .tempdir_in(work_dir)?;
    let path = folder.path().join("backup");
    let mut file = File::create(&path)?;
    verify::copy_to(found, &mut file)?;
    drop(file);

    let open = || crypt::open(File::open(&path)?, keys, manifest.encrypted);
    let mut plain = open()?;
    let restore = Restore {
        work: Work {
            deadline: Deadline::none(),
            folder: folder.path(),
        },
        overwrite: options.overwrite,
        extra: options.extra,
        database: manifest.database.as_deref(),
        extension: &manifest.extension,
        again: &open,
    };
    target
        .restore(&mut plain, &restore)
        .with_context(|| format!("cannot restore {}", manifest.id))
}

/// How to import a decrypted file without Pulih.
pub fn import_hint(kind: &str, extension: &str, file: &str) -> Option<String> {
    Some(match (kind, extension) {
        ("postgres", "sql") => format!("psql --file={file} postgres"),
        ("postgres", _) => format!("pg_restore --single-transaction --dbname=DATABASE {file}"),
        ("mysql", _) => format!("mariadb DATABASE < {file}"),
        ("mongodb", _) => format!("mongorestore --archive={file}"),
        ("redis", _) => format!("start the server with {file} as its dump.rdb"),
        ("clickhouse", _) => {
            format!("clickhouse-client --insert_allow_materialized_columns=1 --queries-file={file}")
        }
        ("etcd", _) => format!("etcdutl snapshot restore {file} --data-dir NEW_FOLDER"),
        ("consul", _) => format!("consul snapshot restore {file}"),
        ("vault", _) => format!("vault operator raft snapshot restore -force {file}"),
        ("rabbitmq", _) => format!("rabbitmqctl import_definitions {file}"),
        ("files" | "s3", _) => format!("tar -xf {file}"),
        _ => return None,
    })
}
