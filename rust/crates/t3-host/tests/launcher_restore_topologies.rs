//! Database rollback across unusual names and link topologies: errors that must stop the
//! rollback, names too long to have sidecars, and symbolic-link chains whose links belong to
//! the user and must survive the restore.
#![cfg(unix)]

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use t3_host::{
    Error,
    pinned_runtime::current_euid,
    service_launcher::{
        NativeBackupCopy, ServiceState, ServiceUpdate, TrialHost,
        clean_stale_restore_staging_for_db, database_backup_blocker, has_restore_marker,
        prepare_and_start_trial, restore_database_backup,
    },
};

const ID: &str = "topology";
const OLD: [&[u8]; 3] = [b"MAIN-OLD", b"WAL-OLD", b"SHM-OLD"];
const TRIAL: [&[u8]; 3] = [b"MAIN-TRIAL", b"WAL-TRIAL", b"SHM-TRIAL"];
const UUID: &str = "123e4567-e89b-12d3-a456-426614174000";

struct NoopTrial;

#[async_trait]
impl TrialHost for NoopTrial {
    async fn start_trial(&self, _pending: &ServiceUpdate) -> t3_host::Result<()> {
        Ok(())
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn siblings(path: &Path) -> [PathBuf; 3] {
    [
        path.to_owned(),
        sidecar(path, "-wal"),
        sidecar(path, "-shm"),
    ]
}

fn write_db(path: &Path, bytes: [&[u8]; 3]) {
    for (p, contents) in siblings(path).into_iter().zip(bytes) {
        fs::write(p, contents).unwrap();
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| format!("ABSENT ({e})"))
}

fn assert_db(path: &Path, bytes: [&[u8]; 3]) {
    for (p, contents) in siblings(path).into_iter().zip(bytes) {
        assert_eq!(
            read(&p),
            String::from_utf8_lossy(contents),
            "{}",
            p.display()
        );
    }
}

fn assert_absent(path: &Path) {
    assert_eq!(
        fs::symlink_metadata(path).map(|_| ()).map_err(|e| e.kind()),
        Err(std::io::ErrorKind::NotFound),
        "{} still exists",
        path.display()
    );
}

fn assert_link(path: &Path, to: &str) {
    assert_eq!(
        fs::read_link(path).map_err(|e| e.to_string()),
        Ok(PathBuf::from(to)),
        "{} is no longer the user's link",
        path.display()
    );
}

/// A service home whose `userdata` is private, as the launcher requires.
fn home(root: &Path) -> PathBuf {
    let base = root.join("home");
    fs::create_dir_all(base.join("userdata")).unwrap();
    fs::set_permissions(base.join("userdata"), fs::Permissions::from_mode(0o700)).unwrap();
    base
}

fn pending_state(db: &Path) -> ServiceState {
    ServiceState {
        protocol: 4,
        active_version: "1.0.0".into(),
        update: Some(ServiceUpdate::Pending {
            id: ID.into(),
            from_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
            db_path: db.to_str().unwrap().into(),
        }),
    }
}

async fn take_backup(base: &Path, db: &Path) -> t3_host::Result<bool> {
    prepare_and_start_trial(
        base,
        &pending_state(db),
        &NativeBackupCopy,
        &NoopTrial,
        t3_process::CancellationToken::new(),
    )
    .await
}

fn restore(base: &Path, db: &Path) -> t3_host::Result<()> {
    restore_database_backup(base, ID, db, current_euid())
}

fn backup_files(base: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(base.join("runtime/db-backup").join(ID))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn staging_leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".restore-"))
        .collect()
}

/// Permission tests mean nothing to root, who bypasses directory modes.
fn running_as_root() -> bool {
    if current_euid() == 0 {
        eprintln!("skipped: root ignores directory permissions");
        return true;
    }
    false
}

/// Puts a directory's mode back when the test ends, pass or fail, so the temp dir can be removed.
struct RestoreMode(PathBuf);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

// ---- Errors that must stop the rollback ----

/// A stale `-wal` the rollback cannot remove (here a directory, which it must not delete) stops
/// the rollback with an error. The restore marker stays, so the next start retries the rollback.
#[tokio::test]
async fn a_stale_sidecar_that_cannot_be_removed_fails_the_restore() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let db = base.join("userdata/db.sqlite");
    fs::write(&db, OLD[0]).unwrap();
    take_backup(&base, &db).await.unwrap();
    fs::write(&db, TRIAL[0]).unwrap();
    let wal = sidecar(&db, "-wal");
    fs::create_dir(&wal).unwrap();
    fs::write(wal.join("keep"), b"DIR-CONTENT").unwrap();

    assert!(matches!(restore(&base, &db), Err(Error::Io)));
    assert!(has_restore_marker(&base, ID).unwrap());
    assert_eq!(read(&wal.join("keep")), "DIR-CONTENT");
    assert_eq!(read(&db), "MAIN-OLD");

    fs::remove_dir_all(&wal).unwrap();
    restore(&base, &db).unwrap();
    assert_eq!(read(&db), "MAIN-OLD");
    assert_absent(&wal);
}

/// The same for a stale sidecar beside a database symlink.
#[tokio::test]
async fn a_stale_link_sidecar_that_cannot_be_removed_fails_the_restore() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let target = base.join("userdata/target.sqlite");
    let link = base.join("userdata/db.sqlite");
    symlink("target.sqlite", &link).unwrap();
    write_db(&target, OLD);
    take_backup(&base, &link).await.unwrap();
    write_db(&target, TRIAL);
    let link_wal = sidecar(&link, "-wal");
    fs::create_dir(&link_wal).unwrap();
    fs::write(link_wal.join("keep"), b"LINK-DIR-CONTENT").unwrap();

    assert!(matches!(restore(&base, &link), Err(Error::Io)));
    assert!(has_restore_marker(&base, ID).unwrap());
    assert_eq!(read(&link_wal.join("keep")), "LINK-DIR-CONTENT");
    assert_db(&target, OLD);

    fs::remove_dir_all(&link_wal).unwrap();
    restore(&base, &link).unwrap();
    assert_db(&target, OLD);
    assert_absent(&link_wal);
}

/// Removing a stale sidecar beside a database symlink changes the link's own directory, which
/// is not the target's. That directory must be flushed too: when it cannot be opened to flush,
/// the rollback reports the error instead of claiming a removal that may not be durable.
#[tokio::test]
async fn restore_flushes_the_directory_of_a_database_link() {
    if running_as_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let userdata = base.join("userdata");
    let sub = userdata.join("sub");
    fs::create_dir(&sub).unwrap();
    let target = sub.join("target.sqlite");
    let link = userdata.join("db.sqlite");
    symlink("sub/target.sqlite", &link).unwrap();
    write_db(&target, OLD);
    take_backup(&base, &link).await.unwrap();
    write_db(&target, TRIAL);
    let link_wal = sidecar(&link, "-wal");
    fs::write(&link_wal, b"STALE-LINK-WAL").unwrap();

    // Writable and searchable, so the stale sidecar can be removed, but not readable, so the
    // directory cannot be opened to flush it.
    let _mode = RestoreMode(userdata.clone());
    fs::set_permissions(&userdata, fs::Permissions::from_mode(0o300)).unwrap();
    assert!(matches!(restore(&base, &link), Err(Error::Io)));
    // Everything before the flush happened, so the flush is what failed.
    assert_db(&target, OLD);
    assert_absent(&link_wal);

    fs::set_permissions(&userdata, fs::Permissions::from_mode(0o700)).unwrap();
    restore(&base, &link).unwrap();
}

// ---- Names too long to have sidecars ----

/// A database name of 253 bytes leaves no room for `-wal` or `-shm` (257 bytes, over the
/// 255-byte name limit): those sidecars cannot exist. Sizing, backing up and restoring the
/// database treat them as absent instead of failing.
#[tokio::test]
async fn a_database_name_too_long_for_its_sidecars_backs_up_and_restores() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let userdata = base.join("userdata");
    let db = userdata.join("d".repeat(253));
    fs::write(&db, OLD[0]).unwrap();
    assert_eq!(
        fs::symlink_metadata(sidecar(&db, "-wal"))
            .map(|_| ())
            .map_err(|e| e.raw_os_error()),
        Err(Some(libc::ENAMETOOLONG)),
        "the test filesystem must reject the 257-byte sidecar name"
    );

    assert_eq!(
        database_backup_blocker(&base, &db, 0, Some(1 << 30), current_euid()).unwrap(),
        None
    );
    assert!(take_backup(&base, &db).await.unwrap());
    assert_eq!(backup_files(&base), ["database"]);
    fs::write(&db, TRIAL[0]).unwrap();

    restore(&base, &db).unwrap();
    assert_eq!(read(&db), "MAIN-OLD");
    assert_eq!(staging_leftovers(&userdata), Vec::<String>::new());
}

/// A 253-byte database symlink to a short name: the target's sidecars are restored, and the
/// link's own sidecars, which cannot exist, are simply absent.
#[tokio::test]
async fn a_database_link_name_too_long_for_its_sidecars_restores() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let userdata = base.join("userdata");
    let target = userdata.join("target.sqlite");
    let link = userdata.join("l".repeat(253));
    symlink("target.sqlite", &link).unwrap();
    write_db(&target, OLD);
    take_backup(&base, &link).await.unwrap();
    write_db(&target, TRIAL);

    restore(&base, &link).unwrap();
    assert_db(&target, OLD);
    assert_link(&link, "target.sqlite");
}

/// A name long enough that `.<name>-wal.restore-<uuid>` exceeds the name limit, while the
/// sidecars themselves fit. The restore stages under a shorter name instead of failing, and a
/// crash leftover under that shorter name is cleaned like any other.
#[tokio::test]
async fn a_long_database_name_restores_through_short_staging_names() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let userdata = base.join("userdata");
    let name = "s".repeat(220);
    let db = userdata.join(&name);
    write_db(&db, OLD);
    take_backup(&base, &db).await.unwrap();
    assert_eq!(
        backup_files(&base),
        ["database", "database-shm", "database-wal"]
    );
    write_db(&db, TRIAL);

    restore(&base, &db).unwrap();
    assert_db(&db, OLD);
    assert_eq!(staging_leftovers(&userdata), Vec::<String>::new());

    let key = |name: &str| hex::encode(&Sha256::digest(name.as_bytes())[..16]);
    let stale = [
        format!(".{}.restore-{UUID}", key(&name)),
        format!(".{}-wal.restore-{UUID}", key(&name)),
        format!(".{}-shm.restore-{UUID}", key(&name)),
    ];
    let unrelated = [
        format!(".{}-wal.restore-{UUID}", key("other.sqlite")),
        format!(".{}-journal.restore-{UUID}", key(&name)),
        format!("{}-wal.restore-{UUID}", key(&name)),
    ];
    for leftover in stale.iter().chain(&unrelated) {
        fs::write(userdata.join(leftover), b"staged").unwrap();
    }
    clean_stale_restore_staging_for_db(&db, current_euid());
    for leftover in &stale {
        assert_absent(&userdata.join(leftover));
    }
    for kept in &unrelated {
        assert_eq!(read(&userdata.join(kept)), "staged", "{kept}");
    }
}

/// Only an impossible name counts as an absent sidecar. A `-wal` that is a link to itself
/// cannot be read either, but that is an error the backup must report, not skip.
#[tokio::test]
async fn other_sidecar_errors_still_fail_the_backup() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let db = base.join("userdata/db.sqlite");
    fs::write(&db, OLD[0]).unwrap();
    symlink("db.sqlite-wal", sidecar(&db, "-wal")).unwrap();

    assert!(matches!(
        database_backup_blocker(&base, &db, 0, Some(1 << 30), current_euid()),
        Err(Error::Io)
    ));
    assert!(matches!(take_backup(&base, &db).await, Err(Error::Io)));
    assert!(!base.join("runtime/db-backup").join(ID).exists());
}

// ---- Link topologies ----

/// `db.sqlite -> db.sqlite-wal -> real.sqlite`: SQLite follows every hop and keeps its `-wal`
/// and `-shm` beside `real.sqlite`, so the intermediate link is the user's, not a stale
/// sidecar. Removing it would leave `db.sqlite` dangling and the service on an empty database.
/// The first link is written plainly, as an absolute path, and through `sub/..`.
#[tokio::test]
async fn a_two_hop_database_link_keeps_its_intermediate_link() {
    for spelling in ["plain", "absolute", "parent"] {
        let temp = tempfile::tempdir().unwrap();
        let base = home(temp.path());
        let userdata = base.join("userdata");
        fs::create_dir(userdata.join("sub")).unwrap();
        let real = userdata.join("real.sqlite");
        let hop = userdata.join("db.sqlite-wal");
        let link = userdata.join("db.sqlite");
        let first = match spelling {
            "plain" => "db.sqlite-wal".to_owned(),
            "absolute" => hop.to_str().unwrap().to_owned(),
            _ => "sub/../db.sqlite-wal".to_owned(),
        };
        symlink("real.sqlite", &hop).unwrap();
        symlink(&first, &link).unwrap();
        write_db(&real, OLD);
        take_backup(&base, &link).await.unwrap();
        write_db(&real, TRIAL);
        fs::write(userdata.join("db.sqlite-shm"), b"STALE-LINK-SHM").unwrap();

        restore(&base, &link).unwrap();
        assert_db(&real, OLD);
        assert_link(&hop, "real.sqlite");
        assert_link(&link, &first);
        assert_eq!(read(&link), "MAIN-OLD", "{spelling}");
        assert_absent(&userdata.join("db.sqlite-shm"));
    }
}

/// The link reaches the database through a directory named like the link's sidecar
/// (`db.sqlite -> db.sqlite-wal/real.sqlite`). That directory, or the directory link in its
/// place, is part of the path to the database, never a stale sidecar.
#[tokio::test]
async fn a_database_link_through_a_directory_named_like_its_sidecar_keeps_it() {
    for directory_is_link in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let base = home(temp.path());
        let userdata = base.join("userdata");
        let via = userdata.join("db.sqlite-wal");
        let real_dir = if directory_is_link {
            let real_dir = userdata.join("store");
            fs::create_dir(&real_dir).unwrap();
            symlink("store", &via).unwrap();
            real_dir
        } else {
            fs::create_dir(&via).unwrap();
            via.clone()
        };
        let real = real_dir.join("real.sqlite");
        let link = userdata.join("db.sqlite");
        symlink("db.sqlite-wal/real.sqlite", &link).unwrap();
        write_db(&real, OLD);
        take_backup(&base, &link).await.unwrap();
        write_db(&real, TRIAL);

        let restored = restore(&base, &link);
        assert!(
            restored.is_ok(),
            "directory link {directory_is_link}: {restored:?}"
        );
        assert_db(&real, OLD);
        if directory_is_link {
            assert_link(&via, "store");
        }
        assert_eq!(read(&link), "MAIN-OLD");
    }
}

/// `db.sqlite -> real.sqlite-wal -> real.sqlite`: a hop of the chain carries the name of the
/// target's own `-wal`. Replacing it with the backed-up `-wal` would cut the user's link, so the
/// restore leaves it alone and still restores the database.
#[tokio::test]
async fn a_link_hop_named_like_the_target_sidecar_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let userdata = base.join("userdata");
    let real = userdata.join("real.sqlite");
    let hop = sidecar(&real, "-wal");
    let link = userdata.join("db.sqlite");
    fs::write(&real, OLD[0]).unwrap();
    fs::write(sidecar(&real, "-shm"), OLD[2]).unwrap();
    symlink("real.sqlite", &hop).unwrap();
    symlink("real.sqlite-wal", &link).unwrap();
    take_backup(&base, &link).await.unwrap();
    fs::write(&real, TRIAL[0]).unwrap();
    fs::write(sidecar(&real, "-shm"), TRIAL[2]).unwrap();

    restore(&base, &link).unwrap();
    assert_link(&hop, "real.sqlite");
    assert_link(&link, "real.sqlite-wal");
    assert_eq!(read(&real), "MAIN-OLD");
    assert_eq!(read(&sidecar(&real, "-shm")), "SHM-OLD");
}

/// A link loop has no database to restore into. The rollback fails without removing anything
/// and keeps its marker and backup; once the link is fixed, it completes.
#[tokio::test]
async fn a_database_link_loop_fails_the_restore_without_removing_anything() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let userdata = base.join("userdata");
    let real = userdata.join("real.sqlite");
    let link = userdata.join("db.sqlite");
    let wal_link = sidecar(&link, "-wal");
    symlink("real.sqlite", &link).unwrap();
    write_db(&real, OLD);
    take_backup(&base, &link).await.unwrap();
    write_db(&real, TRIAL);
    fs::remove_file(&link).unwrap();
    symlink("db.sqlite-wal", &link).unwrap();
    symlink("db.sqlite", &wal_link).unwrap();

    assert!(matches!(restore(&base, &link), Err(Error::Refused(_))));
    assert_link(&link, "db.sqlite-wal");
    assert_link(&wal_link, "db.sqlite");
    assert_db(&real, TRIAL);
    assert!(has_restore_marker(&base, ID).unwrap());

    fs::remove_file(&link).unwrap();
    symlink("real.sqlite", &link).unwrap();
    restore(&base, &link).unwrap();
    assert_db(&real, OLD);
    assert_absent(&wal_link);
}

/// A database path that now leads to a directory cannot take the backup. The restore fails,
/// the directory and its contents stay, and no staging file is left beside it.
#[tokio::test]
async fn a_database_link_to_a_directory_fails_the_restore_without_touching_it() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let userdata = base.join("userdata");
    let real = userdata.join("real.sqlite");
    let link = userdata.join("db.sqlite");
    symlink("real.sqlite", &link).unwrap();
    write_db(&real, OLD);
    take_backup(&base, &link).await.unwrap();
    let dir = userdata.join("folder");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("keep"), b"FOLDER-CONTENT").unwrap();
    fs::remove_file(&link).unwrap();
    symlink("folder", &link).unwrap();

    assert!(restore(&base, &link).is_err());
    assert_eq!(read(&dir.join("keep")), "FOLDER-CONTENT");
    assert_link(&link, "folder");
    assert!(has_restore_marker(&base, ID).unwrap());
    assert_eq!(staging_leftovers(&userdata), Vec::<String>::new());
}

/// Stale sidecars that are links into another database's files are unlinked; the other
/// database's files are never followed or touched.
#[tokio::test]
async fn sidecar_links_into_another_database_only_lose_the_link() {
    let temp = tempfile::tempdir().unwrap();
    let base = home(temp.path());
    let userdata = base.join("userdata");
    let target = userdata.join("target.sqlite");
    let other = userdata.join("other.sqlite");
    let link = userdata.join("db.sqlite");
    symlink("target.sqlite", &link).unwrap();
    fs::write(&target, OLD[0]).unwrap();
    write_db(&other, [b"OTHER-MAIN", b"OTHER-WAL", b"OTHER-SHM"]);
    take_backup(&base, &link).await.unwrap();
    assert_eq!(backup_files(&base), ["database"]);
    fs::write(&target, TRIAL[0]).unwrap();
    symlink("other.sqlite-wal", sidecar(&link, "-wal")).unwrap();
    symlink("other.sqlite-shm", sidecar(&target, "-shm")).unwrap();

    restore(&base, &link).unwrap();
    assert_eq!(read(&target), "MAIN-OLD");
    assert_absent(&sidecar(&link, "-wal"));
    assert_absent(&sidecar(&target, "-shm"));
    assert_db(&other, [b"OTHER-MAIN", b"OTHER-WAL", b"OTHER-SHM"]);
}
