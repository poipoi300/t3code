#![cfg(unix)]

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use t3_host::{
    pinned_runtime::{current_euid, verify_owned_directory, verify_runtime_executable},
    service_launcher::*,
};

const LAUNCHER_DEADLINE: Duration = Duration::from_secs(60);

#[cfg(target_os = "linux")]
const KILLSHIM_C: &str = include_str!("launcher_crash_matrix_killshim.c");

struct NoopTrialHost;
#[async_trait::async_trait]
impl TrialHost for NoopTrialHost {
    async fn start_trial(&self, _pending: &ServiceUpdate) -> t3_host::Result<()> {
        Ok(())
    }
}

fn install_sh_runtime(base: &Path, version: &str, dir_mode: u32, sh_body: &str) {
    let dir = base.join("runtime/versions").join(version);
    fs::create_dir_all(&dir).unwrap();
    for d in [
        base.join("runtime"),
        base.join("runtime/versions"),
        dir.clone(),
    ] {
        fs::set_permissions(&d, fs::Permissions::from_mode(dir_mode)).unwrap();
    }
    let bin = dir.join("t3");
    fs::write(&bin, format!("#!/bin/sh\nset -eu\n{sh_body}\n")).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join(".install-complete"), format!("{version}\n")).unwrap();
}

fn sh_boot_record(ev: &Path, db: &Path, role: &str) -> String {
    format!(
        r#"
read_or_absent() {{
  if [ -f "$1" ]; then cat "$1"; else printf 'ABSENT'; fi
}}
M=$(read_or_absent {db:?})
W=$(read_or_absent "{db_s}-wal")
S=$(read_or_absent "{db_s}-shm")
printf '%s|%s|%s|%s\n' {role:?} "$M" "$W" "$S" >> "{ev_s}/boots.log"
"#,
        db = db,
        db_s = db.display(),
        role = role,
        ev_s = ev.display(),
    )
}

fn setup_matrix_fixture(base: &Path, ev: &Path, target_missing: bool, dir_mode: u32) {
    let data = base.join("userdata");
    let db = data.join("db.sqlite");
    fs::create_dir_all(ev).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(dir_mode)).unwrap();
    fs::write(&db, b"MAIN-OLD").unwrap();
    fs::write(data.join("db.sqlite-wal"), b"WAL-OLD").unwrap();
    fs::write(data.join("db.sqlite-shm"), b"SHM-OLD").unwrap();

    install_sh_runtime(
        base,
        "1.0.0",
        dir_mode,
        &format!(
            "{}\nIFS= read -r _ <&\"$NODE_CHANNEL_FD\" || true\nexit 0",
            sh_boot_record(ev, &db, "active")
        ),
    );
    install_sh_runtime(
        base,
        "1.1.0",
        dir_mode,
        &format!(
            "{}\nprintf 'MAIN-MIGRATED' > {db:?}\nprintf 'WAL-MIGRATED' > \"{db_s}-wal\"\nrm -f \"{db_s}-shm\"\nexit 1",
            sh_boot_record(ev, &db, "trial"),
            db = db,
            db_s = db.display(),
        ),
    );

    let st = ServiceState {
        protocol: 4,
        active_version: "1.0.0".into(),
        update: Some(ServiceUpdate::Pending {
            id: "u1".into(),
            from_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
            db_path: db.to_string_lossy().into_owned(),
        }),
    };
    write_service_state(&base.join("runtime/service-state.json"), &st).unwrap();
    fs::set_permissions(base.join("runtime"), fs::Permissions::from_mode(dir_mode)).unwrap();

    if target_missing {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(prepare_and_start_trial(
            base,
            &st,
            &NativeBackupCopy,
            &NoopTrialHost,
            t3_process::CancellationToken::new(),
        ))
        .unwrap();
        fs::write(&db, b"MAIN-MIGRATED").unwrap();
        fs::write(data.join("db.sqlite-wal"), b"WAL-MIGRATED").unwrap();
        fs::remove_file(data.join("db.sqlite-shm")).unwrap();
        fs::remove_dir_all(base.join("runtime/versions/1.1.0")).unwrap();
    }
}

#[tokio::test]
async fn crash_matrix_child_driver() {
    let Ok(mode) = std::env::var("R3_CRASH_DRIVER_MODE") else {
        return;
    };
    let base = PathBuf::from(std::env::var("R3_CRASH_DRIVER_BASE").unwrap());
    let ev = base.parent().unwrap().join("ev");
    if mode != "run" {
        panic!("unexpected R3_CRASH_DRIVER_MODE={mode}");
    }
    let mut opts = LauncherOptions::new(base.clone());
    opts.handoff_delay = Duration::from_millis(50);
    opts.restart_delay = Duration::from_millis(50);
    opts.shutdown_grace = Duration::from_millis(400);
    opts.backup_headroom_bytes = 0;
    opts.free_bytes_override = Some(1 << 30);
    opts.prepared_timeout = Duration::from_secs(10);
    opts.state_dir_poll_interval = Duration::from_millis(15);
    if let Ok(unit) = std::env::var("R3_CRASH_DRIVER_UNIT") {
        opts.service_unit = Some(PathBuf::from(unit));
    }
    let stop = t3_process::CancellationToken::new();
    let stop_clone = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, stop_clone).await });
    let waited = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if task.is_finished() {
                return false;
            }
            if let Ok(log_txt) = fs::read_to_string(ev.join("boots.log"))
                && log_txt.lines().any(|l| l.starts_with("active|"))
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    match waited {
        Ok(true) => {
            stop.cancel();
            let res = task.await.unwrap();
            assert!(
                res.is_ok(),
                "launcher returned error after active boot: {res:?}"
            );
        }
        Ok(false) => {
            let res = task.await.unwrap();
            eprintln!("DRIVER-LAUNCHER-EXIT {res:?}");
            std::process::exit(3);
        }
        Err(_) => {
            stop.cancel();
            eprintln!("DRIVER-TIMEOUT");
            std::process::exit(4);
        }
    }
}

#[tokio::test]
async fn item1_leftover_partial_backup_directory_recovers_without_crash_loop() {
    // Case A: Pending state with runtime/db-backup/u1.partial (a crash mid-copy) containing ONLY database-wal.
    // A partial directory is never a backup: the launcher sweeps it, builds the backup from the live DB
    // before running the trial, and rolls back cleanly when the trial fails.
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);

    let incomplete_backup = base.join("runtime/db-backup/u1.partial");
    fs::create_dir_all(&incomplete_backup).unwrap();
    fs::set_permissions(
        base.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(&incomplete_backup, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(incomplete_backup.join("database-wal"), b"STALE-PARTIAL-WAL").unwrap();

    let mut opts = LauncherOptions::new(base.clone());
    opts.restart_delay = Duration::from_millis(50);
    opts.shutdown_grace = Duration::from_millis(400);
    opts.backup_headroom_bytes = 0;
    opts.free_bytes_override = Some(1 << 30);
    let stop = t3_process::CancellationToken::new();
    let st = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, st).await });
    let booted = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if task.is_finished() {
                return false;
            }
            if let Ok(s) = fs::read_to_string(ev.join("boots.log"))
                && s.lines().any(|l| l.starts_with("active|"))
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for incomplete-backup recovery");
    stop.cancel();
    let run_res = task.await.unwrap();
    assert!(booted, "launcher failed on incomplete backup: {run_res:?}");
    run_res.unwrap();
    assert_eq!(
        fs::read_to_string(base.join("userdata/db.sqlite")).unwrap(),
        "MAIN-OLD"
    );
    assert_eq!(
        fs::read_to_string(base.join("userdata/db.sqlite-wal")).unwrap(),
        "WAL-OLD"
    );
    assert_eq!(
        fs::read_to_string(base.join("userdata/db.sqlite-shm")).unwrap(),
        "SHM-OLD"
    );
    assert!(!incomplete_backup.exists());

    // Case B: target-runtime-missing when only runtime/db-backup/u1.partial exists: there is no backup to restore.
    let temp2 = tempfile::tempdir().unwrap();
    let base2 = temp2.path().join("probe-home");
    let ev2 = temp2.path().join("ev");
    setup_matrix_fixture(&base2, &ev2, false, 0o700);
    fs::remove_dir_all(base2.join("runtime/versions/1.1.0")).unwrap();
    let incomplete2 = base2.join("runtime/db-backup/u1.partial");
    fs::create_dir_all(&incomplete2).unwrap();
    fs::set_permissions(
        base2.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(&incomplete2, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(incomplete2.join("database-wal"), b"STALE-PARTIAL-WAL").unwrap();

    let mut opts2 = LauncherOptions::new(base2.clone());
    opts2.restart_delay = Duration::from_millis(50);
    opts2.shutdown_grace = Duration::from_millis(400);
    let stop2 = t3_process::CancellationToken::new();
    let st2 = stop2.clone();
    let task2 = tokio::spawn(async move { Launcher::run(opts2, st2).await });
    let booted2 = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if task2.is_finished() {
                return false;
            }
            if let Ok(s) = fs::read_to_string(ev2.join("boots.log"))
                && s.lines().any(|l| l.starts_with("active|"))
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for target-missing incomplete-backup recovery");
    stop2.cancel();
    let run_res2 = task2.await.unwrap();
    assert!(
        booted2,
        "target-runtime-missing failed on incomplete backup: {run_res2:?}"
    );
    run_res2.unwrap();
    assert!(!incomplete2.exists());
}

// ---------------------------------------------------------------------------------------------
// Kill-point matrix. The launcher is SIGKILLed just before every mutating filesystem call of an
// uninterrupted run (`LD_PRELOAD` shim), restarted, and the database is checked. Each scenario
// runs on a disk filesystem and on tmpfs, with the native directory order and with the order
// forced to ascending and descending names, so that no filesystem's readdir order can hide a
// failure, and once more on tmpfs reached through a symbolic link to a parent directory. Every point is run with a single kill and with extra kills during the recovery.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
#[cfg(target_os = "linux")]
enum Scenario {
    /// The trial migrates the database and exits 1.
    Rollback,
    /// A backup and a migrated database exist and the target runtime vanished.
    TargetRuntimeMissing,
    /// A backup and a migrated database exist and the trial binary cannot be executed.
    TrialSpawnFailure,
    /// The first trial exits 78 (another owner holds the state directory).
    StateDirOwned,
    /// `Rollback`, with every in-place `rename` onto a database file failing with `EBUSY`.
    RollbackEbusy,
}

#[derive(Clone, Copy, Debug)]
#[cfg(target_os = "linux")]
enum Disk {
    /// `CARGO_TARGET_TMPDIR`: the build's own filesystem.
    Build,
    /// A private directory under `/dev/shm`, asserted to be tmpfs.
    Tmpfs,
    /// `Tmpfs`, reached through a symbolic link to a parent directory (a home directory that is a
    /// link, macOS `/var`): the database path and its resolved path differ only in a directory.
    TmpfsViaLink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(target_os = "linux")]
enum DirOrder {
    Native,
    Ascending,
    Descending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(target_os = "linux")]
enum Kills {
    Single,
    /// After the first kill, more kills at the 1st, 3rd and 6th mutating call of the recovery.
    Double,
}

const OLD_MAIN: &str = "MAIN-OLD";
const OLD_WAL: &str = "WAL-OLD";
const OLD_SHM: &str = "SHM-OLD";

#[cfg(target_os = "linux")]
fn killshim_so() -> &'static Path {
    // Built once per source text, next to the test binaries (never in /tmp), and reused by every
    // later run: nothing is left behind in a temporary directory.
    static SHIM: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    SHIM.get_or_init(|| {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        KILLSHIM_C.hash(&mut hasher);
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let shim_so = dir.join(format!("launcher-killshim-{:016x}.so", hasher.finish()));
        if shim_so.exists() {
            return shim_so;
        }
        let scratch = tempfile::Builder::new()
            .prefix("launcher-killshim-build-")
            .tempdir_in(&dir)
            .unwrap();
        let shim_c = scratch.path().join("killshim.c");
        let built = scratch.path().join("killshim.so");
        fs::write(&shim_c, KILLSHIM_C).unwrap();
        let cc = Command::new("cc")
            .args([
                "-shared",
                "-fPIC",
                "-O2",
                shim_c.to_str().unwrap(),
                "-o",
                built.to_str().unwrap(),
                "-ldl",
                "-lpthread",
            ])
            .status()
            .expect("cc must be installed to compile killshim.so");
        assert!(cc.success(), "failed to compile killshim.so");
        // Concurrent test processes may race here; a rename is atomic and the content is identical.
        fs::rename(&built, &shim_so).unwrap();
        shim_so
    })
}

/// The case directory and the path the scenario reaches it by.
#[cfg(target_os = "linux")]
fn matrix_case_dir(disk: Disk) -> (tempfile::TempDir, PathBuf) {
    if matches!(disk, Disk::TmpfsViaLink) {
        let (dir, real) = matrix_case_dir(Disk::Tmpfs);
        let real = real.join("real");
        let linked = dir.path().join("linked");
        fs::create_dir(&real).unwrap();
        symlink(&real, &linked).unwrap();
        assert_ne!(
            fs::canonicalize(&linked).unwrap(),
            linked,
            "the linked case directory must not already be canonical"
        );
        return (dir, linked);
    }
    let dir = match disk {
        Disk::Build => tempfile::Builder::new()
            .prefix("launcher-matrix-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap(),
        Disk::Tmpfs => {
            let dir = tempfile::Builder::new()
                .prefix("t3-launcher-matrix-")
                .tempdir_in("/dev/shm")
                .expect("/dev/shm must exist for the tmpfs matrix");
            let stat = rustix::fs::statfs(dir.path()).unwrap();
            // TMPFS_MAGIC
            assert_eq!(
                i128::from(stat.f_type),
                0x0102_1994,
                "/dev/shm must be a tmpfs"
            );
            dir
        }
        Disk::TmpfsViaLink => unreachable!(),
    };
    let root = dir.path().to_path_buf();
    (dir, root)
}

/// Runs the launcher driver once, optionally under the shim. `env` is extra shim configuration.
#[cfg(target_os = "linux")]
fn run_matrix_driver(
    base: &Path,
    kill_at: Option<usize>,
    kill_log: Option<&Path>,
    order: DirOrder,
    env: &[(&str, &Path)],
    ebusy_dst: Option<&str>,
) -> std::process::Output {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        "crash_matrix_child_driver",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("R3_CRASH_DRIVER_MODE", "run")
    .env("R3_CRASH_DRIVER_BASE", base);
    let shimmed = kill_at.is_some()
        || kill_log.is_some()
        || order != DirOrder::Native
        || ebusy_dst.is_some()
        || !env.is_empty();
    if shimmed {
        cmd.env("LD_PRELOAD", killshim_so()).env(
            "KILL_AT",
            kill_at.map_or("-1".to_owned(), |n| n.to_string()),
        );
        if let Some(log) = kill_log {
            cmd.env("KILL_LOG", log);
        }
        match order {
            DirOrder::Native => {}
            DirOrder::Ascending => {
                cmd.env("READDIR_ORDER", "asc");
            }
            DirOrder::Descending => {
                cmd.env("READDIR_ORDER", "desc");
            }
        }
        if let Some(dst) = ebusy_dst {
            cmd.env("EBUSY_DST", dst);
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
    }
    cmd.output().unwrap()
}

/// Creates the backup the way a first trial attempt does, then migrates the live database the
/// way the trial would have.
#[cfg(target_os = "linux")]
fn take_backup_and_migrate_database(base: &Path) {
    let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(prepare_and_start_trial(
        base,
        &st,
        &NativeBackupCopy,
        &NoopTrialHost,
        t3_process::CancellationToken::new(),
    ))
    .unwrap();
    let data = base.join("userdata");
    fs::write(data.join("db.sqlite"), b"MAIN-MIGRATED").unwrap();
    fs::write(data.join("db.sqlite-wal"), b"WAL-MIGRATED").unwrap();
    fs::remove_file(data.join("db.sqlite-shm")).unwrap();
}

#[cfg(target_os = "linux")]
fn setup_scenario(base: &Path, ev: &Path, scenario: Scenario) {
    match scenario {
        Scenario::Rollback | Scenario::RollbackEbusy => {
            setup_matrix_fixture(base, ev, false, 0o700);
        }
        Scenario::TargetRuntimeMissing => setup_matrix_fixture(base, ev, true, 0o700),
        Scenario::TrialSpawnFailure => {
            setup_matrix_fixture(base, ev, false, 0o700);
            take_backup_and_migrate_database(base);
            let bin = base.join("runtime/versions/1.1.0/t3");
            fs::write(&bin, b"#!/nonexistent/t3-missing-interp\n").unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Scenario::StateDirOwned => {
            setup_matrix_fixture(base, ev, false, 0o700);
            let data = base.join("userdata");
            let db = data.join("db.sqlite");
            let flag = ev.join("exited-78-once");
            install_sh_runtime(
                base,
                "1.1.0",
                0o700,
                &format!(
                    "{boot}\nif [ ! -f \"{flag}\" ]; then\n  touch \"{flag}\"\n  exit 78\nfi\nprintf 'MAIN-MIGRATED' > {db:?}\nprintf 'WAL-MIGRATED' > \"{db_s}-wal\"\nrm -f \"{db_s}-shm\"\nexit 1",
                    boot = sh_boot_record(ev, &db, "trial"),
                    flag = flag.display(),
                    db = db,
                    db_s = db.display(),
                ),
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn expects_trial_boots(scenario: Scenario) -> bool {
    matches!(
        scenario,
        Scenario::Rollback | Scenario::RollbackEbusy | Scenario::StateDirOwned
    )
}

fn read_backup_root_names(base: &Path) -> Vec<String> {
    match fs::read_dir(base.join("runtime/db-backup")) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Runs one scenario through every kill point. Returns the number of kill points exercised.
#[cfg(target_os = "linux")]
fn run_kill_matrix(scenario: Scenario, disk: Disk, order: DirOrder, kills: Kills) -> usize {
    use std::os::unix::process::ExitStatusExt;
    let label = format!("{scenario:?}/{disk:?}/{order:?}/{kills:?}");
    let ebusy_dst = matches!(scenario, Scenario::RollbackEbusy).then_some("userdata/db.sqlite");
    // Debugging aid: LAUNCHER_MATRIX_FROM=14 starts at kill point 14.
    let mut n = std::env::var("LAUNCHER_MATRIX_FROM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1usize);
    let mut seen_restore_marker_open = false;
    loop {
        let (case_dir, root) = matrix_case_dir(disk);
        let base = root.join("probe-home");
        let ev = root.join("ev");
        setup_scenario(&base, &ev, scenario);

        let kill_log = case_dir.path().join("kill.log");
        let ebusy_log = case_dir.path().join("ebusy.log");
        let env: [(&str, &Path); 1] = [("EBUSY_LOG", &ebusy_log)];
        let first = run_matrix_driver(&base, Some(n), Some(&kill_log), order, &env, ebusy_dst);
        let was_killed = first.status.signal() == Some(libc::SIGKILL);
        let last_op = fs::read_to_string(&kill_log)
            .unwrap_or_default()
            .lines()
            .last()
            .unwrap_or("")
            .to_owned();

        if was_killed && kills == Kills::Double {
            for k2 in [1usize, 3, 6] {
                let _ = run_matrix_driver(&base, Some(k2), None, order, &env, ebusy_dst);
            }
        }

        let final_out = if !was_killed && first.status.success() {
            first
        } else {
            let mut last = None;
            for _ in 0..3 {
                let out = run_matrix_driver(&base, None, None, order, &env, ebusy_dst);
                let ok = out.status.success();
                last = Some(out);
                if ok {
                    break;
                }
            }
            last.unwrap()
        };
        let at = format!("{label} kill point #{n} ({last_op})");
        assert!(
            final_out.status.success(),
            "{at} never recovered: status={:?} stdout={} stderr={}",
            final_out.status,
            String::from_utf8_lossy(&final_out.stdout),
            String::from_utf8_lossy(&final_out.stderr)
        );

        let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
        assert!(
            matches!(
                st.update,
                Some(ServiceUpdate::RolledBack { .. } | ServiceUpdate::Failed { .. })
            ),
            "{at} ended non-terminal: {st:?}"
        );

        let boots = fs::read_to_string(ev.join("boots.log")).unwrap_or_default();
        let active_lines: Vec<&str> = boots.lines().filter(|l| l.starts_with("active|")).collect();
        let trial_lines: Vec<&str> = boots.lines().filter(|l| l.starts_with("trial|")).collect();
        assert!(!active_lines.is_empty(), "{at} booted 0 active servers");
        for line in &active_lines {
            assert_eq!(
                *line, "active|MAIN-OLD|WAL-OLD|SHM-OLD",
                "{at} booted the active server on the wrong database: {boots}"
            );
        }
        if expects_trial_boots(scenario) {
            assert!(!trial_lines.is_empty(), "{at} booted 0 trial servers");
            assert_eq!(
                trial_lines[0], "trial|MAIN-OLD|WAL-OLD|SHM-OLD",
                "{at} first trial saw the wrong database: {trial_lines:?}"
            );
            for line in &trial_lines {
                assert!(
                    *line == "trial|MAIN-OLD|WAL-OLD|SHM-OLD"
                        || *line == "trial|MAIN-MIGRATED|WAL-MIGRATED|ABSENT",
                    "{at} booted a trial on a half-restored database: {trial_lines:?}"
                );
            }
            if last_op.contains("/.restore-pending") {
                seen_restore_marker_open = true;
            } else if seen_restore_marker_open {
                assert!(
                    !trial_lines.iter().any(|l| l.contains("MIGRATED")),
                    "{at} re-ran the trial on the migrated database after .restore-pending existed: {trial_lines:?}"
                );
            }
        } else {
            assert!(
                trial_lines.is_empty(),
                "{at} booted a trial: {trial_lines:?}"
            );
        }

        let data = base.join("userdata");
        for (name, want) in [
            ("db.sqlite", OLD_MAIN),
            ("db.sqlite-wal", OLD_WAL),
            ("db.sqlite-shm", OLD_SHM),
        ] {
            assert_eq!(
                fs::read_to_string(data.join(name)).unwrap_or_else(|e| format!("ABSENT ({e})")),
                want,
                "{at} ended with the wrong {name}"
            );
        }
        let backup_root = read_backup_root_names(&base);
        assert!(
            backup_root.is_empty(),
            "{at} leaked backup directories: {backup_root:?}"
        );
        let leftover_staged: Vec<String> = fs::read_dir(&data)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".restore-"))
            .collect();
        assert!(
            leftover_staged.is_empty(),
            "{at} left restore staging files in userdata: {leftover_staged:?}"
        );

        if !was_killed {
            if ebusy_dst.is_some() {
                let injected = fs::read_to_string(&ebusy_log).unwrap_or_default();
                assert!(
                    injected.lines().any(|l| l.ends_with("userdata/db.sqlite"))
                        && injected
                            .lines()
                            .any(|l| l.ends_with("userdata/db.sqlite-wal")),
                    "{label}: EBUSY was never injected, so the in-place fallback was not exercised: {injected:?}"
                );
            }
            break;
        }
        n += 1;
        assert!(n <= 200, "{label} exceeded 200 kill points");
    }
    // `n` is the first call number that ran to completion without being killed.
    let points = n - 1;
    eprintln!("MATRIX {label}: {points} kill points, all ended with MAIN-OLD/WAL-OLD/SHM-OLD");
    points
}

#[cfg(target_os = "linux")]
fn run_scenario_everywhere(scenario: Scenario, min_points: usize) {
    for disk in [Disk::Build, Disk::Tmpfs, Disk::TmpfsViaLink] {
        for order in [DirOrder::Native, DirOrder::Ascending, DirOrder::Descending] {
            for kills in [Kills::Single, Kills::Double] {
                // The link changes the paths, not the directory order: one order covers it.
                if matches!(disk, Disk::TmpfsViaLink) && order != DirOrder::Native {
                    continue;
                }
                // Debugging aid: LAUNCHER_MATRIX_FILTER=Tmpfs/Native runs only the matching rows.
                let label = format!("{scenario:?}/{disk:?}/{order:?}/{kills:?}");
                if std::env::var("LAUNCHER_MATRIX_FILTER").is_ok_and(|f| !label.contains(&f)) {
                    continue;
                }
                let points = run_kill_matrix(scenario, disk, order, kills);
                assert!(
                    points >= min_points,
                    "{scenario:?}/{disk:?}/{order:?}/{kills:?} only exercised {points} kill points (expected >= {min_points})"
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn r5_matrix_rollback_after_failed_trial() {
    run_scenario_everywhere(Scenario::Rollback, 40);
}

#[cfg(target_os = "linux")]
#[test]
fn r5_matrix_target_runtime_missing() {
    run_scenario_everywhere(Scenario::TargetRuntimeMissing, 30);
}

#[cfg(target_os = "linux")]
#[test]
fn r5_matrix_trial_spawn_failure() {
    run_scenario_everywhere(Scenario::TrialSpawnFailure, 30);
}

#[cfg(target_os = "linux")]
#[test]
fn r5_matrix_state_dir_owned_exit_78() {
    run_scenario_everywhere(Scenario::StateDirOwned, 50);
}

#[cfg(target_os = "linux")]
#[test]
fn r5_matrix_rollback_with_ebusy_in_place_fallback() {
    run_scenario_everywhere(Scenario::RollbackEbusy, 40);
}

#[test]
fn item2_launcher_runs_through_rollback_under_umask_002_with_0775_directories() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o775);

    // Also configure a service unit inside a 0o775 user systemd dir (Ubuntu/Fedora umask 002 default).
    let unit_dir = temp.path().join("systemd-user");
    fs::create_dir_all(&unit_dir).unwrap();
    fs::set_permissions(&unit_dir, fs::Permissions::from_mode(0o775)).unwrap();
    let unit_path = unit_dir.join("t3code.service");
    let plan = ServicePlan {
        program: vec![
            base.join("runtime/versions/1.0.0/t3")
                .to_string_lossy()
                .into_owned(),
            "__service-launcher".into(),
        ],
        base_dir: base.to_string_lossy().into_owned(),
        log_path: base
            .join("userdata/logs/service.log")
            .to_string_lossy()
            .into_owned(),
        install_bin_dir: None,
    };
    fs::write(&unit_path, render_systemd(&plan).unwrap()).unwrap();
    fs::set_permissions(&unit_path, fs::Permissions::from_mode(0o644)).unwrap();

    let exe = std::env::current_exe().unwrap();
    let out = Command::new("/bin/sh")
        .args([
            "-c",
            r#"umask 002 && exec "$1" --exact crash_matrix_child_driver --nocapture --test-threads=1"#,
            "sh",
            exe.to_str().unwrap(),
        ])
        .env("R3_CRASH_DRIVER_MODE", "run")
        .env("R3_CRASH_DRIVER_BASE", &base)
        .env("R3_CRASH_DRIVER_UNIT", &unit_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "Launcher failed under umask 002 with 0775 dirs: status={:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    // Launcher-owned directories must have had g-w stripped (0o775 -> 0o755):
    for owned in [
        base.join("runtime"),
        base.join("runtime/versions"),
        base.join("runtime/versions/1.0.0"),
        base.join("runtime/versions/1.1.0"),
        base.join("runtime/db-backup"),
    ] {
        let mode = fs::symlink_metadata(&owned).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode & 0o022,
            0,
            "launcher-owned dir {} should have g-w cleared, got {mode:04o}",
            owned.display()
        );
    }
    // userdata is not launcher-owned: rollback succeeded while keeping userdata 0o775!
    let userdata_mode = fs::symlink_metadata(base.join("userdata"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(userdata_mode, 0o775);

    // World-writable (0o777) directories and executables, group-writable (0o775) executables, setuid, and nlink != 1 remain rejected!
    let uid = current_euid();
    let ww_dir = temp.path().join("ww-dir");
    fs::create_dir(&ww_dir).unwrap();
    fs::set_permissions(&ww_dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(verify_owned_directory(&ww_dir, uid).is_err());

    let bin = base.join("runtime/versions/1.0.0/t3");
    for bad_mode in [0o777u32, 0o775, 0o4755, 0o2755] {
        fs::set_permissions(&bin, fs::Permissions::from_mode(bad_mode)).unwrap();
        assert!(
            verify_runtime_executable(&bin, uid, true).is_err(),
            "executable mode {bad_mode:04o} must be rejected"
        );
    }
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let hardlink = temp.path().join("t3-link");
    fs::hard_link(&bin, &hardlink).unwrap();
    assert!(verify_runtime_executable(&bin, uid, true).is_err());
    fs::remove_file(&hardlink).unwrap();
    assert!(verify_runtime_executable(&bin, uid, true).is_ok());
}

#[tokio::test]
async fn item3_explicit_env_map_scrubs_launcher_vars_in_spawn_and_spawn_detached() {
    let launcher_vars = [
        ("T3_SERVICE_LAUNCHER_SOCKET", "/tmp/evil.sock"),
        ("T3_SERVICE_LAUNCHER_CONTEXT", "{\"protocol\":4}"),
        ("NODE_CHANNEL_FD", "9"),
        ("NODE_CHANNEL_SERIALIZATION_MODE", "json"),
    ];

    for inherit_env in [true, false] {
        let mut opts = t3_process::ProcessOptions::new("/usr/bin/env");
        opts.inherit_env = inherit_env;
        opts.env.insert("SAFE_KEEP".into(), Some("yes".into()));
        for (k, v) in launcher_vars {
            opts.env.insert(k.into(), Some(v.into()));
        }
        let out = t3_process::run(opts).await.unwrap();
        let text = out.stdout_text();
        assert!(text.contains("SAFE_KEEP=yes"), "{text}");
        for (k, _) in launcher_vars {
            assert!(
                !text.lines().any(|l| l.starts_with(&format!("{k}="))),
                "t3_process::spawn leaked {k} with inherit_env={inherit_env}: {text}"
            );
        }
    }

    // Also verify t3_process::spawn_detached with both inherited and explicit env map!
    let temp = tempfile::tempdir().unwrap();
    for (idx, inherit_env) in [true, false].into_iter().enumerate() {
        let dump_path = temp.path().join(format!("detached-env-{idx}.txt"));
        let mut opts = t3_process::ProcessOptions::new("/bin/sh")
            .args(["-c", &format!("/usr/bin/env > {:?}", dump_path)]);
        opts.inherit_env = inherit_env;
        opts.env.insert("SAFE_DETACHED".into(), Some("1".into()));
        for (k, v) in launcher_vars {
            opts.env.insert(k.into(), Some(v.into()));
        }
        t3_process::spawn_detached(&opts, t3_process::DetachedConsole::None, false)
            .await
            .unwrap();
        tokio::time::timeout(LAUNCHER_DEADLINE, async {
            while !dump_path.metadata().is_ok_and(|m| m.len() > 0) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("detached process did not write env dump within {LAUNCHER_DEADLINE:?}")
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let text = fs::read_to_string(&dump_path).unwrap();
        assert!(text.contains("SAFE_DETACHED=1"), "{text}");
        for (k, _) in launcher_vars {
            assert!(
                !text.lines().any(|l| l.starts_with(&format!("{k}="))),
                "t3_process::spawn_detached leaked {k} with inherit_env={inherit_env}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn item4_named_socket_env_is_ignored_and_cannot_hijack_launcher_client() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("rogue-ipc");
    fs::create_dir(&sock_dir).unwrap();
    fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = sock_dir.join("s");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();

    let mut env = BTreeMap::new();
    env.insert(
        "T3_SERVICE_LAUNCHER_SOCKET".into(),
        sock_path.to_string_lossy().into_owned(),
    );
    env.insert(
        SERVICE_LAUNCHER_CONTEXT_ENV.into(),
        r#"{"protocol":4,"childVersion":"1.0.0"}"#.into(),
    );

    let client = NativeLauncherClient::from_environment_and_inherited_stream(
        &env,
        None,
        "1.0.0",
        current_euid(),
    )
    .await
    .unwrap();
    assert!(
        !client.managed(),
        "T3_SERVICE_LAUNCHER_SOCKET must be ignored without an inherited NODE_CHANNEL_FD stream"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "NativeLauncherClient must never connect to T3_SERVICE_LAUNCHER_SOCKET"
    );
}

#[tokio::test]
async fn item5_and_6_dotdot_tail_symlink_hot_wal_marked_terminal_and_restore_staging_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    let ud = base.join("userdata");
    fs::create_dir_all(&ud).unwrap();
    fs::create_dir_all(temp.path().join("outside")).unwrap();

    // Item 5a: dotdot-tail escape (`userdata/missing/../../../outside/db`) and in-userdata `..` paths rejected,
    // AND `resolve_canonical_or_missing_path` itself normalizes `..` tails outside `userdata` without relying on the explicit `..` fast-reject:
    let real_ud = resolve_canonical_or_missing_path(&ud).unwrap();
    for tail in [
        ud.join("missing/../../../outside"),
        ud.join("missing/../../outside/x"),
        ud.join("a/b/../../../../outside"),
    ] {
        let resolved = resolve_canonical_or_missing_path(&tail).unwrap();
        assert!(
            !resolved.starts_with(&real_ud),
            "helper failed to normalize .. tail {tail:?}: got {resolved:?}"
        );
    }
    for bad in [
        ud.join("missing/../../../outside/db"),
        ud.join("missing/../../outside/x/db"),
        ud.join("a/b/../../../../outside/db"),
        ud.join("sub/../db.sqlite"),
    ] {
        assert!(
            validate_managed_database_path(&base, &bad).is_err(),
            "must reject {bad:?}"
        );
    }

    // Item 5b: symlinked DB with hot WAL holding ahead migration 9999 must be Blocked by preflight,
    // and `%` in directory path must be properly percent-escaped in immutable URI (`Ready`).
    let real_dir = temp.path().join("real-wal");
    fs::create_dir_all(&real_dir).unwrap();
    let real_db = real_dir.join("state.sqlite");
    drop(t3_persistence::Database::open_v2(&real_db, Default::default()).unwrap());

    let pct_dir = temp.path().join("dir%25pct");
    fs::create_dir_all(&pct_dir).unwrap();
    fs::copy(&real_db, pct_dir.join("state.sqlite")).unwrap();
    assert_eq!(
        run_service_preflight("1.2.0", &pct_dir.join("state.sqlite"), 4),
        ServicePreflightOutput::Ready {
            version: "1.2.0".into(),
            launcher_protocol: 4,
        }
    );

    let conn = t3_persistence::rusqlite::Connection::open(&real_db).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    conn.execute(
        "INSERT INTO effect_sql_migrations (migration_id, created_at, name) VALUES (9999, '2026-12-02', 'FromTheFuture')",
        [],
    )
    .unwrap();
    let link_dir = temp.path().join("link-wal");
    fs::create_dir_all(&link_dir).unwrap();
    symlink(&real_db, link_dir.join("state.sqlite")).unwrap();
    match run_service_preflight("1.2.0", &link_dir.join("state.sqlite"), 4) {
        ServicePreflightOutput::Blocked { reason, .. } => {
            assert!(reason.contains("9999"), "{reason}");
        }
        other => panic!("expected Blocked for symlinked DB with hot ahead WAL, got {other:?}"),
    }
    drop(conn);

    // Item 6c & 6d: terminal state with .restore-pending must NOT leak its backup directory,
    // and stale `.db.sqlite*.restore-<uuid>` files in userdata must be cleaned on startup!
    let t_home = temp.path().join("term-home");
    let t_ev = temp.path().join("term-ev");
    setup_matrix_fixture(&t_home, &t_ev, false, 0o700);
    let leaked_backup = t_home.join("runtime/db-backup/u1");
    fs::create_dir_all(&leaked_backup).unwrap();
    fs::set_permissions(
        t_home.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(&leaked_backup, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(leaked_backup.join("database"), b"OLD").unwrap();
    fs::write(leaked_backup.join(".restore-pending"), b"pending\n").unwrap();

    let stale_staged_main =
        t_home.join("userdata/.db.sqlite.restore-11111111-2222-4333-8444-555555555555");
    let stale_staged_wal =
        t_home.join("userdata/.db.sqlite-wal.restore-11111111-2222-4333-8444-555555555555");
    let keep_unrelated = t_home.join("userdata/.keep-user-file");
    fs::write(&stale_staged_main, b"partial-1").unwrap();
    fs::write(&stale_staged_wal, b"partial-2").unwrap();
    fs::write(&keep_unrelated, b"keep").unwrap();

    write_service_state(
        &t_home.join("runtime/service-state.json"),
        &ServiceState {
            protocol: 4,
            active_version: "1.0.0".into(),
            update: Some(ServiceUpdate::Failed {
                id: "u1".into(),
                from_version: "1.0.0".into(),
                target_version: "1.1.0".into(),
                reason: Some("rollback-interrupted".into()),
            }),
        },
    )
    .unwrap();

    let mut opts = LauncherOptions::new(t_home.clone());
    opts.restart_delay = Duration::from_millis(50);
    opts.shutdown_grace = Duration::from_millis(400);
    let stop = t3_process::CancellationToken::new();
    let st = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, st).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(t_ev.join("boots.log"))
            .unwrap_or_default()
            .lines()
            .any(|l| l.starts_with("active|"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();

    assert!(
        !leaked_backup.exists(),
        "terminal state must discard backup even when .restore-pending was left behind"
    );
    clean_stale_restore_staging_for_db(&t_home.join("userdata/db.sqlite"), current_euid());
    assert!(
        !stale_staged_main.exists() && !stale_staged_wal.exists(),
        "stale .restore-<uuid> staging files for db.sqlite must be cleaned"
    );
    assert!(keep_unrelated.exists());
}

#[tokio::test]
async fn r4_item1a_setup_trialfail_never_boots_old_server_on_migrated_db() {
    // Exact reviewer `setup-trialfail` probe:
    // 1) Trial 1 created backup `u1` (`MAIN-OLD`/`WAL-OLD`/`SHM-OLD`) and migrated live DB to `MAIN-MIGRATED`.
    // 2) `runtime/db-backup` became 0777 so `prepare_and_start_trial` fails its pre-check.
    // Launcher MUST NOT discard `u1` or boot 1.0.0 on `MAIN-MIGRATED`! It must route through
    // `return_to_previous`, refuse the 0777 backup root (keeping `Pending` + `u1` intact), and once
    // `runtime/db-backup` is fixed to 0700, restore `MAIN-OLD`/`WAL-OLD`/`SHM-OLD` and boot 1.0.0 on `MAIN-OLD`.
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let data = base.join("userdata");
    let db = data.join("db.sqlite");
    let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();

    prepare_and_start_trial(
        &base,
        &st,
        &NativeBackupCopy,
        &NoopTrialHost,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();
    fs::write(&db, b"MAIN-MIGRATED").unwrap();
    fs::write(data.join("db.sqlite-wal"), b"WAL-MIGRATED").unwrap();
    fs::remove_file(data.join("db.sqlite-shm")).unwrap();
    fs::set_permissions(
        base.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();

    let mut opts = LauncherOptions::new(base.clone());
    opts.restart_delay = Duration::from_millis(50);
    opts.shutdown_grace = Duration::from_millis(400);
    let stop = t3_process::CancellationToken::new();
    let stop_clone = stop.clone();
    let res = tokio::time::timeout(LAUNCHER_DEADLINE, Launcher::run(opts, stop_clone)).await;
    stop.cancel();
    assert!(
        matches!(res, Ok(Err(_))),
        "setup-trialfail must fail closed within {LAUNCHER_DEADLINE:?} and keep Pending: {res:?}"
    );
    let boots_after_err = fs::read_to_string(ev.join("boots.log")).unwrap_or_default();
    assert!(
        !boots_after_err.contains("active|MAIN-MIGRATED"),
        "1.0.0 booted on MAIN-MIGRATED! boots={boots_after_err}"
    );
    let st_mid = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(
        matches!(st_mid.update, Some(ServiceUpdate::Pending { .. })),
        "state must remain Pending on 0777 backup root: {st_mid:?}"
    );
    assert!(
        base.join("runtime/db-backup/u1/database").exists(),
        "backup u1 must NOT be discarded!"
    );

    // Also verify first-attempt BackupCopy failure (no backup yet) routes through `return_to_previous`
    // with TS reason `"db-backup-failed"` and boots 1.0.0 on `MAIN-OLD`.
    fs::set_permissions(
        base.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let mut opts2 = LauncherOptions::new(base.clone());
    opts2.restart_delay = Duration::from_millis(50);
    opts2.shutdown_grace = Duration::from_millis(400);
    let stop2 = t3_process::CancellationToken::new();
    let st2 = stop2.clone();
    let task2 = tokio::spawn(async move { Launcher::run(opts2, st2).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(ev.join("boots.log"))
            .unwrap_or_default()
            .lines()
            .any(|l| l.starts_with("active|"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop2.cancel();
    task2.await.unwrap().unwrap();
    assert_eq!(fs::read_to_string(&db).unwrap(), "MAIN-OLD");
    assert_eq!(
        fs::read_to_string(data.join("db.sqlite-wal")).unwrap(),
        "WAL-OLD"
    );
    assert_eq!(
        fs::read_to_string(data.join("db.sqlite-shm")).unwrap(),
        "SHM-OLD"
    );
}

#[tokio::test]
async fn r4_item1b_trial_spawn_or_backup_copy_error_restores_old_db_and_records_ts_reason() {
    struct FailingBackupCopy;
    #[async_trait::async_trait]
    impl BackupCopy for FailingBackupCopy {
        async fn try_clone(
            &self,
            _src: &Path,
            _dst: &Path,
            _cancel: t3_process::CancellationToken,
        ) -> t3_host::Result<bool> {
            Err(t3_host::Error::Io)
        }
    }

    // Sub-case 1: First-attempt backup copy error -> records Failed("db-backup-failed") via return_to_previous.
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("copyfail-home");
    let ev = temp.path().join("copyfail-ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let mut opts = LauncherOptions::new(base.clone());
    opts.backup_copy = std::sync::Arc::new(FailingBackupCopy);
    opts.restart_delay = Duration::from_millis(50);
    opts.shutdown_grace = Duration::from_millis(400);
    let stop = t3_process::CancellationToken::new();
    let st_tok = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, st_tok).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(ev.join("boots.log"))
            .unwrap_or_default()
            .lines()
            .any(|l| l.starts_with("active|"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();
    let state_after = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(
        matches!(
            &state_after.update,
            Some(ServiceUpdate::Failed { reason: Some(r), .. }) if r == "db-backup-failed"
        ),
        "expected Failed(db-backup-failed), got {state_after:?}"
    );

    // Sub-case 2: Trial binary fails to spawn (`#!/nonexistent/interpreter`) AFTER backup u1 exists
    // and live DB was migrated to MAIN-MIGRATED -> must restore MAIN-OLD, write Failed("candidate-start-failed"),
    // discard u1, and boot 1.0.0 on MAIN-OLD!
    let base2 = temp.path().join("spawnfail-home");
    let ev2 = temp.path().join("spawnfail-ev");
    setup_matrix_fixture(&base2, &ev2, false, 0o700);
    let st2 = read_service_state(&base2.join("runtime/service-state.json")).unwrap();
    prepare_and_start_trial(
        &base2,
        &st2,
        &NativeBackupCopy,
        &NoopTrialHost,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();
    let data2 = base2.join("userdata");
    fs::write(data2.join("db.sqlite"), b"MAIN-MIGRATED").unwrap();
    fs::write(data2.join("db.sqlite-wal"), b"WAL-MIGRATED").unwrap();
    fs::remove_file(data2.join("db.sqlite-shm")).unwrap();
    let bad_bin = base2.join("runtime/versions/1.1.0/t3");
    fs::write(&bad_bin, b"#!/nonexistent/t3-missing-interp\n").unwrap();
    fs::set_permissions(&bad_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let mut opts2 = LauncherOptions::new(base2.clone());
    opts2.restart_delay = Duration::from_millis(50);
    opts2.shutdown_grace = Duration::from_millis(400);
    let stop2 = t3_process::CancellationToken::new();
    let st_tok2 = stop2.clone();
    let task2 = tokio::spawn(async move { Launcher::run(opts2, st_tok2).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(ev2.join("boots.log"))
            .unwrap_or_default()
            .lines()
            .any(|l| l.starts_with("active|"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop2.cancel();
    task2.await.unwrap().unwrap();
    assert_eq!(
        fs::read_to_string(data2.join("db.sqlite")).unwrap(),
        "MAIN-OLD"
    );
    assert_eq!(
        fs::read_to_string(data2.join("db.sqlite-wal")).unwrap(),
        "WAL-OLD"
    );
    assert_eq!(
        fs::read_to_string(data2.join("db.sqlite-shm")).unwrap(),
        "SHM-OLD"
    );
    assert!(!base2.join("runtime/db-backup/u1").exists());
    let state_after2 = read_service_state(&base2.join("runtime/service-state.json")).unwrap();
    assert!(
        matches!(
            &state_after2.update,
            Some(ServiceUpdate::Failed { reason: Some(r), .. }) if r == "candidate-start-failed"
        ),
        "expected Failed(candidate-start-failed), got {state_after2:?}"
    );
}

#[tokio::test]
async fn r4_item3_restore_staging_sweep_preserves_user_files() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("sweep-home");
    let ev = temp.path().join("sweep-ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let data = base.join("userdata");
    let u = "123e4567-e89b-12d3-a456-426614174000";

    let must_survive = [
        format!(".notes.txt.restore-{u}"),
        format!(".db.sqlite.bak.restore-{u}"),
        format!("db.sqlite.restore-{u}"),
        format!("..restore-{u}"),
        // R4_03c: exactly one leading '.' is required; any other first byte is a user's file.
        format!("Xdb.sqlite.restore-{u}"),
        // R4_03d: the suffix must parse as a UUID, not merely be 36 bytes long.
        ".db.sqlite.restore-zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz".to_owned(),
        ".db.sqlite-wal.restore-not-a-uuid-but-36-bytes-long!".to_owned(),
    ];
    let must_delete = [
        format!(".db.sqlite.restore-{u}"),
        format!(".db.sqlite-wal.restore-{u}"),
        format!(".db.sqlite-shm.restore-{u}"),
    ];
    for name in must_survive.iter().chain(must_delete.iter()) {
        fs::write(data.join(name), b"user-or-staged").unwrap();
    }

    let mut opts = LauncherOptions::new(base.clone());
    opts.restart_delay = Duration::from_millis(50);
    opts.shutdown_grace = Duration::from_millis(400);
    let stop = t3_process::CancellationToken::new();
    let st_tok = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, st_tok).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(ev.join("boots.log"))
            .unwrap_or_default()
            .lines()
            .any(|l| l.starts_with("active|"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();

    for name in &must_delete {
        assert!(
            !data.join(name).exists(),
            "expected DB restore staging file {name} to be swept"
        );
    }
    for name in &must_survive {
        assert!(
            data.join(name).exists(),
            "user file {name} was deleted by restore staging sweep!"
        );
    }

    // Also verify foreign-owned or world-writable directories are refused by the sweep:
    let foreign_staged = data.join(format!(".db.sqlite.restore-{u}"));
    fs::write(&foreign_staged, b"staged").unwrap();
    clean_stale_restore_staging_for_db(&data.join("db.sqlite"), current_euid() + 1);
    assert!(
        foreign_staged.exists(),
        "sweep must refuse directory not owned by expected_uid"
    );
    fs::set_permissions(&data, fs::Permissions::from_mode(0o777)).unwrap();
    clean_stale_restore_staging_for_db(&data.join("db.sqlite"), current_euid());
    assert!(
        foreign_staged.exists(),
        "sweep must refuse world-writable directory"
    );
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    clean_stale_restore_staging_for_db(&data.join("db.sqlite"), current_euid());
    assert!(!foreign_staged.exists());

    // N10: startup sweep on a Pending update that COMMITS (so restore_database_backup never runs)
    // must still clean `.db.sqlite.restore-<uuid>` while preserving `.notes.txt.restore-<uuid>`!
    let base_c = temp.path().join("sweep-commit-home");
    let ev_c = temp.path().join("sweep-commit-ev");
    setup_matrix_fixture(&base_c, &ev_c, false, 0o700);
    install_sh_runtime(
        &base_c,
        "1.1.0",
        0o700,
        &format!(
            "printf '{{\"type\":\"prepared\",\"updateId\":\"u1\"}}\\n' >&\"$NODE_CHANNEL_FD\"\nIFS= read -r _ <&\"$NODE_CHANNEL_FD\" || true\nprintf 'ok\\n' >> \"{}/committed.log\"\nIFS= read -r _ <&\"$NODE_CHANNEL_FD\" || true\nexit 0",
            ev_c.display()
        ),
    );
    let data_c = base_c.join("userdata");
    let staged_c = data_c.join(format!(".db.sqlite.restore-{u}"));
    let keep_c = data_c.join(format!(".notes.txt.restore-{u}"));
    fs::write(&staged_c, b"staged").unwrap();
    fs::write(&keep_c, b"user").unwrap();
    let mut opts_c = LauncherOptions::new(base_c.clone());
    opts_c.restart_delay = Duration::from_millis(30);
    opts_c.shutdown_grace = Duration::from_millis(400);
    let stop_c = t3_process::CancellationToken::new();
    let st_c = stop_c.clone();
    let task_c = tokio::spawn(async move { Launcher::run(opts_c, st_c).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ev_c.join("committed.log").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop_c.cancel();
    let _ = task_c.await;
    assert!(
        !staged_c.exists(),
        "N10: startup sweep must clean DB restore staging file even when trial commits"
    );
    assert!(keep_c.exists());
}

#[tokio::test]
async fn r4_item2_round3_guard_mutants_n02_n03_n04_n05_n09_n13_all_covered() {
    let uid = current_euid();
    let temp = tempfile::tempdir().unwrap();

    // 1) N02: marker (.restore-pending) present with missing `database` file MUST return Err in
    // `restore_database_backup`, preserving the marker. (N03, the same refusal in prepare, is gone with
    // the content heuristics: a directory named `<id>` is complete by construction.)
    let base_m = temp.path().join("marker-home");
    let data_m = base_m.join("userdata");
    let bk_m = base_m.join("runtime/db-backup/u-mark");
    fs::create_dir_all(&data_m).unwrap();
    fs::create_dir_all(&bk_m).unwrap();
    fs::set_permissions(&data_m, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(base_m.join("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        base_m.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(&bk_m, fs::Permissions::from_mode(0o700)).unwrap();
    let db_m = data_m.join("db.sqlite");
    fs::write(&db_m, b"HALF-RESTORED").unwrap();
    fs::write(bk_m.join(".restore-pending"), b"pending\n").unwrap();
    fs::write(bk_m.join("database-wal"), b"WAL-ONLY").unwrap();

    assert!(
        restore_database_backup(&base_m, "u-mark", &db_m, uid).is_err(),
        "N02: restore_database_backup must refuse marked backup missing main database file"
    );
    let pending_m = ServiceState {
        protocol: 4,
        active_version: "1.0.0".into(),
        update: Some(ServiceUpdate::Pending {
            id: "u-mark".into(),
            from_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
            db_path: db_m.to_string_lossy().into_owned(),
        }),
    };
    assert!(
        prepare_and_start_trial(
            &base_m,
            &pending_m,
            &NativeBackupCopy,
            &NoopTrialHost,
            t3_process::CancellationToken::new(),
        )
        .await
        .unwrap(),
        "a directory named exactly `<id>` is a complete backup: prepare trusts it and starts the trial"
    );
    assert!(
        bk_m.join(".restore-pending").exists() && bk_m.join("database-wal").exists(),
        "prepare must not inspect, rebuild or delete a complete backup"
    );

    // 2) N04, N05, N09: DB parent world-writable (0777) and DB parent uid mismatch (`expected_db_uid = uid + 1`)
    // must be refused by `restore_database_backup` / `restore_database_backup_with_uids` / `ensure_db_parent_directory`,
    // leaving `db.sqlite` untouched!
    let base_p = temp.path().join("parent-home");
    let data_p = base_p.join("userdata");
    let bk_p = base_p.join("runtime/db-backup/u-par");
    fs::create_dir_all(&data_p).unwrap();
    fs::create_dir_all(&bk_p).unwrap();
    fs::set_permissions(base_p.join("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        base_p.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(&bk_p, fs::Permissions::from_mode(0o700)).unwrap();
    let db_p = data_p.join("db.sqlite");
    fs::write(&db_p, b"MIGRATED").unwrap();
    fs::write(bk_p.join("database"), b"OLD").unwrap();

    // N04 (and N09): 0777 DB parent
    fs::set_permissions(&data_p, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        restore_database_backup(&base_p, "u-par", &db_p, uid).is_err(),
        "N04/N09: restore_database_backup must reject 0777 DB parent"
    );
    assert_eq!(fs::read_to_string(&db_p).unwrap(), "MIGRATED");

    // N05 (and N09): 0755 DB parent owned by `uid`, checked against injected `expected_db_uid = uid + 1`
    fs::set_permissions(&data_p, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        ensure_db_parent_directory(&data_p, uid + 1).is_err(),
        "N05/N09: ensure_db_parent_directory must reject mismatched uid"
    );
    assert!(
        restore_database_backup_with_uids(&base_p, "u-par", &db_p, uid, uid + 1).is_err(),
        "N05/N09: restore_database_backup_with_uids must reject foreign-owned DB parent"
    );
    assert_eq!(fs::read_to_string(&db_p).unwrap(), "MIGRATED");

    // 3) N13: dangling symlink component inside `userdata` must fail closed (`Err`), never fall back to `candidate`!
    symlink(
        temp.path().join("nonexistent-outside-target"),
        data_p.join("dangling"),
    )
    .unwrap();
    assert!(
        resolve_canonical_or_missing_path(&data_p.join("dangling/db.sqlite")).is_err(),
        "N13: resolve_canonical_or_missing_path must fail closed on dangling symlink component"
    );
    assert!(
        validate_managed_database_path(&base_p, &data_p.join("dangling/db.sqlite")).is_err(),
        "N13: validate_managed_database_path must reject dangling symlink parent"
    );

    // 4) N11 & N14: direct `restore_database_backup` cleans stale `.db.sqlite.restore-<uuid>` (N11)
    // and rejects symlinked `backup/database-wal` via O_NOFOLLOW (N14)!
    fs::set_permissions(&data_p, fs::Permissions::from_mode(0o700)).unwrap();
    let outside_secret = temp.path().join("outside-secret-wal");
    fs::write(&outside_secret, b"SECRET-WAL").unwrap();
    symlink(&outside_secret, bk_p.join("database-wal")).unwrap();
    assert!(
        restore_database_backup(&base_p, "u-par", &db_p, uid).is_err(),
        "N14: restore_database_backup must reject symlinked backup/database-wal via O_NOFOLLOW"
    );
    fs::remove_file(bk_p.join("database-wal")).unwrap();

    let stale_in_restore = data_p.join(".db.sqlite.restore-99999999-8888-4777-8666-555555555555");
    fs::write(&stale_in_restore, b"leftover").unwrap();
    restore_database_backup(&base_p, "u-par", &db_p, uid).unwrap();
    assert!(
        !stale_in_restore.exists(),
        "N11: restore_database_backup must clean stale DB restore staging files"
    );
    assert_eq!(fs::read_to_string(&db_p).unwrap(), "OLD");
}

#[test]
fn r4_item4a_backup_root_verified_on_restore_and_discard() {
    let uid = current_euid();
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("rootcheck-home");
    let data = base.join("userdata");
    let root = base.join("runtime/db-backup");
    let bk = root.join("u1");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&bk).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(base.join("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&bk, fs::Permissions::from_mode(0o700)).unwrap();
    let db = data.join("db.sqlite");
    fs::write(&db, b"LIVE").unwrap();
    fs::write(bk.join("database"), b"BACKUP").unwrap();

    // World-writable runtime/db-backup (0777) must be refused by both restore and discard!
    fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        restore_database_backup(&base, "u1", &db, uid).is_err(),
        "restore_database_backup must reject 0777 runtime/db-backup root"
    );
    assert_eq!(fs::read_to_string(&db).unwrap(), "LIVE");
    assert!(
        discard_database_backup(&base, "u1").is_err(),
        "discard_database_backup must reject 0777 runtime/db-backup root"
    );
    assert!(bk.join("database").exists());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        restore_database_backup_with_uids(&base, "u1", &db, uid + 1, uid).is_err(),
        "restore_database_backup must reject foreign-owned runtime/db-backup root"
    );
    assert!(
        discard_database_backup_with_uid(&base, "u1", uid + 1).is_err(),
        "discard_database_backup_with_uid must reject foreign-owned runtime/db-backup root"
    );
    assert!(bk.join("database").exists());
}

#[tokio::test]
async fn r4_item4b_restore_preserves_original_db_and_sidecar_modes() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("dbmode-home");
    let ev = temp.path().join("dbmode-ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let data = base.join("userdata");
    for suffix in ["", "-wal", "-shm"] {
        fs::set_permissions(
            data.join(format!("db.sqlite{suffix}")),
            fs::Permissions::from_mode(0o664),
        )
        .unwrap();
    }

    let mut opts = LauncherOptions::new(base.clone());
    opts.restart_delay = Duration::from_millis(50);
    opts.shutdown_grace = Duration::from_millis(400);
    let stop = t3_process::CancellationToken::new();
    let st_tok = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, st_tok).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(ev.join("boots.log"))
            .unwrap_or_default()
            .lines()
            .any(|l| l.starts_with("active|"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();

    for suffix in ["", "-wal", "-shm"] {
        let mode = fs::metadata(data.join(format!("db.sqlite{suffix}")))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o664,
            "db.sqlite{suffix} mode changed from 0664 to {mode:04o} across rollback"
        );
    }
}

#[test]
fn r4_item4c_preflight_handles_non_utf8_database_path_without_wal() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    use t3_persistence::rusqlite::Connection;

    let temp = tempfile::tempdir().unwrap();
    let weird_dir = temp.path().join(OsString::from_vec(vec![b'd', 0xff, b'x']));
    fs::create_dir_all(&weird_dir).unwrap();

    let ok_db = weird_dir.join("ok.sqlite");
    let conn = Connection::open(&ok_db).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute_batch("CREATE TABLE effect_sql_migrations (migration_id INTEGER PRIMARY KEY, created_at TEXT, name TEXT);").unwrap();
    drop(conn);
    assert!(!weird_dir.join("ok.sqlite-wal").exists());

    let ahead_db = weird_dir.join("ahead.sqlite");
    let conn2 = Connection::open(&ahead_db).unwrap();
    conn2.execute_batch("CREATE TABLE effect_sql_migrations (migration_id INTEGER PRIMARY KEY, created_at TEXT, name TEXT); INSERT INTO effect_sql_migrations VALUES (99999, 'x', 'Future');").unwrap();
    drop(conn2);

    fs::set_permissions(&ok_db, fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(&weird_dir, fs::Permissions::from_mode(0o500)).unwrap();

    let out_ok = run_service_preflight("1.0.0", &ok_db, 4);
    let out_ahead = run_service_preflight("1.0.0", &ahead_db, 4);

    fs::set_permissions(&weird_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&ok_db, fs::Permissions::from_mode(0o600)).unwrap();

    assert!(
        matches!(out_ok, ServicePreflightOutput::Ready { .. }),
        "benign DB under non-UTF-8 path with no WAL must be Ready, got {out_ok:?}"
    );
    assert!(
        !weird_dir.join("ok.sqlite-wal").exists() && !weird_dir.join("ok.sqlite-shm").exists(),
        "immutable preflight created sidecars in non-UTF-8 dir"
    );
    match out_ahead {
        ServicePreflightOutput::Blocked { reason, .. } => {
            assert!(
                reason.contains("99999"),
                "expected ahead migration block reason, got {reason}"
            );
        }
        other => panic!("expected Blocked for ahead DB in non-UTF-8 dir, got {other:?}"),
    }
}

#[tokio::test]
async fn r4_item4d_state_dir_owned_keeps_pending_and_resumes_trial() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("owned-home");
    let ev = temp.path().join("owned-ev");
    let data = base.join("userdata");
    let db = data.join("db.sqlite");
    fs::create_dir_all(&ev).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&db, b"PRE-OWNER").unwrap();

    install_sh_runtime(
        &base,
        "1.0.0",
        0o700,
        &format!(
            "{}\nIFS= read -r _ <&\"$NODE_CHANNEL_FD\" || true\nexit 0",
            sh_boot_record(&ev, &db, "active")
        ),
    );
    // First trial invocation exits 78 (EXIT_STATE_DIR_OWNED) while simulating another owner's DB write;
    // second trial invocation sends `prepared` for u1 and commits 1.1.0!
    let marker_78 = ev.join("exited-78-once");
    install_sh_runtime(
        &base,
        "1.1.0",
        0o700,
        &format!(
            r#"{boot}
if [ ! -f "{m78}" ]; then
  touch "{m78}"
  printf 'OTHER-OWNER-MIGRATED' > {db:?}
  exit 78
fi
printf '{{"type":"prepared","updateId":"u1"}}\n' >&"$NODE_CHANNEL_FD"
IFS= read -r _ <&"$NODE_CHANNEL_FD" || true
printf 'trial-committed\n' >> "{ev_s}/committed.log"
IFS= read -r _ <&"$NODE_CHANNEL_FD" || true
exit 0"#,
            boot = sh_boot_record(&ev, &db, "trial"),
            m78 = marker_78.display(),
            db = db,
            ev_s = ev.display(),
        ),
    );

    let st = ServiceState {
        protocol: 4,
        active_version: "1.0.0".into(),
        update: Some(ServiceUpdate::Pending {
            id: "u1".into(),
            from_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
            db_path: db.to_string_lossy().into_owned(),
        }),
    };
    write_service_state(&base.join("runtime/service-state.json"), &st).unwrap();

    let mut opts = LauncherOptions::new(base.clone());
    opts.state_dir_poll_interval = Duration::from_millis(15);
    opts.restart_delay = Duration::from_millis(30);
    opts.shutdown_grace = Duration::from_millis(400);
    let stop = t3_process::CancellationToken::new();
    let st_tok = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, st_tok).await });
    let committed = tokio::time::timeout(Duration::from_secs(10), async {
        while !ev.join("committed.log").exists() {
            if task.is_finished() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    })
    .await
    .unwrap_or(false);
    stop.cancel();
    let _ = task.await;

    let final_state = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(
        committed && matches!(final_state.update, Some(ServiceUpdate::Committed { .. })),
        "EXIT_STATE_DIR_OWNED must keep update Pending and resume trial to Committed, got {final_state:?}"
    );
    assert_eq!(fs::read_to_string(&db).unwrap(), "OTHER-OWNER-MIGRATED");

    // N17: if the resumed trial after EXIT_STATE_DIR_OWNED FAILS (`exit 1`), rollback must restore
    // `OTHER-OWNER-MIGRATED` (NOT the stale `PRE-OWNER` backup from before exit 78)!
    let base2 = temp.path().join("owned2-home");
    let ev2 = temp.path().join("owned2-ev");
    let data2 = base2.join("userdata");
    let db2 = data2.join("db.sqlite");
    fs::create_dir_all(&ev2).unwrap();
    fs::create_dir_all(&data2).unwrap();
    fs::set_permissions(&data2, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&db2, b"PRE-OWNER").unwrap();
    install_sh_runtime(
        &base2,
        "1.0.0",
        0o700,
        &format!(
            "{}\nIFS= read -r _ <&\"$NODE_CHANNEL_FD\" || true\nexit 0",
            sh_boot_record(&ev2, &db2, "active")
        ),
    );
    let marker2_78 = ev2.join("exited-78-once");
    install_sh_runtime(
        &base2,
        "1.1.0",
        0o700,
        &format!(
            r#"{boot}
if [ ! -f "{m78}" ]; then
  touch "{m78}"
  printf 'OTHER-OWNER-MIGRATED' > {db:?}
  exit 78
fi
printf 'BROKEN-TRIAL-2' > {db:?}
exit 1"#,
            boot = sh_boot_record(&ev2, &db2, "trial"),
            m78 = marker2_78.display(),
            db = db2,
        ),
    );
    let st2 = ServiceState {
        protocol: 4,
        active_version: "1.0.0".into(),
        update: Some(ServiceUpdate::Pending {
            id: "u1".into(),
            from_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
            db_path: db2.to_string_lossy().into_owned(),
        }),
    };
    write_service_state(&base2.join("runtime/service-state.json"), &st2).unwrap();
    let mut opts2 = LauncherOptions::new(base2.clone());
    opts2.state_dir_poll_interval = Duration::from_millis(15);
    opts2.restart_delay = Duration::from_millis(30);
    opts2.shutdown_grace = Duration::from_millis(400);
    let stop2 = t3_process::CancellationToken::new();
    let st_tok2 = stop2.clone();
    let task2 = tokio::spawn(async move { Launcher::run(opts2, st_tok2).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(ev2.join("boots.log"))
            .unwrap_or_default()
            .lines()
            .any(|l| l.starts_with("active|"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop2.cancel();
    task2.await.unwrap().unwrap();
    assert_eq!(
        fs::read_to_string(&db2).unwrap(),
        "OTHER-OWNER-MIGRATED",
        "N17: stale PRE-OWNER backup must be discarded on exit 78 so resumed trial rollback preserves OTHER-OWNER-MIGRATED"
    );
}

// ---------------------------------------------------------------------------------------------
// Atomic backup lifecycle (round 5): a backup is `<id>` (complete) or absent. `<id>.partial` and
// `<id>.discarding` are leftovers of a crash and are never read.
// ---------------------------------------------------------------------------------------------

/// Starts the launcher on `base`, waits for the active server to boot, stops it and returns the
/// launcher's result. `Err(launcher result)` when the launcher exits first.
async fn run_launcher_to_active(
    base: &Path,
    ev: &Path,
) -> Result<std::result::Result<(), String>, std::result::Result<(), String>> {
    let mut opts = LauncherOptions::new(base.to_path_buf());
    opts.restart_delay = Duration::from_millis(50);
    opts.shutdown_grace = Duration::from_millis(400);
    opts.backup_headroom_bytes = 0;
    opts.free_bytes_override = Some(1 << 30);
    opts.state_dir_poll_interval = Duration::from_millis(15);
    let stop = t3_process::CancellationToken::new();
    let stop_clone = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, stop_clone).await });
    let booted = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if task.is_finished() {
                return false;
            }
            if fs::read_to_string(ev.join("boots.log"))
                .unwrap_or_default()
                .lines()
                .any(|l| l.starts_with("active|"))
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for the active server");
    stop.cancel();
    let result = task.await.unwrap();
    if booted { Ok(result) } else { Err(result) }
}

fn read_db_triple(data: &Path) -> [String; 3] {
    ["db.sqlite", "db.sqlite-wal", "db.sqlite-shm"]
        .map(|name| fs::read_to_string(data.join(name)).unwrap_or_else(|_| "ABSENT".to_owned()))
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn r5_item2_unsafe_backup_root_with_no_backup_is_nothing_to_restore() {
    let uid = current_euid();
    // Unit level: with no backup child there is nothing to read or delete, so an unsafe root
    // is not an error.
    let temp = tempfile::tempdir().unwrap();
    let unit_base = temp.path().join("unit-home");
    let data = unit_base.join("userdata");
    private_dir(&data);
    private_dir(&unit_base.join("runtime"));
    let root = unit_base.join("runtime/db-backup");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
    let db = data.join("db.sqlite");
    fs::write(&db, b"LIVE").unwrap();
    fs::write(data.join("db.sqlite-wal"), b"LIVE-WAL").unwrap();
    restore_database_backup(&unit_base, "u1", &db, uid)
        .expect("no backup child: restore has nothing to do, whatever the root's mode");
    discard_database_backup(&unit_base, "u1")
        .expect("no backup child: discard has nothing to do, whatever the root's mode");
    assert_eq!(fs::read_to_string(&db).unwrap(), "LIVE");
    assert_eq!(
        fs::read_to_string(data.join("db.sqlite-wal")).unwrap(),
        "LIVE-WAL"
    );

    // Launcher level: first attempt, no backup yet, `runtime/db-backup` is 0777. The trial cannot
    // start, nothing needs restoring, so the old server must boot (not crash-loop on Pending).
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    fs::create_dir(base.join("runtime/db-backup")).unwrap();
    fs::set_permissions(
        base.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    let result = run_launcher_to_active(&base, &ev).await;
    let launcher = result.expect("launcher exited instead of booting the old server");
    launcher.unwrap();
    let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(
        matches!(
            &st.update,
            Some(ServiceUpdate::Failed { reason: Some(r), .. }) if r == "db-backup-failed"
        ),
        "expected Failed(db-backup-failed), got {st:?}"
    );
    assert_eq!(
        read_db_triple(&base.join("userdata")),
        [OLD_MAIN, OLD_WAL, OLD_SHM]
    );
    assert!(
        fs::read_to_string(ev.join("boots.log"))
            .unwrap()
            .lines()
            .all(|l| !l.starts_with("trial|")),
        "no trial may start without a backup"
    );
}

struct ObservingCopy {
    root: PathBuf,
    seen: std::sync::Mutex<Vec<(bool, bool)>>,
    fail_on_call: Option<usize>,
}
#[async_trait::async_trait]
impl BackupCopy for ObservingCopy {
    async fn try_clone(
        &self,
        source: &Path,
        destination: &Path,
        cancel: t3_process::CancellationToken,
    ) -> t3_host::Result<bool> {
        let call = {
            let mut seen = self.seen.lock().unwrap();
            seen.push((
                self.root.join("u1").exists(),
                self.root.join("u1.partial").exists(),
            ));
            seen.len()
        };
        if self.fail_on_call == Some(call) {
            return Err(t3_host::Error::Io);
        }
        NativeBackupCopy
            .try_clone(source, destination, cancel)
            .await
    }
}

#[tokio::test]
async fn r5_backup_directory_is_absent_until_every_file_is_copied() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    let root = base.join("runtime/db-backup");

    // Success: `u1` appears only after the last file was copied, in one step.
    let copy = ObservingCopy {
        root: root.clone(),
        seen: Default::default(),
        fail_on_call: None,
    };
    assert!(
        prepare_and_start_trial(
            &base,
            &st,
            &copy,
            &NoopTrialHost,
            t3_process::CancellationToken::new()
        )
        .await
        .unwrap()
    );
    assert_eq!(
        *copy.seen.lock().unwrap(),
        vec![(false, true); 3],
        "while files are being copied, only `u1.partial` may exist"
    );
    assert!(!root.join("u1.partial").exists());
    for (name, want) in [
        ("database", OLD_MAIN),
        ("database-wal", OLD_WAL),
        ("database-shm", OLD_SHM),
    ] {
        assert_eq!(
            fs::read_to_string(root.join("u1").join(name)).unwrap(),
            want
        );
    }

    // Failure after the first file: `u1` never exists and the partial copy is removed.
    discard_database_backup(&base, "u1").unwrap();
    assert_eq!(read_backup_root_names(&base), Vec::<String>::new());
    let failing = ObservingCopy {
        root: root.clone(),
        seen: Default::default(),
        fail_on_call: Some(2),
    };
    assert!(
        prepare_and_start_trial(
            &base,
            &st,
            &failing,
            &NoopTrialHost,
            t3_process::CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert_eq!(read_backup_root_names(&base), Vec::<String>::new());
}

#[tokio::test]
async fn r5_partial_and_discarding_directories_are_never_trusted() {
    let uid = current_euid();
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let data = base.join("userdata");
    let db = data.join("db.sqlite");
    let root = base.join("runtime/db-backup");
    private_dir(&root);
    // What a crash mid-copy and a crash mid-delete leave behind. Both look complete enough to
    // fool a content check: `database` is present.
    for (name, files) in [
        (
            "u1.partial",
            [
                ("database", "PARTIAL-MAIN"),
                ("database-wal", "PARTIAL-WAL"),
            ],
        ),
        (
            "u1.discarding",
            [
                ("database", "DISCARDING-MAIN"),
                ("database-shm", "DISCARDING-SHM"),
            ],
        ),
    ] {
        private_dir(&root.join(name));
        for (file, text) in files {
            fs::write(root.join(name).join(file), text).unwrap();
        }
    }
    let live_before = read_db_triple(&data);

    // Restore reads only a complete `<id>`: with none, it does nothing.
    restore_database_backup(&base, "u1", &db, uid).unwrap();
    assert_eq!(read_db_triple(&data), live_before);
    assert!(!root.join("u1/.restore-pending").exists());

    // A new trial attempt builds a fresh backup from the live database.
    let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(
        prepare_and_start_trial(
            &base,
            &st,
            &NativeBackupCopy,
            &NoopTrialHost,
            t3_process::CancellationToken::new()
        )
        .await
        .unwrap()
    );
    assert!(!root.join("u1.partial").exists());
    assert_eq!(
        fs::read_to_string(root.join("u1/database")).unwrap(),
        OLD_MAIN
    );
    assert_eq!(
        fs::read_to_string(root.join("u1/database-wal")).unwrap(),
        OLD_WAL
    );
}

#[test]
fn r5_startup_sweep_removes_only_partial_and_discarding_leftovers_under_a_safe_root() {
    let uid = current_euid();
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let root = base.join("runtime/db-backup");
    private_dir(&base.join("runtime"));
    private_dir(&root);
    let outside = temp.path().join("outside");
    private_dir(&outside);
    fs::write(outside.join("precious"), b"keep").unwrap();

    let make_dirs = |names: &[&str]| {
        for name in names {
            private_dir(&root.join(name));
            fs::write(root.join(name).join("database"), b"x").unwrap();
        }
    };
    let leftovers = [
        "u1.partial",
        "u2.discarding",
        "id_with-dash9.partial",
        "u4.staging",
    ];
    let kept = [
        "u3",
        "weird name.partial",
        "a.b.discarding",
        ".partial",
        "u4.partial.keep",
    ];
    make_dirs(&leftovers);
    make_dirs(&kept);
    // A leftover that is a symlink or a regular file is removed itself, never followed.
    symlink(&outside, root.join("u5.partial")).unwrap();
    fs::write(root.join("u6.discarding"), b"file").unwrap();
    // A dangling link is removed too (a `metadata` that follows links would not see it).
    symlink("/nonexistent/t3-sweep-target", root.join("u7.partial")).unwrap();

    // Unsafe or foreign root: nothing is touched.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
    sweep_backup_leftovers(&base, uid);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    sweep_backup_leftovers(&base, uid + 1);
    // A root that a group member can write to is skipped, and its mode is not repaired: whoever
    // planted an entry while the root was writable still owns it.
    for mode in [0o775u32, 0o770, 0o757] {
        fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
        sweep_backup_leftovers(&base, uid);
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            mode,
            "the sweep must not repair the root's mode"
        );
        for name in leftovers.iter().chain(&kept) {
            assert!(
                root.join(name).exists(),
                "{name} must survive a {mode:04o} root"
            );
        }
    }
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    for name in leftovers.iter().chain(&kept) {
        assert!(
            root.join(name).exists(),
            "{name} must survive an unsafe root"
        );
    }

    sweep_backup_leftovers(&base, uid);
    for name in leftovers {
        assert!(!root.join(name).exists(), "{name} is a crash leftover");
    }
    assert!(fs::symlink_metadata(root.join("u5.partial")).is_err());
    assert!(!root.join("u6.discarding").exists());
    assert!(fs::symlink_metadata(root.join("u7.partial")).is_err());
    assert_eq!(fs::read(outside.join("precious")).unwrap(), b"keep");
    for name in kept {
        assert!(
            root.join(name).exists(),
            "{name} is not a launcher leftover"
        );
    }
    // A symlinked root is not swept through, even to a private directory of our own.
    let linked_base = temp.path().join("linked-home");
    private_dir(&linked_base.join("runtime"));
    let target = temp.path().join("linked-target");
    private_dir(&target);
    private_dir(&target.join("u1.partial"));
    symlink(&target, linked_base.join("runtime/db-backup")).unwrap();
    sweep_backup_leftovers(&linked_base, uid);
    assert!(target.join("u1.partial").exists());
    // No root at all is fine.
    sweep_backup_leftovers(&temp.path().join("nowhere"), uid);
}

#[test]
fn r5_discard_renames_to_discarding_first_and_replaces_a_stale_discarding_directory() {
    let uid = current_euid();
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let root = base.join("runtime/db-backup");
    private_dir(&base.join("runtime"));
    private_dir(&root);
    private_dir(&root.join("u1"));
    fs::write(root.join("u1/database"), b"x").unwrap();
    private_dir(&root.join("u1.discarding"));
    fs::write(root.join("u1.discarding/database-wal"), b"stale").unwrap();
    discard_database_backup_with_uid(&base, "u1", uid).unwrap();
    assert_eq!(read_backup_root_names(&base), Vec::<String>::new());
    // Discarding what is already gone is fine.
    discard_database_backup_with_uid(&base, "u1", uid).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn r5_lifecycle_syscall_order_copy_fsync_file_fsync_dir_rename_fsync_parent() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let kill_log = temp.path().join("kill.log");
    let out = run_matrix_driver(&base, None, Some(&kill_log), DirOrder::Native, &[], None);
    assert!(out.status.success(), "{out:?}");
    let log = fs::read_to_string(&kill_log).unwrap();
    let ops: Vec<(String, String, String)> = log
        .lines()
        .map(|l| {
            let mut it = l.splitn(4, ' ');
            let _n = it.next();
            (
                it.next().unwrap_or("").to_owned(),
                it.next().unwrap_or("").to_owned(),
                it.next().unwrap_or("").to_owned(),
            )
        })
        .collect();
    let find = |pred: &dyn Fn(&(String, String, String)) -> bool, from: usize| {
        ops.iter()
            .enumerate()
            .skip(from)
            .find(|(_, op)| pred(op))
            .map(|(i, _)| i)
    };
    let backup_root = "/runtime/db-backup";

    // Create: files fsynced, then the directory, then the atomic publish, then the parent.
    let publish = find(
        &|(op, a, b)| {
            op == "rename"
                && a.ends_with(&format!("{backup_root}/u1.partial"))
                && b.ends_with(&format!("{backup_root}/u1"))
        },
        0,
    )
    .expect("backup is published by renaming u1.partial to u1");
    let dir_sync = find(
        &|(op, a, _)| op == "fsync" && a.ends_with(&format!("{backup_root}/u1.partial")),
        0,
    )
    .expect("the partial directory is fsynced");
    assert!(
        dir_sync < publish,
        "directory fsync must precede the publish: {log}"
    );
    for name in ["database", "database-wal", "database-shm"] {
        let file_sync = find(
            &|(op, a, _)| op == "fsync" && a.ends_with(&format!("u1.partial/{name}")),
            0,
        )
        .unwrap_or_else(|| panic!("{name} is fsynced before the publish: {log}"));
        assert!(
            file_sync < dir_sync,
            "{name} fsync must precede the directory fsync: {log}"
        );
    }
    let parent_sync = find(
        &|(op, a, _)| op == "fsync" && a.ends_with(backup_root),
        publish,
    )
    .expect("the backup root is fsynced after the publish");
    let marker_open = find(&|(_, a, _)| a.ends_with("u1/.restore-pending"), publish)
        .expect("the restore marker is created");
    assert!(
        parent_sync < marker_open,
        "root fsync must follow the publish directly: {log}"
    );

    // The marker file's own bytes are flushed before its directory entry, which is before staging.
    let marker_file_sync = find(
        &|(op, a, _)| op == "fsync" && a.ends_with("u1/.restore-pending"),
        marker_open,
    )
    .expect("the restore marker is fsynced");

    // The marker's directory entry is durable before the restore touches the database.
    let marker_dir_sync = find(
        &|(op, a, _)| op == "fsync" && a.ends_with(&format!("{backup_root}/u1")),
        marker_open,
    )
    .expect("the backup directory is fsynced after the marker is created");
    let first_staged = find(
        &|(_, a, _)| a.contains("/userdata/.db.sqlite.restore-"),
        marker_open,
    )
    .expect("restore stages files");
    assert!(
        marker_dir_sync < first_staged,
        "marker must be durable before staging: {log}"
    );
    assert!(
        marker_file_sync < marker_dir_sync,
        "marker bytes before its entry: {log}"
    );

    // Each staged file is fsynced before it is renamed over the database, and `userdata` is
    // fsynced after the last of those renames.
    let mut last_db_rename = 0;
    for suffix in ["", "-wal", "-shm"] {
        let db_name = format!("/userdata/db.sqlite{suffix}");
        let staged_prefix = format!("/userdata/.db.sqlite{suffix}.restore-");
        let rename = find(
            &|(op, a, b)| op == "rename" && a.contains(&staged_prefix) && b.ends_with(&db_name),
            first_staged,
        )
        .unwrap_or_else(|| panic!("restore renames the staged db.sqlite{suffix}: {log}"));
        let staged_path = ops[rename].1.clone();
        let staged_sync = find(
            &|(op, a, _)| op == "fsync" && *a == staged_path,
            first_staged,
        )
        .unwrap_or_else(|| panic!("the staged db.sqlite{suffix} is fsynced: {log}"));
        assert!(
            staged_sync < rename,
            "staged db.sqlite{suffix} must be fsynced before the rename: {log}"
        );
        last_db_rename = last_db_rename.max(rename);
    }
    let userdata_sync = find(
        &|(op, a, _)| op == "fsync" && a.ends_with("/probe-home/userdata"),
        last_db_rename,
    )
    .expect("userdata is fsynced after the database renames");

    // Discard: rename away atomically, make that durable, only then delete.
    let discard = find(
        &|(op, a, b)| {
            op == "rename"
                && a.ends_with(&format!("{backup_root}/u1"))
                && b.ends_with(&format!("{backup_root}/u1.discarding"))
        },
        0,
    )
    .expect("discard renames u1 to u1.discarding");
    assert!(
        discard > userdata_sync,
        "restore, then state, then discard: {log}"
    );
    let discard_sync = find(
        &|(op, a, _)| op == "fsync" && a.ends_with(backup_root),
        discard,
    )
    .expect("the backup root is fsynced after the discard rename");
    for (i, (op, a, _)) in ops.iter().enumerate() {
        if matches!(op.as_str(), "unlinkat" | "unlink" | "rmdir")
            && (a.starts_with("database") || a.contains("/db-backup/u1"))
        {
            assert!(
                i > discard_sync,
                "backup entries may only be deleted after the discard rename is durable ({op} {a}): {log}"
            );
        }
    }
}

#[tokio::test]
async fn r5_restore_never_widens_database_modes_and_drops_special_bits() {
    // R4_07b: the mode of a restored file is the live file's mode masked with 0o775. Setuid,
    // setgid, sticky and world-write must never be copied onto a database file.
    let uid = current_euid();
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let data = base.join("userdata");
    let backup = base.join("runtime/db-backup/u1");
    private_dir(&data);
    private_dir(&base.join("runtime"));
    private_dir(&base.join("runtime/db-backup"));
    private_dir(&backup);
    for (name, text) in [
        ("database", "OLD"),
        ("database-wal", "OLD-WAL"),
        ("database-shm", "OLD-SHM"),
    ] {
        fs::write(backup.join(name), text).unwrap();
    }
    let db = data.join("db.sqlite");
    fs::write(&db, b"NEW").unwrap();
    fs::write(data.join("db.sqlite-wal"), b"NEW-WAL").unwrap();
    // No live -shm: it takes the main database's (masked) mode.
    for (name, mode) in [("db.sqlite", 0o1666u32), ("db.sqlite-wal", 0o4755)] {
        fs::set_permissions(data.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    restore_database_backup(&base, "u1", &db, uid).unwrap();
    let mode = |name: &str| fs::metadata(data.join(name)).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode("db.sqlite"), 0o664, "sticky and world-write dropped");
    assert_eq!(mode("db.sqlite-wal"), 0o755, "setuid dropped");
    assert_eq!(
        mode("db.sqlite-shm"),
        0o664,
        "a new sidecar takes the masked mode of the main file"
    );
    assert_eq!(fs::read_to_string(&db).unwrap(), "OLD");

    // Narrow modes survive exactly; setgid and world bits go.
    fs::write(&db, b"NEW").unwrap();
    fs::write(data.join("db.sqlite-wal"), b"NEW-WAL").unwrap();
    for (name, mode) in [("db.sqlite", 0o400u32), ("db.sqlite-wal", 0o2646)] {
        fs::set_permissions(data.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    restore_database_backup(&base, "u1", &db, uid).unwrap();
    assert_eq!(mode("db.sqlite"), 0o400);
    assert_eq!(mode("db.sqlite-wal"), 0o644);
}

// ---------------------------------------------------------------------------------------------
// Round 6
// ---------------------------------------------------------------------------------------------

/// Puts a directory's mode back on drop, so a failed assertion still lets the temp dir go.
struct ModeGuard(PathBuf);
impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

#[test]
fn r6_item1_only_not_found_means_no_backup() {
    let uid = current_euid();
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let data = base.join("userdata");
    let root = base.join("runtime/db-backup");
    private_dir(&data);
    private_dir(&base.join("runtime"));
    private_dir(&root);
    private_dir(&root.join("u1"));
    for (name, text) in [("database", "OLD"), ("database-wal", "OLD-WAL")] {
        fs::write(root.join("u1").join(name), text).unwrap();
    }
    let db = data.join("db.sqlite");
    fs::write(&db, b"MIGRATED").unwrap();

    // The root cannot be searched: the backup may well exist, so this is an error (EACCES), not
    // "nothing to restore" or "nothing to discard".
    {
        let _guard = ModeGuard(root.clone());
        for mode in [0o600u32, 0o000] {
            fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
            assert!(
                restore_database_backup(&base, "u1", &db, uid).is_err(),
                "restore with a {mode:04o} root must fail, not report no backup"
            );
            assert!(
                discard_database_backup_with_uid(&base, "u1", uid).is_err(),
                "discard with a {mode:04o} root must fail, not report no backup"
            );
        }
    }
    assert_eq!(fs::read_to_string(&db).unwrap(), "MIGRATED");
    assert!(
        root.join("u1/database").exists(),
        "the backup must still be there"
    );

    // An unsearchable `runtime` directory hides the root itself: an error, not "no backup".
    {
        let runtime = base.join("runtime");
        let _guard = ModeGuard(runtime.clone());
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(restore_database_backup(&base, "u1", &db, uid).is_err());
        assert!(discard_database_backup_with_uid(&base, "u1", uid).is_err());
    }
    assert!(root.join("u1/database").exists());

    // A symlinked root is refused before anything is looked up through it.
    let real = temp.path().join("elsewhere");
    private_dir(&real);
    let linked = temp.path().join("linked-home");
    private_dir(&linked.join("userdata"));
    private_dir(&linked.join("runtime"));
    symlink(&real, linked.join("runtime/db-backup")).unwrap();
    let linked_db = linked.join("userdata/db.sqlite");
    fs::write(&linked_db, b"LIVE").unwrap();
    assert!(restore_database_backup(&linked, "u1", &linked_db, uid).is_err());
    assert!(discard_database_backup_with_uid(&linked, "u1", uid).is_err());
    // So is a root that is not a directory.
    let filed = temp.path().join("filed-home");
    private_dir(&filed.join("userdata"));
    private_dir(&filed.join("runtime"));
    fs::write(filed.join("runtime/db-backup"), b"x").unwrap();
    let filed_db = filed.join("userdata/db.sqlite");
    fs::write(&filed_db, b"LIVE").unwrap();
    assert!(restore_database_backup(&filed, "u1", &filed_db, uid).is_err());
    assert!(discard_database_backup_with_uid(&filed, "u1", uid).is_err());

    // No root at all, and a 0777 root with no `<id>` in it, still mean "nothing to do".
    let bare = temp.path().join("bare-home");
    private_dir(&bare.join("userdata"));
    let bare_db = bare.join("userdata/db.sqlite");
    fs::write(&bare_db, b"LIVE").unwrap();
    restore_database_backup(&bare, "u1", &bare_db, uid).unwrap();
    discard_database_backup_with_uid(&bare, "u1", uid).unwrap();
    private_dir(&bare.join("runtime"));
    fs::create_dir(bare.join("runtime/db-backup")).unwrap();
    fs::set_permissions(
        bare.join("runtime/db-backup"),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    restore_database_backup(&bare, "u1", &bare_db, uid).unwrap();
    discard_database_backup_with_uid(&bare, "u1", uid).unwrap();
}

#[tokio::test]
async fn r6_item1a_unsearchable_backup_root_during_rollback_keeps_the_update_pending() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let data = base.join("userdata");
    let db = data.join("db.sqlite");
    let root = base.join("runtime/db-backup");
    let _guard = ModeGuard(root.clone());
    // The trial migrates the database, then something makes the backup root unsearchable.
    install_sh_runtime(
        &base,
        "1.1.0",
        0o700,
        &format!(
            "{boot}\nprintf 'MAIN-MIGRATED' > {db:?}\nprintf 'WAL-MIGRATED' > \"{db_s}-wal\"\nrm -f \"{db_s}-shm\"\nchmod 0600 {root:?}\nexit 1",
            boot = sh_boot_record(&ev, &db, "trial"),
            db = db,
            db_s = db.display(),
            root = root,
        ),
    );
    let first = run_launcher_to_active(&base, &ev).await;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(first, Err(Err(_))),
        "the rollback cannot run, so the launcher must fail instead of booting the old server: {first:?}"
    );
    let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(
        matches!(st.update, Some(ServiceUpdate::Pending { .. })),
        "the update must stay pending: {st:?}"
    );
    assert!(
        root.join("u1/database").exists(),
        "the real backup must survive"
    );
    assert!(
        !fs::read_to_string(ev.join("boots.log"))
            .unwrap()
            .lines()
            .any(|l| l.starts_with("active|")),
        "the old server must not boot on the migrated database"
    );

    // Once the root is searchable again the next start restores the old database.
    install_sh_runtime(
        &base,
        "1.1.0",
        0o700,
        &format!("{}\nexit 1", sh_boot_record(&ev, &db, "trial")),
    );
    run_launcher_to_active(&base, &ev)
        .await
        .expect("the launcher boots the old server once the root is searchable")
        .unwrap();
    assert_eq!(read_db_triple(&data), [OLD_MAIN, OLD_WAL, OLD_SHM]);
}

#[tokio::test]
async fn r6_item1b_exit_78_with_an_unsearchable_backup_root_does_not_keep_a_stale_backup_pending() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let data = base.join("userdata");
    let db = data.join("db.sqlite");
    let root = base.join("runtime/db-backup");
    let _guard = ModeGuard(root.clone());
    let flag = ev.join("exited-78-once");
    // Another owner migrates the database and the backup root becomes unsearchable, then exit 78.
    install_sh_runtime(
        &base,
        "1.1.0",
        0o700,
        &format!(
            "{boot}\nif [ ! -f \"{flag}\" ]; then\n  touch \"{flag}\"\n  printf 'OTHER-OWNER-MIGRATED' > {db:?}\n  chmod 0600 {root:?}\n  exit 78\nfi\nprintf 'BROKEN-TRIAL-2' > {db:?}\nexit 1",
            boot = sh_boot_record(&ev, &db, "trial"),
            flag = flag.display(),
            db = db,
            root = root,
        ),
    );
    let result = run_launcher_to_active(&base, &ev).await;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    result.expect("the launcher boots the old server").unwrap();
    let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(
        matches!(
            &st.update,
            Some(ServiceUpdate::Failed { reason: Some(r), .. }) if r == "state-dir-owned"
        ),
        "a stale backup that could not be discarded must fail the update, not leave it pending: {st:?}"
    );
    let trials = fs::read_to_string(ev.join("boots.log"))
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("trial|"))
        .count();
    assert_eq!(trials, 1, "no second trial may run on the stale backup");
    assert_eq!(
        fs::read_to_string(&db).unwrap(),
        "OTHER-OWNER-MIGRATED",
        "the other owner's database must not be overwritten"
    );
}

#[tokio::test]
async fn r6_item5_prepare_checks_the_backup_id_cap_and_the_blocker_sweeps_leftovers() {
    let uid = current_euid();
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    let db = base.join("userdata/db.sqlite");

    let long_id = "a".repeat(129);
    let mut state = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    state.update = Some(ServiceUpdate::Pending {
        id: long_id,
        from_version: "1.0.0".into(),
        target_version: "1.1.0".into(),
        db_path: db.to_string_lossy().into_owned(),
    });
    assert!(
        prepare_and_start_trial(
            &base,
            &state,
            &NativeBackupCopy,
            &NoopTrialHost,
            t3_process::CancellationToken::new()
        )
        .await
        .is_err(),
        "a 129-byte id is not a valid backup id"
    );
    assert_eq!(read_backup_root_names(&base), Vec::<String>::new());

    // The request-time check removes crash leftovers before it measures free space.
    let root = base.join("runtime/db-backup");
    private_dir(&root);
    for name in ["u8.partial", "u9.discarding"] {
        private_dir(&root.join(name));
        fs::write(root.join(name).join("database"), b"x").unwrap();
    }
    private_dir(&root.join("keep"));
    assert_eq!(
        database_backup_blocker(&base, &db, 0, Some(1 << 30), uid).unwrap(),
        None
    );
    let mut names = read_backup_root_names(&base);
    names.sort();
    assert_eq!(names, vec!["keep".to_owned()]);
}

#[cfg(target_os = "linux")]
#[test]
fn r6_item4_a_failed_fsync_of_the_database_directory_fails_the_restore_and_is_retried() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);
    // `fsync(userdata)` fails with EIO after the database files were renamed into place.
    let first = run_matrix_driver(
        &base,
        None,
        None,
        DirOrder::Native,
        &[("FSYNC_FAIL", Path::new("/probe-home/userdata"))],
        None,
    );
    assert!(
        !first.status.success(),
        "a failed fsync of the database directory must not be reported as a finished rollback: {first:?}"
    );
    let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(
        matches!(st.update, Some(ServiceUpdate::Pending { .. })),
        "the update must stay pending for the retry: {st:?}"
    );
    assert!(base.join("runtime/db-backup/u1/.restore-pending").exists());
    // The retry restores again from the kept backup.
    let second = run_matrix_driver(&base, None, None, DirOrder::Native, &[], None);
    assert!(second.status.success(), "{second:?}");
    assert_eq!(
        read_db_triple(&base.join("userdata")),
        [OLD_MAIN, OLD_WAL, OLD_SHM]
    );
    assert_eq!(read_backup_root_names(&base), Vec::<String>::new());
}
