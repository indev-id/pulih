//! Typesense: collections with their schema and documents, and what belongs to them: aliases,
//! synonyms, curations, stopwords and presets. API keys are not saved, because Typesense never
//! shows them again.
//!
//! Typesense 30 keeps synonyms and curations in sets of their own. Older versions keep them inside
//! each collection. Both work, and a backup goes back to the same kind of server.

use super::lines::{self, Names};
use super::web::{self, Api, Files};
use super::{Restore, Work};
use crate::storage::s3::retry;
use anyhow::{Context, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use ureq::http::Method;

/// How much is sent with one request.
const BATCH: usize = 8 << 20;
const LIMIT: u64 = 1 << 30;
const JSON: (&str, &str) = ("content-type", "application/json");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    /// An admin key, or one that may read and write everything that is saved.
    pub api_key: String,
    pub ca_file: Option<PathBuf>,
    /// Names or patterns such as `shop-*`. All of them, unless given.
    #[serde(default)]
    pub collections: Vec<String>,
}

/// What is created before the documents, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Stopwords,
    SynonymSet,
    CurationSet,
    Preset,
    Collection,
    /// Of a collection, before Typesense 30.
    Synonym,
    Override,
    Alias,
}

impl Kind {
    fn plural(self) -> &'static str {
        match self {
            Self::Stopwords => "stopwords",
            Self::SynonymSet => "synonym sets",
            Self::CurationSet => "curation sets",
            Self::Preset => "presets",
            Self::Collection => "collections",
            Self::Synonym => "synonyms",
            Self::Override => "curations",
            Self::Alias => "aliases",
        }
    }
}

/// One line of the backup, before the documents.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    pulih_typesense: Kind,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
    body: Value,
}

impl Definition {
    fn new(kind: Kind, name: &str, body: Value) -> Self {
        Self {
            pulih_typesense: kind,
            name: name.into(),
            collection: None,
            body,
        }
    }

    /// Where it is created, and with which method.
    fn place(&self) -> (Method, String) {
        let name = encode(&self.name);
        let collection = encode(self.collection.as_deref().unwrap_or_default());
        match self.pulih_typesense {
            Kind::Stopwords => (Method::PUT, format!("/stopwords/{name}")),
            Kind::SynonymSet => (Method::PUT, format!("/synonym_sets/{name}")),
            Kind::CurationSet => (Method::PUT, format!("/curation_sets/{name}")),
            Kind::Preset => (Method::PUT, format!("/presets/{name}")),
            Kind::Collection => (Method::POST, "/collections".into()),
            Kind::Synonym => (
                Method::PUT,
                format!("/collections/{collection}/synonyms/{name}"),
            ),
            Kind::Override => (
                Method::PUT,
                format!("/collections/{collection}/overrides/{name}"),
            ),
            Kind::Alias => (Method::PUT, format!("/aliases/{name}")),
        }
    }
}

fn encode(name: &str) -> String {
    utf8_percent_encode(name, NON_ALPHANUMERIC).to_string()
}

/// Everything of one kind that the server has, by name. Empty when the version doesn't have it.
fn all(api: &Api, kind: Kind) -> Result<BTreeMap<String, Value>> {
    let (path, list, key) = match kind {
        Kind::Stopwords => ("/stopwords", Some("stopwords"), "id"),
        Kind::SynonymSet => ("/synonym_sets", None, "name"),
        Kind::CurationSet => ("/curation_sets", None, "name"),
        Kind::Preset => ("/presets", Some("presets"), "name"),
        Kind::Collection => ("/collections", None, "name"),
        Kind::Alias => ("/aliases", Some("aliases"), "name"),
        Kind::Synonym | Kind::Override => return Ok(BTreeMap::new()),
    };
    let Some(answer) = api.get_found(path, LIMIT)? else {
        return Ok(BTreeMap::new());
    };
    let answer: Value = serde_json::from_slice(&answer)
        .with_context(|| format!("the list of {} is not valid", kind.plural()))?;
    let items = match list {
        Some(list) => &answer[list],
        None => &answer,
    };
    let mut found = BTreeMap::new();
    for item in items.as_array().into_iter().flatten() {
        if let Some(name) = item[key].as_str() {
            found.insert(name.to_string(), portable(kind, item.clone()));
        }
    }
    Ok(found)
}

/// What is created again: without the name, which is in the path, and without what the server
/// sets itself.
fn portable(kind: Kind, mut body: Value) -> Value {
    if let Some(fields) = body.as_object_mut() {
        let drop: &[&str] = match kind {
            Kind::Collection => &["created_at", "num_documents"],
            Kind::Stopwords | Kind::Synonym | Kind::Override => &["id"],
            _ => &["name"],
        };
        for name in drop {
            fields.remove(*name);
        }
    }
    body
}

/// Names of collections, each after those it references: Typesense refuses a document whose
/// reference it can't find.
fn ordered(collections: &BTreeMap<String, Value>) -> Vec<&str> {
    fn visit<'a>(
        name: &'a str,
        all: &'a BTreeMap<String, Value>,
        done: &mut Vec<&'a str>,
        path: &mut Vec<&'a str>,
    ) {
        // A loop of references can't be ordered. Typesense takes it with `async_reference`.
        if done.contains(&name) || path.contains(&name) {
            return;
        }
        path.push(name);
        let fields = all[name]["fields"].as_array().into_iter().flatten();
        for reference in fields.filter_map(|f| f["reference"].as_str()) {
            let target = reference.split('.').next().unwrap_or_default();
            if let Some((target, _)) = all.get_key_value(target) {
                visit(target, all, done, path);
            }
        }
        path.pop();
        done.push(name);
    }
    let mut done = Vec::new();
    for name in collections.keys() {
        visit(name, collections, &mut done, &mut Vec::new());
    }
    done
}

/// The synonyms or curations inside a collection, before Typesense 30.
fn inside(api: &Api, kind: Kind, collection: &str) -> Result<Vec<Definition>> {
    let list = if kind == Kind::Synonym {
        "synonyms"
    } else {
        "overrides"
    };
    let path = format!("/collections/{}/{list}", encode(collection));
    let Some(answer) = api.get_found(&path, LIMIT)? else {
        return Ok(Vec::new());
    };
    let answer: Value = serde_json::from_slice(&answer)?;
    let mut found = Vec::new();
    for item in answer[list].as_array().into_iter().flatten() {
        if let Some(name) = item["id"].as_str() {
            let mut definition = Definition::new(kind, name, portable(kind, item.clone()));
            definition.collection = Some(collection.into());
            found.push(definition);
        }
    }
    Ok(found)
}

impl Config {
    pub fn at(url: &str, old: Option<&Self>) -> Self {
        Self {
            url: url.into(),
            api_key: old.map(|o| o.api_key.clone()).unwrap_or_default(),
            ca_file: old.and_then(|o| o.ca_file.clone()),
            collections: Vec::new(),
        }
    }

    pub fn check(&self) -> Result<()> {
        if self.api_key.is_empty() {
            bail!("api_key is missing");
        }
        Names::new(&self.collections, "collections")?;
        web::check(&self.url)
    }

    fn api(&self) -> Result<Api> {
        let files = Files {
            ca: self.ca_file.as_ref(),
            ..Files::default()
        };
        Ok(Api::new(&self.url, &files)?.secret_header("x-typesense-api-key", &self.api_key))
    }

    /// Everything that is saved, in the order it is created again.
    fn definitions(&self, api: &Api) -> Result<Vec<Definition>> {
        let names = Names::new(&self.collections, "collections")?;
        let everything = self.collections.is_empty();
        let collections: BTreeMap<String, Value> = all(api, Kind::Collection)?
            .into_iter()
            .filter(|(name, _)| names.wanted(name))
            .collect();
        // The sets that the chosen collections use, or all of them.
        let used = |field: &str| -> BTreeSet<&str> {
            let lists = collections.values().map(|c| &c[field]);
            lists
                .flat_map(|l| l.as_array().into_iter().flatten())
                .flat_map(Value::as_str)
                .collect()
        };
        let (synonym_sets, curation_sets) = (used("synonym_sets"), used("curation_sets"));
        let mut definitions = Vec::new();
        for kind in [
            Kind::Stopwords,
            Kind::SynonymSet,
            Kind::CurationSet,
            Kind::Preset,
        ] {
            for (name, body) in all(api, kind)? {
                // Stopwords and presets are small, and any search may use them.
                let wanted = everything
                    || matches!(kind, Kind::Stopwords | Kind::Preset)
                    || (kind == Kind::SynonymSet && synonym_sets.contains(name.as_str()))
                    || (kind == Kind::CurationSet && curation_sets.contains(name.as_str()));
                if wanted {
                    definitions.push(Definition::new(kind, &name, body));
                }
            }
        }
        for name in ordered(&collections) {
            let body = collections[name].clone();
            definitions.push(Definition::new(Kind::Collection, name, body));
        }
        for name in collections.keys() {
            definitions.extend(inside(api, Kind::Synonym, name)?);
            definitions.extend(inside(api, Kind::Override, name)?);
        }
        for (name, body) in all(api, Kind::Alias)? {
            if body["collection_name"]
                .as_str()
                .is_some_and(|c| collections.contains_key(c))
            {
                definitions.push(Definition::new(Kind::Alias, &name, body));
            }
        }
        Ok(definitions)
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let api = self.api()?;
        let definitions = self.definitions(&api)?;
        let collections: Vec<&str> = definitions
            .iter()
            .filter(|d| d.pulih_typesense == Kind::Collection)
            .map(|d| d.name.as_str())
            .collect();
        if collections.is_empty() {
            bail!("there are no collections to save");
        }
        for definition in &definitions {
            writeln!(out, "{}", serde_json::to_string(definition)?)?;
        }
        for name in collections {
            work.deadline.check()?;
            let path = format!("/collections/{}/documents/export", encode(name));
            let answer = api
                .get(&path)
                .with_context(|| format!("cannot read {name}"))?;
            let mut answer = BufReader::with_capacity(1 << 17, answer.into_body().into_reader());
            let (mut line, mut count) = (Vec::new(), 0);
            while lines::read_answer(&mut answer, &mut line)
                .with_context(|| format!("cannot read {name}"))?
            {
                work.deadline.check()?;
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                out.write_all(&line)?;
                out.write_all(b"\n")?;
                count += 1;
            }
            lines::end(name, count, out)?;
        }
        Ok(Vec::new())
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
        if !definitions
            .iter()
            .any(|d| d.pulih_typesense == Kind::Collection)
        {
            bail!("this is not a backup of Typesense, or it has no collections");
        }

        // What is already there, and different.
        let mut there = BTreeMap::new();
        let mut taken = Vec::new();
        for definition in &definitions {
            let kind = definition.pulih_typesense;
            let known = match there.entry(kind) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(place) => place.insert(all(&api, kind)?),
            };
            let old = known.get(&definition.name);
            let differs = match kind {
                // It is made again, so anything is in the way.
                Kind::Collection => old.is_some(),
                _ => old.is_some_and(|old| *old != definition.body),
            };
            if differs {
                taken.push(format!("{} ({})", definition.name, kind.plural()));
            }
        }
        if !taken.is_empty() && !restore.overwrite {
            bail!(
                "these are already there, and nothing was changed: {}. Use --overwrite to replace \
                 them",
                taken.join(", ")
            );
        }

        let create = |definition: &Definition| -> Result<()> {
            let (method, path) = definition.place();
            let mut body = definition.body.clone();
            if definition.pulih_typesense == Kind::Collection {
                body["name"] = json!(definition.name);
            }
            api.send(method, &path, &[JSON], body.to_string())
                .with_context(|| format!("cannot create {}", definition.name))?;
            Ok(())
        };
        for definition in definitions
            .iter()
            .filter(|d| d.pulih_typesense < Kind::Collection)
        {
            create(definition)?;
        }

        let collections = definitions
            .iter()
            .filter(|d| d.pulih_typesense == Kind::Collection);
        // The line after the definitions is already read.
        let mut first = !line.is_empty();
        for collection in collections {
            let name = &collection.name;
            // Made again right before its documents, so a failure leaves the others as they were.
            if there
                .get(&Kind::Collection)
                .is_some_and(|c| c.contains_key(name))
            {
                let path = format!("/collections/{}", encode(name));
                api.send(Method::DELETE, &path, &[], ())
                    .with_context(|| format!("cannot delete {name}"))?;
            }
            create(collection)?;
            let mut batch = Vec::new();
            let mut count = 0;
            loop {
                restore.work.deadline.check()?;
                if !std::mem::take(&mut first) && !lines::read(&mut input, &mut line)? {
                    bail!("the backup ends in the middle of {name}");
                }
                let end = lines::is_end(&line, name);
                if end.is_none() {
                    batch.extend_from_slice(&line);
                    batch.push(b'\n');
                    count += 1;
                }
                if !batch.is_empty() && (batch.len() >= BATCH || end.is_some()) {
                    retry(3, || import(&api, name, &batch))
                        .with_context(|| format!("cannot restore {name}"))?;
                    batch.clear();
                }
                if let Some(expected) = end {
                    if expected != count {
                        bail!("{name} has {count} documents in the backup instead of {expected}");
                    }
                    break;
                }
            }
        }
        if first || lines::read(&mut input, &mut line)? {
            bail!("the backup has more after the last collection");
        }
        for definition in definitions
            .iter()
            .filter(|d| d.pulih_typesense > Kind::Collection)
        {
            create(definition)?;
        }
        Ok(Vec::new())
    }

    pub fn test(&self) -> Result<String> {
        let api = self.api()?;
        let debug = api.get_bytes("/debug", 1 << 20).ok();
        let debug: Value = debug
            .and_then(|d| serde_json::from_slice(&d).ok())
            .unwrap_or_default();
        let version = debug["version"]
            .as_str()
            .map(|v| format!(" {v}"))
            .unwrap_or_default();
        let count = self
            .definitions(&api)?
            .iter()
            .filter(|d| d.pulih_typesense == Kind::Collection)
            .count();
        Ok(format!("Typesense{version}, {count} collections"))
    }
}

/// The same document twice is no problem, because it has its ID.
fn import(api: &Api, collection: &str, batch: &[u8]) -> Result<()> {
    let path = format!(
        "/collections/{}/documents/import?action=upsert",
        encode(collection)
    );
    let answer = api.send(
        Method::POST,
        &path,
        &[("content-type", "text/plain")],
        batch,
    )?;
    let mut answer = BufReader::new(answer.into_body().into_reader());
    let mut line = Vec::new();
    while lines::read_answer(&mut answer, &mut line)? {
        let result: Value = serde_json::from_slice(&line)?;
        if result["success"] != json!(true) {
            let error = result["error"].as_str().unwrap_or("no reason given");
            bail!("a document was refused: {}", api.clean(error));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn definitions_fit_another_server() {
        let collection = json!({"name": "b", "created_at": 1, "num_documents": 2, "fields": []});
        assert_eq!(
            portable(Kind::Collection, collection),
            json!({"name": "b", "fields": []})
        );
        let set = json!({"name": "s", "items": []});
        assert_eq!(portable(Kind::SynonymSet, set), json!({"items": []}));
    }

    #[test]
    fn definitions_are_not_documents() {
        let mut definition = Definition::new(Kind::Synonym, "s1", json!({"synonyms": ["a"]}));
        definition.collection = Some("b".into());
        let line = serde_json::to_string(&definition).unwrap();
        assert!(serde_json::from_str::<Definition>(&line).is_ok());
        let document = r#"{"pulih_typesense":"alias","name":"x","body":{},"id":"1"}"#;
        assert!(serde_json::from_str::<Definition>(document).is_err());
        assert_eq!(definition.place().1, "/collections/b/synonyms/s1");
    }

    #[test]
    fn references_first() {
        let refers = |to: &str| json!({"fields": [{"name": "x", "reference": format!("{to}.id")}]});
        let collections = BTreeMap::from([
            ("a_reviews".to_string(), refers("books")),
            ("books".to_string(), refers("people")),
            ("loop".to_string(), refers("loop")),
            ("people".to_string(), json!({"fields": []})),
            ("z".to_string(), refers("missing")),
        ]);
        assert_eq!(
            ordered(&collections),
            ["people", "books", "a_reviews", "loop", "z"]
        );
    }

    #[test]
    fn created_in_order() {
        assert!(Kind::SynonymSet < Kind::Collection && Kind::Collection < Kind::Alias);
    }
}
