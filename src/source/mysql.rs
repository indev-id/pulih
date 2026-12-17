//! MySQL and MariaDB, with their own dump programs.

use super::{Address, Restore, Work};
use crate::process::Tool;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};

const SYSTEM: &str = "('mysql', 'information_schema', 'performance_schema', 'sys')";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    /// Every database except the ones of the server itself.
    #[serde(default)]
    pub all_databases: bool,
    /// Use the programs inside this Docker container.
    pub container: Option<String>,
    /// More arguments for the dump program.
    #[serde(default)]
    pub options: Vec<String>,
}

/// The programs of MariaDB work with both servers, so they go first.
struct Client {
    maria: bool,
}

impl Client {
    fn find(container: Option<&String>, work: &Work) -> Result<Self> {
        for (name, maria) in [("mariadb-dump", true), ("mysqldump", false)] {
            let version = Tool::new(name)
                .arg("--version")
                .container(container)
                .text(work.deadline);
            match version {
                // `mysqldump` is an old name for the one of MariaDB, too.
                Ok(text) => {
                    return Ok(Self {
                        maria: maria || text.contains("MariaDB"),
                    });
                }
                Err(e) if name == "mysqldump" => {
                    return Err(e.context("neither mariadb-dump nor mysqldump works here"));
                }
                Err(_) => {}
            }
        }
        bail!("neither mariadb-dump nor mysqldump is installed here")
    }

    fn dump(&self) -> &'static str {
        if self.maria {
            "mariadb-dump"
        } else {
            "mysqldump"
        }
    }

    fn shell(&self) -> &'static str {
        if self.maria { "mariadb" } else { "mysql" }
    }
}

impl Config {
    pub fn at(url: &str, old: Option<&Self>) -> Self {
        Self {
            url: url.into(),
            all_databases: old.is_some_and(|o| o.all_databases),
            container: old.and_then(|o| o.container.clone()),
            options: Vec::new(),
        }
    }

    pub fn address(&self) -> Result<Address> {
        Address::parse(&self.url, &["mysql", "mariadb"])
    }

    pub fn check(&self) -> Result<()> {
        if self.address()?.database.is_none() && !self.all_databases {
            bail!("url has no database. Add /name, or set `all_databases: true`");
        }
        self.tool("mysql", true).map(drop)
    }

    fn tool(&self, program: &str, maria: bool) -> Result<Tool> {
        let address = self.address()?;
        let mut tool = Tool::new(program)
            .container(self.container.as_ref())
            .secret(address.password.as_deref());
        if let Some(password) = address.password {
            tool = tool.env("MYSQL_PWD", password);
        }
        for (name, value) in [
            ("host", address.host),
            ("port", address.port.map(|p| p.to_string())),
            ("user", address.user),
        ] {
            if let Some(value) = value {
                tool = tool.arg(format!("--{name}={value}"));
            }
        }
        let mut mode = "preferred".to_string();
        for (name, value) in address.options {
            match name.as_str() {
                "ssl-mode" | "sslmode" | "ssl_mode" => mode = value.to_lowercase(),
                "ssl-ca" | "ssl-cert" | "ssl-key" => tool = tool.arg(format!("--{name}={value}")),
                "socket" => tool = tool.arg(format!("--socket={value}")),
                "charset" | "parseTime" | "connection_limit" | "pool_timeout" => {}
                name => bail!("the option `{name}` in the url is not known"),
            }
        }
        // The two families have different words for the same thing.
        let words: &[&str] = match (mode.replace('-', "_").as_str(), maria) {
            ("disabled" | "disable", true) => &["--skip-ssl"],
            ("preferred" | "prefer", true) => &["--skip-ssl-verify-server-cert"],
            ("required" | "require", true) => &["--ssl", "--skip-ssl-verify-server-cert"],
            ("verify_ca" | "verify_identity", true) => &["--ssl", "--ssl-verify-server-cert"],
            ("disabled" | "disable", false) => &["--ssl-mode=DISABLED"],
            ("preferred" | "prefer", false) => &["--ssl-mode=PREFERRED"],
            ("required" | "require", false) => &["--ssl-mode=REQUIRED"],
            ("verify_ca", false) => &["--ssl-mode=VERIFY_CA"],
            ("verify_identity", false) => &["--ssl-mode=VERIFY_IDENTITY"],
            _ => bail!("`{mode}` is not an ssl-mode such as required or verify_identity"),
        };
        Ok(tool.args(words.iter().copied()))
    }

    fn query(&self, client: &Client, sql: &str, work: &Work) -> Result<String> {
        self.tool(client.shell(), client.maria)?
            .args(["--batch", "--skip-column-names", "--execute", sql])
            .text(work.deadline)
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let client = Client::find(self.container.as_ref(), work)?;
        let mut tool = self.tool(client.dump(), client.maria)?.args([
            // One moment in time, without stopping the application.
            "--single-transaction",
            "--quick",
            "--routines",
            "--events",
            "--triggers",
            "--hex-blob",
            // Would need more rights, and is only for special setups.
            "--no-tablespaces",
            "--default-character-set=utf8mb4",
        ]);
        if !client.maria {
            // Otherwise the result cannot be restored to another server of the same group.
            tool = tool.arg("--set-gtid-purged=OFF");
        }
        tool = tool.args(self.options.iter().cloned());
        if self.all_databases {
            let sql = format!(
                "SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN {SYSTEM}"
            );
            let names = self.query(&client, &sql, work)?;
            if names.is_empty() {
                bail!("the server has no databases");
            }
            tool = tool.arg("--databases").args(names.lines());
        } else {
            tool = tool.arg(self.address()?.database.context("url has no database")?);
        }
        tool.output_to(out, work.deadline)?;
        Ok(Vec::new())
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let work = &restore.work;
        let client = Client::find(self.container.as_ref(), work)?;
        let database = self.address()?.database;
        if !restore.overwrite {
            let place = match &database {
                Some(name) => format!("= '{}'", name.replace('\\', "\\\\").replace('\'', "''")),
                None => format!("NOT IN {SYSTEM}"),
            };
            let sql = format!(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema {place}"
            );
            let count = self.query(&client, &sql, work)?;
            if count != "0" {
                bail!(
                    "there are already {count} tables, and nothing was changed. Use --overwrite to \
                     replace the ones that are in the backup"
                );
            }
        }
        let mut input = BufReader::new(input);
        if !client.maria {
            skip_sandbox_line(&mut input)?;
        }
        self.tool(client.shell(), client.maria)?
            .arg("--default-character-set=utf8mb4")
            .args(restore.extra.iter().cloned())
            .args(database)
            .input_from(&mut input, work.deadline)?;
        Ok(Vec::new())
    }

    pub fn test(&self, work: &Work) -> Result<String> {
        let client = Client::find(self.container.as_ref(), work)?;
        let version = self.query(&client, "SELECT VERSION()", work)?;
        Ok(if version.contains("MariaDB") {
            version
        } else {
            format!("MySQL {version}")
        })
    }
}

/// Dumps of MariaDB start with a line that the client of MySQL does not understand.
fn skip_sandbox_line(input: &mut impl BufRead) -> Result<()> {
    if input.fill_buf()?.starts_with(b"/*M!999999") {
        input.read_until(b'\n', &mut Vec::new())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn arguments() {
        let config = Config::at("mysql://me:hunter2@db/shop?ssl-mode=VERIFY_IDENTITY", None);
        let tool = config.tool("mysql", true).unwrap();
        assert!(!tool.args.join(" ").contains("hunter2"));
        assert!(tool.args.contains(&"--ssl-verify-server-cert".to_string()));
        let tool = config.tool("mysql", false).unwrap();
        assert!(
            tool.args
                .contains(&"--ssl-mode=VERIFY_IDENTITY".to_string())
        );
        assert!(
            Config::at("mysql://db/x?ssl-mode=maybe", None)
                .check()
                .is_err()
        );
        assert!(Config::at("mysql://db", None).check().is_err());
    }

    #[test]
    fn sandbox_line() {
        let mut input = &b"/*M!999999\\- enable the sandbox mode */ \nSELECT 1;"[..];
        skip_sandbox_line(&mut input).unwrap();
        assert_eq!(input, b"SELECT 1;");
        skip_sandbox_line(&mut input).unwrap();
        assert_eq!(input, b"SELECT 1;");
    }
}
