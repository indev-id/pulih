//! Amazon S3 and everything that speaks its language: R2, B2, Spaces, MinIO, RustFS and others.

use super::{Entry, Storage, join};
use crate::http;
use crate::retention::Keep;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use chrono::{DateTime, TimeDelta, Utc};
use md5::{Digest, Md5};
use rusty_s3::actions::{
    CompleteMultipartUploadResponse, CreateMultipartUpload, ListObjectsV2, ListObjectsV2Response,
};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::Deserialize;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;
use url::Url;

/// How long a signed request may be used. Only its start counts, not how long it takes.
const SIGNED: Duration = Duration::from_secs(15 * 60);
/// Files above this go in parts.
const PART: u64 = 8 << 20;
const MAX_PARTS: u64 = 10_000;
/// Parts on the way at the same time, as long as they stay below this much memory.
const TOGETHER: u64 = 4;
const MEMORY: u64 = 64 << 20;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bucket: String,
    #[serde(default)]
    pub prefix: String,
    /// For anything but Amazon.
    pub endpoint: Option<String>,
    pub region: Option<String>,
    /// Without keys, the ones of the environment, the pod or the machine are used.
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub session_token: Option<String>,
    /// `false` puts the bucket in the host name. The default fits the endpoint.
    pub path_style: Option<bool>,
    /// Only for storage.
    pub keep: Option<Keep>,
    /// Only for storage: nobody, including Pulih, can delete a backup for this many days.
    pub object_lock_days: Option<u32>,
    /// Only for storage, such as `STANDARD_IA`.
    pub storage_class: Option<String>,
    /// Only for a source: several prefixes instead of `prefix`.
    #[serde(default)]
    pub prefixes: Vec<String>,
    /// Only for a source: patterns of keys to leave out, such as `*.tmp` or `cache/**`.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Only for a source: only objects changed in this time, such as `30d`.
    pub newer_than: Option<String>,
}

impl Config {
    pub fn check(&self) -> Result<()> {
        if self.access_key_id.is_some() != self.secret_access_key.is_some() {
            bail!("access_key_id and secret_access_key belong together");
        }
        if let Some(endpoint) = &self.endpoint {
            http::check_url(endpoint).context("endpoint")?;
        }
        if self.prefix.starts_with('/') || self.prefixes.iter().any(|p| p.starts_with('/')) {
            bail!("a prefix must not start with /");
        }
        if !self.prefix.is_empty() && !self.prefixes.is_empty() {
            bail!("use either prefix or prefixes");
        }
        if let Some(time) = &self.newer_than {
            crate::text::duration(time).context("newer_than")?;
        }
        crate::source::exclusions(&self.exclude)?;
        self.bucket().map(drop)
    }

    fn region(&self) -> String {
        self.region
            .clone()
            .or_else(|| std::env::var("AWS_REGION").ok())
            .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
            .unwrap_or_else(|| "us-east-1".into())
    }

    fn bucket(&self) -> Result<Bucket> {
        let region = self.region();
        let endpoint = match &self.endpoint {
            Some(endpoint) => endpoint.clone(),
            None => format!("https://s3.{region}.amazonaws.com"),
        };
        // Amazon wants the bucket in the host name, but its certificate has no names with dots.
        let path_style = self
            .path_style
            .unwrap_or(self.endpoint.is_some() || self.bucket.contains('.'));
        let style = if path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        Bucket::new(endpoint.parse()?, style, self.bucket.clone(), region)
            .map_err(|e| anyhow!("the bucket or endpoint is not valid: {e}"))
    }
}

#[derive(Debug)]
pub struct Object {
    pub key: String,
    pub size: u64,
    /// `None` when the server didn't say.
    pub modified: Option<DateTime<Utc>>,
}

pub struct S3 {
    config: Config,
    bucket: Bucket,
    session: Mutex<Option<Session>>,
}

struct Session {
    credentials: Arc<Credentials>,
    expires: Option<DateTime<Utc>>,
}

/// A name in lower case, and its value.
pub type Header = (String, String);

type Response = ureq::http::Response<ureq::Body>;

impl S3 {
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            bucket: config.bucket()?,
            config: config.clone(),
            session: Mutex::new(None),
        })
    }

    pub fn prefix(&self) -> &str {
        &self.config.prefix
    }

    pub fn name(&self) -> &str {
        &self.config.bucket
    }

    fn credentials(&self) -> Result<Arc<Credentials>> {
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = session.as_ref() {
            // Renewed early, because a big upload may take a while.
            let fresh = |end: DateTime<Utc>| end - Utc::now() > TimeDelta::minutes(5);
            if s.expires.is_none_or(fresh) {
                return Ok(s.credentials.clone());
            }
        }
        let new = credentials::find(&self.config)?;
        let result = new.credentials.clone();
        *session = Some(new);
        Ok(result)
    }

    /// The key of an object inside the configured prefix.
    fn full(&self, key: &str) -> String {
        join(&self.config.prefix, key)
    }

    /// `None` when the object does not exist.
    pub fn get(&self, key: &str, offset: u64) -> Result<Option<Response>> {
        let credentials = self.credentials()?;
        let url = self.bucket.get_object(Some(&credentials), key).sign(SIGNED);
        let mut request = http::agent().get(url.as_str());
        if offset > 0 {
            request = request.header("range", format!("bytes={offset}-"));
        }
        let response = request.call().map_err(|e| failed(&e))?;
        match response.status().as_u16() {
            404 => {
                let error = refusal(response);
                // A missing bucket is something else than a missing object.
                if error.to_string().contains("NoSuchBucket") {
                    return Err(error);
                }
                Ok(None)
            }
            200 if offset > 0 => bail!("the server cannot continue in the middle of a file"),
            200 | 206 => Ok(Some(response)),
            _ => Err(refusal(response)),
        }
    }

    /// Everything that starts with `prefix`, in pages, so a big bucket does not fill the memory.
    pub fn list(
        &self,
        prefix: &str,
        mut page: impl FnMut(Vec<Object>) -> Result<()>,
    ) -> Result<()> {
        self.pages(prefix, false, &mut |response| {
            let objects = response
                .contents
                .into_iter()
                .map(|o| Object {
                    key: o.key,
                    size: o.size.unwrap_or(0),
                    modified: o
                        .last_modified
                        .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
                        .map(|t| t.with_timezone(&Utc)),
                })
                .collect();
            page(objects)
        })
    }

    fn pages(
        &self,
        prefix: &str,
        only_level: bool,
        page: &mut dyn FnMut(ListObjectsV2Response) -> Result<()>,
    ) -> Result<()> {
        let mut token: Option<String> = None;
        loop {
            let credentials = self.credentials()?;
            let mut action = self.bucket.list_objects_v2(Some(&credentials));
            action.with_prefix(prefix);
            if only_level {
                action.with_delimiter("/");
            }
            if let Some(token) = &token {
                action.with_continuation_token(token.as_str());
            }
            let url = action.sign(SIGNED);
            let text = body(http::agent().get(url.as_str()).call())?;
            let mut response = ListObjectsV2::parse_response(&text)
                .map_err(|e| anyhow!("the list of objects is not valid: {e}"))?;
            let next = response.next_continuation_token.take();
            page(response)?;
            if next.is_none() {
                return Ok(());
            }
            token = next;
        }
    }

    /// The checksum makes the server refuse data that was damaged on the way.
    fn send<'a, A: S3Action<'a>>(
        &self,
        mut action: A,
        headers: &[Header],
        data: &[u8],
    ) -> Result<Response> {
        let md5 = base64::engine::general_purpose::STANDARD.encode(Md5::digest(data));
        let md5 = [("content-md5".to_string(), md5)];
        for (name, value) in headers.iter().chain(&md5) {
            action.headers_mut().insert(name.clone(), value.clone());
        }
        let url = action.sign(SIGNED);
        let mut request = http::agent().put(url.as_str());
        for (name, value) in headers.iter().chain(&md5) {
            request = request.header(name, value);
        }
        success(request.send(data))
    }

    /// Uploads `size` bytes. Only a few parts at a time are in memory.
    pub fn upload(
        &self,
        key: &str,
        input: &mut dyn Read,
        size: u64,
        headers: &[Header],
    ) -> Result<()> {
        // Whole megabytes, because some servers want equal parts.
        let part = PART.max((size / MAX_PARTS + 1).next_multiple_of(1 << 20));
        let mut next = |left: u64| -> Result<Vec<u8>> {
            let mut data = vec![0; usize::try_from(left.min(part))?];
            input.read_exact(&mut data)?;
            Ok(data)
        };
        let credentials = self.credentials()?;
        if size <= part {
            let data = next(size)?;
            return retry(3, || {
                let action = self.bucket.put_object(Some(&credentials), key);
                self.send(action, headers, &data).map(drop)
            });
        }

        let mut action = self.bucket.create_multipart_upload(Some(&credentials), key);
        for (name, value) in headers {
            action.headers_mut().insert(name.clone(), value.clone());
        }
        let url = action.sign(SIGNED);
        let mut request = http::agent().post(url.as_str());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let text = body(request.send_empty())?;
        let upload = CreateMultipartUpload::parse_response(&text)
            .map_err(|e| anyhow!("cannot start the upload: {e}"))?;

        let together = usize::try_from((MEMORY / part).clamp(1, TOGETHER))?;
        let result = self.parts(key, upload.upload_id(), size, together, &mut next);
        if result.is_err() {
            // Unfinished parts cost money.
            let url = self
                .bucket
                .abort_multipart_upload(Some(&credentials), key, upload.upload_id())
                .sign(SIGNED);
            let _ = http::agent().delete(url.as_str()).call();
        }
        result
    }

    fn parts(
        &self,
        key: &str,
        upload: &str,
        size: u64,
        together: usize,
        next: &mut dyn FnMut(u64) -> Result<Vec<u8>>,
    ) -> Result<()> {
        let send = |number: u16, data: &[u8]| {
            retry(3, || {
                let credentials = self.credentials()?;
                let action = self
                    .bucket
                    .upload_part(Some(&credentials), key, number, upload);
                let response = self.send(action, &[], data)?;
                let etag = response.headers().get("etag").and_then(|e| e.to_str().ok());
                Ok(etag.context("the server sent no ETag")?.to_string())
            })
        };
        let mut etags: Vec<String> = Vec::new();
        let mut left = size;
        while left > 0 {
            if crate::stop::stopped() {
                bail!("stopped");
            }
            let mut group = Vec::new();
            while left > 0 && group.len() < together {
                let number = u16::try_from(etags.len() + group.len() + 1)?;
                let data = next(left)?;
                left -= data.len() as u64;
                group.push((number, data));
            }
            let sent = thread::scope(|scope| {
                let tasks: Vec<_> = group
                    .iter()
                    .map(|(number, data)| scope.spawn(|| send(*number, data)))
                    .collect();
                tasks
                    .into_iter()
                    .map(|t| t.join().unwrap_or_else(|_| bail!("an upload failed")))
                    .collect::<Result<Vec<_>>>()
            })?;
            etags.extend(sent);
        }
        let credentials = self.credentials()?;
        let action = self.bucket.complete_multipart_upload(
            Some(&credentials),
            key,
            upload,
            etags.iter().map(String::as_str),
        );
        let url = action.sign(SIGNED);
        let request = http::agent()
            .post(url.as_str())
            .config()
            // Big uploads are put together while we wait.
            .timeout_per_read(Some(Duration::from_secs(600)))
            .build();
        // S3 can answer 200 and then report an error in the text.
        let text = body(request.send(action.body()))?;
        CompleteMultipartUploadResponse::parse(&text)
            .map(drop)
            .map_err(|_| anyhow!("the upload was not completed: {}", short(&text)))
    }

    /// Headers for everything Pulih stores, as opposed to what it restores.
    fn storage_headers(&self) -> Vec<Header> {
        let mut headers = Vec::new();
        if let Some(days) = self.config.object_lock_days {
            let until = Utc::now() + TimeDelta::days(days.into());
            headers.push(("x-amz-object-lock-mode".into(), "COMPLIANCE".into()));
            headers.push((
                "x-amz-object-lock-retain-until-date".into(),
                until.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            ));
        }
        if let Some(class) = &self.config.storage_class {
            headers.push(("x-amz-storage-class".into(), class.clone()));
        }
        headers
    }
}

impl Storage for S3 {
    fn put(&self, key: &str, file: &Path) -> Result<()> {
        let mut input = File::open(file)?;
        let size = input.metadata()?.len();
        self.upload(&self.full(key), &mut input, size, &self.storage_headers())
    }

    fn read(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>> {
        let response = self
            .get(&self.full(key), offset)?
            .with_context(|| format!("{} does not exist", self.describe(key)))?;
        Ok(Box::new(response.into_body().into_reader()))
    }

    fn files(&self, folder: &str) -> Result<Vec<Entry>> {
        let prefix = format!("{}/", self.full(folder));
        let mut files = Vec::new();
        self.pages(&prefix, true, &mut |page| {
            files.extend(page.contents.into_iter().filter_map(|o| {
                let name = o.key.strip_prefix(&prefix).filter(|n| !n.is_empty())?;
                Some(Entry {
                    name: name.to_string(),
                    size: o.size.unwrap_or(0),
                })
            }));
            Ok(())
        })?;
        Ok(files)
    }

    fn folders(&self) -> Result<Vec<String>> {
        let prefix = self.full("");
        let mut folders = Vec::new();
        self.pages(&prefix, true, &mut |page| {
            folders.extend(page.common_prefixes.into_iter().filter_map(|p| {
                let name = p.prefix.strip_prefix(&prefix)?.trim_end_matches('/');
                Some(name.to_string())
            }));
            Ok(())
        })?;
        Ok(folders)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let credentials = self.credentials()?;
        let key = self.full(key);
        let url = self
            .bucket
            .delete_object(Some(&credentials), &key)
            .sign(SIGNED);
        success(http::agent().delete(url.as_str()).call()).map(drop)
    }

    fn link(&self, key: &str, valid: Duration) -> Option<Result<String>> {
        let sign = || -> Result<String> {
            let credentials = self.credentials()?;
            let session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            // A link ends together with the keys that signed it.
            if let Some(end) = session.as_ref().and_then(|s| s.expires)
                && Utc::now() + valid > end
            {
                let left = (end - Utc::now()).num_minutes().max(0);
                bail!(
                    "the keys of this role only work for {left} more minutes, and so would the \
                     link. Use a shorter --expires, or --serve"
                );
            }
            let key = self.full(key);
            let action = self.bucket.get_object(Some(&credentials), &key);
            Ok(action.sign(valid).to_string())
        };
        Some(sign())
    }

    fn describe(&self, key: &str) -> String {
        format!("s3://{}/{}", self.config.bucket, self.full(key))
    }
}

/// Details of an object that are worth keeping.
pub const KEPT_HEADERS: [&str; 5] = [
    "content-type",
    "cache-control",
    "content-disposition",
    "content-encoding",
    "content-language",
];

/// Tries again after a short pause, because networks fail.
pub fn retry<T>(times: u32, mut work: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 1;
    loop {
        match work() {
            Err(_) if attempt < times && !crate::stop::stopped() => {
                crate::stop::sleep(Duration::from_secs(2u64.pow(attempt)));
                attempt += 1;
            }
            result => return result,
        }
    }
}

fn failed(error: &ureq::Error) -> anyhow::Error {
    anyhow!("{}", http::explain(error))
}

fn success(result: Result<Response, ureq::Error>) -> Result<Response> {
    let response = result.map_err(|e| failed(&e))?;
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(refusal(response))
    }
}

fn body(result: Result<Response, ureq::Error>) -> Result<String> {
    success(result)?
        .body_mut()
        .read_to_string()
        .map_err(|e| failed(&e))
}

/// Why the server refused, in its own words.
fn refusal(mut response: Response) -> anyhow::Error {
    let status = response.status().as_u16();
    let text = response.body_mut().read_to_string().unwrap_or_default();
    match (element(&text, "Code"), element(&text, "Message")) {
        (Some(code), message) => anyhow!("the server answered {code}: {}", message.unwrap_or("")),
        _ if status == 301 => anyhow!("the bucket is in another region; set `region`"),
        _ => anyhow!("the server answered {status}"),
    }
}

fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    rest.split_once(&format!("</{name}>")).map(|(v, _)| v)
}

fn short(text: &str) -> String {
    element(text, "Message").unwrap_or("no reason given").into()
}

mod credentials {
    use super::{Config, Session, body, element};
    use crate::http;
    use anyhow::{Context, Result, bail};
    use chrono::{DateTime, Utc};
    use rusty_s3::Credentials;
    use std::env::var;
    use std::sync::Arc;
    use std::time::Duration;

    fn session(
        key: &str,
        secret: &str,
        token: Option<&str>,
        expires: Option<DateTime<Utc>>,
    ) -> Session {
        let credentials = match token {
            Some(token) => Credentials::new_with_token(key, secret, token),
            None => Credentials::new(key, secret),
        };
        Session {
            credentials: Arc::new(credentials),
            expires,
        }
    }

    /// In the same order as Amazon's own tools.
    pub fn find(config: &Config) -> Result<Session> {
        if let (Some(key), Some(secret)) = (&config.access_key_id, &config.secret_access_key) {
            return Ok(session(key, secret, config.session_token.as_deref(), None));
        }
        if let (Ok(key), Ok(secret)) = (var("AWS_ACCESS_KEY_ID"), var("AWS_SECRET_ACCESS_KEY")) {
            let token = var("AWS_SESSION_TOKEN").ok();
            return Ok(session(&key, &secret, token.as_deref(), None));
        }
        if let (Ok(file), Ok(role)) = (var("AWS_WEB_IDENTITY_TOKEN_FILE"), var("AWS_ROLE_ARN")) {
            return service_account(config, &file, &role)
                .context("cannot use the role of the service account");
        }
        machine().context(
            "there are no S3 keys. Set access_key_id and secret_access_key, or give this machine \
             a role",
        )
    }

    /// Kubernetes on Amazon (IRSA): a token of the pod is exchanged for short-lived keys.
    fn service_account(config: &Config, file: &str, role: &str) -> Result<Session> {
        let token = std::fs::read_to_string(file).with_context(|| format!("cannot read {file}"))?;
        let address = var("AWS_ENDPOINT_URL_STS")
            .unwrap_or_else(|_| format!("https://sts.{}.amazonaws.com", config.region()));
        let form = [
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleSessionName", "pulih"),
            ("RoleArn", role),
            ("WebIdentityToken", token.trim()),
        ];
        let text = body(http::agent().post(&address).send_form(form))?;
        let value = |name| element(&text, name).with_context(|| format!("no {name} in the answer"));
        Ok(session(
            value("AccessKeyId")?,
            value("SecretAccessKey")?,
            Some(value("SessionToken")?),
            Some(value("Expiration")?.parse()?),
        ))
    }

    /// The role of an EC2 machine, from its metadata service.
    fn machine() -> Result<Session> {
        let base = var("AWS_EC2_METADATA_SERVICE_ENDPOINT")
            .unwrap_or_else(|_| "http://169.254.169.254".into());
        let base = base.trim_end_matches('/');
        // Outside of Amazon nobody answers, so do not wait long.
        let wait = Some(Duration::from_secs(2));
        let token = http::agent()
            .put(format!("{base}/latest/api/token"))
            .header("x-aws-ec2-metadata-token-ttl-seconds", "300")
            .config()
            .timeout_global(wait)
            .build()
            .send_empty();
        let token = body(token)?;
        let get = |path: &str| {
            let request = http::agent()
                .get(format!(
                    "{base}/latest/meta-data/iam/security-credentials/{path}"
                ))
                .header("x-aws-ec2-metadata-token", &token)
                .config()
                .timeout_global(wait)
                .build();
            body(request.call())
        };
        let roles = get("")?;
        let Some(role) = roles.lines().next().filter(|r| !r.is_empty()) else {
            bail!("this machine has no role");
        };
        let answer: serde_json::Value = serde_json::from_str(&get(role)?)?;
        let value = |name: &str| {
            answer[name]
                .as_str()
                .with_context(|| format!("no {name} in the answer"))
        };
        Ok(session(
            value("AccessKeyId")?,
            value("SecretAccessKey")?,
            Some(value("Token")?),
            Some(value("Expiration")?.parse()?),
        ))
    }
}

/// Whether two addresses are the same bucket and folder, so that a bucket is not copied into
/// itself.
pub fn overlaps(source: &Config, storage: &Config) -> bool {
    let place = |c: &Config| c.endpoint.as_deref().and_then(|e| Url::parse(e).ok());
    // Backups are stored under this, and a source takes every key that starts with its prefix.
    let stored = match storage.prefix.trim_end_matches('/') {
        "" => String::new(),
        prefix => format!("{prefix}/"),
    };
    let prefixes = if source.prefixes.is_empty() {
        std::slice::from_ref(&source.prefix)
    } else {
        &source.prefixes[..]
    };
    source.bucket == storage.bucket
        && place(source) == place(storage)
        && prefixes
            .iter()
            .any(|p| stored.starts_with(p.as_str()) || p.starts_with(&stored))
}
