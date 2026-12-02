//! Path confinement for everything the importer reads.
//!
//! A browser's own files (`Local State`, `profiles.ini`) are user-writable and name profile
//! directories, so a name from them is never joined onto a path unchecked. Every read goes
//! through a [`Root`]: a known user-data directory whose real location was resolved once, and
//! below which no component may be a symlink, `..` or an absolute path. The final file is opened
//! with `O_NOFOLLOW` and its size is checked on the open descriptor, so a swap between check and
//! open cannot lead out of the root or past a size limit.
use super::sources::lexical_normalize;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The path leaves the root through `..`, an absolute component or a symlink.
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

#[derive(Debug, Clone)]
pub struct Root {
    /// The source's own user-data directory, as against an alternate install (Snap, Flatpak).
    primary: bool,
    /// The directory as configured (what listings are reported relative to).
    configured: PathBuf,
    /// Where it really is. The user may keep a root on another disk behind a symlink; that is
    /// their own choice and is resolved here, once. Nothing below it may be a symlink.
    real: PathBuf,
}

impl Root {
    pub fn open(configured: &Path, primary: bool) -> Option<Self> {
        let real = std::fs::canonicalize(configured).ok()?;
        std::fs::metadata(&real).ok()?.is_dir().then(|| Self {
            primary,
            configured: lexical_normalize(configured),
            real,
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

    /// `relative` joined onto the real root, after checking each component on the way down.
    /// `want_dir` selects whether the last component must be a directory or a regular file.
    pub fn resolve(&self, relative: &Path, want_dir: bool) -> Result<PathBuf, Refusal> {
        let mut current = self.real.clone();
        let mut components = relative.components().peekable();
        while let Some(component) = components.next() {
            let name = match component {
                Component::CurDir => continue,
                Component::Normal(name) => name,
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(Refusal::Escapes);
                }
            };
            current.push(name);
            let metadata = std::fs::symlink_metadata(&current)?;
            let last = components.peek().is_none();
            if metadata.file_type().is_symlink() {
                return Err(Refusal::Escapes);
            }
            let ok = if last && !want_dir {
                metadata.is_file()
            } else {
                metadata.is_dir()
            };
            if !ok {
                return Err(Refusal::Missing);
            }
        }
        if relative
            .components()
            .all(|c| matches!(c, Component::CurDir))
            && !want_dir
        {
            return Err(Refusal::Missing);
        }
        Ok(current)
    }

    pub fn dir(&self, relative: &Path) -> Result<PathBuf, Refusal> {
        self.resolve(relative, true)
    }

    pub fn file(&self, relative: &Path) -> Result<PathBuf, Refusal> {
        self.resolve(relative, false)
    }
}

/// Opens a regular file without following a symlink at the last component.
pub fn open_regular(path: &Path, max_bytes: u64) -> Result<File, Refusal> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            // ELOOP: the last component is a symlink.
            Some(code) if code == nix::libc::ELOOP => Refusal::Escapes,
            _ => Refusal::from(error),
        })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Refusal::Missing);
    }
    if metadata.size() > max_bytes {
        return Err(Refusal::TooLarge);
    }
    Ok(file)
}

pub fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, Refusal> {
    let file = open_regular(path, max_bytes)?;
    let mut bytes = Vec::new();
    // The size was checked on the descriptor; the read limit also holds if the file grows.
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(Refusal::TooLarge);
    }
    Ok(bytes)
}

/// Copies a regular file into `destination` (created owner-only), within `max_bytes`.
pub fn copy_bounded(source: &Path, destination: &Path, max_bytes: u64) -> Result<(), Refusal> {
    let mut input = open_regular(source, max_bytes)?.take(max_bytes + 1);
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
    Ok(())
}
