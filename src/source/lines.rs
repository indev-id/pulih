//! What Typesense and Algolia have in common: a backup of JSON lines. First come the definitions,
//! then the documents of each collection or index, each group closed by a line that counts them.
//! A document always has its ID, so it is never mistaken for one of these lines.

use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read, Write};

const LIMIT: u64 = 1 << 30;

/// Closes the documents of one collection or index.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct End {
    pub pulih_end: String,
    pub documents: u64,
}

/// Names, or patterns such as `shop-*`. Everything, when there are none.
pub struct Names(Option<GlobSet>);

impl Names {
    pub fn new(patterns: &[String], what: &str) -> Result<Self> {
        if patterns.is_empty() {
            return Ok(Self(None));
        }
        let mut set = GlobSetBuilder::new();
        for pattern in patterns {
            if pattern.is_empty() {
                bail!("{what}: a name is empty");
            }
            set.add(
                Glob::new(pattern)
                    .with_context(|| format!("{what}: `{pattern}` is not a valid pattern"))?,
            );
        }
        Ok(Self(Some(set.build()?)))
    }

    pub fn wanted(&self, name: &str) -> bool {
        self.0.as_ref().is_none_or(|set| set.is_match(name))
    }
}

/// One line of a backup, without its line break. `false` at the end.
pub fn read(input: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool> {
    if !raw(input, line)? {
        return Ok(false);
    }
    if line.pop() != Some(b'\n') {
        bail!("the backup ends in the middle of a line");
    }
    Ok(true)
}

/// One line of an answer of a server, whose last line may have no line break.
pub fn read_answer(input: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool> {
    if !raw(input, line)? {
        return Ok(false);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    Ok(true)
}

fn raw(input: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    Ok(input.by_ref().take(LIMIT).read_until(b'\n', line)? > 0)
}

pub fn end(name: &str, documents: u64, out: &mut dyn Write) -> Result<()> {
    let end = End {
        pulih_end: name.into(),
        documents,
    };
    writeln!(out, "{}", serde_json::to_string(&end)?)?;
    Ok(())
}

/// Whether the line closes the documents of `name`, and how many there were.
pub fn is_end(line: &[u8], name: &str) -> Option<u64> {
    if !line.starts_with(b"{\"pulih_end\":") {
        return None;
    }
    let end: End = serde_json::from_slice(line).ok()?;
    (end.pulih_end == name).then_some(end.documents)
}

/// The JSON of one document on one line. Inside JSON, a line break can only be between values.
pub fn one_line(document: &str) -> String {
    document.replace(['\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn ends_are_never_documents() {
        let mut out = Vec::new();
        end("books", 3, &mut out).unwrap();
        let line = out.strip_suffix(b"\n").unwrap();
        assert_eq!(is_end(line, "books"), Some(3));
        assert_eq!(is_end(line, "other"), None);
        // A document with the same field, and its ID.
        assert_eq!(
            is_end(br#"{"pulih_end":"books","documents":3,"id":"1"}"#, "books"),
            None
        );
    }

    #[test]
    fn names() {
        let names = Names::new(&["shop-*".into(), "blog".into()], "indices").unwrap();
        assert!(names.wanted("shop-1") && names.wanted("blog") && !names.wanted("blogs"));
        assert!(Names::new(&[], "indices").unwrap().wanted("x"));
    }

    #[test]
    fn lines() {
        let mut input = &b"a\nb"[..];
        let mut line = Vec::new();
        assert!(read(&mut input, &mut line).unwrap());
        assert_eq!(line, b"a");
        assert!(read(&mut input, &mut line).is_err());
        let mut input = &b"a\n"[..];
        read(&mut input, &mut line).unwrap();
        assert!(!read(&mut input, &mut line).unwrap());
        let mut input = &b"a\nb"[..];
        assert!(read_answer(&mut input, &mut line).unwrap());
        assert!(read_answer(&mut input, &mut line).unwrap());
        assert_eq!(line, b"b");
        assert!(!read_answer(&mut input, &mut line).unwrap());
    }
}
