//! Path confinement for everything the importer reads.
//!
//! A browser's own files (`Local State`, `profiles.ini`) are user-writable and name profile
//! directories, so a name from them is never joined onto a path unchecked. Every read goes
//! through a [`Root`]: a known user-data directory, held open from the moment it is found. Below
//! it, each component is opened relative to the directory above it with `O_NOFOLLOW`, so no
//! component may be a symlink, `..` or an absolute path, and a directory swapped for a symlink
//! after a check cannot redirect a later open. A file is read through a [`Pinned`]: the open
//! directory that holds it and its name there. It must be a regular file with one link (a hard
//! link would name a file outside the root) within a size limit, checked on the open descriptor.
use super::sources::lexical_normalize;
use nix::{
    errno::Errno,
    fcntl::{AtFlags, OFlag, open, openat},
    sys::stat::{FileStat, Mode, SFlag, fstat, fstatat},
};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The path leaves the root through `..`, an absolute component, a symlink or a hard link.
    Escapes,
    /// A component is missing or is not the kind of entry the walk needs.
    Missing,
    /// A file is larger than the limit for it.
    TooLarge,
    Io,
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::Missing,
            _ => Self::Io,
        }
    }
}

impl From<Errno> for Refusal {
    fn from(errno: Errno) -> Self {
        match errno {
            // A symlink where `O_NOFOLLOW` forbids one.
            Errno::ELOOP => Self::Escapes,
            Errno::ENOENT | Errno::ENOTDIR => Self::Missing,
            _ => Self::Io,
        }
    }
}

const DIRECTORY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
/// `O_NONBLOCK`: a FIFO in a file's place must not hang the open.
const REGULAR: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_CLOEXEC);

fn kind(stat: &FileStat) -> SFlag {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
}

fn is_regular(stat: &FileStat) -> bool {
    kind(stat) == SFlag::S_IFREG
}

/// The entry `name` in `directory` without following it, for telling a symlink from a
/// missing or wrong-kind entry after an open refused it.
fn entry(directory: &OwnedFd, name: &OsStr) -> Result<FileStat, Refusal> {
    let stat = fstatat(directory.as_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if kind(&stat) == SFlag::S_IFLNK {
        return Err(Refusal::Escapes);
    }
    Ok(stat)
}

/// The one-component names of `relative`, or `Escapes` for `..`, a root or a prefix.
fn names(relative: &Path) -> Result<Vec<&OsStr>, Refusal> {
    relative
        .components()
        .filter_map(|component| match component {
            Component::CurDir => None,
            Component::Normal(name) => Some(Ok(name)),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                Some(Err(Refusal::Escapes))
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct Root {
    /// The source's own user-data directory, as against an alternate install (Snap, Flatpak).
    primary: bool,
    /// The directory as configured (what listings are reported relative to).
    configured: PathBuf,
    /// Its location with the ancestors resolved, for matching absolute paths a source names.
    real: PathBuf,
    /// The directory itself, opened once. Every read below it starts here.
    directory: Arc<OwnedFd>,
}

impl Root {
    /// The configured directory itself may not be a symlink: it is opened `O_NOFOLLOW`. Its
    /// ancestors are the user's own layout (a home or config directory kept on another disk).
    pub fn open(configured: &Path, primary: bool) -> Option<Self> {
        let directory = open(configured, DIRECTORY, Mode::empty()).ok()?;
        let real = std::fs::canonicalize(configured).ok()?;
        Some(Self {
            primary,
            configured: lexical_normalize(configured),
            real,
            directory: Arc::new(directory),
        })
    }

    pub fn is_primary(&self) -> bool {
        self.primary
    }

    pub fn configured(&self) -> &Path {
        &self.configured
    }

    /// Reads an absolute path a source file named back as a path relative to this root, or
    /// `None` when it is not inside it.
    pub fn relative(&self, absolute: &Path) -> Option<PathBuf> {
        let normal = lexical_normalize(absolute);
        normal
            .strip_prefix(&self.configured)
            .or_else(|_| normal.strip_prefix(&self.real))
            .ok()
            .map(Path::to_path_buf)
    }

    /// Opens each directory of `names` in turn below the root, never following a symlink.
    fn walk(&self, names: &[&OsStr]) -> Result<Arc<OwnedFd>, Refusal> {
        let mut current = self.directory.clone();
        for name in names {
            let next = match openat(current.as_fd(), *name, DIRECTORY, Mode::empty()) {
                Ok(next) => next,
                // `O_DIRECTORY | O_NOFOLLOW` reports a symlink as "not a directory".
                Err(errno) => {
                    entry(&current, name)?;
                    return Err(errno.into());
                }
            };
            current = Arc::new(next);
        }
        Ok(current)
    }

    /// The directory at `relative`, held open.
    pub fn open_dir(&self, relative: &Path) -> Result<Arc<OwnedFd>, Refusal> {
        self.walk(&names(relative)?)
    }

    /// The regular file at `relative`: the open directory holding it and its name there. The
    /// file itself is opened (and checked) when it is read.
    pub fn pin(&self, relative: &Path) -> Result<Pinned, Refusal> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(Refusal::Missing)?;
        let pinned = Pinned {
            directory: self.walk(parents)?,
            name: (*name).to_owned(),
            path: self.configured.join(relative),
        };
        // An early answer for listings, without opening the file (an unreadable one still
        // exists); reads check the descriptor they open.
        if !is_regular(&entry(&pinned.directory, &pinned.name)?) {
            return Err(Refusal::Missing);
        }
        Ok(pinned)
    }

    /// `relative` joined onto the configured root, after opening each component on the way.
    /// `want_dir` selects whether the last component must be a directory or a regular file.
    pub fn resolve(&self, relative: &Path, want_dir: bool) -> Result<PathBuf, Refusal> {
        if want_dir {
            self.open_dir(relative)?;
        } else {
            self.pin(relative)?;
        }
        Ok(self.configured.join(relative))
    }

    pub fn dir(&self, relative: &Path) -> Result<PathBuf, Refusal> {
        self.resolve(relative, true)
    }

    pub fn file(&self, relative: &Path) -> Result<PathBuf, Refusal> {
        self.resolve(relative, false)
    }
}

/// A file named inside a directory that is held open: whatever happens to the path above it
/// later, opening it opens this directory's entry.
#[derive(Debug, Clone)]
pub struct Pinned {
    directory: Arc<OwnedFd>,
    name: OsString,
    /// Where it was found, for messages and tests. Never reopened.
    path: PathBuf,
}

impl Pinned {
    /// A file outside any [`Root`], for a caller that vouches for the directory holding it (a
    /// private copy, a test fixture). Its directory may be reached through symlinks; the file
    /// itself may not be one.
    pub fn at(path: &Path) -> Result<Self, Refusal> {
        let name = path.file_name().ok_or(Refusal::Missing)?.to_owned();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let directory = open(
            parent,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self {
            directory: Arc::new(directory),
            name,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn name(&self) -> &OsStr {
        &self.name
    }

    /// The entry `suffix` names beside this one, in the same open directory (a `-wal` log).
    pub fn sibling(&self, suffix: &str) -> Self {
        let mut name = self.name.clone();
        name.push(suffix);
        Self {
            directory: self.directory.clone(),
            path: self.path.with_file_name(&name),
            name,
        }
    }

    fn open_file(&self) -> Result<File, Refusal> {
        Ok(File::from(openat(
            self.directory.as_fd(),
            self.name.as_os_str(),
            REGULAR,
            Mode::empty(),
        )?))
    }

    /// Opens the file: a regular file with a single link, no larger than `max_bytes`.
    pub fn open(&self, max_bytes: u64) -> Result<File, Refusal> {
        let file = self.open_file()?;
        checked(&file, max_bytes)?;
        Ok(file)
    }

    pub fn read_bounded(&self, max_bytes: u64) -> Result<Vec<u8>, Refusal> {
        read_all(self.open(max_bytes)?, max_bytes)
    }
}

/// The checks on an open descriptor: what it is, how many names it has, how large it is.
fn checked(file: &File, max_bytes: u64) -> Result<u64, Refusal> {
    let stat = fstat(file.as_fd())?;
    if !is_regular(&stat) {
        return Err(Refusal::Missing);
    }
    // A second name may lie outside the root; the directory walk only vouches for this one.
    if stat.st_nlink != 1 {
        return Err(Refusal::Escapes);
    }
    let size = u64::try_from(stat.st_size).map_err(|_| Refusal::Io)?;
    if size > max_bytes {
        return Err(Refusal::TooLarge);
    }
    Ok(size)
}

fn read_all(file: File, max_bytes: u64) -> Result<Vec<u8>, Refusal> {
    let mut bytes = Vec::new();
    // The size was checked on the descriptor; the read limit also holds if the file grows.
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(Refusal::TooLarge);
    }
    Ok(bytes)
}

/// Opens a regular file without following a symlink at the last component, with the same
/// checks as [`Pinned::open`].
pub fn open_regular(path: &Path, max_bytes: u64) -> Result<File, Refusal> {
    Pinned::at(path)?.open(max_bytes)
}

pub fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, Refusal> {
    Pinned::at(path)?.read_bounded(max_bytes)
}

/// Copies `input` (already opened and checked) into `destination`, created owner-only, within
/// `max_bytes`, and says how many bytes it copied.
pub fn copy_open(input: File, destination: &Path, max_bytes: u64) -> Result<u64, Refusal> {
    let mut input = input.take(max_bytes + 1);
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)?;
    let copied = io::copy(&mut input, &mut output)?;
    output.flush()?;
    if copied > max_bytes {
        return Err(Refusal::TooLarge);
    }
    let mut permissions = output.metadata()?.permissions();
    permissions.set_mode(0o600);
    output.set_permissions(permissions)?;
    Ok(copied)
}

/// Copies each opened file into its destination, all of them within `max_bytes` together. The
/// limit is spent as bytes are copied, not as sizes were measured: files that kept growing after
/// they were opened (a browser still writing its database and log) stop at it together.
pub fn copy_together(files: Vec<(File, PathBuf)>, max_bytes: u64) -> Result<(), Refusal> {
    let mut left = max_bytes;
    for (file, destination) in files {
        left -= copy_open(file, &destination, left)?;
    }
    Ok(())
}

/// Copies a regular file into `destination` (created owner-only), within `max_bytes`.
pub fn copy_bounded(source: &Path, destination: &Path, max_bytes: u64) -> Result<(), Refusal> {
    copy_open(open_regular(source, max_bytes)?, destination, max_bytes).map(drop)
}
