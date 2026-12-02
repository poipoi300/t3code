use crate::{
    Error, Result,
    pinned_runtime::{ensure_private_directory, verify_owned_directory},
};
use std::{
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
};

pub const DEFAULT_BACKUP_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;
const RESTORE_MARKER: &str = ".restore-pending";
const DB_SUFFIXES: [&str; 3] = ["", "-wal", "-shm"];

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

pub(crate) fn verify_non_world_writable_owned_dir(path: &Path, expected_uid: u32) -> Result<()> {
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

fn ensure_db_parent_directory(path: &Path, expected_uid: u32) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path).map_err(|_| Error::Io)?;
        }
        Err(_) => return Err(Error::Io),
    }
    verify_non_world_writable_owned_dir(path, expected_uid)
}

pub fn clean_stale_restore_staging_in_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if let Some((prefix, uuid_part)) = name.rsplit_once(".restore-")
            && prefix.starts_with('.')
            && prefix.len() > 1
            && uuid_part.len() == 36
            && uuid::Uuid::try_parse(uuid_part).is_ok()
        {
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

pub(crate) fn direct_backup_child(root: &Path, target: &Path) -> Result<bool> {
    let Ok(meta) = fs::symlink_metadata(target) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::Refused("backup directory is a symbolic link"));
    }
    let real_root = dunce::canonicalize(root).map_err(|_| Error::Io)?;
    let real_target = dunce::canonicalize(target).map_err(|_| Error::Io)?;
    let Some(name) = target.file_name() else {
        return Err(Error::Invalid);
    };
    if real_target != real_root.join(name) {
        return Err(Error::Refused("backup directory escaped root"));
    }
    Ok(true)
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

    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".staging") {
                let path = entry.path();
                if direct_backup_child(&root, &path)? {
                    let _ = fs::remove_dir_all(&path);
                }
            }
        }
    }

    let resolved_db = resolve_database_target_path(db_path)?;
    let mut needed = 0u64;
    let db_str = resolved_db.to_string_lossy();
    for suffix in DB_SUFFIXES {
        let candidate = PathBuf::from(format!("{db_str}{suffix}"));
        match fs::metadata(&candidate) {
            Ok(meta) => needed = needed.saturating_add(meta.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(Error::Io),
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

pub fn has_restore_marker(base_dir: &Path, update_id: &str) -> Result<bool> {
    let dir = database_backup_dir(base_dir, update_id)?;
    dir.join(RESTORE_MARKER).try_exists().map_err(|_| Error::Io)
}

pub fn discard_database_backup(base_dir: &Path, update_id: &str) -> Result<()> {
    let dir = database_backup_dir(base_dir, update_id)?;
    let root = base_dir.join("runtime/db-backup");
    if !root.try_exists().map_err(|_| Error::Io)? {
        return Ok(());
    }
    let staging = root.join(format!("{update_id}.staging"));
    for path in [&staging, &dir] {
        if path.try_exists().map_err(|_| Error::Io)? && direct_backup_child(&root, path)? {
            fs::remove_dir_all(path).map_err(|_| Error::Io)?;
        }
    }
    Ok(())
}

pub fn restore_database_backup(
    base_dir: &Path,
    update_id: &str,
    db_path: &Path,
    expected_uid: u32,
) -> Result<()> {
    if !db_path.is_absolute() {
        return Err(Error::Invalid);
    }
    validate_managed_database_path(base_dir, db_path)?;
    let root = base_dir.join("runtime/db-backup");
    let backup = database_backup_dir(base_dir, update_id)?;
    match fs::symlink_metadata(&backup) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Error::Io),
        Ok(_) => {}
    }
    if !direct_backup_child(&root, &backup)? {
        return Err(Error::Refused("database backup is missing"));
    }
    verify_owned_directory(&backup, expected_uid)
        .map_err(|_| Error::Refused("unsafe backup directory"))?;
    let marker = backup.join(RESTORE_MARKER);
    let marker_exists = marker.try_exists().map_err(|_| Error::Io)?;
    let backup_main = backup.join("database");
    match fs::symlink_metadata(&backup_main) {
        Ok(meta) if meta.file_type().is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !marker_exists => {
            return Ok(());
        }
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

    let resolved_db = resolve_database_target_path(db_path)?;
    let target_parent = resolved_db.parent().ok_or(Error::Invalid)?;
    ensure_db_parent_directory(target_parent, expected_uid)?;
    clean_stale_restore_staging_in_dir(target_parent);
    let resolved_str = resolved_db.to_string_lossy().into_owned();
    let raw_db_str = db_path.to_string_lossy().into_owned();
    let base_name = resolved_db
        .file_name()
        .ok_or(Error::Invalid)?
        .to_string_lossy()
        .into_owned();
    let nonce = uuid::Uuid::new_v4();

    let mut staged_pairs = Vec::new();
    let mut absent_dsts = Vec::new();
    for suffix in DB_SUFFIXES {
        let src = backup.join(format!("database{suffix}"));
        let dst = PathBuf::from(format!("{resolved_str}{suffix}"));
        if !src.try_exists().map_err(|_| Error::Io)? {
            if !suffix.is_empty() {
                absent_dsts.push(dst);
            }
            continue;
        }
        let staged = target_parent.join(format!(".{base_name}{suffix}.restore-{nonce}"));
        let mut src_open = fs::OpenOptions::new();
        src_open.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            src_open.custom_flags(libc::O_NOFOLLOW);
        }
        let mut src_file = src_open.open(&src).map_err(|_| Error::Io)?;

        let mut dst_open = fs::OpenOptions::new();
        dst_open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            dst_open.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut dst_file = dst_open.open(&staged).map_err(|_| Error::Io)?;
        if std::io::copy(&mut src_file, &mut dst_file)
            .and_then(|_| dst_file.sync_all())
            .is_err()
        {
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
        if fs::rename(staged, dst).is_err() {
            for (rem, _) in &staged_pairs {
                let _ = fs::remove_file(rem);
            }
            return Err(Error::Io);
        }
    }
    for dst in absent_dsts {
        if dst.try_exists().map_err(|_| Error::Io)? {
            fs::remove_file(&dst).map_err(|_| Error::Io)?;
        }
    }
    if resolved_db != db_path {
        for suffix in ["-wal", "-shm"] {
            let link_sidecar = PathBuf::from(format!("{raw_db_str}{suffix}"));
            if link_sidecar.try_exists().unwrap_or(false) {
                let _ = fs::remove_file(&link_sidecar);
            }
        }
    }
    #[cfg(unix)]
    if let Ok(dir_file) = fs::File::open(target_parent) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}
