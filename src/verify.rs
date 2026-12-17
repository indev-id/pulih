//! Downloads a backup again and checks it, without restoring it.

use crate::backup::check_content;
use crate::catalog::Found;
use crate::config::Config;
use crate::crypt::{self, Keys};
use crate::state::State;
use crate::text;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::rc::Rc;

/// Hashes what is read, so one pass is enough to check and to decrypt.
pub struct HashReader<R> {
    inner: R,
    hash: Rc<RefCell<(Sha256, u64)>>,
}

impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if crate::stop::stopped() {
            return Err(io::Error::other("stopped"));
        }
        let n = self.inner.read(buf)?;
        let mut hash = self.hash.borrow_mut();
        hash.0.update(&buf[..n]);
        hash.1 += n as u64;
        Ok(n)
    }
}

/// The checksum from when the backup was made here is stronger than the one next to the backup,
/// because somebody who can change one file there can change both.
pub fn check_origin(found: &Found, config: &Config, state: &State) -> Result<()> {
    let manifest = &found.manifest;
    match state.sha256(&manifest.id)? {
        Some(known) if known == manifest.sha256 => Ok(()),
        Some(_) => bail!(
            "{} in {} is not the backup that was made here. Somebody may have changed it",
            manifest.id,
            found.storage_name
        ),
        // Anybody who can write to the storage could have put it there, without any key.
        None if config.encryption.enabled && !manifest.encrypted => bail!(
            "{} in {} is not encrypted, although encryption is on, and it is not in the history of \
             this computer. Somebody may have put it there. If you know that it is yours, set \
             `encryption: {{enabled: false}}` for this restore",
            manifest.id,
            found.storage_name
        ),
        None => Ok(()),
    }
}

/// The description says whether the file is encrypted. The file must agree.
fn open<'a>(found: &Found, raw: impl Read + 'a, keys: &Keys) -> Result<Box<dyn Read + 'a>> {
    crypt::open(raw, keys, found.manifest.encrypted)
}

/// Decrypts the backup into `out`, and fails at the end when the checksum is wrong.
pub fn decrypt_to(found: &Found, keys: &Keys, out: &mut dyn Write) -> Result<()> {
    let manifest = &found.manifest;
    let hash = Rc::new(RefCell::new((Sha256::new(), 0)));
    let raw = HashReader {
        inner: found.storage.read(&manifest.key(), 0)?,
        hash: hash.clone(),
    };
    {
        let mut plain = open(found, raw, keys)?;
        let mut start = [0; 16];
        let mut filled = 0;
        while filled < start.len() {
            match plain
                .read(&mut start[filled..])
                .context("the backup is damaged")?
            {
                0 => break,
                n => filled += n,
            }
        }
        check_content(manifest, filled as u64, &start[..filled])?;
        out.write_all(&start[..filled])?;
        let size = filled as u64 + io::copy(&mut plain, out).context("the backup is damaged")?;
        if size != manifest.original_size {
            bail!(
                "the backup has {size} bytes of data instead of {}",
                manifest.original_size
            );
        }
    }
    check_hash(found, &hash)
}

/// Copies the stored file as it is, still encrypted.
pub fn copy_to(found: &Found, out: &mut dyn Write) -> Result<()> {
    let hash = Rc::new(RefCell::new((Sha256::new(), 0)));
    let mut raw = HashReader {
        inner: found.storage.read(&found.manifest.key(), 0)?,
        hash: hash.clone(),
    };
    io::copy(&mut raw, out).context("cannot download the backup")?;
    check_hash(found, &hash)
}

fn check_hash(found: &Found, hash: &RefCell<(Sha256, u64)>) -> Result<()> {
    let (hash, size) = hash.borrow().clone();
    if size != found.manifest.size || text::hex(&hash.finalize()) != found.manifest.sha256 {
        bail!(
            "the file in {} is damaged: its checksum is wrong",
            found.storage_name
        );
    }
    Ok(())
}

/// Returns what was checked.
pub fn verify(found: &Found, config: &Config, keys: &Keys, state: &State) -> Result<&'static str> {
    check_origin(found, config, state)?;
    if found.manifest.encrypted && keys.is_empty() {
        copy_to(found, &mut io::sink())?;
        return Ok("checksum is right; not decrypted, because the private key is not here");
    }
    decrypt_to(found, keys, &mut io::sink())?;
    Ok("checksum is right, and it can be decrypted")
}
