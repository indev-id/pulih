//! etcd, the memory of Kubernetes. Its gateway gives a snapshot over HTTP, so no `etcdctl` is
//! needed.

use super::web::{self, Api, Files};
use super::{Restore, Work};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use ureq::http::Method;

/// At its end, a snapshot has the checksum of everything before.
const CHECKSUM: usize = 32;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    pub ca_file: Option<PathBuf>,
    /// Who we are, for servers that want a certificate.
    pub cert_file: Option<PathBuf>,
    pub key_file: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Message {
    result: Option<Piece>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Piece {
    #[serde(default)]
    blob: String,
}

impl Config {
    pub fn check(&self) -> Result<()> {
        if self.cert_file.is_some() != self.key_file.is_some() {
            bail!("cert_file and key_file belong together");
        }
        web::check(&self.url)
    }

    fn api(&self) -> Result<Api> {
        let api = Api::new(
            &self.url,
            &Files {
                ca: self.ca_file.as_ref(),
                certificate: self.cert_file.as_ref(),
                key: self.key_file.as_ref(),
            },
        )?;
        let (Some(user), Some(password)) = (&api.user, &api.password) else {
            return Ok(api);
        };
        let login = json!({"name": user, "password": password}).to_string();
        let answer = api.send(Method::POST, "/v3/auth/authenticate", &[], login)?;
        let answer: Value = serde_json::from_slice(&web::read(answer, 1 << 20)?)?;
        let token = answer["token"].as_str().context("etcd sent no token")?;
        Ok(api.secret_header("authorization", token))
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let answer = self
            .api()?
            .send(Method::POST, "/v3/maintenance/snapshot", &[], "{}")?;
        copy(answer.into_body().into_reader(), out, work)?;
        Ok(Vec::new())
    }

    pub fn restore(&self, _: &mut dyn Read, _: &Restore) -> Result<Vec<String>> {
        bail!(
            "etcd only takes a snapshot back while it is stopped. Get the file with `pulih \
             download`, and then run on every member: etcdutl snapshot restore FILE --data-dir NEW"
        )
    }

    pub fn test(&self) -> Result<String> {
        let answer = self
            .api()?
            .send(Method::POST, "/v3/maintenance/status", &[], "{}")?;
        let answer: Value = serde_json::from_slice(&web::read(answer, 1 << 20)?)?;
        Ok(format!(
            "etcd {}",
            answer["version"].as_str().unwrap_or("answers")
        ))
    }
}

/// Puts the pieces together, and checks the result.
fn copy(input: impl Read, out: &mut dyn Write, work: &Work) -> Result<()> {
    let mut input = BufReader::with_capacity(1 << 17, input);
    let mut hash = Sha256::new();
    // The last bytes so far, which may be the checksum.
    let mut end: Vec<u8> = Vec::new();
    let mut line = Vec::new();
    loop {
        work.deadline.check()?;
        line.clear();
        (&mut input)
            .take(64 << 20)
            .read_until(b'\n', &mut line)
            .context("the snapshot was cut off")?;
        if line.is_empty() {
            break;
        }
        let message: Message =
            serde_json::from_slice(&line).context("etcd sent something unexpected")?;
        if let Some(error) = message.error {
            bail!(
                "etcd stopped: {}",
                crate::text::clean(&error.to_string(), &[])
            );
        }
        let piece = message.result.map(|r| r.blob).unwrap_or_default();
        let piece = base64::engine::general_purpose::STANDARD.decode(piece)?;
        out.write_all(&piece)?;
        end.extend(piece);
        let sure = end.len().saturating_sub(CHECKSUM);
        hash.update(&end[..sure]);
        end.drain(..sure);
    }
    if end.len() != CHECKSUM || hash.finalize()[..] != end[..] {
        bail!("the snapshot is not complete: its checksum is wrong");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;
    use crate::stop::Deadline;
    use std::path::Path;

    #[test]
    fn only_a_complete_snapshot_is_good() {
        let data = vec![7; 1000];
        let sum = Sha256::digest(&data).to_vec();
        let message = |blob: &[u8]| {
            let blob = base64::engine::general_purpose::STANDARD.encode(blob);
            format!("{{\"result\":{{\"remaining_bytes\":\"1\",\"blob\":\"{blob}\"}}}}\n")
        };
        let work = Work {
            deadline: Deadline::none(),
            folder: Path::new(""),
        };
        let all = [message(&data[..990]), message(&data[990..]), message(&sum)];
        let mut out = Vec::new();
        copy(all.concat().as_bytes(), &mut out, &work).unwrap();
        assert_eq!(out, [data, sum].concat());
        for cut in [0, 1, 2] {
            assert!(copy(all[..cut].concat().as_bytes(), &mut Vec::new(), &work).is_err());
        }
        let failed = format!("{}{{\"error\":{{\"message\":\"no\"}}}}\n", all[0]);
        assert!(copy(failed.as_bytes(), &mut Vec::new(), &work).is_err());
    }
}
