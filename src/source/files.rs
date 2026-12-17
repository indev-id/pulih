//! Files and folders, such as uploads or a Docker volume.

use super::{Restore, Work, attributes};
use anyhow::{Context, Result, bail};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, EntryType, Header};
use walkdir::WalkDir;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub paths: Vec<PathBuf>,
    /// Patterns such as `*.log` or `**/node_modules`.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Leave out what is mounted inside, such as `/proc` in `/`.
    #[serde(default)]
    pub one_filesystem: bool,
}

impl Config {
    /// As a target, the only path is the folder to unpack into.
    pub fn at(path: &str) -> Self {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.into());
        Self {
            paths: vec![path],
            exclude: Vec::new(),
            one_filesystem: false,
        }
    }

    pub fn check(&self) -> Result<()> {
        if self.paths.is_empty() {
            bail!("paths is empty");
        }
        for path in &self.paths {
            let plain = path
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
            if !path.is_absolute() || !plain {
                bail!("{} must be a full path, starting with /", path.display());
            }
        }
        self.excluded().map(drop)
    }

    pub fn describe(&self) -> String {
        let all: Vec<String> = self.paths.iter().map(|p| p.display().to_string()).collect();
        all.join(", ")
    }

    /// Whether a folder is saved by this.
    pub fn contains(&self, folder: &Path) -> bool {
        let Ok(folder) = folder.canonicalize() else {
            return false;
        };
        let out = self
            .excluded()
            .is_ok_and(|e| folder.ancestors().any(|f| e.is_match(f)));
        !out && self
            .paths
            .iter()
            .filter_map(|p| p.canonicalize().ok())
            .any(|p| {
                folder.starts_with(&p) && !(self.one_filesystem && device(&p) != device(&folder))
            })
    }

    fn excluded(&self) -> Result<GlobSet> {
        let mut set = GlobSetBuilder::new();
        for pattern in &self.exclude {
            // `*.log` means at any depth. A pattern with a slash means exactly that.
            let full = if pattern.contains('/') {
                pattern.clone()
            } else {
                format!("**/{pattern}")
            };
            set.add(
                GlobBuilder::new(&full)
                    .literal_separator(true)
                    .build()
                    .with_context(|| format!("exclude: `{pattern}` is not a valid pattern"))?,
            );
        }
        Ok(set.build()?)
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        let excluded = self.excluded()?;
        let mut tar = Builder::new(out);
        let mut warnings = Warnings::default();
        let mut links = Links::new();
        // A missing path is a mistake, and known before the work. A file that disappears is not.
        for root in &self.paths {
            fs::symlink_metadata(root)
                .with_context(|| format!("cannot read {}", root.display()))?;
        }
        for root in &self.paths {
            let walk = WalkDir::new(root)
                .same_file_system(self.one_filesystem)
                .sort_by_file_name()
                .into_iter();
            // A path inside another one has its own turn. Twice could not be restored.
            let wanted = |path: &Path| {
                !excluded.is_match(path) && (path == root || !self.paths.iter().any(|p| p == path))
            };
            for entry in walk.filter_entry(|e| wanted(e.path())) {
                work.deadline.check()?;
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e)
                        if e.io_error().map(io::Error::kind) == Some(io::ErrorKind::NotFound) =>
                    {
                        warnings.vanished += 1;
                        continue;
                    }
                    Err(e) => return Err(e).context("cannot read a folder"),
                };
                // The program must not back up its own unfinished work.
                if entry.path() == work.folder {
                    continue;
                }
                match append(&mut tar, entry.path(), &mut links, &mut warnings) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => warnings.vanished += 1,
                    result => {
                        result
                            .with_context(|| format!("cannot save {}", entry.path().display()))?;
                    }
                }
            }
        }
        tar.finish()?;
        Ok(warnings.list())
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let folder = &self.paths[0];
        fs::create_dir_all(folder)
            .with_context(|| format!("cannot create {}", folder.display()))?;
        if !restore.overwrite && fs::read_dir(folder)?.next().is_some() {
            bail!(
                "{} is not empty, and nothing was changed. Choose an empty folder, or use \
                 --overwrite",
                folder.display()
            );
        }
        let mut archive = Archive::new(input);
        archive.set_preserve_permissions(true);
        archive.set_preserve_mtime(true);
        archive.set_overwrite(restore.overwrite);
        // Only root can give files to other users.
        archive.set_preserve_ownerships(rustix::process::geteuid().is_root());
        // Folders go last: a read-only one would refuse its own files.
        let mut folders = Vec::new();
        let mut lost = attributes::Lost::default();
        for entry in archive.entries()? {
            restore.work.deadline.check()?;
            let mut entry = entry.context("the archive is damaged")?;
            let path = entry.path()?.into_owned();
            if entry.header().entry_type().is_dir() {
                folders.push(entry);
                continue;
            }
            let hard_link = entry.header().entry_type().is_hard_link();
            // `unpack_in` refuses paths that lead out of the folder.
            let written = entry
                .unpack_in(folder)
                .or_else(|e| {
                    // It replaces files, but not with a hard link. By now it has checked the path.
                    if !(hard_link && restore.overwrite && e.kind() == io::ErrorKind::AlreadyExists)
                    {
                        return Err(e);
                    }
                    fs::remove_file(inside(folder, &path))?;
                    entry.unpack_in(folder)
                })
                .with_context(|| format!("cannot write {}", path.display()))?;
            if !written {
                bail!("the archive has a path that leads out of the folder");
            }
            attributes::restore(&mut entry, &inside(folder, &path), &mut lost)?;
        }
        folders.sort_by_key(|f| std::cmp::Reverse(f.path_bytes().len()));
        for mut entry in folders {
            let path = inside(folder, &entry.path()?);
            if !entry.unpack_in(folder)? {
                bail!("the archive has a path that leads out of the folder");
            }
            attributes::restore(&mut entry, &path, &mut lost)?;
        }
        Ok(lost.warning().into_iter().collect())
    }

    pub fn test(&self) -> Result<String> {
        for path in &self.paths {
            let metadata =
                fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
            if metadata.is_dir() {
                fs::read_dir(path).with_context(|| format!("cannot read {}", path.display()))?;
            } else {
                File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
            }
        }
        Ok(format!("{} can be read", self.describe()))
    }
}

/// Files with more than one name, and the name they were saved with.
type Links = HashMap<(u64, u64), PathBuf>;

fn device(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.dev())
}

/// Where `unpack_in` writes a path.
fn inside(folder: &Path, path: &Path) -> PathBuf {
    let names = path
        .components()
        .filter(|c| matches!(c, Component::Normal(_)));
    folder.join(names.collect::<PathBuf>())
}

#[derive(Default)]
struct Warnings {
    vanished: u64,
    changed: u64,
    special: u64,
}

impl Warnings {
    fn list(&self) -> Vec<String> {
        [
            (self.vanished, "files disappeared while they were read"),
            (self.changed, "files became shorter while they were read"),
            (self.special, "sockets, pipes or devices were left out"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, text)| format!("{n} {text}"))
        .collect()
    }
}

fn append(
    tar: &mut Builder<&mut dyn Write>,
    path: &Path,
    links: &mut Links,
    warnings: &mut Warnings,
) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    let kind = metadata.file_type();
    // Without the first slash, so it can be unpacked anywhere.
    let Ok(name) = path.strip_prefix("/") else {
        return Err(io::Error::other("not a full path"));
    };
    if name.as_os_str().is_empty() {
        return Ok(());
    }
    let mut header = Header::new_gnu();
    header.set_metadata(&metadata);
    header.set_mtime(u64::try_from(metadata.mtime()).unwrap_or(0));
    if kind.is_symlink() {
        header.set_entry_type(EntryType::Symlink);
        header.set_size(0);
        return tar.append_link(&mut header, name, fs::read_link(path)?);
    }
    if kind.is_dir() {
        header.set_size(0);
        attributes::save(tar, path)?;
        return tar.append_data(&mut header, name, io::empty());
    }
    if !kind.is_file() || kind.is_fifo() {
        warnings.special += 1;
        return Ok(());
    }
    let id = (metadata.dev(), metadata.ino());
    if let Some(first) = links.get(&id) {
        header.set_entry_type(EntryType::Link);
        header.set_size(0);
        return tar.append_link(&mut header, name, first);
    }
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    header.set_size(size);
    // Nothing may fail between this and the file, or the next file would get them.
    attributes::save(tar, path)?;
    // The size is already written, so exactly this many bytes must follow.
    let mut exact = Exact {
        inner: file,
        left: size,
        short: false,
    };
    tar.append_data(&mut header, name, &mut exact)?;
    warnings.changed += u64::from(exact.short);
    if metadata.nlink() > 1 {
        links.insert(id, name.into());
    }
    Ok(())
}

/// Reads exactly the promised size, with zeros when the file became shorter.
struct Exact<R> {
    inner: R,
    left: u64,
    short: bool,
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let mut n = if self.short {
            0
        } else {
            self.inner.read(&mut buf[..want])?
        };
        if n == 0 {
            self.short = true;
            buf[..want].fill(0);
            n = want;
        }
        self.left -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;
    use crate::stop::Deadline;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn restore_to<'a>(work: &'a Path, overwrite: bool) -> Restore<'a> {
        Restore {
            work: Work {
                deadline: Deadline::none(),
                folder: work,
            },
            overwrite,
            extra: &[],
            database: None,
            extension: "tar",
            again: &|| bail!("not needed"),
        }
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("data");
        fs::create_dir_all(root.join("sub/node_modules")).unwrap();
        fs::write(root.join("a.txt"), "hello").unwrap();
        fs::write(root.join("sub/x.log"), "noise").unwrap();
        fs::write(root.join("sub/node_modules/x"), "noise").unwrap();
        let long = "n".repeat(180);
        fs::write(root.join(&long), "long").unwrap();
        symlink("a.txt", root.join("link")).unwrap();
        fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(root.join("sub/keep"), "kept").unwrap();
        fs::set_permissions(root.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();

        let config = Config {
            paths: vec![root.clone()],
            exclude: vec!["*.log".into(), "node_modules".into()],
            one_filesystem: true,
        };
        config.check().unwrap();
        assert!(config.contains(&root.join("sub")) && !config.contains(dir.path()));
        assert!(!config.contains(&root.join("sub/node_modules")));
        let mut data = Vec::new();
        let restore = restore_to(dir.path(), false);
        assert!(config.dump(&mut data, &restore.work).unwrap().is_empty());

        let target = dir.path().join("out");
        let place = Config::at(target.to_str().unwrap());
        place.restore(&mut &data[..], &restore).unwrap();
        let copy = target.join(root.strip_prefix("/").unwrap());
        assert_eq!(fs::read_to_string(copy.join("link")).unwrap(), "hello");
        assert!(copy.join("link").is_symlink());
        assert_eq!(fs::read_to_string(copy.join(&long)).unwrap(), "long");
        assert_eq!(fs::read_to_string(copy.join("sub/keep")).unwrap(), "kept");
        assert!(!copy.join("sub/x.log").exists() && !copy.join("sub/node_modules").exists());
        let mode = |p: &str| fs::metadata(copy.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("a.txt"), mode("sub")), (0o640, 0o555));

        // A second time would mix two states.
        assert!(place.restore(&mut &data[..], &restore).is_err());
        for p in [root.join("sub"), copy.join("sub")] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        place
            .restore(&mut &data[..], &restore_to(dir.path(), true))
            .unwrap();
        fs::set_permissions(copy.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn links_and_attributes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("data");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a"), "one").unwrap();
        fs::hard_link(root.join("a"), root.join("sub/b")).unwrap();
        fs::write(root.join("c"), "plain").unwrap();
        let set = |path: &str, name: &str, value: &[u8]| {
            let flags = rustix::fs::XattrFlags::empty();
            rustix::fs::lsetxattr(root.join(path), name, value, flags)
        };
        // Not every filesystem has them.
        let supported = set("a", "user.plain", b"1").is_ok();
        // This one tries to pass as another line of the archive.
        let evil = b"x\n20 path=../../escape\n";
        if supported {
            set("a", "user.evil=%", evil).unwrap();
            set("sub", "user.folder", b"2").unwrap();
            fs::set_permissions(root.join("a"), fs::Permissions::from_mode(0o444)).unwrap();
        }
        let config = Config {
            // One inside the other.
            paths: vec![root.clone(), root.join("sub")],
            exclude: Vec::new(),
            one_filesystem: false,
        };
        let mut data = Vec::new();
        let restore = restore_to(dir.path(), false);
        assert!(config.dump(&mut data, &restore.work).unwrap().is_empty());

        let target = dir.path().join("out");
        let place = Config::at(target.to_str().unwrap());
        let copy = target.join(root.strip_prefix("/").unwrap());
        for overwrite in [false, true] {
            let restore = restore_to(dir.path(), overwrite);
            let lost = place.restore(&mut &data[..], &restore).unwrap();
            assert!(lost.is_empty(), "{lost:?}");
            let inode = |p: &str| fs::metadata(copy.join(p)).unwrap().ino();
            assert_eq!(inode("a"), inode("sub/b"));
            assert_eq!(fs::read_to_string(copy.join("sub/b")).unwrap(), "one");
            if supported {
                let get = |p: &str, name| attributes::get(&copy.join(p), name).unwrap();
                assert_eq!(get("a", "user.plain"), b"1");
                assert_eq!(get("a", "user.evil=%"), evil);
                assert_eq!(get("sub", "user.folder"), b"2");
                assert!(attributes::get(&copy.join("c"), "user.plain").is_err());
                let mode = fs::metadata(copy.join("a")).unwrap().mode();
                assert_eq!(mode & 0o777, 0o444);
            }
        }
    }

    #[test]
    fn an_archive_cannot_write_outside() {
        let dir = tempfile::tempdir().unwrap();
        let mut header = Header::new_gnu();
        header.as_old_mut().name[..9].copy_from_slice(b"../escape");
        header.set_size(1);
        header.set_mode(0o644);
        header.set_cksum();
        let mut tar = Builder::new(Vec::new());
        tar.append(&header, &b"x"[..]).unwrap();
        let data = tar.into_inner().unwrap();
        let place = Config::at(dir.path().join("out").to_str().unwrap());
        assert!(
            place
                .restore(&mut &data[..], &restore_to(dir.path(), false))
                .is_err()
        );
        assert!(!dir.path().join("escape").exists());
    }

    #[test]
    fn a_file_that_shrinks() {
        let mut exact = Exact {
            inner: &b"ab"[..],
            left: 4,
            short: false,
        };
        let mut out = Vec::new();
        exact.read_to_end(&mut out).unwrap();
        assert_eq!((out.as_slice(), exact.short), (&b"ab\0\0"[..], true));
    }

    #[test]
    fn missing_paths_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::at(dir.path().join("no").to_str().unwrap());
        let restore = restore_to(dir.path(), false);
        assert!(config.dump(&mut Vec::new(), &restore.work).is_err());
    }
}
