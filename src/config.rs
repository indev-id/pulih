//! The configuration file, `pulih.yaml`.

use crate::crypt;
use crate::notify::Channel;
use crate::retention::Keep;
use crate::source::Source;
use crate::storage::Destination;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use serde_yaml_ng::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SYSTEM_CONFIG: &str = "/etc/pulih/pulih.yaml";
/// Every night at two.
const DEFAULT_SCHEDULE: &str = "0 2 * * *";
/// Every evening at six, after a working day.
const DEFAULT_REPORT: &str = "0 18 * * *";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Name of this server in notifications.
    pub server: String,
    /// History and locks. No backups are kept here.
    pub data_dir: PathBuf,
    /// Where a backup waits, already encrypted, until it is uploaded.
    pub work_dir: Option<PathBuf>,
    /// Time zone of schedules, and of what counts as one day.
    pub timezone: String,
    pub encryption: Encryption,
    pub storage: BTreeMap<String, Destination>,
    pub defaults: Defaults,
    pub backups: BTreeMap<String, Backup>,
    pub notifications: Vec<Channel>,
    /// How many backups may run at the same time.
    pub parallel: usize,
    /// When to download the newest backups again and check them.
    pub verify_schedule: Option<String>,
    /// Requested every minute while `pulih watch` works, so an uptime service sees when it stops.
    pub ping_url: Option<String>,
    /// When the daily report goes to the channels that have `report` in `on`.
    pub report_schedule: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: hostname(),
            data_dir: std::env::var_os("PULIH_DATA_DIR")
                .map_or_else(|| PathBuf::from(".pulih"), PathBuf::from),
            work_dir: None,
            timezone: "UTC".into(),
            encryption: Encryption::default(),
            storage: BTreeMap::new(),
            defaults: Defaults::default(),
            backups: BTreeMap::new(),
            notifications: Vec::new(),
            parallel: 1,
            verify_schedule: None,
            ping_url: None,
            report_schedule: DEFAULT_REPORT.into(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Encryption {
    /// Only for data that may be public.
    pub enabled: bool,
    /// Public keys. Each matching private key can open the backups.
    pub recipients: Vec<String>,
    pub recipients_file: Option<PathBuf>,
    /// The private key, needed to restore and to verify. Not needed to make backups.
    pub key_file: Option<PathBuf>,
    pub key: Option<String>,
}

impl Default for Encryption {
    fn default() -> Self {
        Self {
            enabled: true,
            recipients: Vec::new(),
            recipients_file: None,
            key_file: None,
            key: None,
        }
    }
}

impl Encryption {
    /// The keys to encrypt for. Empty only when encryption was switched off.
    pub fn recipients(&self) -> Result<Vec<Box<dyn age::Recipient + Send>>> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        let mut text = self.recipients.join("\n");
        if let Some(path) = &self.recipients_file {
            let file = std::fs::read_to_string(path)
                .with_context(|| format!("cannot read the public key {}", path.display()))?;
            text = format!("{text}\n{file}");
        }
        let all = crypt::recipients(&text).context("encryption")?;
        if all.is_empty() {
            bail!(
                "there is no public key to encrypt with. Create one with `pulih keygen`, and set \
                 `encryption.recipients_file`"
            );
        }
        Ok(all)
    }
}

/// Used by every backup that does not say otherwise.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Defaults {
    pub schedule: String,
    /// Names from `storage`. All of them, unless given.
    pub to: Vec<String>,
    pub keep: Keep,
    /// A backup that takes longer is stopped.
    pub timeout: String,
    /// How often a failed backup or upload is tried again.
    pub retries: u32,
    /// 1 (fast) to 19 (small).
    pub compression: i32,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            schedule: DEFAULT_SCHEDULE.into(),
            to: Vec::new(),
            keep: Keep::default(),
            timeout: "6h".into(),
            retries: 2,
            compression: 3,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    pub source: Source,
    /// What this belongs to, such as a project, customer or team.
    pub group: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// A cron expression, or `manual`.
    pub schedule: Option<String>,
    pub to: Option<Vec<String>>,
    pub keep: Option<Keep>,
    pub timeout: Option<String>,
    #[serde(default)]
    pub retries: Option<u32>,
    #[serde(default)]
    pub compression: Option<i32>,
    /// Runs first. The backup only starts when it succeeds.
    pub before: Option<Vec<String>>,
    /// Runs afterwards, also when the backup failed.
    pub after: Option<Vec<String>>,
    /// Shown in its notifications, such as who to ask or where the runbook is.
    pub note: Option<String>,
}

/// A cron expression with its time zone.
pub struct Schedule {
    cron: croner::Cron,
    zone: Tz,
}

impl Schedule {
    fn parse(text: &str, zone: Tz) -> Result<Self> {
        let cron = croner::parser::CronParser::builder()
            .seconds(croner::parser::Seconds::Disallowed)
            .build()
            .parse(text)
            .map_err(|e| anyhow::anyhow!("`{text}` is not a schedule such as `0 2 * * *`: {e}"))?;
        Ok(Self { cron, zone })
    }

    pub fn next(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.cron
            .find_next_occurrence(&after.with_timezone(&self.zone), false)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    }
}

impl Config {
    /// Finds and reads the file: the given one, `pulih.yaml` here, or the one of the system.
    pub fn load(explicit: Option<&Path>) -> Result<(Self, PathBuf)> {
        let path = match explicit {
            Some(path) => path.to_path_buf(),
            None => [Path::new("pulih.yaml"), Path::new(SYSTEM_CONFIG)]
                .into_iter()
                .find(|p| p.exists())
                .context(
                    "there is no pulih.yaml here or in /etc/pulih. Create one with `pulih init`",
                )?
                .to_path_buf(),
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let folder = path.parent().unwrap_or(Path::new("")).to_path_buf();
        let config = Self::parse(&text, &folder).with_context(|| path.display().to_string())?;
        Ok((config, path))
    }

    /// Relative paths in the file start at `folder`.
    pub fn parse(text: &str, folder: &Path) -> Result<Self> {
        let credentials = std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from);
        Self::parse_with(text, folder, &|name| {
            secret(
                name,
                &|name| std::env::var(name).ok(),
                credentials.as_deref(),
            )
        })
    }

    pub fn parse_with(
        text: &str,
        folder: &Path,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let mut value: Value = serde_yaml_ng::from_str(text)?;
        let mut missing = Vec::new();
        expand(&mut value, env, &mut missing)?;
        if !missing.is_empty() {
            missing.sort();
            missing.dedup();
            bail!(
                "these environment variables are not set, and are no systemd credentials: {}",
                missing.join(", ")
            );
        }
        if value.is_null() {
            bail!("the file is empty");
        }
        let mut config: Self = serde_yaml_ng::from_value(value)?;
        config.resolve_paths(folder);
        config.check()?;
        Ok(config)
    }

    fn resolve_paths(&mut self, folder: &Path) {
        let fix = |path: &mut PathBuf| *path = folder.join(&*path);
        fix(&mut self.data_dir);
        self.work_dir.iter_mut().for_each(fix);
        self.encryption.recipients_file.iter_mut().for_each(fix);
        self.encryption.key_file.iter_mut().for_each(fix);
        for destination in self.storage.values_mut() {
            destination.paths().into_iter().for_each(fix);
        }
        for backup in self.backups.values_mut() {
            backup.source.paths().into_iter().for_each(fix);
        }
    }

    fn check(&self) -> Result<()> {
        self.zone()?;
        if self.parallel == 0 {
            bail!("parallel must be at least 1");
        }
        if let Some(schedule) = &self.verify_schedule {
            Schedule::parse(schedule, self.zone()?).context("verify_schedule")?;
        }
        if let Some(url) = &self.ping_url {
            crate::http::check_url(url).context("ping_url")?;
        }
        Schedule::parse(&self.report_schedule, self.zone()?).context("report_schedule")?;
        for (name, destination) in &self.storage {
            check_name(name)
                .and_then(|()| destination.check())
                .with_context(|| format!("storage.{name}"))?;
        }
        self.check_destinations(&self.defaults.to)
            .context("defaults.to")?;
        for (name, backup) in &self.backups {
            self.check_backup(name, backup)
                .with_context(|| format!("backups.{name}"))?;
        }
        for (i, channel) in self.notifications.iter().enumerate() {
            channel
                .check(self)
                .with_context(|| format!("notifications[{i}]"))?;
        }
        Ok(())
    }

    fn check_backup(&self, name: &str, backup: &Backup) -> Result<()> {
        check_name(name)?;
        backup.source.check().context("source")?;
        self.schedule(backup)?;
        self.timeout(backup).context("timeout")?;
        if !(1..=19).contains(&self.compression(backup)) {
            bail!("compression must be between 1 and 19");
        }
        if let Some(to) = &backup.to {
            if to.is_empty() {
                bail!("`to` is empty, so the backup would be stored nowhere");
            }
            self.check_destinations(to)?;
        }
        if self.storage.is_empty() {
            bail!("there is no `storage` to put it in");
        }
        for (label, hook) in [("before", &backup.before), ("after", &backup.after)] {
            if hook.as_ref().is_some_and(Vec::is_empty) {
                bail!("{label} is empty; write for example [\"sh\", \"-c\", \"...\"]");
            }
        }
        Ok(())
    }

    fn check_destinations(&self, names: &[String]) -> Result<()> {
        for name in names {
            if !self.storage.contains_key(name) {
                let known: Vec<&str> = self.storage.keys().map(String::as_str).collect();
                bail!(
                    "there is no storage `{name}`; known are: {}",
                    known.join(", ")
                );
            }
        }
        Ok(())
    }

    pub fn zone(&self) -> Result<Tz> {
        self.timezone.parse().ok().with_context(|| {
            format!(
                "`{}` is not a time zone such as Asia/Jakarta",
                self.timezone
            )
        })
    }

    pub fn work_dir(&self) -> PathBuf {
        self.work_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("work"))
    }

    pub fn backup(&self, name: &str) -> Result<&Backup> {
        self.backups.get(name).with_context(|| {
            let known: Vec<&str> = self.backups.keys().map(String::as_str).collect();
            format!(
                "there is no backup `{name}`; known are: {}",
                known.join(", ")
            )
        })
    }

    /// `None` means it only runs by hand.
    pub fn schedule(&self, backup: &Backup) -> Result<Option<Schedule>> {
        match backup
            .schedule
            .as_ref()
            .unwrap_or(&self.defaults.schedule)
            .as_str()
        {
            "manual" => Ok(None),
            text => Schedule::parse(text, self.zone()?).map(Some),
        }
    }

    pub fn report_schedule(&self) -> Result<Schedule> {
        Schedule::parse(&self.report_schedule, self.zone()?)
    }

    pub fn verify_schedule(&self) -> Result<Option<Schedule>> {
        let zone = self.zone()?;
        self.verify_schedule
            .as_ref()
            .map(|s| Schedule::parse(s, zone))
            .transpose()
    }

    pub fn destinations<'a>(&'a self, backup: &'a Backup) -> Vec<&'a str> {
        let names = backup.to.as_ref().unwrap_or(&self.defaults.to);
        if names.is_empty() {
            self.storage.keys().map(String::as_str).collect()
        } else {
            names.iter().map(String::as_str).collect()
        }
    }

    /// The rule of the backup wins, then the one of the storage, then the default.
    pub fn keep(&self, backup: &Backup, storage: &str) -> Keep {
        let of_storage = self.storage.get(storage).and_then(Destination::keep);
        backup
            .keep
            .as_ref()
            .or(of_storage)
            .unwrap_or(&self.defaults.keep)
            .clone()
    }

    pub fn timeout(&self, backup: &Backup) -> Result<Duration> {
        crate::text::duration(backup.timeout.as_ref().unwrap_or(&self.defaults.timeout))
    }

    pub fn retries(&self, backup: &Backup) -> u32 {
        backup.retries.unwrap_or(self.defaults.retries)
    }

    pub fn compression(&self, backup: &Backup) -> i32 {
        backup.compression.unwrap_or(self.defaults.compression)
    }
}

/// Names become folders and file names, so only harmless characters are allowed.
pub fn check_name(name: &str) -> Result<()> {
    let valid = name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !valid {
        bail!("the name may only have a-z, 0-9, - and _, and at most 63 of them");
    }
    Ok(())
}

pub fn hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// A `${NAME}`: from the environment, or else from the credentials that systemd gives the service
/// (`LoadCredentialEncrypted=`). Those can be locked to the machine, so a copy of the file is
/// useless elsewhere.
fn secret(
    name: &str,
    env: &dyn Fn(&str) -> Option<String>,
    credentials: Option<&Path>,
) -> Option<String> {
    if let Some(value) = env(name).filter(|v| !v.is_empty()) {
        return Some(value);
    }
    // A name never leads out of the folder.
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let file = credentials?.join(name);
    if !plain {
        return None;
    }
    let content = std::fs::read_to_string(file).ok()?;
    Some(content.trim_end_matches(['\r', '\n']).to_string())
}

/// Replaces `${NAME}`, `${NAME:-default}` and `${file:/path}` in all texts. This happens after
/// parsing, so a value can never change the structure of the file.
fn expand(
    value: &mut Value,
    env: &dyn Fn(&str) -> Option<String>,
    missing: &mut Vec<String>,
) -> Result<()> {
    match value {
        Value::String(text) if text.contains("${") => *text = expand_text(text, env, missing)?,
        Value::Sequence(items) => {
            for item in items {
                expand(item, env, missing)?;
            }
        }
        Value::Mapping(map) => {
            for (_, item) in map.iter_mut() {
                expand(item, env, missing)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn expand_text(
    text: &str,
    env: &dyn Fn(&str) -> Option<String>,
    missing: &mut Vec<String>,
) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}').context("a `${` is never closed with `}`")?;
        let inner = &after[..end];
        if let Some(path) = inner.strip_prefix("file:") {
            let content = std::fs::read_to_string(path)
                .with_context(|| format!("cannot read the secret {path}"))?;
            out.push_str(content.trim_end_matches(['\r', '\n']));
        } else {
            let (name, default) = match inner.split_once(":-") {
                Some((name, default)) => (name, Some(default)),
                None => (inner, None),
            };
            // An empty value is most often a mistake, such as a secret that was not filled in.
            match env(name).filter(|v| !v.is_empty()) {
                Some(value) => out.push_str(&value),
                None => match default {
                    Some(default) => out.push_str(default),
                    None => missing.push(name.to_string()),
                },
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    const BASE: &str = "
storage:
  disk: {type: local, path: backups}
  cloud: {type: s3, bucket: b, keep: {monthly: 12}}
";

    fn parse(text: &str) -> Result<Config> {
        Config::parse_with(&format!("{BASE}{text}"), Path::new("/etc/pulih"), &|name| {
            (name == "PW").then(|| "a: {b}\"".into())
        })
    }

    fn error(text: &str) -> String {
        format!("{:#}", parse(text).err().unwrap())
    }

    #[test]
    fn defaults_and_overrides() {
        let c = parse(
            "
backups:
  a: {source: {type: files, paths: [/srv]}}
  b: {source: {type: files, paths: [/srv]}, to: [disk], schedule: manual, keep: {last: 1}}
",
        )
        .unwrap();
        let (a, b) = (c.backup("a").unwrap(), c.backup("b").unwrap());
        assert_eq!(c.destinations(a), ["cloud", "disk"]);
        assert_eq!(c.destinations(b), ["disk"]);
        assert_eq!(c.keep(a, "disk"), Keep::default());
        assert_eq!(c.keep(a, "cloud").to_string(), "12 monthly");
        assert_eq!(c.keep(b, "cloud").to_string(), "1 last");
        assert!(c.schedule(b).unwrap().is_none());
        let now = "2026-12-17T10:00:00Z".parse().unwrap();
        let next = c.schedule(a).unwrap().unwrap().next(now).unwrap();
        assert_eq!(next.to_rfc3339(), "2026-12-18T02:00:00+00:00");
        assert!(c.data_dir.starts_with("/etc/pulih"));
    }

    #[test]
    fn schedules_follow_the_time_zone() {
        let c = parse("timezone: Asia/Jakarta\nbackups: {a: {source: {type: files, paths: [/a]}}}");
        let c = c.unwrap();
        let now = "2026-12-17T10:00:00Z".parse().unwrap();
        let next = c
            .schedule(c.backup("a").unwrap())
            .unwrap()
            .unwrap()
            .next(now);
        assert_eq!(next.unwrap().to_rfc3339(), "2026-12-17T19:00:00+00:00");
    }

    #[test]
    fn secrets_cannot_change_the_structure() {
        let c = parse("server: x ${PW} ${NO:-y}").unwrap();
        assert_eq!(c.server, "x a: {b}\" y");
        let text = error("server: ${NO} ${ALSO}");
        assert!(text.contains("credentials: ALSO, NO"), "{text}");
    }

    #[test]
    fn systemd_credentials() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("DB_URL"), "postgres://x\n").unwrap();
        std::fs::write(dir.path().join("OTHER"), "no").unwrap();
        let env = |name: &str| (name == "OTHER").then(|| "from env".to_string());
        let get = |name| secret(name, &env, Some(dir.path()));
        assert_eq!(get("DB_URL").as_deref(), Some("postgres://x"));
        // The environment comes first.
        assert_eq!(get("OTHER").as_deref(), Some("from env"));
        assert_eq!(get("NONE"), None);
        assert_eq!(get("../DB_URL"), None);
        assert_eq!(secret("DB_URL", &env, None), None);
    }

    #[test]
    fn secret_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, "s3cret\n").unwrap();
        let c = parse(&format!("server: ${{file:{}}}", path.display())).unwrap();
        assert_eq!(c.server, "s3cret");
    }

    #[test]
    fn mistakes_are_explained() {
        for (text, expected) in [
            (
                "backups: {../x: {source: {type: files, paths: [/a]}}}",
                "a-z",
            ),
            (
                "backups: {a: {source: {type: files, paths: [/a]}, to: [nas]}}",
                "cloud, disk",
            ),
            (
                "backups: {a: {source: {type: files, paths: [/a]}, schedule: daily-ish}}",
                "schedule",
            ),
            (
                "backups: {a: {source: {type: files, paths: [/a]}, keep: {daily: 0}}}",
                "everything",
            ),
            (
                "backups: {a: {source: {type: files, paths: [a]}}}",
                "backups.a: source",
            ),
            ("backups: {a: {source: {type: oracle}}}", "oracle"),
            ("timezone: Jakarta", "Asia/Jakarta"),
            ("sevrer: x", "sevrer"),
            ("defaults: {to: [x]}", "defaults.to"),
        ] {
            let error = error(text);
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    #[test]
    fn encryption_cannot_be_forgotten() {
        assert!(parse("").unwrap().encryption.recipients().is_err());
        let off = parse("encryption: {enabled: false}").unwrap();
        assert!(off.encryption.recipients().unwrap().is_empty());
    }
}
