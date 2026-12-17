//! Splits a Redis or Valkey snapshot (RDB) into its keys. Values are not decoded, only their
//! length is found, because the server takes them as they are with `RESTORE`.

use anyhow::{Context, Result, bail};
use std::io::Read;

/// Larger than what a server accepts by default.
const MAX_STRING: u64 = 1 << 30;

pub struct Key {
    pub database: u64,
    pub name: Vec<u8>,
    /// Milliseconds since 1970, or 0 for never.
    pub expires: u64,
    /// What `RESTORE` wants.
    pub payload: Vec<u8>,
}

pub enum Item {
    Key(Key),
    /// The source code of a library of functions.
    Functions(Vec<u8>),
}

/// Reads, and remembers what was read while `keep` is set.
struct Input<R> {
    inner: R,
    kept: Option<Vec<u8>>,
}

enum Length {
    Plain(u64),
    /// A string in a special, shorter form.
    Special(u8),
}

impl<R: Read> Input<R> {
    fn bytes(&mut self, count: u64) -> Result<Vec<u8>> {
        if count > MAX_STRING {
            bail!("the snapshot is damaged: a value of {count} bytes");
        }
        let mut data = Vec::new();
        (&mut self.inner).take(count).read_to_end(&mut data)?;
        if data.len() as u64 != count {
            bail!("the snapshot ends too early");
        }
        if let Some(kept) = &mut self.kept {
            kept.extend_from_slice(&data);
        }
        Ok(data)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.bytes(N as u64)?.try_into().ok().context("too short")
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn encoded_length(&mut self) -> Result<Length> {
        let first = self.byte()?;
        Ok(match first >> 6 {
            0 => Length::Plain(u64::from(first & 0x3f)),
            1 => Length::Plain(u64::from(first & 0x3f) << 8 | u64::from(self.byte()?)),
            2 if first == 0x80 => Length::Plain(u32::from_be_bytes(self.array()?).into()),
            2 if first == 0x81 => Length::Plain(u64::from_be_bytes(self.array()?)),
            3 => Length::Special(first & 0x3f),
            _ => bail!("the snapshot is damaged: a length of kind {first}"),
        })
    }

    fn length(&mut self) -> Result<u64> {
        match self.encoded_length()? {
            Length::Plain(n) => Ok(n),
            Length::Special(_) => bail!("the snapshot is damaged: no length"),
        }
    }

    fn string(&mut self) -> Result<Vec<u8>> {
        match self.encoded_length()? {
            Length::Plain(n) => self.bytes(n),
            Length::Special(0) => Ok(i8::from_le_bytes(self.array()?).to_string().into()),
            Length::Special(1) => Ok(i16::from_le_bytes(self.array()?).to_string().into()),
            Length::Special(2) => Ok(i32::from_le_bytes(self.array()?).to_string().into()),
            Length::Special(3) => {
                let (short, long) = (self.length()?, self.length()?);
                let data = self.bytes(short)?;
                lzf(&data, usize::try_from(long.min(MAX_STRING))?)
            }
            Length::Special(kind) => bail!("the snapshot is damaged: a string of kind {kind}"),
        }
    }

    fn strings(&mut self, count: u64) -> Result<()> {
        for _ in 0..count {
            self.string()?;
        }
        Ok(())
    }

    fn lengths(&mut self, count: u64) -> Result<()> {
        for _ in 0..count {
            self.length()?;
        }
        Ok(())
    }

    /// Reads over one value of the given type.
    fn value(&mut self, kind: u8) -> Result<()> {
        match kind {
            // String, and everything that is packed into one string.
            0 | 9..=13 | 16 | 17 | 20 => self.strings(1),
            // List, set and quicklist.
            1 | 2 | 14 => {
                let count = self.length()?;
                self.strings(count)
            }
            // Sorted set with scores as text.
            3 => {
                for _ in 0..self.length()? {
                    self.string()?;
                    let size = self.byte()?;
                    if size < 253 {
                        self.bytes(size.into())?;
                    }
                }
                Ok(())
            }
            // Hash.
            4 => {
                let count = self.length()?;
                self.strings(count.saturating_mul(2))
            }
            // Sorted set with binary scores.
            5 => {
                for _ in 0..self.length()? {
                    self.string()?;
                    self.bytes(8)?;
                }
                Ok(())
            }
            7 => {
                self.length()?;
                self.module()
            }
            // Quicklist of packed lists.
            18 => {
                for _ in 0..self.length()? {
                    self.length()?;
                    self.string()?;
                }
                Ok(())
            }
            15 | 19 | 21 | 26 | 27 => self.stream(kind),
            // Hash whose fields can expire, in Valkey.
            22 => {
                for _ in 0..self.length()? {
                    self.strings(2)?;
                    self.bytes(8)?;
                }
                Ok(())
            }
            // The same in Redis.
            24 => {
                self.bytes(8)?;
                for _ in 0..self.length()? {
                    self.length()?;
                    self.strings(2)?;
                }
                Ok(())
            }
            25 => {
                self.bytes(8)?;
                self.strings(1)
            }
            kind => bail!("{}", unknown(kind)),
        }
    }

    fn module(&mut self) -> Result<()> {
        loop {
            match self.length()? {
                0 => return Ok(()),
                1 | 2 => self.lengths(1)?,
                3 => drop(self.bytes(4)?),
                4 => drop(self.bytes(8)?),
                5 => self.strings(1)?,
                kind => bail!("the snapshot is damaged: module data of kind {kind}"),
            }
        }
    }

    fn stream(&mut self, kind: u8) -> Result<()> {
        let nodes = self.length()?;
        self.strings(nodes.saturating_mul(2))?;
        // The count and the last ID, and since Redis 7 two more IDs and a counter.
        self.lengths(if kind >= 19 { 8 } else { 3 })?;
        for _ in 0..self.length()? {
            self.string()?;
            self.lengths(if kind >= 19 { 3 } else { 2 })?;
            for _ in 0..self.length()? {
                self.bytes(16 + 8)?;
                self.length()?;
            }
            for _ in 0..self.length()? {
                self.string()?;
                self.bytes(if kind >= 21 { 16 } else { 8 })?;
                let pending = self.length()?;
                for _ in 0..pending {
                    self.bytes(16)?;
                }
            }
            // Since Redis 8: entries that a consumer gave back.
            if kind >= 27 {
                for _ in 0..self.length()? {
                    self.bytes(16)?;
                }
            }
        }
        // Since Redis 8: IDs that producers used, to notice duplicates.
        if kind >= 26 {
            self.lengths(2)?;
            for _ in 0..self.length()? {
                self.string()?;
                for _ in 0..self.length()? {
                    self.string()?;
                    self.lengths(2)?;
                }
            }
            self.lengths(2)?;
        }
        Ok(())
    }
}

fn unknown(kind: u8) -> String {
    format!(
        "the snapshot has data of type {kind}, which this version of Pulih cannot load into a \
         running server. Use `pulih download`, and start the server with that file as its dump.rdb"
    )
}

/// Calls `item` for everything in the snapshot.
pub fn read(input: impl Read, mut item: impl FnMut(Item) -> Result<()>) -> Result<()> {
    let mut input = Input {
        inner: input,
        kept: None,
    };
    let start = input.bytes(9)?;
    // "REDIS0011", or "VALKEY080" since Valkey 9.
    let version = ["REDIS", "VALKEY"]
        .iter()
        .find_map(|magic| start.strip_prefix(magic.as_bytes()))
        .and_then(|v| std::str::from_utf8(v).ok()?.parse::<u16>().ok())
        .context("the backup is not a Redis snapshot")?;
    let (mut database, mut expires) = (0, 0);
    loop {
        match input.byte()? {
            255 => return Ok(()),
            254 => database = input.length()?,
            253 => expires = u64::from(u32::from_le_bytes(input.array()?)) * 1000,
            252 => expires = u64::from_le_bytes(input.array()?),
            251 => input.lengths(2)?,
            250 => input.strings(2)?,
            249 => drop(input.byte()?),
            248 => input.lengths(1)?,
            247 => {
                input.length()?;
                input.module()?;
            }
            245 => item(Item::Functions(input.string()?))?,
            244 => input.lengths(3)?,
            kind @ 236..=243 => bail!("{}", unknown(kind)),
            kind => {
                let name = input.string()?;
                input.kept = Some(vec![kind]);
                input.value(kind)?;
                let mut payload = input.kept.take().unwrap_or_default();
                payload.extend(version.to_le_bytes());
                payload.extend(crc64(&payload).to_le_bytes());
                item(Item::Key(Key {
                    database,
                    name,
                    expires: std::mem::take(&mut expires),
                    payload,
                }))?;
            }
        }
    }
}

/// The compression that Redis uses for strings.
fn lzf(input: &[u8], length: usize) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut rest = input.iter().copied();
    let mut next = || rest.next().context("a compressed string is damaged");
    while out.len() < length {
        let control = usize::from(next()?);
        if control < 32 {
            for _ in 0..=control {
                out.push(next()?);
            }
            continue;
        }
        let mut count = control >> 5;
        if count == 7 {
            count += usize::from(next()?);
        }
        let back = ((control & 0x1f) << 8 | usize::from(next()?)) + 1;
        let start = out
            .len()
            .checked_sub(back)
            .context("a compressed string is damaged")?;
        for i in start..start + count + 2 {
            out.push(out[i]);
        }
    }
    if out.len() != length {
        bail!("a compressed string is damaged");
    }
    Ok(out)
}

/// The "Jones" variant, as in Redis.
fn crc64(data: &[u8]) -> u64 {
    const TABLE: [u64; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u64;
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 1 == 1 {
                    crc >> 1 ^ 0x95ac_9329_ac4b_c9b5
                } else {
                    crc >> 1
                };
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    data.iter()
        .fold(0, |crc, byte| TABLE[(crc as u8 ^ byte) as usize] ^ crc >> 8)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn checksum() {
        // The example in the source code of Redis.
        assert_eq!(crc64(b"123456789"), 0xe9c6_d914_c4b8_d9ca);
    }

    #[test]
    fn compressed_strings() {
        // "a", then 9 more copied from one step back.
        assert_eq!(lzf(&[0, b'a', 0xe0, 0, 0], 10).unwrap(), b"aaaaaaaaaa");
        assert!(lzf(&[0xe0, 0, 5], 10).is_err());
        assert!(lzf(&[0], 10).is_err());
    }

    #[test]
    fn splits_keys() {
        let mut data = b"REDIS0011".to_vec();
        data.extend([250, 1, b'v', 1, b'1', 254, 2, 251, 2, 1]);
        data.extend([252, 5, 0, 0, 0, 0, 0, 0, 0]);
        data.extend([0, 1, b'k', 0xc0, 42]); // the string 42 as a number
        data.extend([1, 1, b'l', 2, 1, b'a', 1, b'b', 255]);
        let mut keys = Vec::new();
        read(&data[..], |item| {
            if let Item::Key(key) = item {
                keys.push(key);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!((keys[0].database, keys[0].expires), (2, 5));
        assert_eq!(keys[0].payload[..5], [0, 0xc0, 42, 11, 0]);
        assert_eq!((keys[1].name.as_slice(), keys[1].expires), (&b"l"[..], 0));
        for cut in 0..data.len() {
            assert!(read(&data[..cut], |_| Ok(())).is_err());
        }
    }
}
