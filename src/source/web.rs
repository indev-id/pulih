//! What the sources have in common that are reached over HTTP: the login, certificates and errors.

use crate::{http, text};
use anyhow::{Context, Result, anyhow};
use base64::Engine;
use percent_encoding::percent_decode_str;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use ureq::http::{Method, Request, Response};
use ureq::{AsSendBody, Body, SendBody};
use url::Url;

/// Certificates, for servers that do not have one that everybody knows.
#[derive(Debug, Default)]
pub struct Files<'a> {
    pub ca: Option<&'a PathBuf>,
    pub certificate: Option<&'a PathBuf>,
    pub key: Option<&'a PathBuf>,
}

pub struct Api {
    agent: ureq::Agent,
    /// Without the login.
    base: Url,
    pub user: Option<String>,
    pub password: Option<String>,
    headers: Vec<(String, String)>,
    secrets: Vec<String>,
}

/// Only `https://`, except in a private network. Errors never repeat the URL, because of its
/// password.
pub fn check(url: &str) -> Result<()> {
    http::check_url(url).context("url")
}

impl Api {
    pub fn new(url: &str, files: &Files) -> Result<Self> {
        check(url)?;
        let mut base = Url::parse(url)?;
        let decode = |text: &str| -> Result<Option<String>> {
            let text = percent_decode_str(text)
                .decode_utf8()
                .ok()
                .context("url has invalid characters")?;
            Ok(Some(text.into_owned()).filter(|t| !t.is_empty()))
        };
        let user = decode(base.username())?;
        let password = decode(base.password().unwrap_or_default())?;
        let _ = base.set_username("");
        let _ = base.set_password(None);
        Ok(Self {
            agent: http::agent_with(files.ca, files.certificate.zip(files.key))?,
            base,
            user,
            secrets: password.iter().cloned().collect(),
            password,
            headers: Vec::new(),
        })
    }

    /// Sends the login of the URL in the usual way.
    pub fn basic(mut self) -> Self {
        if let Some(user) = &self.user {
            let login = format!("{user}:{}", self.password.as_deref().unwrap_or_default());
            let login = base64::engine::general_purpose::STANDARD.encode(login);
            self.headers
                .push(("authorization".into(), format!("Basic {login}")));
        }
        self
    }

    /// A header that proves who we are.
    pub fn secret_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self.secrets.push(value.into());
        self
    }

    /// The first part of the path, which says for example which database is meant.
    pub fn first(&self) -> Result<Option<String>> {
        let part = self.base.path().trim_matches('/');
        let part = percent_decode_str(part).decode_utf8()?.into_owned();
        Ok(Some(part).filter(|p| !p.is_empty()))
    }

    /// `path` starts with a slash, and replaces the one of the URL.
    pub fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: impl AsSendBody,
    ) -> Result<Response<Body>> {
        let mut request = Request::builder()
            .method(method)
            .uri(self.base.join(path)?.as_str());
        let own = self.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()));
        for (name, value) in own.chain(headers.iter().copied()) {
            request = request.header(name, value);
        }
        let request = request
            .body(body)
            .map_err(|_| anyhow!("the request is not valid"))?;
        let response = self
            .agent
            .run(request)
            .map_err(|e| anyhow!("{}", http::explain(&e)))?;
        if response.status().is_success() {
            return Ok(response);
        }
        Err(self.refusal(response))
    }

    fn refusal(&self, response: Response<Body>) -> anyhow::Error {
        let status = response.status().as_u16();
        let mut text = Vec::new();
        let _ = response
            .into_body()
            .into_reader()
            .take(1 << 16)
            .read_to_end(&mut text);
        let text = text::clean(&String::from_utf8_lossy(&text), &self.secrets);
        anyhow::Error::new(Refused { status, text })
    }

    /// `None` when the server doesn't have it, such as an older version.
    pub fn get_found(&self, path: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        match self.get(path) {
            Ok(response) => read(response, limit).map(Some),
            Err(e) if e.downcast_ref::<Refused>().is_some_and(|r| r.status == 404) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn get(&self, path: &str) -> Result<Response<Body>> {
        self.send(Method::GET, path, &[], ())
    }

    /// A whole answer, up to `limit` bytes.
    pub fn get_bytes(&self, path: &str, limit: u64) -> Result<Vec<u8>> {
        read(self.get(path)?, limit)
    }

    /// Streams what `input` has.
    pub fn upload(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        input: &mut dyn Read,
    ) -> Result<Response<Body>> {
        self.send(method, path, headers, SendBody::from_reader(input))
    }

    pub fn clean(&self, text: &str) -> String {
        text::clean(text, &self.secrets)
    }
}

/// The server answered, but not with success.
#[derive(Debug)]
pub struct Refused {
    pub status: u16,
    text: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.status {
            300..400 => write!(
                f,
                "the server sends us to another address; use that one in `url`"
            ),
            code if self.text.is_empty() => write!(f, "the server answered {code}"),
            code => write!(f, "the server answered {code}: {}", self.text),
        }
    }
}

impl std::error::Error for Refused {}

pub fn read(response: Response<Body>, limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(limit + 1)
        .read_to_end(&mut data)
        .context("the connection broke")?;
    if data.len() as u64 > limit {
        return Err(anyhow!("the answer is longer than {}", text::size(limit)));
    }
    Ok(data)
}

pub fn copy(response: Response<Body>, out: &mut dyn Write) -> Result<()> {
    // Fails when the connection ends before the answer does.
    io::copy(&mut response.into_body().into_reader(), out).context("the download was cut off")?;
    Ok(())
}
