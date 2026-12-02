use crate::{
    Error, Result,
    pinned_runtime::{current_euid, ensure_private_directory, verify_owned_directory},
};
use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
};

pub const DEFAULT_BACKUP_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;
const RESTORE_MARKER: &str = ".restore-pending";
const DB_SUFFIXES: [&str; 3] = ["", "-wal", "-shm"];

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

fn matches_db_restore_staging_name(entry_bytes: &[u8], base_bytes: &[u8]) -> bool {
    const MARKER: &[u8] = b".restore-";
    const UUID_LEN: usize = 36;
    if base_bytes.is_empty() || entry_bytes.len() < 1 + base_bytes.len() + MARKER.len() + UUID_LEN {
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
    if !stem.starts_with(base_bytes) {
        return false;
    }
    matches!(&stem[base_bytes.len()..], b"" | b"-wal" | b"-shm")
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

pub(crate) fn direct_backup_child(_root: &Path, target: &Path) -> Result<bool> {
    let Ok(meta) = fs::symlink_metadata(target) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::Refused("backup directory is a symbolic link"));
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
    for suffix in DB_SUFFIXES {
        let candidate = append_path_suffix(&resolved_db, suffix);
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
    discard_database_backup_with_uid(base_dir, update_id, current_euid())
}

pub fn discard_database_backup_with_uid(
    base_dir: &Path,
    update_id: &str,
    expected_uid: u32,
) -> Result<()> {
    let dir = database_backup_dir(base_dir, update_id)?;
    let root = base_dir.join("runtime/db-backup");
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Error::Io),
        Ok(_) => {}
    }
    verify_owned_directory(&root, expected_uid)
        .map_err(|_| Error::Refused("unsafe backup root directory"))?;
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
    let root = base_dir.join("runtime/db-backup");
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Error::Io),
        Ok(_) => {}
    }
    verify_owned_directory(&root, expected_runtime_uid)
        .map_err(|_| Error::Refused("unsafe backup root directory"))?;
    let backup = database_backup_dir(base_dir, update_id)?;
    match fs::symlink_metadata(&backup) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Error::Io),
        Ok(_) => {}
    }
    if !direct_backup_child(&root, &backup)? {
        return Err(Error::Refused("database backup is missing"));
    }
    verify_owned_directory(&backup, expected_runtime_uid)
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
        if !src.try_exists().map_err(|_| Error::Io)? {
            if !suffix.is_empty() {
                absent_dsts.push(dst);
            }
            continue;
        }
        let mut staged_name = OsString::from(".");
        staged_name.push(base_name);
        staged_name.push(suffix);
        staged_name.push(format!(".restore-{nonce}"));
        let staged = target_parent.join(staged_name);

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
        let mut dst_file = dst_open.open(&staged).map_err(|_| Error::Io)?;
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
    for dst in absent_dsts {
        if dst.try_exists().map_err(|_| Error::Io)? {
            fs::remove_file(&dst).map_err(|_| Error::Io)?;
        }
    }
    if resolved_db != db_path {
        for suffix in ["-wal", "-shm"] {
            let link_sidecar = append_path_suffix(db_path, suffix);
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
