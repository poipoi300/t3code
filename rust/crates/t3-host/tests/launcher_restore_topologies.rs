//! Database rollback across unusual names and link topologies: errors that must stop the
//! rollback.
#![cfg(unix)]

use async_trait::async_trait;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use t3_host::{
    Error,
    pinned_runtime::current_euid,
    service_launcher::{
        NativeBackupCopy, ServiceState, ServiceUpdate, TrialHost, has_restore_marker,
        prepare_and_start_trial, restore_database_backup,
    },
};

const ID: &str = "topology";
const OLD: [&[u8]; 3] = [b"MAIN-OLD", b"WAL-OLD", b"SHM-OLD"];
const TRIAL: [&[u8]; 3] = [b"MAIN-TRIAL", b"WAL-TRIAL", b"SHM-TRIAL"];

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
