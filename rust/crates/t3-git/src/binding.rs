use crate::{ExecuteOptions, Git, GitError};
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

/// The saved shape of [`RepositoryBinding`]. Version 3 adds birth times to the file ids.
pub const REPOSITORY_BINDING_VERSION: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RepositoryBinding {
    /// Absent (0) in records saved before file ids were recorded.
    #[serde(default)]
    pub version: u32,
    pub top_level: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<RepositoryIds>,
}

impl RepositoryBinding {
    /// Saved in the current format, with file ids. Earlier records need explicit trust.
    fn is_current(&self) -> bool {
        self.version == REPOSITORY_BINDING_VERSION && self.ids.is_some()
    }
}

/// The file ids of the `.git` entry at the top-level, the Git directory and the common
/// directory, so a `.git` replaced at the same path no longer matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RepositoryIds {
    pub git_entry: FileId,
    pub git_dir: FileId,
    pub common_dir: FileId,
}

/// A file's volume and file id (Windows: volume serial number and file index, from a handle
/// opened on the entry itself; POSIX: device and inode), with its birth time when available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileId {
    pub device: u64,
    pub inode: u64,
    // Unix seconds and nanoseconds distinguish recycled inodes without tracking edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    birth_time: Option<(i64, u32)>,
    // Kernel overlayfs entry recorded after its trust-time copy-up. Overlay records saved
    // before that change lack it, so they no longer match and need one re-trust.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    overlayfs: bool,
}

impl FileId {
    pub fn directory(path: &Path) -> std::io::Result<Self> {
        Self::read_directory(path, FileIdRead::Observe)
    }

    fn read_directory(path: &Path, read: FileIdRead) -> std::io::Result<Self> {
        if !std::fs::symlink_metadata(path)?.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Expected a directory entry",
            ));
        }
        file_id(path, read)
    }
}

#[derive(Clone, Copy)]
enum FileIdRead {
    /// Read the entry as it is.
    Observe,
    /// Record the entry for a new binding. On overlayfs, copy it up first so later Git
    /// writes cannot change its birth time.
    Capture,
    /// Read the entry to compare with a recorded identity. Never writes.
    Verify(FileId),
}

/// Compare a folder id the caller observed before a binding. An overlayfs copy-up since
/// then (for example, `git init` creating `.git` in it) changes only its birth time.
fn same_observed_folder(actual: FileId, observed: FileId) -> bool {
    if actual.overlayfs && observed.overlayfs {
        (actual.device, actual.inode) == (observed.device, observed.inode)
    } else {
        actual == observed
    }
}

impl FileIdRead {
    fn binding(recorded: Option<FileId>) -> Self {
        recorded.map_or(Self::Capture, Self::Verify)
    }
}

fn birth_time(time: SystemTime) -> (i64, u32) {
    let time = filetime::FileTime::from_system_time(time);
    (time.unix_seconds(), time.nanoseconds())
}

#[cfg(target_os = "linux")]
fn is_overlayfs(fs_type: i128) -> bool {
    fs_type == 0x794c_7630
}

#[cfg(target_os = "linux")]
fn copy_up_unavailable(error: rustix::io::Errno) -> bool {
    use rustix::io::Errno;
    matches!(error, Errno::ROFS | Errno::PERM | Errno::ACCESS)
}

#[cfg(target_os = "linux")]
fn open_entry(path: &Path) -> std::io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, open};
    Ok(open(
        path,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

/// The device, inode and type of an entry that was read.
#[cfg(target_os = "linux")]
type EntryKey = (u64, u64, rustix::fs::FileType);

#[cfg(target_os = "linux")]
fn entry_key(metadata: &std::fs::Metadata) -> EntryKey {
    use std::os::unix::fs::MetadataExt;
    (
        metadata.dev(),
        metadata.ino(),
        rustix::fs::FileType::from_raw_mode(metadata.mode()),
    )
}

/// Rewriting the access time triggers the copy-up. The modification time is left alone, so a
/// concurrent Git write is never rolled back.
#[cfg(target_os = "linux")]
fn copy_up_times(metadata: &std::fs::Metadata) -> rustix::fs::Timestamps {
    use rustix::fs::{Timespec, Timestamps, UTIME_OMIT};
    use std::os::unix::fs::MetadataExt;
    Timestamps {
        last_access: Timespec {
            tv_sec: metadata.atime(),
            tv_nsec: metadata.atime_nsec() as _,
        },
        last_modification: Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
    }
}

#[cfg(target_os = "linux")]
fn copy_up_overlay_entry(
    path: &Path,
    entry: &std::fs::File,
    metadata: &std::fs::Metadata,
) -> rustix::io::Result<()> {
    use rustix::{
        fs::{AtFlags, utimensat},
        io::Errno,
    };

    if !metadata.is_dir() && !metadata.is_file() && !metadata.is_symlink() {
        return Err(Errno::INVAL);
    }
    let times = copy_up_times(metadata);
    // An empty path writes the O_PATH | O_NOFOLLOW entry itself: no second lookup, and no
    // read permission, which a `.git` directory with mode 0300 lacks. Linux 5.8 and later.
    let written = utimensat(entry, "", &times, AtFlags::EMPTY_PATH);
    if needs_reopen(written, metadata) {
        return copy_up_by_reopening(path, entry_key(metadata), &times);
    }
    written
}

/// Linux before 5.8 refuses `AT_EMPTY_PATH` with `EINVAL`. A file or directory can then be
/// reopened, but a symlink cannot.
#[cfg(target_os = "linux")]
fn needs_reopen(written: rustix::io::Result<()>, metadata: &std::fs::Metadata) -> bool {
    written == Err(rustix::io::Errno::INVAL) && !metadata.is_symlink()
}

/// Before Linux 5.8, futimens needs a readable descriptor. Reopen the path and write only
/// if it is still the entry that was read.
#[cfg(target_os = "linux")]
fn copy_up_by_reopening(
    path: &Path,
    read: EntryKey,
    times: &rustix::fs::Timestamps,
) -> rustix::io::Result<()> {
    use rustix::{
        fs::{FileType, Mode, OFlags, fstat, futimens, open},
        io::Errno,
    };

    let opened = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let reopened = fstat(&opened)?;
    if (
        reopened.st_dev,
        reopened.st_ino,
        FileType::from_raw_mode(reopened.st_mode),
    ) != read
    {
        return Err(Errno::STALE);
    }
    futimens(&opened, times)
}

fn file_id(path: &Path, read: FileIdRead) -> std::io::Result<FileId> {
    let mut actual = read_file_id(path, matches!(read, FileIdRead::Capture))?;
    // Only an overlay entry that could not be copied up is recorded without birth time, and
    // it compares without it. Any other record must match the birth time the filesystem
    // reports. A live entry on another filesystem still differs in the overlayfs flag.
    if let FileIdRead::Verify(saved) = read
        && saved.overlayfs
        && saved.birth_time.is_none()
    {
        actual.birth_time = None;
    }
    Ok(actual)
}

#[cfg(target_os = "linux")]
fn read_file_id(path: &Path, copy_up: bool) -> std::io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;

    let entry = open_entry(path)?;
    let overlayfs = is_overlayfs(i128::from(rustix::fs::fstatfs(&entry)?.f_type));
    let mut metadata = entry.metadata()?;
    let created = if copy_up && overlayfs {
        match copy_up_overlay_entry(path, &entry, &metadata) {
            Ok(()) => {
                metadata = entry.metadata()?;
                metadata.created().ok()
            }
            // A read-only mount cannot copy up, and an entry owned by someone else can still
            // be copied up by its owner later, so neither can keep a stable birth time.
            Err(error) if copy_up_unavailable(error) => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        metadata.created().ok()
    };
    Ok(FileId {
        device: metadata.dev(),
        inode: metadata.ino(),
        birth_time: created.map(birth_time),
        overlayfs,
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn read_file_id(path: &Path, _copy_up: bool) -> std::io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::symlink_metadata(path)?;
    Ok(FileId {
        device: metadata.dev(),
        inode: metadata.ino(),
        birth_time: metadata.created().ok().map(birth_time),
        overlayfs: false,
    })
}

#[cfg(windows)]
fn read_file_id(path: &Path, _copy_up: bool) -> std::io::Result<FileId> {
    use cap_fs_ext::MetadataExt;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    // The entry itself (not a link's target), attribute access only, any sharing.
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(7)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    // Built from the handle, so the volume serial number and file index are present.
    let metadata = cap_std::fs::Metadata::from_file(&file)?;
    Ok(FileId {
        device: metadata.dev(),
        inode: metadata.ino(),
        birth_time: metadata
            .created()
            .ok()
            .map(|time| birth_time(time.into_std())),
        overlayfs: false,
    })
}

impl RepositoryIds {
    fn read(
        entry: &Path,
        admin: &Path,
        common: &Path,
        recorded: Option<Self>,
        recorded_common: Option<FileId>,
    ) -> std::io::Result<Self> {
        let recorded_common = recorded.map(|ids| ids.common_dir).or(recorded_common);
        Ok(Self {
            git_entry: file_id(
                entry,
                FileIdRead::binding(recorded.map(|ids| ids.git_entry)),
            )?,
            git_dir: FileId::read_directory(
                admin,
                FileIdRead::binding(recorded.map(|ids| ids.git_dir)),
            )?,
            common_dir: FileId::read_directory(common, FileIdRead::binding(recorded_common))?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Marker {
    Missing,
    Directory(PathBuf, FileId),
    File(Vec<u8>, PathBuf, FileId),
}

impl Marker {
    fn file_id(&self) -> Option<FileId> {
        match self {
            Self::Missing => None,
            Self::Directory(_, id) | Self::File(_, _, id) => Some(*id),
        }
    }
}

pub(crate) struct BoundRepository {
    pub identity: RepositoryBinding,
    scope: PathBuf,
    markers: BTreeMap<PathBuf, Marker>,
}

fn changed(path: &Path, detail: &'static str) -> GitError {
    GitError::RepositoryChanged {
        path: path.to_owned(),
        detail,
    }
}

fn marker(path: &Path, read: FileIdRead) -> Result<Marker, GitError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(Marker::Directory(
            std::fs::canonicalize(path)?,
            file_id(path, read)?,
        )),
        Ok(metadata) if metadata.len() <= 16_384 && std::fs::metadata(path)?.is_file() => {
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(16_385)
                .read_to_end(&mut bytes)?;
            if bytes.len() > 16_384 {
                return Err(changed(path, "Repository pointer exceeds the size limit."));
            }
            Ok(Marker::File(
                bytes,
                std::fs::canonicalize(path)?,
                file_id(path, read)?,
            ))
        }
        Ok(_) => Err(changed(
            path,
            "Repository pointer is not a supported file or directory.",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Marker::Missing),
        Err(error) => Err(error.into()),
    }
}

impl BoundRepository {
    fn snapshot(identity: RepositoryBinding, cwd: &Path) -> Result<Self, GitError> {
        let scope = crate::safety::resolve(cwd)?;
        if !scope.starts_with(&identity.top_level) {
            return Err(changed(cwd, "Scope is outside the recorded top-level."));
        }
        let mut markers = BTreeMap::new();
        for directory in scope.ancestors() {
            let path = directory.join(".git");
            let top_level = directory == identity.top_level;
            // The top-level entry is part of the recorded identity, so it is only compared.
            let read = if top_level {
                identity
                    .ids
                    .map_or(FileIdRead::Observe, |ids| FileIdRead::Verify(ids.git_entry))
            } else {
                FileIdRead::Observe
            };
            markers.insert(path.clone(), marker(&path, read)?);
            if top_level {
                break;
            }
        }
        for name in ["commondir", "gitdir"] {
            let path = identity.git_dir.join(name);
            markers.insert(path.clone(), marker(&path, FileIdRead::Observe)?);
        }
        Ok(Self {
            identity,
            scope,
            markers,
        })
    }

    fn check(&self, cwd: &Path) -> Result<(), GitError> {
        if crate::safety::resolve(cwd).map_err(|_| changed(cwd, "Scope cannot be resolved."))?
            != self.scope
        {
            return Err(changed(cwd, "Scope now resolves to a different directory."));
        }
        for path in [
            &self.identity.top_level,
            &self.identity.git_dir,
            &self.identity.common_dir,
        ] {
            if std::fs::canonicalize(path)
                .map_err(|_| changed(path, "Recorded directory is unavailable."))?
                != *path
            {
                return Err(changed(path, "Recorded directory now resolves elsewhere."));
            }
        }
        if let Some(ids) = &self.identity.ids {
            for (path, expected) in [
                (&self.identity.git_dir, ids.git_dir),
                (&self.identity.common_dir, ids.common_dir),
            ] {
                if file_id(path, FileIdRead::Verify(expected))
                    .map_err(|_| changed(path, "Recorded directory is unavailable."))?
                    != expected
                {
                    return Err(changed(
                        path,
                        "Recorded Git directory was replaced at the same path.",
                    ));
                }
            }
        }
        for (path, expected) in &self.markers {
            let read = expected
                .file_id()
                .map_or(FileIdRead::Observe, FileIdRead::Verify);
            if marker(path, read)
                .map_err(|_| changed(path, "Repository metadata cannot be checked."))?
                != *expected
            {
                return Err(changed(
                    path,
                    "Repository metadata was added, removed or redirected.",
                ));
            }
        }
        Ok(())
    }

    pub(crate) async fn validate(self: &Arc<Self>, cwd: &Path) -> Result<(), GitError> {
        let binding = self.clone();
        let cwd = cwd.to_owned();
        tokio::task::spawn_blocking(move || binding.check(&cwd))
            .await
            .map_err(|_| GitError::Unavailable("Repository identity check failed.".into()))?
    }
}

type Bindings = tokio::sync::Mutex<BTreeMap<PathBuf, Arc<BoundRepository>>>;
fn bindings() -> &'static Bindings {
    // Identity must not be evicted or forgotten when a transport recreates its Git handle.
    static BINDINGS: OnceLock<Bindings> = OnceLock::new();
    BINDINGS.get_or_init(Default::default)
}

fn forget_scope(
    bindings: &mut BTreeMap<PathBuf, Arc<BoundRepository>>,
    key: &Path,
    resolved: &Path,
) {
    let forgotten: Vec<_> = [key, resolved]
        .into_iter()
        .filter_map(|path| bindings.remove(path))
        .map(|bound| bound.identity.clone())
        .collect();
    // Subdirectory bindings never unpin the whole parent repository.
    bindings.retain(|_, bound| {
        !forgotten
            .iter()
            .any(|id| *id == bound.identity && id.top_level == resolved)
    });
}

/// Read a bounded, ordinary Git pointer relative to its containing directory.
pub(crate) fn pointer(path: &Path, prefix: &str) -> Result<PathBuf, GitError> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(changed(path, "Expected a regular repository pointer."));
    }
    let Marker::File(bytes, actual, _) = marker(path, FileIdRead::Observe)? else {
        return Err(changed(path, "Repository pointer is missing."));
    };
    let value = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|s| s.trim_end_matches(['\r', '\n']).strip_prefix(prefix))
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
        .ok_or_else(|| changed(path, "Invalid repository pointer."))?;
    Ok(std::fs::canonicalize(
        actual
            .parent()
            .ok_or_else(|| changed(path, "Missing parent."))?
            .join(value),
    )?)
}

impl Git {
    /// Pin maintenance commands without invoking Git's repository discovery on an untrusted checkout.
    pub async fn cleanup_checkout(
        &self,
        source: Option<&RepositoryBinding>,
        recorded: Option<&RepositoryBinding>,
    ) -> Result<Self, GitError> {
        let root = std::fs::canonicalize(self.cwd())?;
        // Refuse earlier records before reading ids, which can copy up overlay entries.
        if source.is_some_and(|saved| !saved.is_current())
            || recorded.is_some_and(|saved| !saved.is_current())
        {
            return Err(changed(
                &root,
                "The checkout's recorded repository was saved by an earlier version.",
            ));
        }
        let marker_path = root.join(".git");
        let (admin, common) = match source {
            Some(source) => (
                pointer(&marker_path, "gitdir: ")?,
                source.common_dir.clone(),
            ),
            None if recorded.is_some() && !std::fs::symlink_metadata(&marker_path)?.is_dir() => {
                let saved = recorded.ok_or_else(|| changed(&root, "Missing project binding."))?;
                (saved.git_dir.clone(), saved.common_dir.clone())
            }
            None => (marker_path.clone(), marker_path.clone()),
        };
        if source.is_some() && admin.parent() != Some(common.join("worktrees").as_path()) {
            return Err(changed(&root, "Unregistered worktree directory."));
        }
        let ids = RepositoryIds::read(
            &marker_path,
            &admin,
            &common,
            recorded.and_then(|saved| saved.ids),
            source.and_then(|saved| saved.ids.map(|ids| ids.common_dir)),
        )?;
        let identity = RepositoryBinding {
            version: REPOSITORY_BINDING_VERSION,
            top_level: root.clone(),
            git_dir: admin.clone(),
            common_dir: common.clone(),
            ids: Some(ids),
        };
        if recorded.is_some_and(|saved| saved != &identity)
            || source
                .is_some_and(|saved| saved.ids.map(|ids| ids.common_dir) != Some(ids.common_dir))
        {
            return Err(changed(
                &root,
                "The checkout differs from its recorded repository.",
            ));
        }
        let bound = BoundRepository::snapshot(identity, &root)?;
        if admin != marker_path || source.is_some() {
            if admin.parent() != Some(common.join("worktrees").as_path())
                || pointer(&marker_path, "gitdir: ")? != admin
                || pointer(&admin.join("commondir"), "")? != common
                || pointer(&admin.join("gitdir"), "")? != marker_path
            {
                return Err(changed(
                    &root,
                    "The worktree registration does not match its checkout.",
                ));
            }
        } else if !matches!(
            marker(&admin.join("commondir"), FileIdRead::Observe)?,
            Marker::Missing
        ) {
            return Err(changed(
                &root,
                "The project Git directory redirects its common directory.",
            ));
        }
        let mut git = self.clone();
        git.bound_repository = Some(Arc::new(bound));
        git.fsmonitor_disabled = true;
        git.cleanup_mode = true;
        git.checkpoint_mode = true;
        let top = git.discover_path("--show-toplevel").await?;
        if std::fs::canonicalize(top)? != root {
            return Err(changed(&root, "The checkout top-level changed."));
        }
        Ok(git)
    }

    /// A module store must be beneath the verified parent's own administrative directory.
    /// Populated modules also have a gitfile and a core.worktree backlink.
    pub async fn cleanup_submodule(
        &self,
        checkout: Option<&Path>,
        store: Option<&Path>,
    ) -> Result<Self, GitError> {
        let parent = self
            .recorded_repository()
            .flatten()
            .filter(|_| self.cleanup_mode)
            .ok_or_else(|| changed(self.cwd(), "Missing cleanup repository."))?;
        let root = match checkout {
            Some(path) => std::fs::canonicalize(path)?,
            None => parent.top_level.clone(),
        };
        if !root.starts_with(&parent.top_level) || checkout.is_some() && root == parent.top_level {
            return Err(changed(
                &root,
                "Submodule checkout lies outside its parent.",
            ));
        }
        let entry = root.join(".git");
        let directory = match store {
            Some(directory) => std::fs::canonicalize(directory)?,
            None => pointer(&entry, "gitdir: ")?,
        };
        let modules = parent.git_dir.join("modules");
        if !directory.starts_with(&modules)
            || directory == modules
            || !matches!(
                marker(&directory.join("commondir"), FileIdRead::Observe)?,
                Marker::Missing
            )
        {
            return Err(changed(&directory, "Unregistered submodule store."));
        }
        let dir_id = FileId::read_directory(&directory, FileIdRead::Capture)?;
        let identity = RepositoryBinding {
            version: REPOSITORY_BINDING_VERSION,
            top_level: root.clone(),
            git_dir: directory.clone(),
            common_dir: directory.clone(),
            ids: Some(RepositoryIds {
                git_entry: file_id(&entry, FileIdRead::Capture)?,
                git_dir: dir_id,
                common_dir: dir_id,
            }),
        };
        let mut git = self.at(&root);
        git.bound_repository = Some(Arc::new(BoundRepository::snapshot(identity, &root)?));
        if checkout.is_some() {
            if pointer(&entry, "gitdir: ")? != directory {
                return Err(changed(&root, "Submodule registration changed."));
            }
            let backlink = git
                .execute(
                    &["config", "--local", "--get", "core.worktree"],
                    Default::default(),
                )
                .await?
                .stdout_text();
            if std::fs::canonicalize(directory.join(backlink.trim_end_matches(['\n', '\r'])))?
                != root
            {
                return Err(changed(&root, "Submodule checkout backlink changed."));
            }
        }
        let top = git.discover_path("--show-toplevel").await?;
        if std::fs::canonicalize(top)? != root {
            return Err(changed(&root, "Submodule top-level changed."));
        }
        Ok(git)
    }

    pub async fn bind_repository(&self) -> Result<Option<RepositoryBinding>, GitError> {
        Ok(self
            .repository_operation()
            .await?
            .bound_repository
            .as_ref()
            .map(|bound| bound.identity.clone()))
    }

    /// Trusts the repository now at this scope: forgets the in-process identity recorded for the
    /// scope (and for the same repository at other scopes), then binds what is there. Only for
    /// the user's explicit trust or a repository the server itself just created in the folder
    /// (a clone, a recreated worktree); everything else keeps refusing a changed repository.
    pub async fn rebind_repository(&self) -> Result<Option<RepositoryBinding>, GitError> {
        let key = crate::safety::lexical_absolute(self.cwd())?;
        let resolved = crate::safety::resolve(self.cwd())?;
        {
            let mut bindings = bindings().lock().await;
            forget_scope(&mut bindings, &key, &resolved);
        }
        let mut fresh = self.clone();
        fresh.bound_repository = None;
        fresh.bound_no_repository = false;
        fresh.bind_repository().await
    }

    /// Only replace the cached identity after discovery proves that the linked
    /// checkout belongs to the expected source repository. A refusal changes no cache entry.
    pub async fn bind_recreated_worktree(
        &self,
        source: &RepositoryBinding,
    ) -> Result<RepositoryBinding, GitError> {
        self.resolve_binding(None, Some(source), None)
            .await?
            .map(|binding| binding.identity.clone())
            .ok_or_else(|| changed(self.cwd(), "The recreated checkout is missing."))
    }

    /// Install an identity only after discovery verifies the standalone clone and its directory.
    pub async fn bind_cloned_repository(
        &self,
        destination: FileId,
        git_directory: FileId,
    ) -> Result<RepositoryBinding, GitError> {
        self.resolve_binding(None, None, Some((destination, git_directory)))
            .await?
            .map(|binding| binding.identity.clone())
            .ok_or_else(|| changed(self.cwd(), "The cloned repository is missing."))
    }

    pub async fn with_repository_binding(
        mut self,
        identity: RepositoryBinding,
    ) -> Result<Self, GitError> {
        if !identity.is_current() {
            return Err(changed(
                self.cwd(),
                "The saved binding was recorded by an earlier version and cannot prove this is the same repository; trust the repository again to continue.",
            ));
        }
        self.bound_repository = None;
        self.bound_no_repository = false;
        self.fsmonitor_disabled = true;
        self.bound_repository = self.resolve_repository_binding(Some(&identity)).await?;
        Ok(self)
    }

    /// The explicit pin carried by this handle. The outer option is absent for discovery.
    pub fn recorded_repository(&self) -> Option<Option<&RepositoryBinding>> {
        if self.bound_no_repository {
            Some(None)
        } else {
            self.bound_repository
                .as_ref()
                .map(|binding| Some(&binding.identity))
        }
    }

    pub async fn with_no_repository_binding(mut self) -> Result<Self, GitError> {
        self.bound_repository = None;
        self.bound_no_repository = true;
        self.fsmonitor_disabled = true;
        self.resolve_repository_binding(None).await?;
        Ok(self)
    }

    pub(crate) async fn repository_reader(&self) -> Result<Self, GitError> {
        let mut reader = self.without_fsmonitor();
        if let Some(binding) = &reader.bound_repository {
            binding.validate(reader.cwd()).await?;
        } else {
            reader.bound_repository = reader.resolve_repository_binding(None).await?;
        }
        Ok(reader)
    }

    pub(crate) async fn repository_operation(&self) -> Result<Self, GitError> {
        if self.cleanup_mode {
            return self.repository_reader().await;
        }
        let expected = self
            .bound_repository
            .as_ref()
            .map(|bound| bound.identity.clone());
        let mut reader = self.without_fsmonitor();
        reader.bound_repository = None;
        reader.bound_repository = reader.resolve_repository_binding(expected.as_ref()).await?;
        Ok(reader)
    }

    pub(crate) async fn checkpoint_reader(&self) -> Result<Self, GitError> {
        let mut reader = if self.checkpoint_mode {
            self.repository_reader().await?
        } else {
            self.repository_operation().await?
        };
        reader.checkpoint_mode = true;
        Ok(reader)
    }

    async fn resolve_repository_binding(
        &self,
        expected: Option<&RepositoryBinding>,
    ) -> Result<Option<Arc<BoundRepository>>, GitError> {
        self.resolve_binding(expected, None, None).await
    }

    async fn discover_path(&self, field: &str) -> Result<String, GitError> {
        let output = self
            .execute_unbound(
                &["rev-parse", "--path-format=absolute", field],
                ExecuteOptions {
                    max_output_bytes: 65_536,
                    ..Default::default()
                },
            )
            .await?;
        let path = output.stdout_text();
        let path = if cfg!(windows) {
            path.strip_suffix("\r\n")
        } else {
            None
        }
        .or_else(|| path.strip_suffix('\n'))
        .filter(|path| !path.is_empty())
        .ok_or_else(|| GitError::InvalidOutput("repository identity".into()))?;
        Ok(path.to_owned())
    }

    async fn resolve_binding(
        &self,
        expected: Option<&RepositoryBinding>,
        recreated_from: Option<&RepositoryBinding>,
        cloned: Option<(FileId, FileId)>,
    ) -> Result<Option<Arc<BoundRepository>>, GitError> {
        let key = crate::safety::lexical_absolute(self.cwd())?;
        let resolved = crate::safety::resolve(self.cwd())?;
        let previous = {
            let bindings = bindings().lock().await;
            bindings
                .get(&key)
                .or_else(|| bindings.get(&resolved))
                .cloned()
        };
        let replacing = recreated_from.is_some() || cloned.is_some();
        let cached = previous.as_ref().filter(|_| !replacing);
        if let Some(cached) = cached {
            cached.validate(self.cwd()).await?;
        }
        let mut discovery = self.without_fsmonitor();
        discovery.bound_repository = None;
        discovery.bound_no_repository = false;
        discovery.git_dir = None;
        let output = match discovery
            .execute_unbound(
                &[
                    "rev-parse",
                    "--is-inside-work-tree",
                    "--path-format=absolute",
                    "--absolute-git-dir",
                    "--git-common-dir",
                    "--show-toplevel",
                ],
                ExecuteOptions {
                    allow_nonzero: true,
                    max_output_bytes: 65_536,
                    output_mode: crate::OutputMode::Error,
                    ..Default::default()
                },
            )
            .await
        {
            Err(GitError::Process(crate::ProcessError::NotFound { .. }))
                if expected.is_none() && cached.is_none() =>
            {
                return Ok(None);
            }
            result => result?,
        };
        if output.code != Some(0)
            || !output.stdout_text().starts_with("true\n")
                && !output.stdout_text().starts_with("true\r\n")
        {
            if expected.is_some() || cached.is_some() {
                return Err(changed(
                    self.cwd(),
                    "Discovery no longer finds the recorded repository.",
                ));
            }
            return Ok(None);
        }
        if self.bound_no_repository {
            return Err(changed(
                self.cwd(),
                "A Git repository was created in this folder after T3 Code first saw it without one.",
            ));
        }
        let text = output.stdout_text();
        let lines: Vec<_> = text.lines().collect();
        let separate;
        let (git_dir, common_dir, top_level) = match lines.as_slice() {
            ["true", git_dir, common_dir, top_level] => (*git_dir, *common_dir, *top_level),
            _ => {
                // Git emits literal newlines in path names. Separate the records at the
                // process boundary when line splitting cannot identify all three paths.
                separate = [
                    discovery.discover_path("--absolute-git-dir").await?,
                    discovery.discover_path("--git-common-dir").await?,
                    discovery.discover_path("--show-toplevel").await?,
                ];
                (&*separate[0], &*separate[1], &*separate[2])
            }
        };
        let top_level = std::fs::canonicalize(top_level)?;
        let git_dir = std::fs::canonicalize(git_dir)?;
        let common_dir = std::fs::canonicalize(common_dir)?;
        let invalid_clone = || {
            changed(
                self.cwd(),
                "The clone no longer has the verified repository identity.",
            )
        };
        let invalid_worktree = || {
            changed(
                self.cwd(),
                "The recreated checkout does not belong to the recorded project repository.",
            )
        };
        // Check paths before reading ids, which can copy up overlay entries.
        if let Some((destination, _)) = cloned
            && (crate::core::git_path(&resolved) != crate::core::git_path(&key)
                || !same_observed_folder(FileId::directory(&resolved)?, destination)
                || top_level != resolved
                || git_dir != resolved.join(".git")
                || common_dir != git_dir)
        {
            return Err(invalid_clone());
        }
        if let Some(source) = recreated_from
            && (!source.is_current()
                || top_level != resolved
                || git_dir == common_dir
                || common_dir != source.common_dir)
        {
            return Err(invalid_worktree());
        }
        // The caller observed a clone's new `.git`, so it is compared rather than captured,
        // and a refused clone is never written.
        let recorded = cloned
            .map(|(_, git_directory)| RepositoryIds {
                git_entry: git_directory,
                git_dir: git_directory,
                common_dir: git_directory,
            })
            .or_else(|| {
                expected
                    .or_else(|| cached.map(|binding| &binding.identity))
                    .and_then(|identity| identity.ids)
            });
        let source_common = recreated_from.and_then(|source| source.ids.map(|ids| ids.common_dir));
        let ids = RepositoryIds::read(
            &top_level.join(".git"),
            &git_dir,
            &common_dir,
            recorded,
            source_common,
        )?;
        if let Some((_, git_directory)) = cloned
            && (ids.git_entry != git_directory || ids.git_dir != git_directory)
        {
            return Err(invalid_clone());
        }
        if source_common.is_some_and(|source_common| ids.common_dir != source_common) {
            return Err(invalid_worktree());
        }
        let identity = RepositoryBinding {
            version: REPOSITORY_BINDING_VERSION,
            top_level,
            git_dir,
            common_dir,
            ids: Some(ids),
        };
        if expected.is_some_and(|expected| *expected != identity)
            || cached.is_some_and(|cached| cached.identity != identity)
        {
            return Err(changed(
                self.cwd(),
                "Discovered Git directory, common directory or top-level differs from the recorded repository.",
            ));
        }
        if let Some(cached) = cached {
            return Ok(Some(cached.clone()));
        }
        let cwd = self.cwd().to_owned();
        let root_identity = identity.clone();
        let (binding, root) = tokio::task::spawn_blocking(move || {
            Ok::<_, GitError>((
                Arc::new(BoundRepository::snapshot(identity, &cwd)?),
                Arc::new(BoundRepository::snapshot(
                    root_identity.clone(),
                    &root_identity.top_level,
                )?),
            ))
        })
        .await
        .map_err(|_| GitError::Unavailable("Repository binding failed.".into()))??;
        binding.validate(self.cwd()).await?;
        let mut bindings = bindings().lock().await;
        if let Some((destination, _)) = cloned
            && !same_observed_folder(FileId::directory(&resolved)?, destination)
        {
            return Err(changed(
                self.cwd(),
                "The clone destination changed while verifying the repository.",
            ));
        }
        if replacing {
            let current = bindings.get(&key).or_else(|| bindings.get(&resolved));
            if current.map(|b| &b.identity) != previous.as_ref().map(|b| &b.identity) {
                return Err(changed(
                    self.cwd(),
                    "The repository binding changed while verifying a replacement checkout.",
                ));
            }
            forget_scope(&mut bindings, &key, &resolved);
        }
        let binding = bindings.entry(key).or_insert(binding).clone();
        if binding.identity != root.identity {
            return Err(changed(
                self.cwd(),
                "Concurrent binding selected a different repository.",
            ));
        }
        bindings.entry(resolved).or_insert_with(|| binding.clone());
        bindings
            .entry(root.identity.top_level.clone())
            .or_insert(root);
        Ok(Some(binding))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{
        FileId, FileIdRead, copy_up_by_reopening, copy_up_overlay_entry, copy_up_times,
        copy_up_unavailable, entry_key, file_id, is_overlayfs, needs_reopen, open_entry,
        same_observed_folder,
    };
    use filetime::FileTime;
    use std::os::unix::fs::{MetadataExt, symlink};

    const READ: (i64, u32) = (1_600_000_000, 123_456_789);
    const LATER: (i64, u32) = (1_700_000_000, 987_654_321);

    fn at((seconds, nanos): (i64, u32)) -> FileTime {
        FileTime::from_unix_time(seconds, nanos)
    }

    fn times(m: &std::fs::Metadata) -> ((i64, i64), (i64, i64)) {
        ((m.atime(), m.atime_nsec()), (m.mtime(), m.mtime_nsec()))
    }

    const fn pair((seconds, nanos): (i64, u32)) -> (i64, i64) {
        (seconds, nanos as i64)
    }

    #[test]
    fn only_kernel_overlayfs_needs_copy_up() {
        assert!(is_overlayfs(0x794c_7630));
        for other in [0x0000_ef53, 0x0102_1994, 0x6573_5546, 0x794c_7631] {
            assert!(!is_overlayfs(other), "filesystem magic {other:#x}");
        }
    }

    #[test]
    fn only_read_only_or_permission_errors_allow_overlay_fallback() {
        use rustix::io::Errno;

        for error in [Errno::ROFS, Errno::PERM, Errno::ACCESS] {
            assert!(copy_up_unavailable(error), "{error}");
        }
        for error in [
            Errno::INVAL,
            Errno::IO,
            Errno::NOENT,
            Errno::OPNOTSUPP,
            Errno::STALE,
        ] {
            assert!(!copy_up_unavailable(error), "{error}");
        }
    }

    #[test]
    fn observed_overlay_folders_compare_without_birth_time() {
        let id = |inode, birth_time, overlayfs| FileId {
            device: 1,
            inode,
            birth_time,
            overlayfs,
        };
        assert!(same_observed_folder(
            id(7, Some((2, 0)), true),
            id(7, Some((1, 0)), true)
        ));
        assert!(!same_observed_folder(
            id(8, Some((2, 0)), true),
            id(7, Some((2, 0)), true)
        ));
        assert!(!same_observed_folder(
            id(7, Some((2, 0)), false),
            id(7, Some((1, 0)), false)
        ));
        assert!(!same_observed_folder(
            id(7, Some((1, 0)), false),
            id(7, Some((1, 0)), true)
        ));
    }

    #[test]
    fn copy_up_restores_the_exact_access_time_and_keeps_a_newer_write() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("file");
        let directory = temp.path().join("directory");
        std::fs::write(&file, "")?;
        std::fs::create_dir(&directory)?;
        for entry in [file, directory] {
            for reopen in [false, true] {
                filetime::set_file_times(&entry, at(READ), at(READ))?;
                let read = entry.symlink_metadata()?;
                // Git writes between the read and the copy-up.
                filetime::set_file_times(&entry, at(LATER), at(LATER))?;

                if reopen {
                    copy_up_by_reopening(&entry, entry_key(&read), &copy_up_times(&read))?;
                } else {
                    copy_up_overlay_entry(&entry, &open_entry(&entry)?, &read)?;
                }

                assert_eq!(
                    times(&entry.symlink_metadata()?),
                    (pair(READ), pair(LATER)),
                    "{} (reopened: {reopen})",
                    entry.display()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn copy_up_writes_the_entry_that_was_read_even_after_a_rename() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        std::fs::write(&target, "")?;
        for kind in ["file", "directory", "symlink"] {
            let path = temp.path().join(kind);
            let moved = temp.path().join(format!("{kind}-moved"));
            match kind {
                "file" => std::fs::write(&path, "")?,
                "directory" => std::fs::create_dir(&path)?,
                _ => symlink(&target, &path)?,
            }
            filetime::set_symlink_file_times(&path, at(READ), at(READ))?;
            let entry = open_entry(&path)?;
            let read = path.symlink_metadata()?;
            filetime::set_symlink_file_times(&path, at(LATER), at(LATER))?;
            std::fs::rename(&path, &moved)?;
            std::fs::write(&path, "replacement")?;
            let target_before = target.metadata()?;
            let replacement_before = path.symlink_metadata()?;

            copy_up_overlay_entry(&path, &entry, &read)?;

            assert_eq!(
                times(&moved.symlink_metadata()?),
                (pair(READ), pair(LATER)),
                "{kind}"
            );
            assert_eq!(times(&target.metadata()?), times(&target_before), "{kind}");
            assert_eq!(
                times(&path.symlink_metadata()?),
                times(&replacement_before),
                "{kind}"
            );
        }
        Ok(())
    }

    /// Only an unprivileged run tells the paths apart. overlay_copy_up_keeps_binding checks
    /// the same case without capabilities.
    #[test]
    fn copy_up_needs_no_read_permission() -> std::io::Result<()> {
        use rustix::fs::{AtFlags, utimensat};
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let probe = temp.path().join("probe");
        std::fs::write(&probe, "")?;
        let probe_times = copy_up_times(&probe.symlink_metadata()?);
        if utimensat(&open_entry(&probe)?, "", &probe_times, AtFlags::EMPTY_PATH)
            == Err(rustix::io::Errno::INVAL)
        {
            // Before Linux 5.8, the reopened fallback needs read access by design.
            eprintln!("Skipping: this kernel refuses AT_EMPTY_PATH");
            return Ok(());
        }
        let directory = temp.path().join("directory");
        std::fs::create_dir(&directory)?;
        filetime::set_file_times(&directory, at(READ), at(READ))?;
        let read = directory.symlink_metadata()?;
        filetime::set_file_times(&directory, at(LATER), at(LATER))?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o300))?;
        // Without CAP_DAC_OVERRIDE, the directory cannot be opened for reading.
        let unreadable = std::fs::File::open(&directory).is_err();

        let result = copy_up_overlay_entry(&directory, &open_entry(&directory)?, &read);
        let reopened = copy_up_by_reopening(&directory, entry_key(&read), &copy_up_times(&read));
        let after = directory.symlink_metadata()?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;

        result?;
        assert_eq!(times(&after), (pair(READ), pair(LATER)));
        if unreadable {
            assert_eq!(reopened, Err(rustix::io::Errno::ACCESS));
        }
        Ok(())
    }

    #[test]
    fn only_a_file_or_directory_is_reopened_after_an_empty_path_is_refused() -> std::io::Result<()>
    {
        use rustix::io::Errno;

        let temp = tempfile::tempdir()?;
        let file = temp.path().join("file");
        let directory = temp.path().join("directory");
        let link = temp.path().join("link");
        std::fs::write(&file, "")?;
        std::fs::create_dir(&directory)?;
        symlink(&file, &link)?;
        let [file, directory, link] = [file, directory, link].map(|path| path.symlink_metadata());
        let (file, directory, link) = (file?, directory?, link?);

        assert!(needs_reopen(Err(Errno::INVAL), &file));
        assert!(needs_reopen(Err(Errno::INVAL), &directory));
        assert!(!needs_reopen(Err(Errno::INVAL), &link));
        for written in [
            Ok(()),
            Err(Errno::ACCESS),
            Err(Errno::PERM),
            Err(Errno::ROFS),
        ] {
            assert!(!needs_reopen(written, &file), "{written:?}");
        }
        Ok(())
    }

    #[test]
    fn reopening_refuses_an_entry_of_another_type() -> std::io::Result<()> {
        use rustix::fs::FileType;

        let temp = tempfile::tempdir()?;
        let file = temp.path().join("file");
        std::fs::write(&file, "")?;
        let read = file.symlink_metadata()?;
        let (device, inode, _) = entry_key(&read);

        assert_eq!(
            copy_up_by_reopening(
                &file,
                (device, inode, FileType::Directory),
                &copy_up_times(&read)
            ),
            Err(rustix::io::Errno::STALE)
        );
        assert_eq!(times(&file.symlink_metadata()?), times(&read));
        Ok(())
    }

    #[test]
    fn copy_up_never_opens_a_special_file() -> std::io::Result<()> {
        use rustix::fs::{CWD, FileType, Mode, mknodat};

        let temp = tempfile::tempdir()?;
        let fifo = temp.path().join("fifo");
        mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0)?;
        let read = fifo.symlink_metadata()?;
        assert_eq!(
            copy_up_overlay_entry(&fifo, &open_entry(&fifo)?, &read),
            Err(rustix::io::Errno::INVAL)
        );
        assert_eq!(times(&fifo.symlink_metadata()?), times(&read));
        Ok(())
    }

    #[test]
    fn reopening_never_opens_a_symlink_swapped_in_after_the_read() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("entry");
        let target = temp.path().join("target");
        std::fs::write(&path, "")?;
        std::fs::write(&target, "")?;
        let read = path.symlink_metadata()?;
        std::fs::remove_file(&path)?;
        symlink(&target, &path)?;
        let target_before = target.metadata()?;

        assert_eq!(
            copy_up_by_reopening(&path, entry_key(&read), &copy_up_times(&read)),
            Err(rustix::io::Errno::LOOP)
        );
        assert_eq!(times(&target.metadata()?), times(&target_before));
        Ok(())
    }

    #[test]
    fn reopening_refuses_an_entry_replaced_after_it_was_read() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("entry");
        let moved = temp.path().join("moved");
        std::fs::write(&path, "")?;
        let read = path.symlink_metadata()?;
        std::fs::rename(&path, &moved)?;
        std::fs::write(&path, "replacement")?;
        let (moved_before, replacement_before) = (moved.metadata()?, path.metadata()?);

        assert_eq!(
            copy_up_by_reopening(&path, entry_key(&read), &copy_up_times(&read)),
            Err(rustix::io::Errno::STALE)
        );
        assert_eq!(times(&moved.metadata()?), times(&moved_before));
        assert_eq!(times(&path.metadata()?), times(&replacement_before));
        Ok(())
    }

    #[test]
    fn file_id_uses_the_symlink_entry() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let link = temp.path().join("link");
        std::fs::write(&target, "")?;
        symlink(&target, &link)?;

        let id = file_id(&link, FileIdRead::Observe)?;
        let metadata = link.symlink_metadata()?;
        assert_eq!((id.device, id.inode), (metadata.dev(), metadata.ino()));
        assert_ne!(id, file_id(&target, FileIdRead::Observe)?);
        Ok(())
    }
}
