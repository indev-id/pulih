//! A bucket. Its objects become a tar archive, where the details of each object are in its
//! extended header.

use super::{Restore, Work};
use crate::storage::s3::{Config, Header, KEPT_HEADERS, Object, S3};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use globset::GlobSet;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::thread;
use tar::{Archive, Builder};

/// Up to this size, several objects are moved at the same time.
const SMALL: u64 = 1 << 20;
const TOGETHER: usize = 16;

const KEY: &str = "PULIH.key";
const HEADERS: &str = "PULIH.headers";

type Reader = Box<dyn Read + Send>;

struct Loaded {
    key: String,
    size: u64,
    headers: BTreeMap<String, String>,
    data: Reader,
}

/// `None` when the object was deleted in the meantime.
fn load(s3: &S3, object: &Object) -> Result<Option<Loaded>> {
    let work = || -> Result<Option<Loaded>> {
        let Some(response) = s3.get(&object.key, 0)? else {
            return Ok(None);
        };
        let headers = response
            .headers()
            .iter()
            .filter(|(name, _)| {
                KEPT_HEADERS.contains(&name.as_str()) || name.as_str().starts_with("x-amz-meta-")
            })
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_string())))
            .collect();
        // The object may have changed since it was listed.
        let size = response.body().content_length().unwrap_or(object.size);
        let mut data: Reader = Box::new(response.into_body().into_reader());
        if size <= SMALL {
            let mut bytes = Vec::new();
            data.take(size).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != size {
                bail!("the download was cut off");
            }
            data = Box::new(io::Cursor::new(bytes));
        }
        Ok(Some(Loaded {
            key: object.key.clone(),
            size,
            headers,
            data,
        }))
    };
    crate::storage::s3::retry(3, work).with_context(|| format!("cannot read {}", object.key))
}

/// Keys can be almost anything, but not every key can be a path.
fn is_path(key: &str) -> bool {
    !key.contains('\0') && key.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn append(tar: &mut Builder<&mut dyn Write>, mut object: Loaded, number: u64) -> Result<()> {
    let headers = serde_json::to_string(&object.headers)?;
    let mut extra = vec![(HEADERS, headers.as_bytes())];
    let path = if is_path(&object.key) {
        object.key.clone()
    } else {
        extra.push((KEY, object.key.as_bytes()));
        format!(".pulih-unusual-keys/{number}")
    };
    if path.len() > 100 {
        extra.push(("path", path.as_bytes()));
    }
    tar.append_pax_extensions(extra)?;
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(object.size);
    let short = if path.len() > 100 {
        format!(".pulih-long-keys/{number}")
    } else {
        path.clone()
    };
    header.set_path(&short)?;
    header.set_cksum();
    let mut counted = (&mut object.data).take(object.size);
    tar.append(&header, &mut counted)?;
    if counted.limit() > 0 {
        bail!("the download of {} was cut off", object.key);
    }
    Ok(())
}

/// Which objects are saved.
struct Selection {
    prefixes: Vec<String>,
    exclude: GlobSet,
    since: Option<DateTime<Utc>>,
}

impl Selection {
    fn new(config: &Config) -> Result<Self> {
        let mut prefixes = if config.prefixes.is_empty() {
            vec![config.prefix.clone()]
        } else {
            config.prefixes.clone()
        };
        // One inside another would be saved twice.
        prefixes.sort();
        let mut kept: Vec<String> = Vec::new();
        for prefix in prefixes {
            if !kept.iter().any(|k| prefix.starts_with(k.as_str())) {
                kept.push(prefix);
            }
        }
        let since = match &config.newer_than {
            Some(time) => {
                let time = TimeDelta::from_std(crate::text::duration(time)?)?;
                Some(Utc::now() - time)
            }
            None => None,
        };
        Ok(Self {
            prefixes: kept,
            exclude: super::exclusions(&config.exclude)?,
            since,
        })
    }

    /// `None` for the whole bucket.
    fn describe(&self) -> Option<String> {
        (self.prefixes != [""]).then(|| self.prefixes.join(", "))
    }

    fn wanted(&self, object: &Object) -> bool {
        let recent = |since| object.modified.is_none_or(|m| m >= since);
        !self.exclude.is_match(&object.key) && self.since.is_none_or(recent)
    }
}

pub fn dump(config: &Config, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
    let s3 = S3::new(config)?;
    let selection = Selection::new(config)?;
    let mut tar = Builder::new(out);
    let (mut vanished, mut number, mut found) = (0, 0, 0);
    for prefix in &selection.prefixes {
        s3.list(prefix, |page| {
            found += page.len();
            let (small, big): (Vec<Object>, Vec<Object>) = page
                .into_iter()
                .filter(|o| selection.wanted(o))
                .partition(|o| o.size <= SMALL);
            for group in small.chunks(TOGETHER).chain(big.chunks(1)) {
                work.deadline.check()?;
                let loaded: Vec<Result<Option<Loaded>>> = thread::scope(|scope| {
                    let tasks: Vec<_> = group
                        .iter()
                        .map(|object| scope.spawn(|| load(&s3, object)))
                        .collect();
                    tasks
                        .into_iter()
                        .map(|t| t.join().unwrap_or_else(|_| bail!("a download failed")))
                        .collect()
                });
                for object in loaded {
                    match object? {
                        Some(object) => {
                            number += 1;
                            append(&mut tar, object, number)?;
                        }
                        None => vanished += 1,
                    }
                }
            }
            Ok(())
        })?;
    }
    tar.finish()?;
    let mut warnings = Vec::new();
    if vanished > 0 {
        warnings.push(format!(
            "{vanished} objects were deleted while the bucket was read"
        ));
    }
    // A typo in a prefix or pattern would otherwise give an empty backup every time. With
    // newer_than alone, a quiet day is normal.
    if found == 0 {
        warnings.push(match selection.describe() {
            None => format!("the bucket {} is empty", s3.name()),
            Some(prefixes) => format!("the bucket {} has nothing under {prefixes}", s3.name()),
        });
    } else if number == 0 && vanished == 0 && config.newer_than.is_none() {
        warnings.push("exclude leaves out every object, so nothing was saved".into());
    }
    Ok(warnings)
}

/// Reads the original key and details of an entry.
fn details<R: Read>(entry: &mut tar::Entry<R>) -> Result<(String, Vec<Header>)> {
    let mut key = String::from_utf8(entry.path_bytes().into_owned())?;
    let mut headers = Vec::new();
    if let Some(extensions) = entry.pax_extensions()? {
        for extension in extensions {
            let extension = extension?;
            match extension.key()? {
                KEY => key = extension.value()?.to_string(),
                HEADERS => {
                    let map: BTreeMap<String, String> = serde_json::from_str(extension.value()?)?;
                    headers = map.into_iter().collect();
                }
                _ => {}
            }
        }
    }
    Ok((key, headers))
}

pub fn restore(config: &Config, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
    let s3 = S3::new(config)?;
    if !restore.overwrite {
        for prefix in Selection::new(config)?.prefixes {
            s3.list(&prefix, |page| {
                if page.is_empty() {
                    return Ok(());
                }
                bail!(
                    "the bucket {} already has objects there, and nothing was changed. Use \
                     --overwrite to replace the ones that are in the backup",
                    s3.name()
                )
            })?;
        }
    }
    let mut archive = Archive::new(input);
    let mut waiting: Vec<(String, Vec<Header>, Vec<u8>)> = Vec::new();
    let send = |group: &mut Vec<(String, Vec<Header>, Vec<u8>)>| -> Result<()> {
        thread::scope(|scope| {
            let tasks: Vec<_> = group
                .iter()
                .map(|(key, headers, data)| {
                    let upload = || s3.upload(key, &mut &data[..], data.len() as u64, headers);
                    scope.spawn(move || upload().with_context(|| format!("cannot write {key}")))
                })
                .collect();
            tasks
                .into_iter()
                .try_for_each(|t| t.join().unwrap_or_else(|_| bail!("an upload failed")))
        })?;
        group.clear();
        Ok(())
    };
    for entry in archive.entries()? {
        restore.work.deadline.check()?;
        let mut entry = entry.context("the archive is damaged")?;
        let (key, headers) = details(&mut entry)?;
        let size = entry.size();
        if size > SMALL {
            s3.upload(&key, &mut entry, size, &headers)
                .with_context(|| format!("cannot write {key}"))?;
            continue;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        waiting.push((key, headers, data));
        if waiting.len() == TOGETHER {
            send(&mut waiting)?;
        }
    }
    send(&mut waiting)?;
    Ok(Vec::new())
}

pub fn test(config: &Config) -> Result<String> {
    let s3 = S3::new(config)?;
    let mut answer = String::new();
    // One page is enough to see that it works, so it stops there.
    let selection = Selection::new(config)?;
    let first = selection.prefixes.first().map_or("", String::as_str);
    let result = s3.list(first, |page| {
        answer = match page.len() {
            1000.. => "1000 or more objects".into(),
            n => format!("{n} objects"),
        };
        bail!("enough")
    });
    match result {
        Err(e) if answer.is_empty() => Err(e),
        _ => Ok(answer),
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn selections() {
        let config: Config = serde_yaml_ng::from_str(
            "{bucket: b, prefixes: [a/, a/b/, c/], exclude: ['*.tmp', 'c/cache/**'], newer_than: 7d}",
        )
        .unwrap();
        config.check().unwrap();
        let selection = Selection::new(&config).unwrap();
        assert_eq!(selection.prefixes, ["a/", "c/"]);
        let object = |key: &str, days: Option<i64>| Object {
            key: key.into(),
            size: 1,
            modified: days.map(|d| Utc::now() - TimeDelta::days(d)),
        };
        assert!(selection.wanted(&object("a/x.jpg", Some(1))));
        assert!(selection.wanted(&object("a/x.jpg", None)));
        assert!(!selection.wanted(&object("a/x.jpg", Some(8))));
        assert!(!selection.wanted(&object("a/deep/x.tmp", Some(1))));
        assert!(!selection.wanted(&object("x.tmp", Some(1))));
        assert!(!selection.wanted(&object("c/cache/1/2", Some(1))));
        assert!(selection.wanted(&object("a/cache/1", Some(1))));
        assert_eq!(selection.describe().unwrap(), "a/, c/");

        // Stored inside what it saves.
        let storage: Config = serde_yaml_ng::from_str("{bucket: b, prefix: backups}").unwrap();
        let overlaps = |source: &str| {
            let source: Config = serde_yaml_ng::from_str(source).unwrap();
            crate::storage::s3::overlaps(&source, &storage)
        };
        assert!(overlaps("{bucket: b}"));
        assert!(overlaps("{bucket: b, prefix: back}"));
        assert!(overlaps("{bucket: b, prefixes: [photos/, backups/]}"));
        assert!(overlaps("{bucket: b, prefixes: [backups/old/]}"));
        assert!(!overlaps("{bucket: b, prefixes: [photos/, backupsx/]}"));
        assert!(!overlaps("{bucket: other}"));

        let both: Config =
            serde_yaml_ng::from_str("{bucket: b, prefix: x/, prefixes: [y/]}").unwrap();
        assert!(both.check().is_err());
    }

    #[test]
    fn every_key_survives() {
        let long = format!("{}/ü", "k".repeat(300));
        let keys = [
            "a/b.txt",
            "folder/",
            "/start",
            "a//b",
            "../up",
            ".",
            &long,
            "with space",
        ];
        let mut data = Vec::new();
        {
            let mut tar = Builder::new(&mut data as &mut dyn Write);
            for (i, key) in keys.iter().enumerate() {
                let object = Loaded {
                    key: (*key).into(),
                    size: 2,
                    headers: [("content-type".into(), "text/x".into())].into(),
                    data: Box::new(&b"hi"[..]),
                };
                append(&mut tar, object, i as u64).unwrap();
            }
            tar.finish().unwrap();
        }
        let mut archive = Archive::new(&data[..]);
        let mut found = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let (key, headers) = details(&mut entry).unwrap();
            assert_eq!(
                headers,
                [("content-type".to_string(), "text/x".to_string())]
            );
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            assert_eq!(text, "hi");
            found.push(key);
        }
        assert_eq!(found, keys);
    }
}
