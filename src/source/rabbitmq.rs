//! RabbitMQ: its definitions, which are the users, queues, exchanges, bindings and policies. The
//! messages are not part of them.

use super::web::{self, Api, Files};
use super::{Restore, Work};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::io::{Read, Write};
use std::path::PathBuf;
use ureq::http::Method;

/// Much more than thousands of queues need.
const LIMIT: u64 = 256 << 20;
const JSON: (&str, &str) = ("content-type", "application/json");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Of the management plugin.
    pub url: String,
    pub ca_file: Option<PathBuf>,
}

impl Config {
    pub fn at(url: &str, old: Option<&Self>) -> Self {
        Self {
            url: url.into(),
            ca_file: old.and_then(|o| o.ca_file.clone()),
        }
    }

    pub fn check(&self) -> Result<()> {
        web::check(&self.url)
    }

    fn api(&self) -> Result<Api> {
        let files = Files {
            ca: self.ca_file.as_ref(),
            ..Files::default()
        };
        Ok(Api::new(&self.url, &files)?.basic())
    }

    pub fn dump(&self, out: &mut dyn Write, _: &Work) -> Result<Vec<String>> {
        let data = self.api()?.get_bytes("/api/definitions", LIMIT)?;
        let all: Value =
            serde_json::from_slice(&data).context("RabbitMQ sent something unexpected")?;
        if all["users"].as_array().is_none_or(Vec::is_empty) {
            bail!("the answer has no users. The login must be an administrator");
        }
        out.write_all(&data)?;
        Ok(Vec::new())
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let api = self.api()?;
        let queues: Value = serde_json::from_slice(&api.get_bytes("/api/queues", LIMIT)?)?;
        if !restore.overwrite && queues.as_array().is_none_or(|q| !q.is_empty()) {
            bail!(
                "the server already has queues, and nothing was changed. Use --overwrite to add \
                 the definitions of the backup to them"
            );
        }
        api.upload(Method::POST, "/api/definitions", &[JSON], input)?;
        Ok(Vec::new())
    }

    pub fn test(&self) -> Result<String> {
        let answer = self.api()?.get_bytes("/api/overview", LIMIT)?;
        let answer: Value = serde_json::from_slice(&answer)?;
        let version = answer["rabbitmq_version"].as_str().unwrap_or("answers");
        Ok(format!("RabbitMQ {version}"))
    }
}
