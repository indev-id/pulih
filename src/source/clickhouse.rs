//! ClickHouse, over its HTTP interface. The backup is SQL with one statement in each line, so
//! `clickhouse-client` can import it, too.

use super::web::{self, Api, Files};
use super::{Restore, Work};
use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use ureq::Body;
use ureq::http::{Method, Response};
use url::form_urlencoded::Serializer;

const INSERT: &[u8] = b"INSERT INTO ";
/// Everything but rows: names, columns and definitions.
const LIMIT: u64 = 256 << 20;
/// The databases of the server itself.
const OWN: &str = "('system', 'information_schema', 'INFORMATION_SCHEMA')";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// With a database, only that one is saved. Otherwise all of them.
    pub url: String,
    pub ca_file: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Table {
    database: String,
    name: String,
    engine: String,
    create_table_query: String,
}

#[derive(Deserialize)]
struct Column {
    database: String,
    table: String,
    name: String,
}

/// The first line of the backup, as a comment.
#[derive(Serialize, Deserialize)]
struct Content {
    /// `None` when it has all of them.
    database: Option<String>,
    tables: Vec<(String, String)>,
}

impl Table {
    fn is_view(&self) -> bool {
        self.engine.ends_with("View")
    }

    /// Whether it has rows of its own. The others only show what is somewhere else.
    fn has_rows(&self) -> bool {
        match self.engine.as_str() {
            "Log" | "TinyLog" | "StripeLog" | "Memory" | "EmbeddedRocksDB" | "KeeperMap" => true,
            "MaterializedView" => {
                let start = self.create_table_query.split(" AS SELECT ").next();
                start.is_some_and(|s| s.contains(" ENGINE = "))
            }
            engine => engine.ends_with("MergeTree"),
        }
    }
}

fn quote(name: &str) -> String {
    format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
}

fn text(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn place(database: &str, table: &str) -> String {
    format!("{}.{}", quote(database), quote(table))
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

    pub fn database(&self) -> Option<String> {
        self.api().ok()?.first().ok()?
    }

    fn api(&self) -> Result<Api> {
        let files = Files {
            ca: self.ca_file.as_ref(),
            ..Files::default()
        };
        Ok(Api::new(&self.url, &files)?.basic())
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let api = self.api()?;
        let database = api.first()?;
        let only = match &database {
            Some(name) => format!("database = {}", text(name)),
            None => format!("database NOT IN {OWN}"),
        };
        let mut tables: Vec<Table> = rows(
            &api,
            // What was made first cannot need what came later.
            &format!(
                "SELECT database, name, engine, create_table_query FROM system.tables
                 WHERE {only} AND NOT is_temporary AND NOT startsWith(name, '.inner')
                 ORDER BY metadata_modification_time, database, name"
            ),
        )?;
        if tables.is_empty() {
            bail!("there are no tables. Is the database right, and may the user see it?");
        }
        // Rows that are put into a table must not go through its views again.
        tables.sort_by_key(Table::is_view);
        let mut columns: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for column in rows::<Column>(
            &api,
            &format!(
                "SELECT database, table, name FROM system.columns
                 WHERE {only} AND default_kind NOT IN ('ALIAS', 'EPHEMERAL')
                 ORDER BY database, table, position"
            ),
        )? {
            columns
                .entry((column.database, column.table))
                .or_default()
                .push(quote(&column.name));
        }

        let content = Content {
            database: database.clone(),
            tables: tables
                .iter()
                .map(|t| (t.database.clone(), t.name.clone()))
                .collect(),
        };
        writeln!(out, "-- {}", serde_json::to_string(&content)?)?;
        if database.is_none() {
            let all: HashSet<&str> = tables.iter().map(|t| t.database.as_str()).collect();
            for name in all {
                writeln!(out, "CREATE DATABASE IF NOT EXISTS {};", quote(name))?;
            }
        }
        let mut warnings = Vec::new();
        for views in [false, true] {
            let some = || tables.iter().filter(|t| t.is_view() == views);
            for table in some() {
                if table.create_table_query.contains("[HIDDEN]") {
                    warnings.push(format!(
                        "the definition of {} has a password that ClickHouse does not show",
                        table.name
                    ));
                }
                // A line break can only be inside of a text, where it is written as \n.
                let query = table.create_table_query.replace('\n', " ");
                writeln!(out, "{query};")?;
            }
            for table in some().filter(|t| t.has_rows()) {
                work.deadline.check()?;
                let key = (table.database.clone(), table.name.clone());
                let columns = columns.get(&key).map(|c| c.join(", "));
                let columns = columns.context("a table has no columns")?;
                let place = place(&table.database, &table.name);
                let answer = query(
                    &api,
                    &[
                        ("output_format_sql_insert_table_name", place.as_str()),
                        ("output_format_sql_insert_max_batch_size", "1000000"),
                    ],
                    format!("SELECT {columns} FROM {place} FORMAT SQLInsert").as_bytes(),
                )?;
                copy_inserts(&api, answer.into_body().into_reader(), out)
                    .with_context(|| format!("cannot read {}", table.name))?;
            }
        }
        Ok(warnings)
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let api = self.api()?;
        let mut input = BufReader::with_capacity(1 << 16, input);
        let mut first = String::new();
        (&mut input).take(LIMIT).read_line(&mut first)?;
        let content = first.strip_prefix("-- ").context("it has no description")?;
        let content: Content = serde_json::from_str(content)?;
        let names = match (content.database, api.first()?) {
            (Some(from), Some(to)) => Some((from, to)),
            (Some(from), None) => Some((from.clone(), from)),
            (None, None) => None,
            (None, Some(_)) => bail!("the backup has all databases, so leave the name out of --to"),
        };
        let renamed = names.as_ref().filter(|(from, to)| from != to);
        let new = |database: &str| match &names {
            Some((_, to)) => to.clone(),
            None => database.to_string(),
        };

        #[derive(Deserialize)]
        struct Known {
            database: String,
            name: String,
            engine: String,
        }
        let known: Vec<Known> = rows(&api, "SELECT database, name, engine FROM system.tables")?;
        let known: BTreeMap<(String, String), String> = known
            .into_iter()
            .map(|k| ((k.database, k.name), k.engine))
            .collect();
        let old: Vec<(String, String, &String)> = content
            .tables
            .iter()
            .filter_map(|(database, name)| {
                let key = (new(database), name.clone());
                known.get(&key).map(|engine| (key.0, key.1, engine))
            })
            .collect();
        if let Some((database, name, _)) = old.first()
            && !restore.overwrite
        {
            bail!(
                "{database}.{name} is already there, and nothing was changed. Use --overwrite to \
                 replace it, or another database"
            );
        }
        for (database, name, engine) in old.iter().rev() {
            let what = match engine.as_str() {
                "Dictionary" => "DICTIONARY",
                _ => "TABLE",
            };
            let sql = format!("DROP {what} IF EXISTS {} SYNC", place(database, name));
            // What depends on it is in the backup, too, and comes back.
            query(&api, &[("check_table_dependencies", "0")], sql.as_bytes())
                .with_context(|| format!("cannot replace {name}"))?;
        }
        if let Some((_, to)) = &names {
            let sql = format!("CREATE DATABASE IF NOT EXISTS {}", quote(to));
            query(&api, &[], sql.as_bytes())?;
        }

        // Definitions that need another one which is not there yet.
        let mut waiting: Vec<String> = Vec::new();
        loop {
            restore.work.deadline.check()?;
            let mut start = Vec::new();
            (&mut input)
                .take(INSERT.len() as u64)
                .read_until(b'\n', &mut start)?;
            if start.is_empty() {
                break;
            }
            if start != INSERT {
                if start.last() != Some(&b'\n') {
                    (&mut input).take(LIMIT).read_until(b'\n', &mut start)?;
                }
                let mut sql = String::from_utf8(start)?;
                if let Some((from, to)) = renamed {
                    sql = rename(&sql, from, to);
                }
                if sql.trim_end() != ";" && query(&api, &[], sql.as_bytes()).is_err() {
                    waiting.push(sql);
                }
                continue;
            }
            create_waiting(&api, &mut waiting)?;
            if let Some((from, to)) = renamed {
                let mut old = vec![0; quote(from).len()];
                input.read_exact(&mut old)?;
                if old != quote(from).as_bytes() {
                    bail!("the backup has rows of another database");
                }
                start.extend(quote(to).bytes());
            }
            let mut line = Line {
                inner: &mut input,
                done: false,
            };
            let mut body = io::Cursor::new(start).chain(&mut line);
            insert(&api, &mut body)?;
        }
        create_waiting(&api, &mut waiting)?;
        Ok(Vec::new())
    }

    pub fn test(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Answer {
            version: String,
        }
        let api = self.api()?;
        let answer: Vec<Answer> = rows(&api, "SELECT version() AS version")?;
        let version = answer.into_iter().next().context("no answer")?.version;
        if let Some(name) = api.first()? {
            let sql = format!(
                "SELECT name FROM system.databases WHERE name = {}",
                text(&name)
            );
            if rows::<serde_json::Value>(&api, &sql)?.is_empty() {
                bail!("there is no database `{name}`");
            }
        }
        Ok(format!("ClickHouse {version}"))
    }
}

fn path(settings: &[(&str, &str)]) -> String {
    let mut path = Serializer::new(String::from("/?"));
    path.extend_pairs(settings);
    path.finish()
}

fn query(api: &Api, settings: &[(&str, &str)], sql: &[u8]) -> Result<Response<Body>> {
    api.send(Method::POST, &path(settings), &[], sql)
}

/// The whole body is read by the server while it works, so a big table fills no memory.
fn insert(api: &Api, sql: &mut dyn Read) -> Result<()> {
    let path = path(&[
        // Columns that the server filled in by itself keep their old values.
        ("insert_allow_materialized_columns", "1"),
        // Equal rows are not a mistake.
        ("insert_deduplicate", "0"),
        ("max_partitions_per_insert_block", "0"),
    ]);
    api.upload(Method::POST, &path, &[], sql)
        .context("cannot insert rows")
        .map(drop)
}

fn rows<T: DeserializeOwned>(api: &Api, sql: &str) -> Result<Vec<T>> {
    let answer = query(api, &[], format!("{sql} FORMAT JSONEachRow").as_bytes())?;
    web::read(answer, LIMIT)?
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_slice(line).map_err(|_| {
                anyhow!(
                    "ClickHouse stopped: {}",
                    api.clean(&String::from_utf8_lossy(line))
                )
            })
        })
        .collect()
}

/// Tries until nothing more works, because the order of views is not certain.
fn create_waiting(api: &Api, waiting: &mut Vec<String>) -> Result<()> {
    while !waiting.is_empty() {
        let before = waiting.len();
        let mut problem = None;
        waiting.retain(|sql| match query(api, &[], sql.as_bytes()) {
            Ok(_) => false,
            Err(e) => {
                problem = Some(e);
                true
            }
        });
        if let Some(e) = problem
            && waiting.len() == before
        {
            let name = waiting[0].chars().take(80).collect::<String>();
            return Err(e.context(format!("cannot run `{name}…`")));
        }
    }
    Ok(())
}

/// Copies what `FORMAT SQLInsert` gives. When ClickHouse fails in the middle, it has already said
/// that all is well, and writes the reason between the rows. So every line must be complete.
fn copy_inserts(api: &Api, mut input: impl Read, out: &mut dyn Write) -> Result<()> {
    let mut buffer = vec![0; 1 << 17];
    // The start and the end of the current line.
    let (mut start, mut end) = (Vec::new(), Vec::new());
    let good = |start: &[u8], end: &[u8]| {
        start == b";" || (start.starts_with(INSERT) && end.ends_with(b");"))
    };
    let stopped = |end: &[u8]| {
        let text = String::from_utf8_lossy(end);
        let reason = text
            .find("Code: ")
            .map_or("no reason given", |at| &text[at..]);
        anyhow!("ClickHouse stopped in the middle: {}", api.clean(reason))
    };
    loop {
        let n = input.read(&mut buffer).map_err(|e| {
            // The reason is better than `the connection broke`.
            match String::from_utf8_lossy(&end).contains("DB::Exception") {
                true => stopped(&end),
                false => anyhow!(e).context("the connection broke"),
            }
        })?;
        if n == 0 {
            break;
        }
        let mut rest = &buffer[..n];
        while !rest.is_empty() {
            let at = rest.iter().position(|b| *b == b'\n');
            let part = &rest[..at.unwrap_or(rest.len())];
            let missing = INSERT.len() - start.len().min(INSERT.len());
            start.extend(&part[..missing.min(part.len())]);
            end.extend(&part[part.len().saturating_sub(2048)..]);
            let much = end.len().saturating_sub(2048);
            end.drain(..much);
            if let Some(at) = at {
                if !good(&start, &end) {
                    return Err(stopped(&end));
                }
                start.clear();
                end.clear();
                rest = &rest[at + 1..];
            } else {
                rest = &[];
            }
        }
        out.write_all(&buffer[..n])?;
    }
    if !start.is_empty() {
        return Err(stopped(&end));
    }
    Ok(())
}

/// Reads up to the end of the line.
struct Line<'a, R> {
    inner: &'a mut R,
    done: bool,
}

impl<R: BufRead> Read for Line<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        let data = self.inner.fill_buf()?;
        let mut n = data.len().min(buf.len());
        if let Some(at) = data[..n].iter().position(|b| *b == b'\n') {
            n = at + 1;
            self.done = true;
        }
        buf[..n].copy_from_slice(&data[..n]);
        self.inner.consume(n);
        Ok(n)
    }
}

/// Replaces the name of the database in a definition, but not inside of texts.
fn rename(sql: &str, from: &str, to: &str) -> String {
    let (quoted, plain) = (format!("{}.", quote(from)), format!("{from}."));
    let name = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut inside = None;
    let mut before = ' ';
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        if inside.is_none() && before != '.' {
            let word = !name(before) && rest.starts_with(&plain);
            if word || rest.starts_with(&quoted) {
                out.push_str(&format!("{}.", quote(to)));
                rest = &rest[if word { plain.len() } else { quoted.len() }..];
                before = '.';
                continue;
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
        if c == '\\' && inside.is_some() {
            if let Some(next) = rest.chars().next() {
                out.push(next);
                rest = &rest[next.len_utf8()..];
            }
        } else if inside == Some(c) {
            inside = None;
        } else if inside.is_none() && matches!(c, '\'' | '`' | '"') {
            inside = Some(c);
        }
        before = c;
    }
    out
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn another_database() {
        let sql = "CREATE VIEW shop.v AS SELECT 'shop.x \\' shop.y', a.shop.z, myshop.b \
                   FROM `shop`.`shop.t` JOIN shop.u";
        assert_eq!(
            rename(sql, "shop", "co-py"),
            "CREATE VIEW `co-py`.v AS SELECT 'shop.x \\' shop.y', a.shop.z, myshop.b \
             FROM `co-py`.`shop.t` JOIN `co-py`.u"
        );
    }

    #[test]
    fn half_an_answer_is_noticed() {
        let api = Api::new("http://localhost", &Files::default()).unwrap();
        let check = |text: &str| copy_inserts(&api, text.as_bytes(), &mut Vec::new());
        check("INSERT INTO a (b) VALUES (1), (2);\nINSERT INTO a (b) VALUES (3);\n").unwrap();
        check(";\n").unwrap();
        check("").unwrap();
        for bad in [
            "INSERT INTO a (b) VALUES (1), (2);\nINSERT INTO a (b) VALUES (3)",
            "INSERT INTO a (b) VALUES (1)Code: 395. DB::Exception: no\n",
            "INSERT INTO a (b) VALUES (1);\nCode: 395. DB::Exception: no",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
        let error = check("INSERT INTO a (b) VALUES (1)Code: 395. DB::Exception: no\n");
        assert!(format!("{:#}", error.unwrap_err()).contains("395"));
    }

    #[test]
    fn one_line_at_a_time() {
        let mut input = BufReader::with_capacity(3, &b"first\nsecond"[..]);
        for expected in ["first\n", "second", ""] {
            let mut text = String::new();
            let mut line = Line {
                inner: &mut input,
                done: false,
            };
            line.read_to_string(&mut text).unwrap();
            assert_eq!(text, expected);
        }
    }
}
