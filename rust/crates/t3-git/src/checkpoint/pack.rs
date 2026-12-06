//! Packed object staging for large Linux checkpoint captures.
//!
//! Git flushes every loose object it writes, which costs one disk flush per new blob. A
//! large capture instead writes its blobs, unflushed, into a private object directory
//! inside `objects/pack`, packs them there with full flushes, and links the pack into the
//! live pack directory before `write-tree`.
//!
//! Until the checkpoint ref reaches them, the installed objects are unreachable, and
//! `git repack -a -d` deletes unreachable packs that have no `.keep` file. Each installed
//! pack is therefore published behind a `.keep` that holds [`KEEP_MARKER`] and an
//! exclusive `flock`, and the keep is removed only after `update-ref`. The kernel releases
//! the lock when its owner exits, so a later capture can tell a crashed capture's keep (or
//! staging directory) from a live one by taking the lock, and removes it. Keeps without
//! the marker belong to Git or to the user and are never removed.

use super::INDEX_CONFIG;
use crate::{ExecuteOptions, Git, GitError};
use std::{
    fs::{File, TryLockError},
    io::{ErrorKind, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use t3_process::{Environment, ProcessOutput};

/// Fewer new paths than this keep Git's loose-object writes.
const PACK_MIN_PATHS: usize = 64;
const STAGING_PREFIX: &str = "t3-checkpoint-objects-";
/// Created in a staging directory after its owner locks the directory.
const STAGING_OWNER: &str = "t3-checkpoint-owner";
/// The contents of every keep file a capture writes.
const KEEP_MARKER: &[u8] = b"t3code checkpoint capture\n";
/// Bounds the wait for another live capture that owns the keep of an identical pack.
const LOCK_WAIT: Duration = Duration::from_secs(120);
const LOCK_POLL: Duration = Duration::from_millis(20);

/// A private object directory for one capture's new loose objects.
pub(super) struct BlobStage {
    // Fields drop in order: the directory goes before its lock is released.
    directory: tempfile::TempDir,
    _lock: File,
    pack_dir: PathBuf,
    pub(super) env: Environment,
}

/// Packs installed by one capture, protected until it drops after `update-ref`.
pub(super) struct InstalledPacks {
    _keeps: Vec<Keep>,
}

/// An owned `.keep` file, locked for as long as it exists.
struct Keep {
    path: PathBuf,
    file: File,
}

impl Drop for Keep {
    fn drop(&mut self) {
        // The lock is still held, so no other capture adopts or removes this keep meanwhile.
        if same_file(&self.path, &self.file) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn same_file(path: &Path, file: &File) -> bool {
    match (std::fs::symlink_metadata(path), file.metadata()) {
        (Ok(linked), Ok(open)) => linked.dev() == open.dev() && linked.ino() == open.ino(),
        _ => false,
    }
}

async fn lock(file: &File, deadline: Instant) -> Result<(), GitError> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                tokio::time::sleep(LOCK_POLL).await;
            }
            Err(TryLockError::WouldBlock) => {
                return Err(GitError::Unavailable(
                    "Another checkpoint capture kept its pack locked for too long.".into(),
                ));
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

/// Waits before another attempt at a keep that changed under this capture, or fails once
/// `deadline` has passed.
async fn retry(deadline: Instant) -> Result<(), GitError> {
    if Instant::now() >= deadline {
        return Err(GitError::Unavailable(
            "Another writer kept replacing a checkpoint pack keep.".into(),
        ));
    }
    tokio::time::sleep(LOCK_POLL).await;
    Ok(())
}

/// Removes keeps and staging directories whose capture exited without removing them.
fn remove_abandoned(pack_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(pack_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.as_bytes();
        let keep = name.starts_with(b"pack-") && name.ends_with(b".keep");
        if !keep && !name.starts_with(STAGING_PREFIX.as_bytes()) {
            continue;
        }
        let path = entry.path();
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        // A held lock means its capture is still running.
        if file.try_lock().is_err() {
            continue;
        }
        if keep {
            if !same_file(&path, &file) {
                continue;
            }
            let mut contents = Vec::new();
            if (&mut file)
                .take(KEEP_MARKER.len() as u64 + 1)
                .read_to_end(&mut contents)
                .is_ok()
                && contents == KEEP_MARKER
            {
                let _ = std::fs::remove_file(&path);
            }
        } else if path.join(STAGING_OWNER).exists() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Publishes `pack-<name>.keep` for this capture, or returns `None` when a keep that T3
/// Code did not write already protects the pack.
async fn acquire_keep(
    pack_dir: &Path,
    staging: &Path,
    name: &str,
) -> Result<Option<Keep>, GitError> {
    let keep_name = format!("pack-{name}.keep");
    let path = pack_dir.join(&keep_name);
    let draft = staging.join(&keep_name);
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        // The keep becomes visible already locked and complete.
        match std::fs::remove_file(&draft) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&draft)?;
        file.write_all(KEEP_MARKER)?;
        file.try_lock().map_err(std::io::Error::from)?;
        match std::fs::hard_link(&draft, &path) {
            Ok(()) => return Ok(Some(Keep { path, file })),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        drop(file);
        // Git treats only an entry it can reach as a keep, and only T3 Code's own regular
        // files can be adopted, so any other entry under this name fails the capture.
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(GitError::Unavailable(
                    "A pack keep in the repository is not a regular file.".into(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                retry(deadline).await?;
                continue;
            }
            Err(error) => return Err(error.into()),
        }
        let mut existing = match File::open(&path) {
            Ok(existing) => existing,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                retry(deadline).await?;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        // A live capture holds this lock until it has published its ref and removed its keep.
        lock(&existing, deadline).await?;
        if !same_file(&path, &existing) {
            retry(deadline).await?;
            continue;
        }
        let mut contents = Vec::new();
        (&mut existing)
            .take(KEEP_MARKER.len() as u64 + 1)
            .read_to_end(&mut contents)?;
        // The capture that wrote this keep exited without removing it, so adopt it.
        if contents == KEEP_MARKER {
            return Ok(Some(Keep {
                path,
                file: existing,
            }));
        }
        return Ok(None);
    }
}

impl Git {
    /// Chooses packed staging for a large capture and creates its private object directory.
    pub(super) async fn checkpoint_blob_stage(
        &self,
        common: &Path,
        tracked_only: bool,
        commit_env: &Environment,
    ) -> Result<Option<BlobStage>, GitError> {
        if ["GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"]
            .into_iter()
            .any(|key| {
                self.environment
                    .get(std::ffi::OsStr::new(key))
                    .is_some_and(Option::is_some)
            })
        {
            return Ok(None);
        }
        let objects = common.join("objects");
        let pack_dir = objects.join("pack");
        remove_abandoned(&pack_dir);
        if !self.many_new_paths(tracked_only, commit_env).await? {
            return Ok(None);
        }

        // Git links the temporary pack files into place, so stage on the pack filesystem.
        let Ok(directory) = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(&pack_dir)
        else {
            return Ok(None);
        };
        let lock_file = File::open(directory.path())?;
        // Without file locks, an exited capture's keeps could not be told from a live one's.
        if lock(&lock_file, Instant::now() + LOCK_WAIT).await.is_err() {
            return Ok(None);
        }
        File::create(directory.path().join(STAGING_OWNER))?;
        let mut alternate = vec![b'"'];
        for &byte in objects.as_os_str().as_bytes() {
            if matches!(byte, b'"' | b'\\') {
                alternate.push(b'\\');
            }
            alternate.push(byte);
        }
        alternate.push(b'"');
        let mut env = commit_env.clone();
        env.insert(
            "GIT_OBJECT_DIRECTORY".into(),
            Some(directory.path().as_os_str().to_owned()),
        );
        env.insert(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES".into(),
            Some(std::ffi::OsString::from_vec(alternate)),
        );
        Ok(Some(BlobStage {
            directory,
            _lock: lock_file,
            pack_dir,
            env,
        }))
    }

    /// Counts the paths `git add` would hash, without running clean filters on them. Only
    /// racily clean index entries have their contents read, as `git add` does again.
    async fn many_new_paths(
        &self,
        tracked_only: bool,
        commit_env: &Environment,
    ) -> Result<bool, GitError> {
        let list = |command: &'static [&'static str]| {
            let mut args = INDEX_CONFIG.to_vec();
            args.extend(command);
            async move {
                self.execute(
                    &args,
                    ExecuteOptions {
                        capture: true,
                        allow_nonzero: true,
                        env: commit_env.clone(),
                        max_output_bytes: 16 * 1024,
                        ..Default::default()
                    },
                )
                .await
            }
        };
        let changed = list(&[
            "diff-files",
            "--name-only",
            "-z",
            "--ignore-submodules",
            "--diff-filter=d",
            "--",
            ".",
        ]);
        let untracked = async {
            if tracked_only {
                Ok(None)
            } else {
                list(&[
                    "ls-files",
                    "-z",
                    "--others",
                    "--exclude-standard",
                    "--",
                    ".",
                ])
                .await
                .map(Some)
            }
        };
        let (changed, untracked) = tokio::try_join!(changed, untracked)?;
        let mut paths = 0;
        for output in std::iter::once(&changed).chain(untracked.as_ref()) {
            let ProcessOutput {
                code,
                stdout,
                stdout_truncated,
                ..
            } = output;
            if *code != Some(0) {
                return Ok(false);
            }
            if *stdout_truncated {
                return Ok(true);
            }
            paths += stdout
                .split(|&byte| byte == 0)
                .filter(|path| !path.is_empty())
                .count();
        }
        Ok(paths >= PACK_MIN_PATHS)
    }

    /// Packs the staged objects and installs the pack behind owned keeps. Every staged
    /// object reaches the live pack directory, and its entries are flushed, before this
    /// returns.
    pub(super) async fn install_checkpoint_pack(
        &self,
        stage: &BlobStage,
    ) -> Result<InstalledPacks, GitError> {
        let base = stage.directory.path().join("pack");
        let base = base
            .to_str()
            .ok_or_else(|| GitError::InvalidOutput("checkpoint pack path encoding".into()))?;
        let args = [
            "-c",
            // Name every component written here: the pack, its index and reverse index.
            "core.fsync=pack,pack-metadata",
            "-c",
            "core.fsyncMethod=fsync",
            "pack-objects",
            "--local",
            "--revs",
            "--pack-loose-unreachable",
            "--keep-unreachable",
            "--non-empty",
            "--window=0",
            "--no-write-bitmap-index",
            base,
        ];
        let packed = self
            .capture_execute(&args, &stage.env, Some(Vec::new()))
            .await?;
        let mut keeps = Vec::new();
        for name in packed.stdout_text().lines() {
            if !matches!(name.len(), 40 | 64) || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(GitError::InvalidOutput("git pack-objects pack name".into()));
            }
            keeps.extend(acquire_keep(&stage.pack_dir, stage.directory.path(), name).await?);
            // Git's own order: the index goes last because it makes the pack visible.
            for extension in ["pack", "rev", "idx"] {
                let file = format!("pack-{name}.{extension}");
                match std::fs::hard_link(
                    stage.directory.path().join(&file),
                    stage.pack_dir.join(&file),
                ) {
                    Ok(()) => {}
                    // The same name holds the same contents, installed by another capture.
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    // pack.writeReverseIndex=false
                    Err(error) if error.kind() == ErrorKind::NotFound && extension == "rev" => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        // Also covers entries that another capture installed and this capture's tree reuses.
        tokio::fs::File::open(&stage.pack_dir)
            .await?
            .sync_all()
            .await?;
        Ok(InstalledPacks { _keeps: keeps })
    }
}
