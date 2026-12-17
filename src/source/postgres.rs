//! PostgreSQL, with its own `pg_dump` and `pg_restore`.

use super::{Address, Restore, Work};
use crate::process::Tool;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::io::{self, BufRead, BufReader, Read, Write};

const SCHEMES: [&str; 2] = ["postgres", "postgresql"];

/// Every backup made with the client 17 or newer sets this, and older servers do not know it.
const TOO_NEW: &str = "transaction_timeout";

/// What libraries add to URLs, and PostgreSQL itself does not know.
const FOREIGN: [&str; 7] = [
    "schema",
    "connection_limit",
    "pool_timeout",
    "pgbouncer",
    "statement_cache_size",
    "pool_max_conns",
    "max_conns",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    /// Every database and all roles, instead of only the database of the URL.
    #[serde(default)]
    pub all_databases: bool,
    /// Use the programs inside this Docker container.
    pub container: Option<String>,
    /// More arguments for pg_dump.
    #[serde(default)]
    pub options: Vec<String>,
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
        Address::parse(&self.url, &SCHEMES)
    }

    pub fn check(&self) -> Result<()> {
        let address = self.address()?;
        if address.database.is_none() && !self.all_databases {
            bail!("url has no database. Add /name, or set `all_databases: true`");
        }
        self.tool("pg_dump").map(drop)
    }

    /// A client program that knows how to connect. Everything goes through the environment.
    fn tool(&self, program: &str) -> Result<Tool> {
        let address = self.address()?;
        let mut tool = Tool::new(program)
            .arg("--no-password")
            .container(self.container.as_ref())
            .secret(address.password.as_deref())
            .env("PGAPPNAME", "pulih")
            .env("PGCONNECT_TIMEOUT", "20");
        for (name, value) in [
            ("PGHOST", address.host),
            ("PGPORT", address.port.map(|p| p.to_string())),
            ("PGUSER", address.user),
            ("PGPASSWORD", address.password),
            ("PGDATABASE", address.database),
        ] {
            if let Some(value) = value {
                tool = tool.env(name, value);
            }
        }
        for (name, value) in address.options {
            let variable = match name.as_str() {
                "host" => "PGHOST",
                "port" => "PGPORT",
                "user" => "PGUSER",
                "sslmode" => "PGSSLMODE",
                "sslrootcert" => "PGSSLROOTCERT",
                "sslcert" => "PGSSLCERT",
                "sslkey" => "PGSSLKEY",
                "sslnegotiation" => "PGSSLNEGOTIATION",
                "channel_binding" => "PGCHANNELBINDING",
                "options" => "PGOPTIONS",
                "application_name" => "PGAPPNAME",
                "connect_timeout" => "PGCONNECT_TIMEOUT",
                "target_session_attrs" => "PGTARGETSESSIONATTRS",
                name if FOREIGN.contains(&name) => continue,
                // Ignoring a misspelled sslmode would be dangerous.
                name => bail!("the option `{name}` in the url is not known"),
            };
            tool.env.retain(|(n, _)| n != variable);
            tool = tool.env(variable, value);
        }
        Ok(tool)
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let tool = if self.all_databases {
            self.tool("pg_dumpall")?
        } else {
            // Not compressed, because Pulih does that better.
            self.tool("pg_dump")?
                .args(["--format=custom", "--compress=0"])
        };
        tool.args(self.options.iter().cloned())
            .output_to(out, work.deadline)
            .map_err(explain)?;
        Ok(Vec::new())
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let deadline = restore.work.deadline;
        if restore.extension == "sql" {
            return self.restore_all(input, restore);
        }
        let database = self.address()?.database.context("--to has no database")?;
        // All or nothing: after an error the database is as it was.
        let mut tool = self
            .tool("pg_restore")?
            .args(["--single-transaction", "--exit-on-error"]);
        if restore.overwrite {
            tool = tool.args(["--clean", "--if-exists"]);
        }
        tool = tool.args(restore.extra.iter().cloned());
        let server = self.server(&restore.work)?;
        let client = self.client("pg_restore", &restore.work)?;
        let done = if major(&server) < Some(17) && major(&client) >= Some(17) {
            self.restore_old(&tool, input, restore)
        } else {
            tool.arg(format!("--dbname={database}"))
                .input_from(input, deadline)
        };
        done.map(|_| Vec::new()).map_err(explain)
    }

    /// Lets `pg_restore` write SQL, takes out what the old server does not know, and gives it to
    /// `psql`. The SQL ends with its COMMIT, so nothing is kept if it is cut off.
    fn restore_old(&self, tool: &Tool, input: &mut dyn Read, restore: &Restore) -> Result<String> {
        let deadline = restore.work.deadline;
        let psql = self
            .tool("psql")?
            .args(["--no-psqlrc", "--quiet", "--set=ON_ERROR_STOP=1"]);
        let (sql, out) = io::pipe()?;
        std::thread::scope(|scope| {
            let load = scope.spawn(move || psql.input_from(&mut without_too_new(sql)?, deadline));
            let made = tool
                .clone()
                .arg("--file=-")
                .feed(input, out.into(), deadline);
            let loaded = load
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("psql stopped")));
            // When psql fails, pg_restore only says that nobody listens.
            loaded.and(made)
        })
    }

    /// `pg_dumpall` makes SQL, which is not one transaction.
    fn restore_all(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        if restore.overwrite {
            bail!("a backup of all databases can only be restored to an empty server");
        }
        let mut tool = self.tool("psql")?.args(["--no-psqlrc", "--quiet"]);
        if self.address()?.database.is_none() {
            tool = tool.arg("--dbname=postgres");
        }
        let user = self.address()?.user;
        let version = major(&self.server(&restore.work)?).unwrap_or(u32::MAX);
        let mut sql = OldSql::new(without_role(input, user.as_deref())?, version);
        let errors = tool
            .args(restore.extra.iter().cloned())
            .input_from(&mut sql, restore.work.deadline)
            .map_err(explain)?;
        // The own role always exists already. Everything else is a real problem.
        let real: Vec<&str> = errors
            .lines()
            .filter(|l| l.contains("ERROR:") || l.contains("FATAL:"))
            .filter(|l| !(l.contains("role \"") && l.ends_with("already exists")))
            .filter(|l| !l.ends_with(&format!("parameter \"{TOO_NEW}\"")))
            .collect();
        if let Some(first) = real.first() {
            bail!(
                "{} statements failed, so the server has only a part of the data. The first: {}",
                real.len(),
                crate::text::clean(first, &tool_secrets(&self.address()?))
            );
        }
        Ok(Vec::new())
    }

    /// The version of the server, like `17.2`.
    fn server(&self, work: &Work) -> Result<String> {
        let mut tool = self
            .tool("psql")?
            .args(["--no-psqlrc", "-Atc", "show server_version"]);
        if self.address()?.database.is_none() {
            tool = tool.arg("--dbname=postgres");
        }
        tool.text(work.deadline).map_err(explain)
    }

    fn client(&self, program: &str, work: &Work) -> Result<String> {
        Tool::new(program)
            .arg("--version")
            .container(self.container.as_ref())
            .text(work.deadline)
    }

    pub fn test(&self, work: &Work) -> Result<String> {
        let server = self.server(work)?;
        let client = self.client("pg_dump", work)?;
        if let (Some(s), Some(c)) = (major(&server), major(&client))
            && c < s
        {
            bail!("the server is version {s}, but pg_dump here is {c}. Install the client {s}");
        }
        Ok(format!("PostgreSQL {server}"))
    }
}

fn major(version: &str) -> Option<u32> {
    let start = version.find(|c: char| c.is_ascii_digit())?;
    let digits = version[start..].split(|c: char| !c.is_ascii_digit()).next();
    digits?.parse().ok()
}

/// Reads the head of the SQL, up to the line where `drop` says `None`, and leaves out the lines it
/// wants dropped. The data comes later and is never touched.
fn without(sql: impl Read, drop: impl Fn(&str) -> Option<bool>) -> Result<impl Read> {
    let mut sql = BufReader::new(sql);
    let mut head = Vec::new();
    let mut line = Vec::new();
    while sql.read_until(b'\n', &mut line)? > 0 {
        let wanted = drop(&String::from_utf8_lossy(&line));
        if wanted != Some(true) {
            head.extend_from_slice(&line);
        }
        if wanted.is_none() {
            break;
        }
        line.clear();
    }
    Ok(io::Cursor::new(head).chain(sql))
}

/// For servers that do not know the setting. It comes before the first object.
fn without_too_new(sql: impl Read) -> Result<impl Read> {
    let unwanted = format!("SET {TOO_NEW} ");
    without(sql, move |line| {
        (!line.starts_with("SELECT ")).then(|| line.starts_with(&unwanted))
    })
}

/// The server keeps its own login. With the password from the backup, the next connection of this
/// same restore would fail.
fn without_role(sql: impl Read, user: Option<&str>) -> Result<impl Read> {
    let unwanted: Vec<String> = user
        .into_iter()
        .flat_map(|user| {
            [
                user.to_string(),
                format!("\"{}\"", user.replace('"', "\"\"")),
            ]
        })
        .flat_map(|user| {
            [
                format!("CREATE ROLE {user};"),
                format!("ALTER ROLE {user} WITH "),
            ]
        })
        .collect();
    without(sql, move |line| {
        (!line.starts_with("\\connect")).then(|| unwanted.iter().any(|u| line.starts_with(u)))
    })
}

/// New versions of `pg_dumpall` write a `CREATE DATABASE` that old servers do not understand.
struct OldSql<R> {
    sql: BufReader<R>,
    version: u32,
    line: Vec<u8>,
    given: usize,
    in_data: bool,
}

impl<R: Read> OldSql<R> {
    fn new(sql: R, version: u32) -> Self {
        Self {
            sql: BufReader::new(sql),
            version,
            line: Vec::new(),
            given: 0,
            in_data: false,
        }
    }

    fn translate(&mut self) {
        if self.in_data {
            self.in_data = self.line != b"\\.\n";
        } else if self.line.starts_with(b"COPY ") && self.line.ends_with(b" FROM stdin;\n") {
            self.in_data = true;
        } else if self.line.starts_with(b"CREATE DATABASE ")
            && let Ok(line) = std::str::from_utf8(&self.line)
        {
            self.line = old_database(line, self.version).into_bytes();
        }
    }
}

impl<R: Read> Read for OldSql<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.version >= 15 {
            return self.sql.read(buffer);
        }
        if self.given == self.line.len() {
            self.line.clear();
            self.given = 0;
            self.sql.read_until(b'\n', &mut self.line)?;
            self.translate();
        }
        let n = (&self.line[self.given..]).read(buffer)?;
        self.given += n;
        Ok(n)
    }
}

fn old_database(line: &str, version: u32) -> String {
    let line = line.replacen(" LOCALE_PROVIDER = libc", "", 1);
    let Some((start, rest)) = line.split_once(" LOCALE = '").filter(|_| version < 13) else {
        return line;
    };
    let (locale, end) = rest.split_once('\'').unwrap_or((rest, ""));
    format!("{start} LC_COLLATE = '{locale}' LC_CTYPE = '{locale}'{end}")
}

fn tool_secrets(address: &Address) -> Vec<String> {
    address.password.iter().cloned().collect()
}

/// Adds what to do to the most common errors.
fn explain(error: anyhow::Error) -> anyhow::Error {
    let text = error.to_string();
    let hint = if text.contains("server version mismatch") {
        "install a pg_dump that is at least as new as the server, or set `container`"
    } else if text.contains("already exists") {
        "the database is not empty, and nothing was changed. Use --overwrite to replace what is in \
         the backup"
    } else if text.contains("role \"") && text.contains("does not exist") {
        "nothing was changed. Create the role, or add `-- --no-owner --no-privileges`"
    } else if text.contains("database \"") && text.contains("does not exist") {
        "create the database first"
    } else {
        return error;
    };
    error.context(hint)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    fn config(url: &str) -> Config {
        Config::at(url, None)
    }

    #[test]
    fn the_password_is_never_an_argument() {
        let tool = config("postgres://me:hunter2@db:5433/shop?sslmode=require&schema=public")
            .tool("pg_dump")
            .unwrap();
        assert!(!tool.args.join(" ").contains("hunter2"));
        let env = |name: &str| {
            tool.env
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(env("PGPASSWORD"), Some("hunter2"));
        assert_eq!(env("PGPORT"), Some("5433"));
        assert_eq!(env("PGSSLMODE"), Some("require"));
    }

    fn read(sql: Result<impl Read>) -> String {
        let mut out = String::new();
        sql.unwrap().read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn the_server_keeps_its_login() {
        let sql = "CREATE ROLE me;\nALTER ROLE me WITH LOGIN PASSWORD 'x';\nCREATE ROLE men;\n\\connect shop\nCREATE ROLE me;\n";
        assert_eq!(
            read(without_role(sql.as_bytes(), Some("me"))),
            "CREATE ROLE men;\n\\connect shop\nCREATE ROLE me;\n"
        );
        assert_eq!(read(without_role(sql.as_bytes(), None)), sql);
    }

    #[test]
    fn old_databases() {
        let create =
            "CREATE DATABASE a WITH TEMPLATE = template0 LOCALE_PROVIDER = libc LOCALE = 'C';\n";
        let copy = "COPY t (a) FROM stdin;\n";
        let sql = format!("{create}{copy}{create}\\.\n{create}");
        let at = |version| read(Ok(OldSql::new(sql.as_bytes(), version)));
        assert_eq!(at(15), sql);
        let new = "CREATE DATABASE a WITH TEMPLATE = template0 LOCALE = 'C';\n";
        assert_eq!(at(14), format!("{new}{copy}{create}\\.\n{new}"));
        let new = "CREATE DATABASE a WITH TEMPLATE = template0 LC_COLLATE = 'C' LC_CTYPE = 'C';\n";
        assert_eq!(at(12), format!("{new}{copy}{create}\\.\n{new}"));
    }

    #[test]
    fn old_servers() {
        let sql = "BEGIN;\nSET a = 0;\nSET transaction_timeout = 0;\nSELECT 1;\nSET transaction_timeout = 0;\n";
        assert_eq!(
            read(without_too_new(sql.as_bytes())),
            "BEGIN;\nSET a = 0;\nSELECT 1;\nSET transaction_timeout = 0;\n"
        );
        assert_eq!(read(without_too_new(&b"a\nb"[..])), "a\nb");
        assert_eq!(major("pg_restore (PostgreSQL) 18.1"), Some(18));
        assert_eq!(major("9.6.24"), Some(9));
    }

    #[test]
    fn mistakes() {
        assert!(config("postgres://db").check().is_err());
        assert!(config("postgres://db/shop?sslmod=require").check().is_err());
        assert!(
            config("postgres:///shop?host=/run/postgresql")
                .check()
                .is_ok()
        );
    }
}
