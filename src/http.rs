//! The one place that talks HTTP.

use anyhow::{Result, bail};
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig};

/// The certificates of the system are trusted, so a company's own ones work too.
pub fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        ureq::Agent::config_builder()
            .tls_config(tls)
            .user_agent(concat!("pulih/", env!("CARGO_PKG_VERSION")))
            // No redirects: a secret in a request must not travel to another host.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(20)))
            // Big files take long. What must not happen is silence.
            .timeout_per_read(Some(Duration::from_secs(120)))
            .timeout_per_write(Some(Duration::from_secs(120)))
            .build()
            .into()
    })
}

/// Never shows the error as it is: it can contain the address, and that can be a secret.
pub fn explain(error: &ureq::Error) -> String {
    match error {
        ureq::Error::Timeout(_) => "no answer in time".into(),
        ureq::Error::HostNotFound => "the host was not found".into(),
        ureq::Error::BadUri(_) => "the address is not valid".into(),
        ureq::Error::Rustls(e) => format!("no secure connection: {e}"),
        ureq::Error::Io(e) => format!("the connection failed: {e}"),
        ureq::Error::ConnectionFailed => "the connection failed".into(),
        _ => "the request failed".into(),
    }
}

/// Sends JSON and expects success.
pub fn post(url: &str, headers: &[(&str, &str)], body: &Value) -> Result<()> {
    let mut request = agent()
        .post(url)
        .config()
        .timeout_global(Some(Duration::from_secs(30)))
        .build();
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    finish(request.send_json(body))
}

pub fn ping(url: &str) -> Result<()> {
    let request = agent()
        .get(url)
        .config()
        .timeout_global(Some(Duration::from_secs(20)))
        .build();
    finish(request.call())
}

fn finish(result: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<()> {
    match result {
        Ok(response) if response.status().is_success() => Ok(()),
        Ok(response) => bail!("the server answered {}", response.status().as_u16()),
        Err(e) => bail!("{}", explain(&e)),
    }
}

/// Secrets and backups may only travel encrypted, or inside this computer or private network.
pub fn check_url(url: &str) -> Result<()> {
    match url::Url::parse(url) {
        Ok(url) if url.scheme() == "https" && url.has_host() => Ok(()),
        Ok(url) if url.scheme() == "http" && is_private(&url) => Ok(()),
        Ok(url) if url.scheme() == "http" => {
            bail!(
                "http:// is not encrypted and only allowed inside a private network; use https://"
            )
        }
        _ => bail!("the address must start with https://"),
    }
}

/// Addresses that the internet does not route, and names without a public ending.
fn is_private(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local(),
        Some(url::Host::Domain(name)) => {
            !name.contains('.')
                || [".localhost", ".local", ".internal", ".lan", ".svc"]
                    .iter()
                    .any(|end| name.ends_with(end))
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::check_url;

    #[test]
    fn only_private_networks_may_skip_encryption() {
        for good in [
            "https://s3.example.com",
            "http://localhost:9000",
            "http://minio:9000",
            "http://10.0.0.4:9000",
            "http://minio.storage.svc",
            "http://minio.storage.svc.cluster.local:9000",
        ] {
            assert!(check_url(good).is_ok(), "{good}");
        }
        for bad in [
            "http://s3.example.com",
            "http://8.8.8.8",
            "http://localhost.evil.test",
            "ftp://a",
            "minio:9000",
            "",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }
}
