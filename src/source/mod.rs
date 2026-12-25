//! What can be backed up. Every source writes one stream, and reads the same stream to restore.

mod algolia;
mod attributes;
mod clickhouse;
mod command;
mod elasticsearch;
mod etcd;
mod files;
mod lines;
mod mongodb;
mod mysql;
mod postgres;
mod rabbitmq;
mod raft;
mod rdb;
mod redis;
mod s3;
mod sqlite;
mod typesense;
mod web;

use crate::stop::Deadline;
use crate::storage::{self, Destination};
use anyhow::{Context, Result, bail};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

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
    Clickhouse(clickhouse::Config),
    #[serde(alias = "opensearch")]
    Elasticsearch(elasticsearch::Config),
    Typesense(typesense::Config),
    Algolia(algolia::Config),
    Etcd(etcd::Config),
    Consul(raft::Config),
    #[serde(alias = "openbao")]
    Vault(raft::Config),
    Rabbitmq(rabbitmq::Config),
    #[serde(alias = "snapshot", alias = "folder")]
    Files(files::Config),
    // Much bigger than the others.
    S3(Box<storage::s3::Config>),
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
            Self::Clickhouse(c) => c.check(),
            Self::Elasticsearch(c) => c.check(),
            Self::Typesense(c) => c.check(),
            Self::Algolia(c) => c.check(),
            Self::Etcd(c) => c.check(),
            Self::Consul(c) | Self::Vault(c) => c.check(),
            Self::Rabbitmq(c) => c.check(),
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
            Self::Clickhouse(_) => "clickhouse",
            Self::Elasticsearch(_) => "elasticsearch",
            Self::Typesense(_) => "typesense",
            Self::Algolia(_) => "algolia",
            Self::Etcd(_) => "etcd",
            Self::Consul(_) => "consul",
            Self::Vault(_) => "vault",
            Self::Rabbitmq(_) => "rabbitmq",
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
            Self::Mysql(_) | Self::Clickhouse(_) => "sql",
            Self::Elasticsearch(_) => "ndjson",
            Self::Typesense(_) | Self::Algolia(_) => "jsonl",
            Self::Etcd(_) => "snapshot",
            Self::Consul(_) | Self::Vault(_) => "tgz",
            Self::Rabbitmq(_) => "json",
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
            Self::Clickhouse(c) => c.database(),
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
            Self::Clickhouse(c) => redact(&c.url),
            Self::Elasticsearch(c) => redact(&c.url),
            Self::Typesense(c) => redact(&c.url),
            Self::Algolia(c) => c.describe(),
            Self::Etcd(c) => redact(&c.url),
            Self::Consul(c) | Self::Vault(c) => redact(&c.url),
            Self::Rabbitmq(c) => redact(&c.url),
            Self::Files(c) => c.describe(),
            Self::S3(c) => format!("s3://{}/{}", c.bucket, c.prefix),
            Self::Command(c) => c.describe(),
        }
    }

    /// Paths that may be relative to the configuration file.
    pub fn paths(&mut self) -> Vec<&mut PathBuf> {
        match self {
            Self::Sqlite(c) => vec![&mut c.path],
            Self::Clickhouse(c) => c.ca_file.iter_mut().collect(),
            Self::Elasticsearch(c) => c.ca_file.iter_mut().collect(),
            Self::Typesense(c) => c.ca_file.iter_mut().collect(),
            Self::Consul(c) | Self::Vault(c) => c.ca_file.iter_mut().collect(),
            Self::Rabbitmq(c) => c.ca_file.iter_mut().collect(),
            Self::Etcd(c) => c
                .ca_file
                .iter_mut()
                .chain(&mut c.cert_file)
                .chain(&mut c.key_file)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// What to change when the data and the password would cross the internet in the open. The
    /// sources with `https://` refuse that themselves.
    pub fn exposed(&self) -> Option<&'static str> {
        let far = |address: &Address| {
            let host = address.host.as_deref();
            host.is_some_and(|h| !crate::http::is_private_host(h))
        };
        let option = |address: &Address, names: &[&str]| {
            let found = address
                .options
                .iter()
                .find(|(name, _)| names.contains(&name.as_str()));
            found.map(|(_, value)| value.to_lowercase().replace('-', "_"))
        };
        let safe = |mode: Option<String>| {
            mode.is_some_and(|m| m.starts_with("require") || m.starts_with("verify"))
        };
        match self {
            Self::Postgres(c) if c.container.is_none() => {
                let address = c.address().ok()?;
                (far(&address) && !safe(option(&address, &["sslmode"]))).then_some(
                    "nothing makes sure that the connection is encrypted. Add ?sslmode=require to \
                     the url, or better verify-full",
                )
            }
            Self::Mysql(c) if c.container.is_none() => {
                let address = c.address().ok()?;
                let mode = option(&address, &["ssl-mode", "sslmode", "ssl_mode"]);
                (far(&address) && !safe(mode)).then_some(
                    "nothing makes sure that the connection is encrypted. Add ?ssl-mode=required \
                     to the url, or better verify_identity",
                )
            }
            Self::Redis(c) => (!c.encrypted() && far(&c.address().ok()?))
                .then_some("the connection is not encrypted. Use rediss:// if the server can"),
            Self::Mongodb(c) => c
                .exposed()
                .then_some("the connection is not encrypted. Add tls=true to the url"),
            _ => None,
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
            Self::Clickhouse(c) => c.dump(out, work),
            Self::Elasticsearch(c) => c.dump(out, work),
            Self::Typesense(c) => c.dump(out, work),
            Self::Algolia(c) => c.dump(out, work),
            Self::Etcd(c) => c.dump(out, work),
            Self::Consul(c) => c.dump(&raft::CONSUL, out, work),
            Self::Vault(c) => c.dump(&raft::VAULT, out, work),
            Self::Rabbitmq(c) => c.dump(out, work),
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
            Self::Clickhouse(c) => c.restore(input, restore),
            Self::Elasticsearch(c) => c.restore(input, restore),
            Self::Typesense(c) => c.restore(input, restore),
            Self::Algolia(c) => c.restore(input, restore),
            Self::Etcd(c) => c.restore(input, restore),
            Self::Consul(c) => c.restore(&raft::CONSUL, input, restore),
            Self::Vault(c) => c.restore(&raft::VAULT, input, restore),
            Self::Rabbitmq(c) => c.restore(input, restore),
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
            Self::Clickhouse(c) => c.test(),
            Self::Elasticsearch(c) => c.test(),
            Self::Typesense(c) => c.test(),
            Self::Algolia(c) => c.test(),
            Self::Etcd(c) => c.test(),
            Self::Consul(c) => c.test(&raft::CONSUL),
            Self::Vault(c) => c.test(&raft::VAULT),
            Self::Rabbitmq(c) => c.test(),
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
        // Settings besides the address, such as certificates, stay the same.
        macro_rules! old {
            ($kind:ident) => {
                match configured {
                    Some(Self::$kind(c)) => Some(c),
                    _ => None,
                }
            };
        }
        let source = match kind {
            "postgres" => Self::Postgres(postgres::Config::at(to, old!(Postgres))),
            "mysql" => Self::Mysql(mysql::Config::at(to, old!(Mysql))),
            "mongodb" => Self::Mongodb(mongodb::Config::at(to)),
            "redis" => Self::Redis(redis::Config::at(to)),
            "sqlite" => Self::Sqlite(sqlite::Config { path: to.into() }),
            "clickhouse" => Self::Clickhouse(clickhouse::Config::at(to, old!(Clickhouse))),
            "elasticsearch" => {
                Self::Elasticsearch(elasticsearch::Config::at(to, old!(Elasticsearch)))
            }
            "typesense" => Self::Typesense(typesense::Config::at(to, old!(Typesense))),
            "algolia" => bail!(
                "Algolia has no --to. To restore into another application, change app_id in the \
                 configuration"
            ),
            "consul" => Self::Consul(raft::Config::at(to, old!(Consul))),
            "vault" => Self::Vault(raft::Config::at(to, old!(Vault))),
            "rabbitmq" => Self::Rabbitmq(rabbitmq::Config::at(to, old!(Rabbitmq))),
            "files" => Self::Files(files::Config::at(to)),
            // A bucket from `storage`, or a folder.
            "s3" => match storage.get(to) {
                Some(Destination::S3(c)) => Self::S3(Box::new(storage::s3::Config {
                    keep: None,
                    object_lock_days: None,
                    storage_class: None,
                    ..c.clone()
                })),
                Some(_) => bail!("the storage `{to}` is not S3"),
                None if to.contains('/') || to == "." => Self::Files(files::Config::at(to)),
                None => bail!(
                    "there is no storage `{to}`. For a folder, write it with a slash, such as \
                     ./{to}"
                ),
            },
            "command" | "etcd" => bail!("this kind has no --to. Use `pulih download` instead"),
            other => bail!("this version of Pulih does not know the kind `{other}`"),
        };
        source.check().context("--to")?;
        Ok(source)
    }
}

/// Patterns of what to leave out. `*.log` means at any depth, and a pattern with a slash means
/// exactly that.
pub fn exclusions(patterns: &[String]) -> Result<globset::GlobSet> {
    let mut set = globset::GlobSetBuilder::new();
    for pattern in patterns {
        let full = if pattern.contains('/') {
            pattern.clone()
        } else {
            format!("**/{pattern}")
        };
        set.add(
            globset::GlobBuilder::new(&full)
                .literal_separator(true)
                .build()
                .with_context(|| format!("exclude: `{pattern}` is not a valid pattern"))?,
        );
    }
    Ok(set.build()?)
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

    #[test]
    fn connections_in_the_open() {
        let exposed = |text: &str| {
            let source: Source = serde_yaml_ng::from_str(text).unwrap();
            source.check().unwrap();
            source.exposed().is_some()
        };
        for bad in [
            "{type: postgres, url: 'postgres://db.example.com/x'}",
            "{type: postgres, url: 'postgres://db.example.com/x?sslmode=prefer'}",
            "{type: mysql, url: 'mysql://8.8.8.8/x'}",
            "{type: redis, url: 'redis://cache.example.com'}",
            "{type: mongodb, url: 'mongodb://a,m.example.com/x'}",
        ] {
            assert!(exposed(bad), "{bad}");
        }
        for good in [
            "{type: postgres, url: 'postgres://db/x'}",
            "{type: postgres, url: 'postgres://10.0.0.1/x'}",
            "{type: postgres, url: 'postgres://db.example.com/x?sslmode=verify-full'}",
            "{type: mysql, url: 'mysql://db.example.com/x?ssl-mode=VERIFY_IDENTITY'}",
            "{type: redis, url: 'rediss://cache.example.com'}",
            "{type: mongodb, url: 'mongodb+srv://m.example.com/x'}",
            "{type: mongodb, url: 'mongodb://m.example.com/x?tls=true'}",
        ] {
            assert!(!exposed(good), "{good}");
        }
    }
}
