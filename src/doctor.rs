//! `pulih check`: tries everything that a backup needs, without making one.

use crate::catalog;
use crate::config::Config;
use crate::crypt::{self, Keys, Sealer};
use crate::source::{Source, Work};
use crate::state::{State, private_folder};
use crate::stop::Deadline;
use crate::storage::{Destination, Storage};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Good,
    Warning,
    Bad,
}

pub struct Finding {
    pub level: Level,
    pub subject: String,
    pub text: String,
}

/// Calls `show` with each result as soon as it is there.
pub fn run(config: &Config, path: &Path, keys: &Keys, show: &mut dyn FnMut(&Finding)) -> bool {
    let mut good = true;
    let mut add = |subject: &str, result: Result<String>| {
        let (level, text) = match result {
            Ok(text) => (Level::Good, text),
            Err(e) => (Level::Bad, format!("{e:#}")),
        };
        good &= level != Level::Bad;
        show(&Finding {
            level,
            subject: subject.into(),
            text,
        });
    };
    add(
        "history",
        State::open(&config.data_dir).map(|_| config.data_dir.display().to_string()),
    );
    add("encryption", encryption(config, keys));
    for (name, destination) in &config.storage {
        let result = destination
            .open()
            .and_then(|storage| storage_works(config, destination, storage.as_ref()));
        add(&format!("storage {name}"), result);
    }
    for (name, backup) in &config.backups {
        let test = || -> Result<String> {
            let folder = config.work_dir();
            private_folder(&folder)?;
            let work = Work {
                deadline: Deadline::after(Duration::from_secs(60)),
                folder: &folder,
            };
            backup.source.test(&work)
        };
        add(&format!("backup {name}"), test());
    }
    for text in warnings(config, path) {
        show(&Finding {
            level: Level::Warning,
            subject: "note".into(),
            text,
        });
    }
    good
}

/// Encrypts something and opens it again. A key pair that does not fit would otherwise only be
/// noticed on the day of the restore.
fn encryption(config: &Config, keys: &Keys) -> Result<String> {
    let recipients = config.encryption.recipients()?;
    if recipients.is_empty() {
        return Ok("is switched off. Everybody who gets a backup can read it".into());
    }
    if keys.is_empty() {
        return Ok(
            "on. The private key is not on this server, so keep it safe: restoring needs it".into(),
        );
    }
    let mut sealer = Sealer::new(Vec::new(), &recipients, 1)?;
    sealer.write_all(b"pulih")?;
    let (sealed, _) = sealer.finish()?;
    let mut text = String::new();
    crypt::open(&sealed[..], keys, true)
        .context("the private key does not fit the public key")?
        .read_to_string(&mut text)?;
    Ok("on, and the private key fits. Keep a copy of it away from this computer".into())
}

/// Writes, reads and deletes a small file.
fn storage_works(
    config: &Config,
    destination: &Destination,
    storage: &dyn Storage,
) -> Result<String> {
    if matches!(destination, Destination::S3(c) if c.object_lock_days.is_some()) {
        storage.folders()?;
        return Ok("can be read. Not written to, because object lock would keep the test".into());
    }
    let folder = config.work_dir();
    private_folder(&folder)?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(b"pulih")?;
    let key = catalog::new_id("pulih-check", Utc::now());
    storage.put(&key, file.path()).context("cannot write")?;
    let read = || -> Result<()> {
        let mut text = String::new();
        storage.read(&key, 0)?.read_to_string(&mut text)?;
        if text != "pulih" {
            bail!("the file came back with other content");
        }
        Ok(())
    };
    let result = read().context("cannot read");
    storage
        .delete(&key)
        .context("cannot delete, so old backups would stay forever")?;
    result?;
    Ok(format!("works, {}", storage.describe("")))
}

/// A disk that is too full is better noticed now than at night.
fn space(config: &Config) -> Option<String> {
    let state = State::open(&config.data_dir).ok()?;
    let largest = config
        .backups
        .keys()
        .filter_map(|name| state.last_good(name).ok()?)
        .map(|run| run.size)
        .max()?;
    let folder = config.work_dir();
    let disk = rustix::fs::statvfs(&folder).ok()?;
    let free = disk.f_bavail.saturating_mul(disk.f_frsize);
    (free < largest + largest / 4).then(|| {
        format!(
            "only {} are free in {}, and the largest backup needs {}. Set `work_dir` to a bigger \
             disk",
            crate::text::size(free),
            folder.display(),
            crate::text::size(largest)
        )
    })
}

fn warnings(config: &Config, path: &Path) -> Vec<String> {
    let mut all = Vec::new();
    let open =
        |path: &Path, mask| fs::metadata(path).is_ok_and(|m| m.permissions().mode() & mask != 0);
    if let Some(key) = &config.encryption.key_file
        && open(key, 0o004)
    {
        all.push(format!(
            "every user here can read the private key; run chmod 600 {}",
            key.display()
        ));
    }
    if open(path, 0o002) {
        all.push(format!("every user here can change {}", path.display()));
    }
    // The files that docker compose and the systemd service read secrets from.
    let folder = path.parent().unwrap_or(Path::new(""));
    for name in [".env", "pulih.env"] {
        let secrets = folder.join(name);
        if open(&secrets, 0o004) {
            all.push(format!(
                "every user here can read the secrets in {}; run chmod 600 {}",
                secrets.display(),
                secrets.display()
            ));
        }
    }
    // Several places can share one file.
    let logins: BTreeSet<&Path> = config
        .storage
        .values()
        .filter_map(|destination| match destination {
            Destination::Rclone(c) => c.config_file.as_deref(),
            _ => None,
        })
        .collect();
    for file in logins {
        if open(file, 0o004) {
            all.push(format!(
                "every user here can read the logins in {}; run chmod 600 {}",
                file.display(),
                file.display()
            ));
        }
    }
    all.extend(space(config));
    let mut only_here = Vec::new();
    for (name, backup) in &config.backups {
        let places = config.destinations(backup);
        if places
            .iter()
            .all(|p| matches!(config.storage[*p], Destination::Local(_)))
        {
            only_here.push(name.as_str());
        }
        if let Some(text) = backup.source.exposed() {
            all.push(format!("{name}: {text}"));
        }
        if let Source::Files(source) = &backup.source {
            for place in &places {
                if let Destination::Local(target) = &config.storage[*place]
                    && source.contains(&target.path)
                {
                    all.push(format!(
                        "{name} saves the folder of the storage {place}, so every backup has all \
                         older ones. Add it to `exclude`"
                    ));
                }
            }
        }
        if let Source::S3(source) = &backup.source {
            if let Some(time) = &source.newer_than {
                all.push(format!(
                    "{name} saves only objects changed in the last {time}. Older ones are in no \
                     backup of it"
                ));
            }
            for place in places {
                if let Destination::S3(target) = &config.storage[place]
                    && crate::storage::s3::overlaps(source, target)
                {
                    all.push(format!(
                        "{name} is stored inside the bucket it saves, so every backup has all older ones"
                    ));
                }
            }
        }
    }
    if !only_here.is_empty() {
        all.push(format!(
            "only stored in folders here, and lost together with this computer: {}",
            only_here.join(", ")
        ));
    }
    if config.notifications.is_empty() {
        all.push("there are no notifications, so nobody hears about a failure".into());
    }
    all
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn secrets_others_can_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pulih.yaml");
        let text = "storage: {disk: {type: local, path: b}}\nbackups: {}\n";
        fs::write(&path, text).unwrap();
        let config = Config::parse(text, dir.path()).unwrap();
        let env = dir.path().join(".env");
        fs::write(&env, "PW=x").unwrap();
        fs::set_permissions(&env, fs::Permissions::from_mode(0o644)).unwrap();
        let all = warnings(&config, &path).join("\n");
        assert!(
            all.contains("can read the secrets in") && all.contains(".env"),
            "{all}"
        );
        fs::set_permissions(&env, fs::Permissions::from_mode(0o600)).unwrap();
        let all = warnings(&config, &path).join("\n");
        assert!(!all.contains("secrets"), "{all}");

        let text = "storage: {a: {type: rclone, remote: 'g:a', config_file: r.conf}, \
                    b: {type: rclone, remote: 'g:b', config_file: r.conf}}\nbackups: {}\n";
        let config = Config::parse(text, dir.path()).unwrap();
        let logins = dir.path().join("r.conf");
        fs::write(&logins, "[g]").unwrap();
        for (mode, count) in [(0o644, 1), (0o600, 0)] {
            fs::set_permissions(&logins, fs::Permissions::from_mode(mode)).unwrap();
            let all = warnings(&config, &path).join("\n");
            assert_eq!(all.matches("the logins in").count(), count, "{all}");
        }
    }
}
