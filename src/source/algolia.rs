//! Algolia: the records of each index, with its settings, synonyms and rules. Replicas keep their
//! own settings, synonyms and rules, and get their records from their primary index again.
//!
//! A restore fills a new index and then moves it over the old one in one step, as Algolia
//! recommends. Searches keep working meanwhile, and an index whose restore fails stays as it was.

use super::lines::{self, Names};
use super::web::{self, Api, Files};
use super::{Restore, Work};
use crate::storage::s3::retry;
use anyhow::{Context, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::io::{BufReader, Read, Write};
use std::time::Duration;
use ureq::http::Method;

/// Algolia takes up to 10 MB in one request.
const BATCH: usize = 5 << 20;
const RECORDS: usize = 1000;
const LIMIT: u64 = 1 << 30;
const JSON: (&str, &str) = ("content-type", "application/json");
/// Algolia takes up to 5000 tasks that wait. Pulih waits for its own before there are more.
const WAITING: usize = 500;
/// Added to the name of the index that is filled first.
const NEW: &str = "_pulih_restore";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub app_id: String,
    /// The admin key, or one with the rights that the documentation names.
    pub api_key: String,
    /// Names or patterns such as `shop_*`. All of them, unless given.
    #[serde(default)]
    pub indices: Vec<String>,
    /// Another address, such as a proxy. Normally the one of the application.
    pub url: Option<String>,
}

/// One line of the backup, before the records.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    pulih_algolia: String,
    settings: Map<String, Value>,
    synonyms: Vec<Value>,
    rules: Vec<Value>,
}

impl Definition {
    /// The primary index of a replica.
    fn primary(&self) -> Option<&str> {
        self.settings.get("primary").and_then(Value::as_str)
    }

    fn replicas(&self) -> Vec<String> {
        let list = self.settings.get("replicas").and_then(Value::as_array);
        list.into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(replica_name)
            .collect()
    }

    /// The settings without the links between indices, which are made at the end.
    fn own_settings(&self) -> Value {
        let mut settings = self.settings.clone();
        settings.remove("primary");
        settings.remove("replicas");
        Value::Object(settings)
    }
}

/// Virtual replicas are listed as `virtual(name)`.
fn replica_name(entry: &str) -> String {
    entry
        .strip_prefix("virtual(")
        .and_then(|e| e.strip_suffix(')'))
        .unwrap_or(entry)
        .to_string()
}

fn encode(name: &str) -> String {
    utf8_percent_encode(name, NON_ALPHANUMERIC).to_string()
}

/// What the search shows besides the item itself.
fn without_highlights(mut item: Value) -> Value {
    if let Some(fields) = item.as_object_mut() {
        fields.retain(|name, _| !name.starts_with("_highlightResult"));
    }
    item
}

#[derive(Deserialize)]
struct Task {
    #[serde(rename = "taskID")]
    id: u64,
}

impl Config {
    pub fn check(&self) -> Result<()> {
        if self.app_id.is_empty() || !self.app_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("app_id is not valid: it has only letters and digits, such as ABC123XYZ");
        }
        if self.api_key.is_empty() {
            bail!("api_key is missing");
        }
        Names::new(&self.indices, "indices")?;
        web::check(&self.address())
    }

    fn address(&self) -> String {
        match &self.url {
            Some(url) => url.clone(),
            None => format!("https://{}.algolia.net", self.app_id.to_lowercase()),
        }
    }

    pub fn describe(&self) -> String {
        format!("Algolia {}", self.app_id)
    }

    fn api(&self) -> Result<Api> {
        let api = Api::new(&self.address(), &Files::default())?;
        Ok(api
            .secret_header("x-algolia-api-key", &self.api_key)
            .secret_header("x-algolia-application-id", &self.app_id))
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let api = self.api()?;
        let names = Names::new(&self.indices, "indices")?;
        let known = indices(&api)?;
        let mut chosen: BTreeSet<String> = known
            .iter()
            .filter(|name| names.wanted(name))
            .cloned()
            .collect();
        if chosen.is_empty() {
            bail!("there are no indices to save");
        }
        let mut definitions = Vec::new();
        let mut done = BTreeSet::new();
        // Replicas of the chosen ones belong to them.
        while let Some(name) = chosen.pop_first() {
            if !done.insert(name.clone()) {
                continue;
            }
            work.deadline.check()?;
            let definition =
                definition(&api, &name).with_context(|| format!("cannot read {name}"))?;
            chosen.extend(
                definition
                    .replicas()
                    .into_iter()
                    .filter(|r| known.contains(r)),
            );
            definitions.push(definition);
        }
        // Primaries first, so that their replicas find them.
        definitions.sort_by_key(|d| d.primary().is_some());
        let mut warnings = Vec::new();
        for definition in &definitions {
            let hidden = definition.settings.get("unretrievableAttributes");
            if hidden
                .and_then(Value::as_array)
                .is_some_and(|h| !h.is_empty())
            {
                warnings.push(format!(
                    "{} has unretrievableAttributes. Algolia shows them only to the admin key, so \
                     with another key they are not in the backup",
                    definition.pulih_algolia
                ));
            }
        }
        for definition in &definitions {
            writeln!(out, "{}", serde_json::to_string(definition)?)?;
        }
        for definition in definitions.iter().filter(|d| d.primary().is_none()) {
            let name = &definition.pulih_algolia;
            let count =
                records(&api, name, out, work).with_context(|| format!("cannot read {name}"))?;
            lines::end(name, count, out)?;
        }
        Ok(warnings)
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let api = self.api()?;
        let mut input = BufReader::with_capacity(1 << 17, input);
        let mut line = Vec::new();
        let mut definitions = Vec::new();
        while lines::read(&mut input, &mut line)? {
            match serde_json::from_slice::<Definition>(&line) {
                Ok(definition) => definitions.push(definition),
                Err(_) => break,
            }
        }
        if !definitions.iter().any(|d| d.primary().is_none()) {
            bail!("this is not a backup of Algolia, or it has no indices");
        }
        let known = indices(&api)?;
        let taken: Vec<&str> = definitions
            .iter()
            .map(|d| d.pulih_algolia.as_str())
            .filter(|name| known.contains(*name))
            .collect();
        if !taken.is_empty() && !restore.overwrite {
            bail!(
                "these indices are already there, and nothing was changed: {}. Use --overwrite to \
                 replace them",
                taken.join(", ")
            );
        }

        let mut warnings = Vec::new();
        // The line after the definitions is already read.
        let mut first = !line.is_empty();
        let primaries = definitions.iter().filter(|d| d.primary().is_none());
        for definition in primaries {
            let name = &definition.pulih_algolia;
            let new = format!("{name}{NEW}");
            let mut fill = || -> Result<()> {
                if known.contains(&new) {
                    let task = task(api.send(Method::DELETE, &index(&new, ""), &[], ())?)?;
                    wait_for(&api, &new, task, &restore.work)?;
                }
                let mut tasks = configure(&api, &new, definition)?;
                let mut batch = Vec::new();
                let (mut count, mut size) = (0, 0);
                loop {
                    restore.work.deadline.check()?;
                    if !std::mem::take(&mut first) && !lines::read(&mut input, &mut line)? {
                        bail!("the backup ends in the middle of {name}");
                    }
                    let end = lines::is_end(&line, name);
                    if end.is_none() {
                        let record: &RawValue = serde_json::from_slice(&line)
                            .with_context(|| format!("a record of {name} is not valid"))?;
                        size += line.len();
                        batch.push(record.get().to_string());
                        count += 1;
                    }
                    if !batch.is_empty()
                        && (batch.len() >= RECORDS || size >= BATCH || end.is_some())
                    {
                        tasks.push(retry(3, || add(&api, &new, &batch))?);
                        (batch, size) = (Vec::new(), 0);
                        if tasks.len() >= WAITING {
                            for task in tasks.drain(..) {
                                wait_for(&api, &new, task, &restore.work)?;
                            }
                        }
                    }
                    if let Some(expected) = end {
                        if expected != count {
                            bail!("{name} has {count} records in the backup instead of {expected}");
                        }
                        break;
                    }
                }
                for task in tasks {
                    wait_for(&api, &new, task, &restore.work)?;
                }
                let operation = json!({"operation": "move", "destination": name}).to_string();
                let path = index(&new, "/operation");
                let moved = task(api.send(Method::POST, &path, &[JSON], operation)?)?;
                wait_for(&api, &new, moved, &restore.work)?;
                if !definition.replicas().is_empty() {
                    let replicas = json!({"replicas": definition.settings["replicas"]});
                    let path = index(name, "/settings");
                    let linked =
                        task(api.send(Method::PUT, &path, &[JSON], replicas.to_string())?)?;
                    wait_for(&api, name, linked, &restore.work)?;
                }
                Ok(())
            };
            if let Err(error) = fill() {
                // What is left of the new index is of no use.
                let _ = api.send(Method::DELETE, &index(&new, ""), &[], ());
                return Err(error.context(format!("cannot restore {name}")));
            }
        }

        if first || lines::read(&mut input, &mut line)? {
            bail!("the backup has more after the last index");
        }

        let restored: BTreeSet<&str> = definitions
            .iter()
            .filter(|d| d.primary().is_none())
            .map(|d| d.pulih_algolia.as_str())
            .collect();
        for definition in definitions.iter().filter(|d| d.primary().is_some()) {
            let name = &definition.pulih_algolia;
            let primary = definition.primary().unwrap_or_default();
            if !restored.contains(primary) && !known.contains(name) {
                warnings.push(format!(
                    "{name} was a replica of {primary}, which is not in the backup, and is now an \
                     index of its own without records"
                ));
            }
            // The records are already back. A replica that refuses a setting should not hide that.
            let configured = configure(&api, name, definition).and_then(|tasks| {
                tasks
                    .into_iter()
                    .try_for_each(|task| wait_for(&api, name, task, &restore.work))
            });
            if let Err(error) = configured {
                warnings.push(format!(
                    "the settings, synonyms or rules of the replica {name} were not restored: {error:#}"
                ));
            }
        }
        Ok(warnings)
    }

    pub fn test(&self) -> Result<String> {
        let api = self.api()?;
        let count = indices(&api)?.len();
        // Only keys other than the admin key are listed.
        let key = format!("/1/keys/{}", encode(&self.api_key));
        if let Ok(answer) = api.get_bytes(&key, 1 << 20) {
            let answer: Value = serde_json::from_slice(&answer).unwrap_or_default();
            let rights: BTreeSet<&str> = answer["acl"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let missing: Vec<&str> = ["browse", "settings", "listIndexes"]
                .into_iter()
                .filter(|r| !rights.contains(r))
                .collect();
            if !rights.is_empty() && !missing.is_empty() {
                bail!("the API key lacks these rights: {}", missing.join(", "));
            }
        }
        Ok(format!("Algolia {}, {count} indices", self.app_id))
    }
}

fn index(name: &str, rest: &str) -> String {
    format!("/1/indexes/{}{rest}", encode(name))
}

/// The names of all indices.
fn indices(api: &Api) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for page in 0.. {
        let answer = api.get_bytes(&format!("/1/indexes?page={page}&hitsPerPage=1000"), LIMIT)?;
        let answer: Value = serde_json::from_slice(&answer)?;
        let items = answer["items"].as_array().cloned().unwrap_or_default();
        names.extend(
            items
                .iter()
                .filter_map(|i| i["name"].as_str())
                .map(String::from),
        );
        let pages = answer["nbPages"].as_u64().unwrap_or(1);
        if items.is_empty() || page + 1 >= pages {
            break;
        }
    }
    Ok(names)
}

fn definition(api: &Api, name: &str) -> Result<Definition> {
    let settings = api.get_bytes(&index(name, "/settings?getVersion=2"), LIMIT)?;
    let Value::Object(settings) = serde_json::from_slice(&settings)? else {
        bail!("the settings are not valid");
    };
    Ok(Definition {
        pulih_algolia: name.into(),
        settings,
        synonyms: search(api, name, "synonyms")?,
        rules: search(api, name, "rules")?,
    })
}

/// All synonyms or rules, page by page.
fn search(api: &Api, name: &str, what: &str) -> Result<Vec<Value>> {
    let mut found = Vec::new();
    for page in 0.. {
        let question = json!({"query": "", "page": page, "hitsPerPage": 1000}).to_string();
        let path = index(name, &format!("/{what}/search"));
        let answer = web::read(api.send(Method::POST, &path, &[JSON], question)?, LIMIT)?;
        let answer: Value = serde_json::from_slice(&answer)?;
        let hits = answer["hits"].as_array().cloned().unwrap_or_default();
        let end = hits.is_empty();
        found.extend(hits.into_iter().map(without_highlights));
        let total = answer["nbHits"].as_u64().unwrap_or(0);
        if end || found.len() as u64 >= total {
            return Ok(found);
        }
    }
    unreachable!()
}

/// Copies the records as they are, and counts them.
fn records(api: &Api, name: &str, out: &mut dyn Write, work: &Work) -> Result<u64> {
    #[derive(Deserialize)]
    struct Page<'a> {
        #[serde(borrow)]
        hits: Vec<&'a RawValue>,
        cursor: Option<String>,
    }
    let path = index(name, "/browse");
    let mut question = json!({"hitsPerPage": 1000, "attributesToRetrieve": ["*"]});
    let mut count = 0;
    loop {
        work.deadline.check()?;
        let answer = retry(3, || {
            let answer = api.send(Method::POST, &path, &[JSON], question.to_string())?;
            web::read(answer, LIMIT)
        })?;
        let page: Page = serde_json::from_slice(&answer).context("the answer is not valid")?;
        for record in page.hits {
            writeln!(out, "{}", lines::one_line(record.get()))?;
            count += 1;
        }
        match page.cursor {
            Some(cursor) => question = json!({"cursor": cursor}),
            None => return Ok(count),
        }
    }
}

/// Settings, synonyms and rules, as in the backup.
fn configure(api: &Api, name: &str, definition: &Definition) -> Result<Vec<u64>> {
    let mut tasks = Vec::new();
    let settings = definition.own_settings().to_string();
    tasks.push(task(api.send(
        Method::PUT,
        &index(name, "/settings"),
        &[JSON],
        settings,
    )?)?);
    let synonyms = Value::Array(definition.synonyms.clone()).to_string();
    let path = index(name, "/synonyms/batch?replaceExistingSynonyms=true");
    tasks.push(task(api.send(Method::POST, &path, &[JSON], synonyms)?)?);
    let rules = Value::Array(definition.rules.clone()).to_string();
    let path = index(name, "/rules/batch?clearExistingRules=true");
    tasks.push(task(api.send(Method::POST, &path, &[JSON], rules)?)?);
    Ok(tasks)
}

/// The same record twice is no problem, because it has its ID.
fn add(api: &Api, name: &str, records: &[String]) -> Result<u64> {
    let mut body = String::from("{\"requests\":[");
    for (n, record) in records.iter().enumerate() {
        if n > 0 {
            body.push(',');
        }
        body.push_str("{\"action\":\"updateObject\",\"body\":");
        body.push_str(record);
        body.push('}');
    }
    body.push_str("]}");
    task(api.send(Method::POST, &index(name, "/batch"), &[JSON], body)?)
}

fn task(answer: ureq::http::Response<ureq::Body>) -> Result<u64> {
    let answer = web::read(answer, 1 << 20)?;
    let task: Task = serde_json::from_slice(&answer).context("the answer has no task")?;
    Ok(task.id)
}

/// Algolia does the work later. This waits until it is done.
fn wait_for(api: &Api, name: &str, task: u64, work: &Work) -> Result<()> {
    let path = index(name, &format!("/task/{task}"));
    for attempt in 0u32.. {
        work.deadline.check()?;
        let answer = retry(3, || api.get_bytes(&path, 1 << 20))?;
        let answer: Value = serde_json::from_slice(&answer)?;
        if answer["status"] == "published" {
            return Ok(());
        }
        crate::stop::sleep(Duration::from_millis(200 * u64::from(attempt.min(10) + 1)));
    }
    unreachable!()
}
