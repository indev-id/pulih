//! Consul and Vault (also OpenBao). Both give a snapshot of everything with one request, and take
//! it back with another.

use super::web::{self, Api, Files};
use super::{Restore, Work};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::io::{Read, Write};
use std::path::PathBuf;
use ureq::http::Method;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    /// Needs the right to make snapshots.
    pub token: Option<String>,
    pub ca_file: Option<PathBuf>,
}

/// What differs between the two.
pub struct Product {
    name: &'static str,
    header: &'static str,
    snapshot: &'static str,
    restore: (Method, &'static str),
    /// Answers only when the token is right.
    test: &'static str,
}

pub const CONSUL: Product = Product {
    name: "Consul",
    header: "x-consul-token",
    snapshot: "/v1/snapshot",
    restore: (Method::PUT, "/v1/snapshot"),
    test: "/v1/agent/self",
};

pub const VAULT: Product = Product {
    name: "Vault",
    header: "x-vault-token",
    snapshot: "/v1/sys/storage/raft/snapshot",
    // Also when the snapshot is of another cluster, which is what a new server is.
    restore: (Method::POST, "/v1/sys/storage/raft/snapshot-force"),
    test: "/v1/sys/storage/raft/configuration",
};

impl Config {
    pub fn at(url: &str, old: Option<&Self>) -> Self {
        Self {
            url: url.into(),
            token: old.and_then(|o| o.token.clone()),
            ca_file: old.and_then(|o| o.ca_file.clone()),
        }
    }

    pub fn check(&self) -> Result<()> {
        web::check(&self.url)
    }

    fn api(&self, product: &Product) -> Result<Api> {
        let files = Files {
            ca: self.ca_file.as_ref(),
            ..Files::default()
        };
        let api = Api::new(&self.url, &files)?;
        // The one in the URL wins, so that --to can bring its own.
        let token = api.password.clone().or_else(|| self.token.clone());
        Ok(match token {
            Some(token) => api.secret_header(product.header, &token),
            None => api,
        })
    }

    pub fn dump(&self, product: &Product, out: &mut dyn Write, _: &Work) -> Result<Vec<String>> {
        web::copy(self.api(product)?.get(product.snapshot)?, out)?;
        Ok(Vec::new())
    }

    pub fn restore(
        &self,
        product: &Product,
        input: &mut dyn Read,
        restore: &Restore,
    ) -> Result<Vec<String>> {
        if !restore.overwrite {
            bail!(
                "this replaces everything in {}, and nothing was changed. Use --overwrite if you \
                 want that",
                product.name
            );
        }
        let (method, path) = product.restore.clone();
        self.api(product)?.upload(method, path, &[], input)?;
        Ok(if product.name == "Vault" {
            vec!["unseal it with the keys of the server that the backup was made of".into()]
        } else {
            Vec::new()
        })
    }

    pub fn test(&self, product: &Product) -> Result<String> {
        self.api(product)?
            .get_bytes(product.test, 64 << 20)
            .with_context(|| format!("{} refuses", product.name))?;
        Ok(format!("{} answers", product.name))
    }
}
