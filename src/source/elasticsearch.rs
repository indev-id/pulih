//! Elasticsearch and OpenSearch: the indices with their settings, mappings, aliases and documents.
//! The snapshots of the servers need a storage that the servers themselves can reach. This only
//! needs HTTP.
//!
//! The backup has one JSON text in each line. First come the definitions of all indices, then the
//! documents in the format of the `_bulk` request.

use super::web::{self, Api, Files};
use super::{Restore, Work};
use crate::storage::s3::retry;
use anyhow::{Context, Result, anyhow, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use ureq::http::Method;

/// How much is read or written with one request.
const BATCH: usize = 8 << 20;
const LIMIT: u64 = 1 << 30;
const JSON: (&str, &str) = ("content-type", "application/json");
const LINES: (&str, &str) = ("content-type", "application/x-ndjson");
/// Marks the definition of an index.
const DEFINITION: &str = "{\"pulih_index\":";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    /// Instead of a login in the URL.
    pub api_key: Option<String>,
    pub ca_file: Option<PathBuf>,
    /// Names or patterns such as `shop-*`. All of them, unless given.
    #[serde(default)]
    pub indices: Vec<String>,
}

#[derive(Deserialize)]
struct Definition {
    pulih_index: String,
    body: Value,
}

/// The documents are copied as they are. Reading them as numbers could change some.
#[derive(Deserialize)]
struct Page<'a> {
    #[serde(rename = "_scroll_id")]
    scroll: String,
    #[serde(default)]
    timed_out: bool,
    #[serde(rename = "_shards")]
    shards: Shards,
    #[serde(borrow)]
    hits: Hits<'a>,
}

#[derive(Deserialize)]
struct Shards {
    failed: u64,
}

#[derive(Deserialize)]
struct Hits<'a> {
    total: Value,
    #[serde(borrow)]
    hits: Vec<Document<'a>>,
}

#[derive(Deserialize)]
struct Document<'a> {
    #[serde(rename = "_index")]
    index: String,
    #[serde(rename = "_id")]
    id: String,
    #[serde(rename = "_routing")]
    routing: Option<String>,
    #[serde(rename = "_source", borrow)]
    source: Option<&'a RawValue>,
}

/// An index may have `%` or `+` in its name.
fn encode(name: &str) -> String {
    utf8_percent_encode(name, NON_ALPHANUMERIC).to_string()
}

impl Config {
    pub fn at(url: &str, old: Option<&Self>) -> Self {
        Self {
            url: url.into(),
            api_key: None,
            ca_file: old.and_then(|o| o.ca_file.clone()),
            indices: Vec::new(),
        }
    }

    pub fn check(&self) -> Result<()> {
        for name in &self.indices {
            if name.is_empty() || name.starts_with(['_', '-']) || name.contains([',', '/', '?']) {
                bail!("`{name}` is not the name of an index");
            }
        }
        web::check(&self.url)
    }

    fn api(&self) -> Result<Api> {
        let files = Files {
            ca: self.ca_file.as_ref(),
            ..Files::default()
        };
        let api = Api::new(&self.url, &files)?;
        Ok(match &self.api_key {
            Some(key) => api.secret_header("authorization", &format!("ApiKey {key}")),
            None => api.basic(),
        })
    }

    /// The open indices, without the ones that the server made for itself.
    fn definitions(&self, api: &Api) -> Result<BTreeMap<String, Value>> {
        let names = if self.indices.is_empty() {
            "*".into()
        } else {
            let all: Vec<String> = self.indices.iter().map(|n| encode(n)).collect();
            all.join(",")
        };
        let answer = api.get_bytes(&format!("/{names}?expand_wildcards=open"), LIMIT)?;
        let all: BTreeMap<String, Value> = serde_json::from_slice(&answer)?;
        Ok(all
            .into_iter()
            .filter(|(name, _)| !name.starts_with('.'))
            .map(|(name, body)| (name, portable(body)))
            .collect())
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let api = self.api()?;
        let all = self.definitions(&api)?;
        let mut warnings = Vec::new();
        // Old servers do not know them.
        let streams = api.get_bytes("/_data_stream", LIMIT).unwrap_or_default();
        let streams: Value = serde_json::from_slice(&streams).unwrap_or_default();
        let streams: Vec<&str> = streams["data_streams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["name"].as_str())
            .filter(|name| !name.starts_with('.') && self.indices.is_empty())
            .collect();
        if !streams.is_empty() {
            warnings.push(format!(
                "data streams are not saved: {}",
                streams.join(", ")
            ));
        }
        if all.is_empty() {
            bail!("there are no indices to save");
        }
        for (name, body) in &all {
            let (name, body) = (serde_json::to_string(name)?, serde_json::to_string(body)?);
            writeln!(out, "{DEFINITION}{name},\"body\":{body}}}")?;
        }
        for name in all.keys() {
            documents(&api, name, out, work).with_context(|| format!("cannot read {name}"))?;
        }
        Ok(warnings)
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let api = self.api()?;
        let mut input = BufReader::with_capacity(1 << 17, input);
        let mut line = Vec::new();
        let mut all = Vec::new();
        loop {
            line.clear();
            read_line(&mut input, &mut line)?;
            if !line.starts_with(DEFINITION.as_bytes()) {
                break;
            }
            all.push(serde_json::from_slice::<Definition>(&line)?);
        }
        let known = self.known(&api)?;
        let old: Vec<&str> = all
            .iter()
            .map(|d| d.pulih_index.as_str())
            .filter(|name| known.contains_key(*name))
            .collect();
        if !old.is_empty() && !restore.overwrite {
            bail!(
                "these indices are already there, and nothing was changed: {}. Use --overwrite to \
                 replace them",
                old.join(", ")
            );
        }
        for name in old {
            api.send(Method::DELETE, &format!("/{}", encode(name)), &[], ())
                .with_context(|| format!("cannot delete {name}"))?;
        }
        for definition in &all {
            let name = &definition.pulih_index;
            let body = definition.body.to_string();
            api.send(Method::PUT, &format!("/{}", encode(name)), &[JSON], body)
                .with_context(|| format!("cannot create {name}"))?;
        }

        // Two lines are one document: where it belongs, and its content.
        let mut batch = std::mem::take(&mut line);
        while !batch.is_empty() {
            restore.work.deadline.check()?;
            read_line(&mut input, &mut batch)?;
            let more = read_line(&mut input, &mut line)?;
            if batch.len() >= BATCH || more == 0 {
                retry(3, || send(&api, &batch))?;
                batch.clear();
            }
            batch.append(&mut line);
        }
        for definition in &all {
            let path = format!("/{}/_refresh", encode(&definition.pulih_index));
            api.send(Method::POST, &path, &[], ())?;
        }
        Ok(Vec::new())
    }

    fn known(&self, api: &Api) -> Result<BTreeMap<String, Value>> {
        // Closed ones are in the way, too.
        let answer = api.get_bytes("/_all/_settings/index.uuid?expand_wildcards=all", LIMIT)?;
        Ok(serde_json::from_slice(&answer)?)
    }

    pub fn test(&self) -> Result<String> {
        let api = self.api()?;
        let answer: Value = serde_json::from_slice(&api.get_bytes("/", 1 << 20)?)?;
        let version = &answer["version"];
        let product = match version["distribution"].as_str() {
            Some("opensearch") => "OpenSearch",
            _ => "Elasticsearch",
        };
        let number = version["number"].as_str().unwrap_or("answers");
        let count = self.definitions(&api)?.len();
        Ok(format!("{product} {number}, {count} indices"))
    }
}

/// A definition without what only belongs to this one server.
fn portable(mut body: Value) -> Value {
    if let Some(settings) = body["settings"]["index"].as_object_mut() {
        for name in [
            "uuid",
            "creation_date",
            "provided_name",
            "version",
            "resize",
            "history",
            // It would refuse the documents.
            "blocks",
        ] {
            settings.remove(name);
        }
        if let Some(routing) = settings
            .get_mut("routing")
            .and_then(|r| r.get_mut("allocation"))
            .and_then(Value::as_object_mut)
        {
            routing.remove("initial_recovery");
        }
    }
    let Value::Object(mut body) = body else {
        return Value::Object(Map::new());
    };
    body.retain(|name, _| ["aliases", "mappings", "settings"].contains(&name.as_str()));
    Value::Object(body)
}

fn documents(api: &Api, index: &str, out: &mut dyn Write, work: &Work) -> Result<()> {
    let index = encode(index);
    let stats = api.get_bytes(&format!("/{index}/_stats/docs,store"), LIMIT)?;
    let stats: Value = serde_json::from_slice(&stats)?;
    let stats = &stats["_all"]["primaries"];
    let number = |value: &Value| value.as_u64().unwrap_or(0);
    let average = number(&stats["store"]["size_in_bytes"]) / number(&stats["docs"]["count"]).max(1);
    // Stored documents are compressed, so they are a few times longer here.
    let size = (BATCH as u64 / (average * 4).max(1)).clamp(10, 5000);

    let question = json!({
        "size": size,
        "sort": ["_doc"],
        "track_total_hits": true,
        "query": {"match_all": {}},
    });
    let path = format!("/{index}/_search?scroll=10m");
    let mut answer = api.send(Method::POST, &path, &[JSON], question.to_string())?;
    let (mut count, mut scroll) = (0, None);
    let copy = || -> Result<()> {
        loop {
            work.deadline.check()?;
            let text = web::read(answer, LIMIT)?;
            let page: Page = serde_json::from_slice(&text)
                .map_err(|e| anyhow!("the answer is not valid: {e}"))?;
            if page.timed_out || page.shards.failed > 0 {
                bail!("a part of the index did not answer");
            }
            let total = page.hits.total.as_u64();
            let total = total.or_else(|| page.hits.total["value"].as_u64());
            let end = page.hits.hits.is_empty();
            for document in page.hits.hits {
                write_document(&document, out)?;
                count += 1;
            }
            if end {
                if total != Some(count) {
                    bail!("got {count} documents instead of {}", total.unwrap_or(0));
                }
                scroll = Some(page.scroll);
                return Ok(());
            }
            let next = json!({"scroll": "10m", "scroll_id": page.scroll}).to_string();
            scroll = Some(page.scroll);
            answer = api.send(Method::POST, "/_search/scroll", &[JSON], next)?;
        }
    };
    let result = copy();
    if let Some(id) = scroll {
        // It ends by itself, too, but costs the server memory until then.
        let body = json!({"scroll_id": id}).to_string();
        let _ = api.send(Method::DELETE, "/_search/scroll", &[JSON], body);
    }
    result
}

fn write_document(document: &Document, out: &mut dyn Write) -> Result<()> {
    let source = document
        .source
        .context("the index does not keep its documents (_source is off)")?;
    let mut place = json!({"_index": document.index, "_id": document.id});
    if let Some(routing) = &document.routing {
        place["routing"] = json!(routing);
    }
    writeln!(out, "{}", json!({"index": place}))?;
    // In JSON, a line break can only be between values.
    writeln!(out, "{}", source.get().replace(['\n', '\r'], " "))?;
    Ok(())
}

/// Adds a line to `line`.
fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> Result<usize> {
    let n = input.take(LIMIT).read_until(b'\n', line)?;
    Ok(n)
}

/// The same document twice is no problem, because it has its ID.
fn send(api: &Api, batch: &[u8]) -> Result<()> {
    // Documents were already prepared when they came in for the first time.
    let path = "/_bulk?pipeline=_none&filter_path=errors,items.*.error";
    let answer = api.send(Method::POST, path, &[LINES], batch)?;
    let answer: Value = serde_json::from_slice(&web::read(answer, LIMIT)?)?;
    if answer["errors"] == json!(false) {
        return Ok(());
    }
    let error = answer["items"]
        .as_array()
        .and_then(|items| items.iter().flat_map(|i| i.as_object()).next())
        .and_then(|item| item.values().next())
        .map(Value::to_string)
        .unwrap_or_default();
    bail!("a document was refused: {}", api.clean(&error))
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn definitions_fit_another_server() {
        let body = json!({
            "aliases": {"a": {}},
            "mappings": {"properties": {}},
            "settings": {"index": {"uuid": "x", "number_of_shards": "2", "blocks": {"write": "true"}}},
            "data_stream": "x",
        });
        assert_eq!(
            portable(body),
            json!({
                "aliases": {"a": {}},
                "mappings": {"properties": {}},
                "settings": {"index": {"number_of_shards": "2"}},
            })
        );
    }

    #[test]
    fn documents_stay_exactly_the_same() {
        let text = r#"{"_index":"i","_id":"1","_routing":"r","_source":{
            "n": 1.10, "big": 12345678901234567890123, "t": "a\nb"}}"#;
        let document: Document = serde_json::from_str(text).unwrap();
        let mut out = Vec::new();
        write_document(&document, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains(r#""routing":"r""#));
        assert!(lines[1].contains(r#""n": 1.10, "big": 12345678901234567890123, "t": "a\nb""#));
    }
}
