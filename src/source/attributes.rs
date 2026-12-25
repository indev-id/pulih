//! What a file has besides its permissions: ACLs, capabilities and other extended attributes.

use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD as BASE64};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, percent_encode};
use rustix::fs::{XattrFlags, lgetxattr, lgetxattr_query, llistxattr, llistxattr_query, lsetxattr};
use rustix::io::Errno;
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tar::{Builder, Entry};

/// The way of GNU tar, with the value as it is.
const PLAIN: &str = "SCHILY.xattr.";
/// The way of bsdtar, with an encoded name and value.
const ENCODED: &str = "LIBARCHIVE.xattr.";

/// Writes the attributes of a file in front of it. They belong to whatever is written next.
pub fn save(tar: &mut Builder<&mut dyn Write>, path: &Path) -> io::Result<()> {
    let mut lines = Vec::new();
    for name in list(path)? {
        if !wanted(&name) {
            continue;
        }
        let value = match get(path, &name) {
            Ok(value) => value,
            // Removed in between.
            Err(Errno::NODATA) => continue,
            Err(e) => return Err(e.into()),
        };
        // A line break in a value could pass as another line, such as another path for the file.
        let odd = value.contains(&b'\n') || name.contains(['=', '\n']);
        lines.push(if odd {
            let name = percent_encode(name.as_bytes(), NON_ALPHANUMERIC);
            let value = BASE64.encode(value).into_bytes();
            (format!("{ENCODED}{name}"), value)
        } else {
            (format!("{PLAIN}{name}"), value)
        });
    }
    if lines.is_empty() {
        return Ok(());
    }
    tar.append_pax_extensions(lines.iter().map(|(k, v)| (k.as_str(), v.as_slice())))
}

/// Attributes that the new place does not take, which is no reason to stop.
#[derive(Default)]
pub struct Lost {
    count: u64,
    first: String,
}

impl Lost {
    pub fn warning(self) -> Option<String> {
        (self.count > 0).then(|| {
            format!(
                "{} attributes could not be set, such as {}. Some need root, or another filesystem",
                self.count, self.first
            )
        })
    }
}

/// Sets the attributes after the owner, because a change of the owner removes capabilities.
pub fn restore<R: Read>(entry: &mut Entry<R>, path: &Path, lost: &mut Lost) -> io::Result<()> {
    let Some(lines) = entry.pax_extensions()? else {
        return Ok(());
    };
    for line in lines {
        let line = line?;
        let Ok(key) = line.key() else { continue };
        let (name, value) = if let Some(name) = key.strip_prefix(PLAIN) {
            (name.to_owned(), line.value_bytes().to_vec())
        } else if let Some(name) = key.strip_prefix(ENCODED) {
            let name = percent_decode_str(name).decode_utf8_lossy().into_owned();
            (
                name,
                BASE64
                    .decode(line.value_bytes())
                    .map_err(io::Error::other)?,
            )
        } else {
            continue;
        };
        if !wanted(&name) {
            continue;
        }
        if let Err(e) = set(path, &name, &value) {
            lost.count += 1;
            if lost.first.is_empty() {
                lost.first = format!("{name} of {} ({e})", path.display());
            }
        }
    }
    Ok(())
}

fn set(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    let set = || lsetxattr(path, name, value, XattrFlags::empty());
    if set() != Err(Errno::ACCESS) {
        return Ok(set()?);
    }
    // The file is read-only, even for its owner.
    let mode = fs::symlink_metadata(path)?.permissions().mode();
    fs::set_permissions(path, Permissions::from_mode(mode | 0o200))?;
    let result = set();
    fs::set_permissions(path, Permissions::from_mode(mode))?;
    Ok(result?)
}

/// Not the labels of SELinux and others: they belong to the system, which can set them again.
fn wanted(name: &str) -> bool {
    if cfg!(target_os = "macos") {
        return name != "com.apple.provenance";
    }
    name.starts_with("user.")
        || (name.starts_with("trusted.") && !name.starts_with("trusted.overlay."))
        || [
            "security.capability",
            "system.posix_acl_access",
            "system.posix_acl_default",
        ]
        .contains(&name)
}

fn list(path: &Path) -> io::Result<Vec<String>> {
    let names = match read(|| llistxattr_query(path), |buf| llistxattr(path, buf)) {
        Ok(names) => names,
        // This filesystem has none.
        Err(Errno::NOTSUP) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let names = names.split(|b| *b == 0).filter(|n| !n.is_empty());
    Ok(names
        .filter_map(|n| String::from_utf8(n.into()).ok())
        .collect())
}

pub fn get(path: &Path, name: &str) -> Result<Vec<u8>, Errno> {
    read(
        || lgetxattr_query(path, name),
        |buf| lgetxattr(path, name, buf),
    )
}

/// Asks for the size first, and again when it grew in between.
fn read(
    size: impl Fn() -> Result<usize, Errno>,
    ask: impl Fn(&mut [u8]) -> Result<usize, Errno>,
) -> Result<Vec<u8>, Errno> {
    loop {
        let mut data = vec![0; size()?];
        if data.is_empty() {
            return Ok(data);
        }
        match ask(&mut data) {
            Ok(n) => {
                data.truncate(n);
                return Ok(data);
            }
            Err(Errno::RANGE) => {}
            Err(e) => return Err(e),
        }
    }
}
