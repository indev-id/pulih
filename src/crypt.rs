//! Compression and encryption. A backup is a zstd stream inside an age file, so the standard
//! `age` and `zstd` programs open it too.

use crate::config::Encryption;
use age::secrecy::ExposeSecret;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::str::FromStr;

type Recipient = Box<dyn age::Recipient + Send>;
type Identity = Box<dyn age::Identity>;

const AGE_MAGIC: &[u8] = b"age-encryption.org/";

/// Counts and hashes what is written.
pub struct Hashed<W> {
    inner: W,
    hash: Sha256,
    size: u64,
}

impl<W: Write> Hashed<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            size: 0,
        }
    }

    pub fn finish(mut self) -> io::Result<(W, u64, String)> {
        self.inner.flush()?;
        let hash = crate::text::hex(&self.hash.finalize());
        Ok((self.inner, self.size, hash))
    }
}

impl<W: Write> Write for Hashed<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

enum Layer<W: Write> {
    Age(age::stream::StreamWriter<W>),
    Plain(W),
}

impl<W: Write> Write for Layer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Age(w) => w.write(buf),
            Self::Plain(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Age(w) => w.flush(),
            Self::Plain(w) => w.flush(),
        }
    }
}

type Output<W> = Hashed<BufWriter<W>>;

/// Compresses and encrypts everything written to it.
pub struct Sealer<W: Write>(zstd::Encoder<'static, Layer<Output<W>>>);

pub struct Sealed {
    pub size: u64,
    pub sha256: String,
}

impl<W: Write> Sealer<W> {
    /// Without recipients the result is only compressed.
    pub fn new(output: W, recipients: &[Recipient], level: i32) -> Result<Self> {
        let output = Hashed::new(BufWriter::with_capacity(1 << 17, output));
        let layer = if recipients.is_empty() {
            Layer::Plain(output)
        } else {
            let all = recipients.iter().map(|r| r.as_ref() as &dyn age::Recipient);
            Layer::Age(age::Encryptor::with_recipients(all)?.wrap_output(output)?)
        };
        let mut encoder = zstd::Encoder::new(layer, level)?;
        encoder.include_checksum(true)?;
        Ok(Self(encoder))
    }

    /// Must be called, or the end of the backup is missing.
    pub fn finish(self) -> Result<(W, Sealed)> {
        let output = match self.0.finish()? {
            Layer::Age(w) => w.finish()?,
            Layer::Plain(w) => w,
        };
        let (buffer, size, sha256) = output.finish()?;
        let inner = buffer.into_inner().map_err(|e| e.into_error())?;
        Ok((inner, Sealed { size, sha256 }))
    }
}

impl<W: Write> Write for Sealer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Decrypts and decompresses. A file that should be `encrypted` and is not is refused: without any
/// key, somebody could have put it there.
pub fn open<'a>(input: impl Read + 'a, keys: &Keys, encrypted: bool) -> Result<Box<dyn Read + 'a>> {
    let mut input = BufReader::with_capacity(1 << 17, input);
    let start = io::BufRead::fill_buf(&mut input)?;
    if !start.starts_with(AGE_MAGIC) {
        if encrypted {
            bail!("the file is not encrypted, but it should be. Somebody may have changed it");
        }
        return Ok(Box::new(zstd::Decoder::with_buffer(input)?));
    }
    if keys.0.is_empty() {
        bail!(
            "the backup is encrypted, and there is no private key here. Use --key FILE, or set \
             `encryption.key_file`"
        );
    }
    let plain = age::Decryptor::new_buffered(input)
        .context("the encrypted file is damaged")?
        .decrypt(keys.0.iter().map(|k| k.as_ref() as &dyn age::Identity))
        .map_err(|e| match e {
            age::DecryptError::NoMatchingKeys => {
                anyhow::anyhow!(
                    "this private key does not fit. The backup was made for another one"
                )
            }
            e => anyhow::anyhow!("cannot decrypt: {e}"),
        })?;
    Ok(Box::new(zstd::Decoder::new(plain)?))
}

/// The private keys that can open backups. There may be none on a server that only makes them.
#[derive(Default)]
pub struct Keys(Vec<Identity>);

impl Keys {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut keys: Vec<Identity> = Vec::new();
        for line in lines(text) {
            // The line is secret, so errors do not repeat it.
            if let Ok(key) = age::pq::Identity::from_str(line) {
                keys.push(Box::new(key));
            } else if let Ok(key) = age::x25519::Identity::from_str(line) {
                keys.push(Box::new(key));
            } else {
                bail!("a line is not an age private key (AGE-SECRET-KEY-...)");
            }
        }
        if keys.is_empty() {
            bail!("there is no private key in it");
        }
        Ok(Self(keys))
    }

    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the key {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("the key {}", path.display()))
    }

    /// The key from the command line, or else from the configuration, if there is one.
    pub fn load(explicit: Option<&Path>, config: Option<&Encryption>) -> Result<Self> {
        if let Some(path) = explicit {
            return Self::read(path);
        }
        match config {
            Some(Encryption { key: Some(key), .. }) => Self::parse(key).context("encryption.key"),
            // It is fine, and safer, when the file was moved away.
            Some(Encryption {
                key_file: Some(path),
                ..
            }) if path.exists() => Self::read(path),
            _ => Ok(Self::default()),
        }
    }
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

/// Classic keys still work, for people who have one. New ones are always hybrid.
#[expect(deprecated, reason = "existing keys must keep working")]
pub fn recipients(text: &str) -> Result<Vec<Recipient>> {
    lines(text)
        .map(|line| -> Result<Recipient> {
            if line.starts_with("AGE-SECRET-KEY") {
                bail!("a private key (AGE-SECRET-KEY-...) is used where the public one belongs");
            }
            if let Ok(key) = age::pq::Recipient::from_str(line) {
                return Ok(Box::new(key));
            }
            if let Ok(key) = age::x25519::Recipient::from_str(line) {
                return Ok(Box::new(key));
            }
            let start: String = line.chars().take(20).collect();
            bail!("`{start}…` is not an age public key (age1...)");
        })
        .collect()
}

pub struct KeyPair {
    pub public: String,
    /// The content of the key file.
    pub private_file: String,
}

/// A hybrid key: safe against today's computers, and against the quantum computers that could
/// read stolen backups in the future.
pub fn generate() -> KeyPair {
    let key = age::pq::Identity::generate();
    let public = key.to_public().to_string();
    let private_file = format!(
        "# The private key for Pulih backups. Without it nobody can open them, including you.\n\
         # Keep a copy away from this server. It also works with age 1.3 or newer.\n{}\n",
        key.to_string().expose_secret()
    );
    KeyPair {
        public,
        private_file,
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    fn seal(data: &[u8], to: &[Recipient]) -> (Vec<u8>, Sealed) {
        let mut sealer = Sealer::new(Vec::new(), to, 3).unwrap();
        sealer.write_all(data).unwrap();
        sealer.finish().unwrap()
    }

    fn unseal(data: &[u8], keys: &Keys) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        open(data, keys, data.starts_with(AGE_MAGIC))?.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn round_trip() {
        let pair = generate();
        let keys = Keys::parse(&pair.private_file).unwrap();
        let data = "pulih ".repeat(100_000).into_bytes();
        let (sealed, info) = seal(&data, &recipients(&pair.public).unwrap());
        assert_eq!(info.size, sealed.len() as u64);
        assert_eq!(info.sha256, crate::text::hex(&Sha256::digest(&sealed)));
        assert_eq!(unseal(&sealed, &keys).unwrap(), data);
        assert!(!sealed.windows(5).any(|w| w == b"pulih"));
    }

    #[test]
    fn wrong_damaged_and_shortened() {
        let pair = generate();
        let keys = Keys::parse(&pair.private_file).unwrap();
        // Does not compress, so it has several encrypted blocks.
        let mut data = vec![0; 300_000];
        getrandom::fill(&mut data).unwrap();
        let (sealed, _) = seal(&data, &recipients(&pair.public).unwrap());

        let other = Keys::parse(&generate().private_file).unwrap();
        let error = unseal(&sealed, &other).unwrap_err().to_string();
        assert!(error.contains("another one"), "{error}");
        assert!(unseal(&sealed, &Keys::default()).is_err());

        let mut damaged = sealed.clone();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 1;
        assert!(unseal(&damaged, &keys).is_err());
        for cut in [1, 1000, 100_000] {
            assert!(unseal(&sealed[..sealed.len() - cut], &keys).is_err());
        }
    }

    #[test]
    fn unencrypted() {
        let (sealed, _) = seal(b"hello", &[]);
        assert_eq!(unseal(&sealed, &Keys::default()).unwrap(), b"hello");
        assert!(open(&sealed[..], &Keys::default(), true).is_err());
    }

    #[test]
    #[expect(deprecated, reason = "existing keys must keep working")]
    fn classic_keys_and_mistakes() {
        let key = age::x25519::Identity::generate();
        let to = recipients(&key.to_public().to_string()).unwrap();
        let (sealed, _) = seal(b"hello", &to);
        let secret = key.to_string();
        let keys = Keys::parse(secret.expose_secret()).unwrap();
        assert_eq!(unseal(&sealed, &keys).unwrap(), b"hello");

        let error = recipients(secret.expose_secret()).err().unwrap();
        assert!(!error.to_string().contains(secret.expose_secret()));
        assert!(Keys::parse("# only a comment").is_err());
    }
}
