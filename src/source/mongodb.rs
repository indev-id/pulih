//! MongoDB, with `mongodump` and `mongorestore`.

use super::{Restore, Work};
use crate::process::Tool;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::io::{Read, Write};
use tempfile::NamedTempFile;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// With a database, only that one is saved. Otherwise all of them.
    pub url: String,
    /// More arguments for mongodump.
    #[serde(default)]
    pub options: Vec<String>,
}

/// The pieces of a URL. It may have several hosts, which a normal URL cannot.
struct Parts<'a> {
    scheme: &'a str,
    login: Option<&'a str>,
    hosts: &'a str,
    database: &'a str,
    options: &'a str,
}

impl Config {
    pub fn at(url: &str) -> Self {
        Self {
            url: url.into(),
            options: Vec::new(),
        }
    }

    fn parts(&self) -> Result<Parts<'_>> {
        let (scheme, rest) = self
            .url
            .split_once("://")
            .filter(|(s, _)| *s == "mongodb" || *s == "mongodb+srv")
            .context("url must start with mongodb:// or mongodb+srv://")?;
        let (rest, options) = rest.split_once('?').unwrap_or((rest, ""));
        let (servers, database) = rest.split_once('/').unwrap_or((rest, ""));
        let (login, hosts) = match servers.rsplit_once('@') {
            Some((login, hosts)) => (Some(login), hosts),
            None => (None, servers),
        };
        if hosts.is_empty() {
            bail!("url has no host");
        }
        Ok(Parts {
            scheme,
            login,
            hosts,
            database,
            options,
        })
    }

    pub fn check(&self) -> Result<()> {
        self.parts().map(drop)
    }

    /// Whether something in between could listen.
    pub fn exposed(&self) -> bool {
        self.parts().is_ok_and(|p| {
            let encrypted = p.scheme == "mongodb+srv"
                || p.options.contains("tls=true")
                || p.options.contains("ssl=true");
            let far = |host: &str| {
                let end = host.rfind(':').filter(|_| !host.ends_with(']'));
                let name = end.map_or(host, |end| &host[..end]);
                !crate::http::is_private_host(name.trim_matches(['[', ']']))
            };
            !encrypted && p.hosts.split(',').any(far)
        })
    }

    pub fn database(&self) -> Option<String> {
        let parts = self.parts().ok()?;
        Some(parts.database.to_string()).filter(|d| !d.is_empty())
    }

    pub fn describe(&self) -> String {
        match self.parts() {
            Ok(p) => format!("{}://{}/{}", p.scheme, p.hosts, p.database),
            Err(_) => "mongodb".into(),
        }
    }

    /// The URL is in a file that only we can read, because the tools have no better way to
    /// take a password.
    fn tool(&self, program: &str, url: &str, work: &Work) -> Result<(Tool, NamedTempFile)> {
        let mut file = tempfile::Builder::new()
            .prefix("pulih-")
            .tempfile_in(work.folder)?;
        // JSON text is YAML text, too.
        writeln!(file, "uri: {}", serde_json::to_string(url)?)?;
        file.flush()?;
        let password = self
            .parts()?
            .login
            .and_then(|l| l.split_once(':'))
            .map(|(_, p)| p.to_string());
        let tool = Tool::new(program)
            .arg(format!("--config={}", file.path().display()))
            .secret(password.as_deref());
        Ok((tool, file))
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let (tool, _file) = self.tool("mongodump", &self.url, work)?;
        tool.arg("--archive")
            .args(self.options.iter().cloned())
            .output_to(out, work.deadline)?;
        Ok(Vec::new())
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let parts = self.parts()?;
        // The database moves from the URL to the rules below, but still says where the user is.
        let mut options = parts.options.to_string();
        if parts.login.is_some() && !parts.database.is_empty() && !options.contains("authSource=") {
            let end = if options.is_empty() { "" } else { "&" };
            options = format!("{options}{end}authSource={}", parts.database);
        }
        let login = parts.login.map(|l| format!("{l}@")).unwrap_or_default();
        let url = format!("{}://{login}{}/?{options}", parts.scheme, parts.hosts);

        let (mut tool, _file) = self.tool("mongorestore", &url, &restore.work)?;
        tool = tool.arg("--archive");
        if let Some(from) = restore.database {
            tool = tool.arg(format!("--nsInclude={from}.*"));
            if !parts.database.is_empty() && parts.database != from {
                tool = tool.args([
                    format!("--nsFrom={from}.*"),
                    format!("--nsTo={}.*", parts.database),
                ]);
            }
        } else if !parts.database.is_empty() {
            bail!("the backup has several databases, so leave the database out of --to");
        }
        if restore.overwrite {
            tool = tool.arg("--drop");
        }
        let messages = tool
            .args(restore.extra.iter().cloned())
            .input_from(input, restore.work.deadline)?;
        // It reports documents that already exist, but calls that a success.
        match failed_documents(&messages) {
            0 => Ok(Vec::new()),
            count => bail!(
                "{count} documents were not restored, most likely because they already exist. Use \
                 --overwrite to replace the collections of the backup"
            ),
        }
    }

    pub fn test(&self, work: &Work) -> Result<String> {
        // Reads one collection that every server has, and keeps nothing.
        let parts = self.parts()?;
        let (tool, _file) = self.tool("mongodump", &self.url, work)?;
        let mut tool = tool.args(["--archive", "--collection=pulih-does-not-exist"]);
        if parts.database.is_empty() {
            tool = tool.arg("--db=admin");
        }
        tool.output_to(&mut std::io::sink(), work.deadline)?;
        Ok("MongoDB answers".into())
    }
}

/// From a line such as "3 document(s) restored successfully. 2 document(s) failed to restore."
fn failed_documents(messages: &str) -> u64 {
    messages
        .lines()
        .filter_map(|line| line.split_once(" document(s) failed to restore"))
        .filter_map(|(before, _)| before.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn urls_with_several_hosts() {
        let config = Config::at("mongodb://me:p%40ss@a:27017,b:27017/shop?replicaSet=r");
        assert_eq!(config.database().unwrap(), "shop");
        assert_eq!(config.describe(), "mongodb://a:27017,b:27017/shop");
        assert!(Config::at("mongodb://a").database().is_none());
        assert!(Config::at("postgres://a").check().is_err());
        assert!(Config::at("mongodb:///x").check().is_err());
    }

    #[test]
    fn counts_failures() {
        let text = "x\t3 document(s) restored successfully. 2 document(s) failed to restore.";
        assert_eq!(failed_documents(text), 2);
        assert_eq!(failed_documents("nothing"), 0);
    }
}
