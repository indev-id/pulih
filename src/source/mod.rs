//! What can be backed up. Every source writes one stream, and reads the same stream to restore.

mod command;
mod files;
mod mongodb;
mod mysql;
mod postgres;
mod rdb;
mod redis;
mod s3;
mod sqlite;

use crate::stop::Deadline;
use crate::storage::{self, Destination};
use anyhow::{Context, Result, bail};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;

/// The `source` of a backup in the configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Source {
    #[serde(alias = "postgresql")]
    Postgres(postgres::Config),
    #[serde(alias = "mariadb")]
    Mysql(mysql::Config),
    #[serde(alias = "mongo")]
    Mongodb(mongodb::Config),
    #[serde(alias = "valkey")]
    Redis(redis::Config),
    Sqlite(sqlite::Config),
    #[serde(alias = "snapshot", alias = "folder")]
    Files(files::Config),
    S3(storage::s3::Config),
    Command(command::Config),
}

/// What a source may need while it works.
pub struct Work<'a> {
    pub deadline: Deadline,
    /// For short-lived files.
    pub folder: &'a Path,
}

/// What the user asked for when restoring.
pub struct Restore<'a> {
    pub work: Work<'a>,
    /// Replace what is already there.
    pub overwrite: bool,
    /// Passed on to the client program.
    pub extra: &'a [String],
    /// The database that the backup was made of.
    pub database: Option<&'a str>,
    /// The extension of the backup, where one kind has several formats.
    pub extension: &'a str,
    /// Opens the backup once more, to look at it before anything is changed.
    pub again: &'a dyn Fn() -> Result<Box<dyn Read + 'a>>,
}

impl Source {
    pub fn check(&self) -> Result<()> {
        match self {
            Self::Postgres(c) => c.check(),
            Self::Mysql(c) => c.check(),
            Self::Mongodb(c) => c.check(),
            Self::Redis(c) => c.check(),
            Self::Sqlite(_) => Ok(()),
            Self::Files(c) => c.check(),
            Self::S3(c) => {
                if c.keep.is_some() || c.object_lock_days.is_some() || c.storage_class.is_some() {
                    bail!("keep, object_lock_days and storage_class belong to `storage`");
                }
                c.check()
            }
            Self::Command(c) => c.check(),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Postgres(_) => "postgres",
            Self::Mysql(_) => "mysql",
            Self::Mongodb(_) => "mongodb",
            Self::Redis(_) => "redis",
            Self::Sqlite(_) => "sqlite",
            Self::Files(_) => "files",
            Self::S3(_) => "s3",
            Self::Command(_) => "command",
        }
    }

    /// Tells what is inside once the backup is decrypted.
    pub fn extension(&self) -> &str {
        match self {
            Self::Postgres(c) if c.all_databases => "sql",
            Self::Postgres(_) => "dump",
            Self::Mysql(_) => "sql",
            Self::Mongodb(_) => "archive",
            Self::Redis(_) => "rdb",
            Self::Sqlite(_) => "db",
            Self::Files(_) | Self::S3(_) => "tar",
            Self::Command(c) => c.extension.as_deref().unwrap_or("out"),
        }
    }

    pub fn database(&self) -> Option<String> {
        match self {
            Self::Postgres(c) if !c.all_databases => c.address().ok()?.database,
            Self::Mysql(c) if !c.all_databases => c.address().ok()?.database,
            Self::Mongodb(c) => c.database(),
            _ => None,
        }
    }

    /// Where the data lives, without any secret.
    pub fn describe(&self) -> String {
        let redact = crate::text::redact_url;
        match self {
            Self::Postgres(c) => redact(&c.url),
            Self::Mysql(c) => redact(&c.url),
            Self::Mongodb(c) => c.describe(),
            Self::Redis(c) => redact(&c.url),
            Self::Sqlite(c) => c.path.display().to_string(),
            Self::Files(c) => c.describe(),
            Self::S3(c) => format!("s3://{}/{}", c.bucket, c.prefix),
            Self::Command(c) => c.describe(),
        }
    }

    /// Writes the backup and returns warnings.
    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        match self {
            Self::Postgres(c) => c.dump(out, work),
            Self::Mysql(c) => c.dump(out, work),
            Self::Mongodb(c) => c.dump(out, work),
            Self::Redis(c) => c.dump(out, work),
            Self::Sqlite(c) => c.dump(out, work),
            Self::Files(c) => c.dump(out, work),
            Self::S3(c) => s3::dump(c, out, work),
            Self::Command(c) => c.dump(out, work),
        }
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        match self {
            Self::Postgres(c) => c.restore(input, restore),
            Self::Mysql(c) => c.restore(input, restore),
            Self::Mongodb(c) => c.restore(input, restore),
            Self::Redis(c) => c.restore(input, restore),
            Self::Sqlite(c) => c.restore(input, restore),
            Self::Files(c) => c.restore(input, restore),
            Self::S3(c) => s3::restore(c, input, restore),
            Self::Command(c) => c.restore(input, restore),
        }
    }

    /// Whether the source can be reached, with a short answer for people.
    pub fn test(&self, work: &Work) -> Result<String> {
        match self {
            Self::Postgres(c) => c.test(work),
            Self::Mysql(c) => c.test(work),
            Self::Mongodb(c) => c.test(work),
            Self::Redis(c) => c.test(work),
            Self::Sqlite(c) => c.test(),
            Self::Files(c) => c.test(),
            Self::S3(c) => s3::test(c),
            Self::Command(c) => c.test(),
        }
    }

    /// The same kind of source at another place, to restore to. `configured` is missing when
    /// the backup is no longer in the configuration.
    pub fn at(
        kind: &str,
        configured: Option<&Self>,
        to: Option<&str>,
        storage: &BTreeMap<String, Destination>,
    ) -> Result<Self> {
        let Some(to) = to else {
            return match configured {
                Some(Self::Files(_)) | None => {
                    bail!("say where to restore to, with --to")
                }
                Some(source) => Ok(source.clone()),
            };
        };
        let source = match kind {
            "postgres" => {
                let old = configured.and_then(|s| match s {
                    Self::Postgres(c) => Some(c),
                    _ => None,
                });
                Self::Postgres(postgres::Config::at(to, old))
            }
            "mysql" => {
                let old = configured.and_then(|s| match s {
                    Self::Mysql(c) => Some(c),
                    _ => None,
                });
                Self::Mysql(mysql::Config::at(to, old))
            }
            "mongodb" => Self::Mongodb(mongodb::Config::at(to)),
            "redis" => Self::Redis(redis::Config::at(to)),
            "sqlite" => Self::Sqlite(sqlite::Config { path: to.into() }),
            "files" => Self::Files(files::Config::at(to)),
            // A bucket from `storage`, or a folder.
            "s3" => match storage.get(to) {
                Some(Destination::S3(c)) => Self::S3(storage::s3::Config {
                    keep: None,
                    object_lock_days: None,
                    storage_class: None,
                    ..c.clone()
                }),
                Some(_) => bail!("the storage `{to}` is not S3"),
                None if to.contains('/') || to == "." => Self::Files(files::Config::at(to)),
                None => bail!(
                    "there is no storage `{to}`. For a folder, write it with a slash, such as \
                     ./{to}"
                ),
            },
            "command" => bail!("this kind has no --to. Use `pulih download` instead"),
            other => bail!("this version of Pulih does not know the kind `{other}`"),
        };
        source.check().context("--to")?;
        Ok(source)
    }
}

/// The parts of a database URL.
#[derive(Debug, Default)]
pub struct Address {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
    pub options: Vec<(String, String)>,
}

impl Address {
    /// Errors never repeat the URL, because it has a password.
    fn parse(text: &str, schemes: &[&str]) -> Result<Self> {
        let example = schemes[0];
        let url = url::Url::parse(text).map_err(|e| {
            anyhow::anyhow!(
                "url is not valid ({e}). It looks like {example}://user:password@host/database, \
                 and special characters in the password are written like %40"
            )
        })?;
        if !schemes.contains(&url.scheme()) {
            bail!("url must start with {example}://");
        }
        let decode = |text: &str| -> Result<Option<String>> {
            let text = percent_decode_str(text)
                .decode_utf8()
                .ok()
                .context("url has invalid characters")?;
            Ok(Some(text.into_owned()).filter(|t| !t.is_empty()))
        };
        // An IPv6 address is in brackets in a URL, and nowhere else.
        let host = decode(url.host_str().unwrap_or_default())?
            .map(|h| h.trim_matches(['[', ']']).to_string());
        Ok(Self {
            host,
            port: url.port(),
            user: decode(url.username())?,
            password: decode(url.password().unwrap_or_default())?,
            database: decode(url.path().trim_start_matches('/'))?,
            options: url.query_pairs().into_owned().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn addresses() {
        let a =
            Address::parse("postgres://me:p%40ss@[::1]:5433/my%20db?a=b", &["postgres"]).unwrap();
        assert_eq!(a.host.unwrap(), "::1");
        assert_eq!(a.port, Some(5433));
        assert_eq!(a.password.unwrap(), "p@ss");
        assert_eq!(a.database.unwrap(), "my db");
        assert_eq!(a.options, [("a".to_string(), "b".to_string())]);
        let a = Address::parse("postgres://db", &["postgres"]).unwrap();
        assert!(a.user.is_none() && a.database.is_none());
        let error = Address::parse("mysql://me:hunter2@db", &["postgres"]).unwrap_err();
        assert!(!error.to_string().contains("hunter2"));
    }
}
