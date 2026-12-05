use crate::{
    Error, Result,
    pinned_runtime::{current_euid, ensure_private_directory, verify_owned_directory},
};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{ErrorKind, Write},
    path::{Component, Path, PathBuf},
};

pub const DEFAULT_BACKUP_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;
const RESTORE_MARKER: &str = ".restore-pending";
/// A backup is built in `<id>.partial` and published by renaming it to `<id>`.
const PARTIAL_SUFFIX: &str = ".partial";
/// A backup is discarded by renaming `<id>` to `<id>.discarding`, then deleting that.
const DISCARDING_SUFFIX: &str = ".discarding";
/// What the TypeScript launcher (and earlier Rust builds) called a backup being built.
const LEGACY_STAGING_SUFFIX: &str = ".staging";
const DB_SUFFIXES: [&str; 3] = ["", "-wal", "-shm"];
/// How many symbolic links SQLite's unix VFS follows while resolving a database path.
const SQLITE_MAX_SYMLINKS: usize = 200;

fn append_path_suffix(base: &Path, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        return base.to_path_buf();
    }
    let mut os: OsString = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub fn resolve_canonical_or_missing_path(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(Error::Invalid);
    }
    let mut resolved = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() {
                    return Err(Error::Invalid);
                }
            }
            Component::Normal(part) => {
                let candidate = resolved.join(part);
                match fs::symlink_metadata(&candidate) {
                    Ok(_) => {
                        resolved = dunce::canonicalize(&candidate).map_err(|_| Error::Io)?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        resolved = candidate;
                    }
                    Err(_) => return Err(Error::Io),
                }
            }
        }
    }
    Ok(resolved)
}

pub fn verify_non_world_writable_owned_dir(path: &Path, expected_uid: u32) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|_| Error::Io)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::Refused("directory is a symbolic link"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != expected_uid || meta.permissions().mode() & 0o002 != 0 {
            return Err(Error::Refused("directory has unsafe ownership or mode"));
        }
    }
    #[cfg(not(unix))]
    let _ = expected_uid;
    Ok(())
}

pub fn ensure_db_parent_directory(path: &Path, expected_uid: u32) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path).map_err(|_| Error::Io)?;
        }
        Err(_) => return Err(Error::Io),
    }
    verify_non_world_writable_owned_dir(path, expected_uid)
}

/// Whether a `-wal` or `-shm` lookup error means there is no such sidecar. Besides "not found",
/// that is a name the filesystem rejects (`ENAMETOOLONG`: a 253-byte database name leaves no
/// room for the suffix under the 255-byte limit), which can never exist, so SQLite never has
/// that sidecar either. Every other error stays an error.
fn sidecar_cannot_exist(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::InvalidFilename
    )
}

/// The metadata of a database file or sidecar, following links as SQLite does when it opens
/// one, or `None` when there is none.
pub(crate) fn sidecar_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if sidecar_cannot_exist(&error) => Ok(None),
        Err(_) => Err(Error::Io),
    }
}

/// The name a restored file is staged under beside its destination:
/// `.<stem><suffix>.restore-<nonce>`.
fn restore_staging_name(stem: &OsStr, suffix: &str, nonce: &uuid::Uuid) -> OsString {
    let mut name = OsString::from(".");
    name.push(stem);
    name.push(suffix);
    name.push(format!(".restore-{nonce}"));
    name
}

/// The stem used instead of the database name when `.<name><suffix>.restore-<nonce>` is too
/// long for the filesystem: a fixed-length key of the name, so a crash leftover can still be
/// matched to its database.
fn short_staging_stem(base_bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(base_bytes)[..16])
}

fn matches_db_restore_staging_name(entry_bytes: &[u8], base_bytes: &[u8]) -> bool {
    const MARKER: &[u8] = b".restore-";
    const UUID_LEN: usize = 36;
    if base_bytes.is_empty() || entry_bytes.len() < 1 + MARKER.len() + UUID_LEN {
        return false;
    }
    let marker_start = entry_bytes.len() - (MARKER.len() + UUID_LEN);
    if &entry_bytes[marker_start..marker_start + MARKER.len()] != MARKER {
        return false;
    }
    let uuid_bytes = &entry_bytes[marker_start + MARKER.len()..];
    let Ok(uuid_str) = std::str::from_utf8(uuid_bytes) else {
        return false;
    };
    if uuid::Uuid::try_parse(uuid_str).is_err() {
        return false;
    }
    let head = &entry_bytes[..marker_start];
    if head.first() != Some(&b'.') {
        return false;
    }
    let stem = &head[1..];
    let short_stem = short_staging_stem(base_bytes);
    [base_bytes, short_stem.as_bytes()].into_iter().any(|name| {
        stem.strip_prefix(name)
            .is_some_and(|rest| matches!(rest, b"" | b"-wal" | b"-shm"))
    })
}

pub fn clean_stale_restore_staging_for_db(resolved_db: &Path, expected_uid: u32) {
    let Some(dir) = resolved_db.parent() else {
        return;
    };
    let Some(base_os) = resolved_db.file_name() else {
        return;
    };
    if verify_non_world_writable_owned_dir(dir, expected_uid).is_err() {
        return;
    }
    let base_bytes = base_os.as_encoded_bytes();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if matches_db_restore_staging_name(file_name.as_encoded_bytes(), base_bytes) {
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

pub fn validate_managed_database_path(base_dir: &Path, db_path: &Path) -> Result<()> {
    if !db_path.is_absolute()
        || db_path.file_name().is_none()
        || db_path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(Error::Refused("database path is invalid"));
    }
    let parent = db_path.parent().ok_or(Error::Invalid)?;
    let userdata = base_dir.join("userdata");
    let real_userdata = resolve_canonical_or_missing_path(&userdata)?;
    let real_parent = resolve_canonical_or_missing_path(parent)?;
    if !real_parent.starts_with(&real_userdata) {
        return Err(Error::Refused("database path is outside service userdata"));
    }
    Ok(())
}

pub fn resolve_database_target_path(db_path: &Path) -> Result<PathBuf> {
    let mut current = db_path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&current).map_err(|_| Error::Io)?;
                current = if link.is_absolute() {
                    link
                } else {
                    let parent = current.parent().ok_or(Error::Invalid)?;
                    resolve_canonical_or_missing_path(parent)?.join(link)
                };
            }
            Ok(_) => return dunce::canonicalize(&current).map_err(|_| Error::Io),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return resolve_canonical_or_missing_path(&current);
            }
            Err(_) => return Err(Error::Io),
        }
    }
    Err(Error::Refused(
        "too many symbolic links resolving database path",
    ))
}

/// Every directory entry looked up while resolving `db_path` the way SQLite's unix VFS does
/// (`unixFullPathname`): each component is appended to the directory resolved so far and, when
/// it is a symbolic link, replaced by the link's contents. The database link, every hop after
/// it and every directory passed through are how `db_path` reaches the database; SQLite keeps
/// its `-wal` and `-shm` beside the final target only. So none of these entries is ever a stale
/// sidecar, whatever its name, and the rollback must not remove or replace one.
fn database_path_entries(db_path: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    let mut resolved = PathBuf::new();
    let mut links = 0;
    walk_database_path(db_path, &mut resolved, &mut entries, &mut links)?;
    Ok(entries)
}

fn walk_database_path(
    path: &Path,
    resolved: &mut PathBuf,
    entries: &mut Vec<PathBuf>,
    links: &mut usize,
) -> Result<()> {
    for component in path.components() {
        match component {
            // Pushing a root replaces what was resolved so far: an absolute link starts over.
            Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                let entry = resolved.join(name);
                entries.push(entry.clone());
                match fs::symlink_metadata(&entry) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        *links += 1;
                        if *links > SQLITE_MAX_SYMLINKS {
                            return Err(Error::Refused(
                                "too many symbolic links resolving database path",
                            ));
                        }
                        let target = fs::read_link(&entry).map_err(|_| Error::Io)?;
                        walk_database_path(&target, resolved, entries, links)?;
                    }
                    Ok(_) => *resolved = entry,
                    Err(error) if error.kind() == ErrorKind::NotFound => *resolved = entry,
                    Err(_) => return Err(Error::Io),
                }
            }
        }
    }
    Ok(())
}

pub fn is_valid_backup_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn database_backup_dir(base_dir: &Path, update_id: &str) -> Result<PathBuf> {
    if !is_valid_backup_id(update_id) {
        return Err(Error::Invalid);
    }
    Ok(base_dir.join("runtime/db-backup").join(update_id))
}

/// Whether `target` is a backup directory directly under the backup root `root`. Like the TS
/// `pathExists`, only "not found" means "no backup": every other error is an error, so an
/// unreadable or unsearchable root can never be mistaken for an empty one. The root is looked
/// at first, without following a symbolic link, so a link cannot redirect the lookup.
pub(crate) fn direct_backup_child(root: &Path, target: &Path) -> Result<bool> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(Error::Io),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(Error::Refused("unsafe backup root directory"));
        }
        Ok(_) => {}
    }
    match fs::symlink_metadata(target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(Error::Io),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            Err(Error::Refused("backup directory is a symbolic link"))
        }
        Ok(_) => Ok(true),
    }
}

pub(crate) fn backup_root(base_dir: &Path) -> PathBuf {
    base_dir.join("runtime/db-backup")
}

pub(crate) fn partial_backup_dir(root: &Path, update_id: &str) -> PathBuf {
    root.join(format!("{update_id}{PARTIAL_SUFFIX}"))
}

fn discarding_backup_dir(root: &Path, update_id: &str) -> PathBuf {
    root.join(format!("{update_id}{DISCARDING_SUFFIX}"))
}

/// Flushes a directory's entries (creates, renames, removals) to disk.
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(path)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| Error::Io)
    }
    // Windows cannot open a directory to flush it.
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Deletes whatever sits at `path` without following a symbolic link. Absent is fine.
pub(crate) fn remove_leftover(path: &Path) -> Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Error::Io),
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    };
    removed.map_err(|_| Error::Io)
}

/// Removes a stale `-wal` or `-shm` without following a symbolic link, so a link whose target
/// is gone is removed too. Absent (or impossible, see [`sidecar_cannot_exist`]) is fine; a
/// directory in its place is refused.
fn remove_stale_sidecar(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if sidecar_cannot_exist(&error) => Ok(()),
        Err(_) => Err(Error::Io),
        Ok(_) => fs::remove_file(path).map_err(|_| Error::Io),
    }
}

/// Publishes a fully built `<id>.partial` as `<id>`. Every file in it was already fsynced.
/// The directory entries are flushed first, then one `rename` makes the backup appear, then
/// the parent is flushed so the rename is durable. Before the rename there is no `<id>`; after
/// it there is a complete one.
pub(crate) fn publish_partial_backup(root: &Path, partial: &Path, complete: &Path) -> Result<()> {
    sync_directory(partial)?;
    fs::rename(partial, complete).map_err(|_| Error::Io)?;
    sync_directory(root)
}

fn format_mib(bytes: u64) -> String {
    format!("{} MiB", bytes / (1024 * 1024))
}

pub fn database_backup_blocker(
    base_dir: &Path,
    db_path: &Path,
    min_headroom_bytes: u64,
    free_bytes_override: Option<u64>,
    expected_uid: u32,
) -> Result<Option<String>> {
    validate_managed_database_path(base_dir, db_path)?;
    let runtime_dir = base_dir.join("runtime");
    ensure_private_directory(&runtime_dir, expected_uid).map_err(|_| Error::Io)?;
    let root = runtime_dir.join("db-backup");
    ensure_private_directory(&root, expected_uid).map_err(|_| Error::Io)?;
    // Leftovers of an earlier crash or failed delete must not count against the free space.
    sweep_backup_leftovers(base_dir, expected_uid);

    let resolved_db = resolve_database_target_path(db_path)?;
    let mut needed = 0u64;
    for suffix in DB_SUFFIXES {
        let candidate = append_path_suffix(&resolved_db, suffix);
        if let Some(meta) = sidecar_metadata(&candidate)? {
            needed = needed.saturating_add(meta.len());
        }
    }

    let available = match free_bytes_override {
        Some(bytes) => Some(bytes),
        None => available_disk_bytes(&root),
    };
    let Some(available) = available else {
        return Ok(None);
    };
    let required = needed.saturating_add(min_headroom_bytes);
    if available >= required {
        return Ok(None);
    }
    Ok(Some(format!(
        "Not enough free disk space to back up the server database before updating ({} available, {} required).",
        format_mib(available),
        format_mib(required)
    )))
}

fn available_disk_bytes(target: &Path) -> Option<u64> {
    let canonical = dunce::canonicalize(target).ok()?;
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .list()
        .iter()
        .filter_map(|disk| {
            let mount = dunce::canonicalize(disk.mount_point())
                .unwrap_or_else(|_| disk.mount_point().to_path_buf());
            canonical
                .starts_with(&mount)
                .then(|| (mount.as_os_str().len(), disk.available_space()))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, avail)| avail)
}

/// Requires a real directory. On Unix the root must belong to `expected_uid`, with group and
/// other write bits clear. Repairing the mode would leave entries planted by earlier writers.
fn is_private_backup_root(root: &Path, expected_uid: u32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let Ok(dir) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root)
        else {
            return false;
        };
        dir.metadata().is_ok_and(|meta| {
            meta.is_dir() && meta.uid() == expected_uid && meta.mode() & 0o022 == 0
        })
    }
    #[cfg(not(unix))]
    {
        let _ = expected_uid;
        is_backup_directory(root)
    }
}

#[cfg(any(not(unix), test))]
fn is_backup_directory(root: &Path) -> bool {
    fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir())
}

/// Startup sweep: deletes the `<id>.partial` and `<id>.discarding` directories (and the
/// `<id>.staging` ones of the TypeScript launcher) that a crash left in the backup root. Neither is ever read, so removing them loses nothing. Does nothing
/// unless the backup root passes the platform directory check.
pub fn sweep_backup_leftovers(base_dir: &Path, expected_uid: u32) {
    let root = backup_root(base_dir);
    if !is_private_backup_root(&root, expected_uid) {
        return;
    }
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let stem = [PARTIAL_SUFFIX, DISCARDING_SUFFIX, LEGACY_STAGING_SUFFIX]
            .into_iter()
            .find_map(|suffix| name.strip_suffix(suffix));
        if stem.is_some_and(is_valid_backup_id) {
            let _ = remove_leftover(&entry.path());
        }
    }
}

pub fn has_restore_marker(base_dir: &Path, update_id: &str) -> Result<bool> {
    let dir = database_backup_dir(base_dir, update_id)?;
    dir.join(RESTORE_MARKER).try_exists().map_err(|_| Error::Io)
}

pub fn discard_database_backup(base_dir: &Path, update_id: &str) -> Result<()> {
    discard_database_backup_with_uid(base_dir, update_id, current_euid())
}

/// Discards a backup atomically: `<id>` is renamed to `<id>.discarding` (and the parent
/// flushed) before anything is deleted, so a crash while deleting leaves no `<id>`, never a
/// directory that is only partly there. With no `<id>` there is nothing to discard and the
/// backup root is not even looked at.
pub fn discard_database_backup_with_uid(
    base_dir: &Path,
    update_id: &str,
    expected_uid: u32,
) -> Result<()> {
    let root = backup_root(base_dir);
    let backup = database_backup_dir(base_dir, update_id)?;
    if !direct_backup_child(&root, &backup)? {
        return Ok(());
    }
    verify_owned_directory(&root, expected_uid)
        .map_err(|_| Error::Refused("unsafe backup root directory"))?;
    let discarding = discarding_backup_dir(&root, update_id);
    remove_leftover(&discarding)?;
    fs::rename(&backup, &discarding).map_err(|_| Error::Io)?;
    sync_directory(&root)?;
    // The backup is gone as of the rename. Failing to delete the renamed directory only leaks
    // disk until the next startup sweep.
    let _ = remove_leftover(&discarding);
    Ok(())
}

pub fn restore_database_backup(
    base_dir: &Path,
    update_id: &str,
    db_path: &Path,
    expected_uid: u32,
) -> Result<()> {
    restore_database_backup_with_uids(base_dir, update_id, db_path, expected_uid, expected_uid)
}

pub fn restore_database_backup_with_uids(
    base_dir: &Path,
    update_id: &str,
    db_path: &Path,
    expected_runtime_uid: u32,
    expected_db_uid: u32,
) -> Result<()> {
    if !db_path.is_absolute() {
        return Err(Error::Invalid);
    }
    validate_managed_database_path(base_dir, db_path)?;
    let root = backup_root(base_dir);
    let backup = database_backup_dir(base_dir, update_id)?;
    // Only a complete `<id>` is ever read. With none there is nothing to restore, so an unsafe
    // backup root must not turn "nothing to restore" into a launcher that cannot start.
    if !direct_backup_child(&root, &backup)? {
        return Ok(());
    }
    verify_owned_directory(&root, expected_runtime_uid)
        .map_err(|_| Error::Refused("unsafe backup root directory"))?;
    verify_owned_directory(&backup, expected_runtime_uid)
        .map_err(|_| Error::Refused("unsafe backup directory"))?;
    let marker = backup.join(RESTORE_MARKER);
    match fs::symlink_metadata(backup.join("database")) {
        Ok(meta) if meta.file_type().is_file() => {}
        _ => return Err(Error::Refused("database backup is incomplete")),
    }

    {
        let mut open = fs::OpenOptions::new();
        open.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = open.open(&marker).map_err(|_| Error::Io)?;
        f.write_all(b"pending\n").map_err(|_| Error::Io)?;
        f.sync_all().map_err(|_| Error::Io)?;
    }
    // The marker must be durable before the database is touched: after a crash, its presence
    // is what routes the next start to the rollback instead of re-running the trial.
    sync_directory(&backup)?;

    let resolved_db = resolve_database_target_path(db_path)?;
    let path_entries = database_path_entries(db_path)?;
    // `db_path` with only its directories resolved. It differs from `resolved_db` exactly when
    // the database file itself is a symbolic link; a symlinked parent directory (a home reached
    // through a link) names the same files and must not be mistaken for one.
    let link_parent = db_path
        .parent()
        .ok_or(Error::Invalid)
        .and_then(resolve_canonical_or_missing_path)?;
    let link_db = link_parent.join(db_path.file_name().ok_or(Error::Invalid)?);
    let db_is_link = link_db != resolved_db;
    let target_parent = resolved_db.parent().ok_or(Error::Invalid)?;
    ensure_db_parent_directory(target_parent, expected_db_uid)?;
    clean_stale_restore_staging_for_db(&resolved_db, expected_db_uid);
    let base_name = resolved_db.file_name().ok_or(Error::Invalid)?;
    let nonce = uuid::Uuid::new_v4();

    #[cfg(unix)]
    let main_existing_mode = {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(&resolved_db)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| m.permissions().mode() & 0o775)
    };

    let mut staged_pairs = Vec::new();
    let mut absent_dsts = Vec::new();
    for suffix in DB_SUFFIXES {
        let src = backup.join(format!("database{suffix}"));
        let dst = append_path_suffix(&resolved_db, suffix);
        if !suffix.is_empty() && path_entries.contains(&dst) {
            // A link or directory on the way to the database that carries its sidecar's name
            // (`db.sqlite -> real.sqlite-wal -> real.sqlite`) is the user's, not a sidecar.
            continue;
        }
        if !src.try_exists().map_err(|_| Error::Io)? {
            if !suffix.is_empty() {
                absent_dsts.push(dst);
            }
            continue;
        }
        let mut src_open = fs::OpenOptions::new();
        src_open.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            src_open.custom_flags(libc::O_NOFOLLOW);
        }
        let mut src_file = src_open.open(&src).map_err(|_| Error::Io)?;

        #[cfg(unix)]
        let desired_mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::symlink_metadata(&dst)
                .ok()
                .filter(|m| m.file_type().is_file())
                .map(|m| m.permissions().mode() & 0o775)
                .or(main_existing_mode)
                .unwrap_or(0o600)
        };

        let mut dst_open = fs::OpenOptions::new();
        dst_open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            dst_open.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let staged = target_parent.join(restore_staging_name(base_name, suffix, &nonce));
        let (staged, mut dst_file) = match dst_open.open(&staged) {
            Ok(file) => (staged, file),
            Err(error) if error.kind() == ErrorKind::InvalidFilename => {
                let short_stem = short_staging_stem(base_name.as_encoded_bytes());
                let staged = target_parent.join(restore_staging_name(
                    OsStr::new(&short_stem),
                    suffix,
                    &nonce,
                ));
                let file = dst_open.open(&staged).map_err(|_| Error::Io)?;
                (staged, file)
            }
            Err(_) => return Err(Error::Io),
        };
        let copied_ok = std::io::copy(&mut src_file, &mut dst_file)
            .and_then(|_| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if desired_mode != 0o600 {
                        dst_file.set_permissions(fs::Permissions::from_mode(desired_mode))?;
                    }
                }
                dst_file.sync_all()
            })
            .is_ok();
        if !copied_ok {
            let _ = fs::remove_file(&staged);
            for (prev_staged, _) in &staged_pairs {
                let _ = fs::remove_file(prev_staged);
            }
            return Err(Error::Io);
        }
        drop(dst_file);
        staged_pairs.push((staged, dst));
    }

    for (staged, dst) in &staged_pairs {
        match fs::rename(staged, dst) {
            Ok(()) => {}
            #[cfg(unix)]
            Err(err) if err.raw_os_error() == Some(libc::EBUSY) => {
                use std::os::unix::fs::OpenOptionsExt;
                let overwrite = fs::File::open(staged).and_then(|mut sf| {
                    let mut df = fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(dst)?;
                    std::io::copy(&mut sf, &mut df)?;
                    df.sync_all()
                });
                let _ = fs::remove_file(staged);
                if overwrite.is_err() {
                    for (rem, _) in &staged_pairs {
                        let _ = fs::remove_file(rem);
                    }
                    return Err(Error::Io);
                }
            }
            Err(_) => {
                for (rem, _) in &staged_pairs {
                    let _ = fs::remove_file(rem);
                }
                return Err(Error::Io);
            }
        }
    }
    for dst in &absent_dsts {
        remove_stale_sidecar(dst)?;
    }
    if db_is_link {
        // A name beside the link that is on its way to the database (the database itself in
        // `db.sqlite -> db.sqlite-wal`, the middle hop of `db.sqlite -> db.sqlite-wal ->
        // real.sqlite`, the directory of `db.sqlite -> db.sqlite-wal/real.sqlite`) shares its
        // name with a stale sidecar of the link, but is the user's and must never be cleared.
        for suffix in ["-wal", "-shm"] {
            let link_sidecar = append_path_suffix(&link_db, suffix);
            if !path_entries.contains(&link_sidecar) {
                remove_stale_sidecar(&link_sidecar)?;
            }
        }
    }
    sync_directory(target_parent)?;
    if db_is_link && link_parent != target_parent {
        // The removal of stale sidecar links happened in the symlink's own directory.
        sync_directory(&link_parent)?;
    }
    Ok(())
}

#[cfg(test)]
mod backup_directory_tests {
    use super::*;

    #[test]
    fn portable_backup_root_requires_a_real_directory() {
        let temp = tempfile::tempdir().expect("backup root fixture");
        assert!(is_backup_directory(temp.path()));

        let file = temp.path().join("file");
        fs::write(&file, "").expect("regular file fixture");
        assert!(!is_backup_directory(&file));
        assert!(!is_backup_directory(&temp.path().join("missing")));

        #[cfg(unix)]
        {
            let symlink = temp.path().join("link");
            std::os::unix::fs::symlink(temp.path(), &symlink).expect("directory symlink fixture");
            assert!(symlink.is_dir(), "the link resolves to a directory");
            assert!(!is_backup_directory(&symlink));
        }
    }

    /// The entries SQLite's path resolution looks up: each link is replaced by its contents,
    /// relative to the directory resolved so far, an absolute link starts over from the root,
    /// `..` steps out of the resolved directory, a missing name ends the walk where it is, and a
    /// loop is refused.
    #[cfg(unix)]
    #[test]
    fn database_path_entries_follow_links_like_sqlite() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().expect("link fixture");
        let root = dunce::canonicalize(temp.path()).expect("canonical fixture root");
        fs::create_dir(root.join("store")).expect("store fixture");
        fs::create_dir(root.join("sub")).expect("sub fixture");
        symlink("store", root.join("dir")).expect("directory link fixture");
        symlink(root.join("dir/real.sqlite"), root.join("hop")).expect("absolute hop fixture");
        symlink("sub/../hop", root.join("db.sqlite")).expect("database link fixture");
        symlink("missing.sqlite", root.join("dangling.sqlite")).expect("dangling link fixture");

        let entries = database_path_entries(&root.join("db.sqlite")).expect("entries");
        let tail: Vec<_> = entries
            .iter()
            .filter_map(|entry| entry.strip_prefix(&root).ok())
            .filter(|tail| !tail.as_os_str().is_empty())
            .collect();
        assert_eq!(
            tail,
            [
                Path::new("db.sqlite"),
                Path::new("sub"),
                Path::new("hop"),
                Path::new("dir"),
                Path::new("store"),
                Path::new("store/real.sqlite"),
            ]
        );

        let dangling = database_path_entries(&root.join("dangling.sqlite")).expect("entries");
        assert_eq!(dangling.last(), Some(&root.join("missing.sqlite")));

        // Any lookup error but "not found" is an error, here a name under a regular file.
        fs::write(root.join("plain"), b"").expect("regular file fixture");
        assert!(matches!(
            database_path_entries(&root.join("plain/db.sqlite")),
            Err(Error::Io)
        ));

        symlink("loop-b", root.join("loop-a")).expect("loop fixture");
        symlink("loop-a", root.join("loop-b")).expect("loop fixture");
        assert!(matches!(
            database_path_entries(&root.join("loop-a")),
            Err(Error::Refused(_))
        ));
    }
}
