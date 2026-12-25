//! The one place that talks HTTP.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use ureq::tls::{Certificate, ClientCert, PemItem, PrivateKey, RootCerts, TlsConfig, parse_pem};

/// The certificates of the system are trusted, so a company's own ones work too.
pub fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let tls = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier);
        build(tls.build(), Duration::from_secs(120))
    })
}

fn build(tls: TlsConfig, silence: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(concat!("pulih/", env!("CARGO_PKG_VERSION")))
        // No redirects: a secret in a request must not travel to another host.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(20)))
        // Big files take long. What must not happen is silence.
        .timeout_per_read(Some(silence))
        .timeout_per_write(Some(silence))
        .build()
        .into()
}

/// For databases, which may have certificates of their own and can think for long. With `ca`, only
/// that one is trusted. `own` is our certificate and its key.
pub fn agent_with(ca: Option<&PathBuf>, own: Option<(&PathBuf, &PathBuf)>) -> Result<ureq::Agent> {
    let read = |path: &PathBuf| {
        std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))
    };
    let certificates = |path: &PathBuf| -> Result<Vec<Certificate<'static>>> {
        let all: Vec<_> = parse_pem(&read(path)?)
            .filter_map(|item| match item {
                Ok(PemItem::Certificate(c)) => Some(c),
                _ => None,
            })
            .collect();
        if all.is_empty() {
            bail!("{} has no certificate", path.display());
        }
        Ok(all)
    };
    let roots = match ca {
        Some(path) => RootCerts::new_with_certs(&certificates(path)?),
        None => RootCerts::PlatformVerifier,
    };
    let mut tls = TlsConfig::builder().root_certs(roots);
    if let Some((certificate, key)) = own {
        let private = PrivateKey::from_pem(&read(key)?)
            .map_err(|_| anyhow!("{} has no private key", key.display()))?;
        let own = ClientCert::new_with_certs(&certificates(certificate)?, private);
        tls = tls.client_cert(Some(own));
    }
    Ok(build(tls.build(), Duration::from_secs(600)))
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
    url.host()
        .is_some_and(|host| private_host(&host.to_owned()))
}

/// The same for a host on its own.
pub fn is_private_host(host: &str) -> bool {
    // A file name is a socket on this computer.
    host.starts_with('/')
        || match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) => private_host(&url::Host::Ipv4(ip)),
            Ok(std::net::IpAddr::V6(ip)) => private_host(&url::Host::Ipv6(ip)),
            Err(_) => private_host(&url::Host::Domain(host.into())),
        }
}

fn private_host(host: &url::Host) -> bool {
    match host {
        url::Host::Ipv4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        url::Host::Ipv6(ip) => ip.is_loopback() || ip.is_unique_local(),
        url::Host::Domain(name) => {
            !name.contains('.')
                || [".localhost", ".local", ".internal", ".lan", ".svc"]
                    .iter()
                    .any(|end| name.ends_with(end))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{check_url, is_private_host};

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
        for good in ["db", "10.1.2.3", "::1", "fd00::1", "/run/postgresql"] {
            assert!(is_private_host(good), "{good}");
        }
        for bad in ["db.example.com", "8.8.8.8", "2001:4860::1"] {
            assert!(!is_private_host(bad), "{bad}");
        }
    }
}
