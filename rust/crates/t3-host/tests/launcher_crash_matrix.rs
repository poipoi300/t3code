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

const KILLSHIM_C: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <unistd.h>

static long counter = 0, kill_at = -1;
static pid_t main_pid = 0;
static FILE *logf = NULL;
static const char *marker = "probe-home";

__attribute__((constructor)) static void init(void) {
  const char *k = getenv("KILL_AT");
  kill_at = k ? atol(k) : -1;
  main_pid = getpid();
  const char *l = getenv("KILL_LOG");
  if (l) logf = fopen(l, "a");
  unsetenv("LD_PRELOAD");
}

static void hit(const char *op, const char *a, const char *b) {
  if (getpid() != main_pid) return;
  if (a && a[0] == '/' && !strstr(a, marker)) return;
  counter++;
  if (logf) {
    fprintf(logf, "%ld %s %s %s\n", counter, op, a ? a : "-", b ? b : "");
    fflush(logf);
  }
  if (kill_at >= 0 && counter == kill_at) {
    raise(SIGKILL);
  }
}

#define REAL(name, ret, args) \
  static ret (*real_##name) args; \
  if (!real_##name) real_##name = dlsym(RTLD_NEXT, #name)

int rename(const char *a, const char *b) { hit("rename", a, b); REAL(rename,int,(const char*,const char*)); return real_rename(a,b); }
int renameat(int fa, const char *a, int fb, const char *b) { hit("renameat", a, b); REAL(renameat,int,(int,const char*,int,const char*)); return real_renameat(fa,a,fb,b); }
int renameat2(int fa, const char *a, int fb, const char *b, unsigned f) { hit("renameat2", a, b); REAL(renameat2,int,(int,const char*,int,const char*,unsigned)); return real_renameat2(fa,a,fb,b,f); }
int unlink(const char *a) { hit("unlink", a, ""); REAL(unlink,int,(const char*)); return real_unlink(a); }
int unlinkat(int d, const char *a, int f) { hit("unlinkat", a, d==AT_FDCWD?"cwd":"dirfd"); REAL(unlinkat,int,(int,const char*,int)); return real_unlinkat(d,a,f); }
int rmdir(const char *a) { hit("rmdir", a, ""); REAL(rmdir,int,(const char*)); return real_rmdir(a); }
int mkdir(const char *a, mode_t m) { hit("mkdir", a, ""); REAL(mkdir,int,(const char*,mode_t)); return real_mkdir(a,m); }
int fsync(int fd) { hit("fsync", "-", ""); REAL(fsync,int,(int)); return real_fsync(fd); }
int fdatasync(int fd) { hit("fdatasync", "-", ""); REAL(fdatasync,int,(int)); return real_fdatasync(fd); }
static int is_mut(int flags) { return flags & (O_CREAT | O_TRUNC | O_WRONLY | O_RDWR); }
int open64(const char *a, int flags, ...) { mode_t m = 0; if (flags & O_CREAT) { va_list ap; va_start(ap, flags); m = va_arg(ap, mode_t); va_end(ap);} if (is_mut(flags)) hit("open", a, ""); REAL(open64,int,(const char*,int,...)); return real_open64(a, flags, m); }
int open(const char *a, int flags, ...) { mode_t m = 0; if (flags & O_CREAT) { va_list ap; va_start(ap, flags); m = va_arg(ap, mode_t); va_end(ap);} if (is_mut(flags)) hit("open", a, ""); REAL(open,int,(const char*,int,...)); return real_open(a, flags, m); }
int openat64(int d, const char *a, int flags, ...) { mode_t m = 0; if (flags & O_CREAT) { va_list ap; va_start(ap, flags); m = va_arg(ap, mode_t); va_end(ap);} if (is_mut(flags)) hit("openat", a, d==AT_FDCWD?"cwd":"dirfd"); REAL(openat64,int,(int,const char*,int,...)); return real_openat64(d, a, flags, m); }
int openat(int d, const char *a, int flags, ...) { mode_t m = 0; if (flags & O_CREAT) { va_list ap; va_start(ap, flags); m = va_arg(ap, mode_t); va_end(ap);} if (is_mut(flags)) hit("openat", a, d==AT_FDCWD?"cwd":"dirfd"); REAL(openat,int,(int,const char*,int,...)); return real_openat(d, a, flags, m); }
ssize_t copy_file_range(int a, long *b, int c, long *d, size_t n, unsigned f) { hit("copy_file_range", "-", ""); REAL(copy_file_range,ssize_t,(int,long*,int,long*,size_t,unsigned)); return real_copy_file_range(a,b,c,d,n,f); }
"#;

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
async fn item1_incomplete_backup_directory_recovers_without_crash_loop() {
    // Case A: Pending state with runtime/db-backup/u1 containing ONLY database-wal (no `database` file, no marker).
    // Launcher must treat the backup directory as incomplete, rebuild it from the live DB before running the trial,
    // and roll back cleanly when the trial fails.
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("probe-home");
    let ev = temp.path().join("ev");
    setup_matrix_fixture(&base, &ev, false, 0o700);

    let incomplete_backup = base.join("runtime/db-backup/u1");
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

    // Case B: target-runtime-missing when runtime/db-backup/u1 holds only database-wal (no `database`, no marker).
    let temp2 = tempfile::tempdir().unwrap();
    let base2 = temp2.path().join("probe-home");
    let ev2 = temp2.path().join("ev");
    setup_matrix_fixture(&base2, &ev2, false, 0o700);
    fs::remove_dir_all(base2.join("runtime/versions/1.1.0")).unwrap();
    let incomplete2 = base2.join("runtime/db-backup/u1");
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

#[cfg(target_os = "linux")]
#[test]
fn item1_kill_at_every_mutating_syscall_recovers_cleanly_including_double_kill() {
    use std::os::unix::process::ExitStatusExt;

    let shim_dir = tempfile::tempdir().unwrap();
    let shim_c = shim_dir.path().join("killshim.c");
    let shim_so = shim_dir.path().join("killshim.so");
    fs::write(&shim_c, KILLSHIM_C).unwrap();
    let cc = Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            "-O2",
            shim_c.to_str().unwrap(),
            "-o",
            shim_so.to_str().unwrap(),
            "-ldl",
        ])
        .status()
        .expect("cc must be installed to compile killshim.so");
    assert!(cc.success(), "failed to compile killshim.so");

    let exe = std::env::current_exe().unwrap();
    let run_driver = |base: &Path, kill_at: Option<usize>, kill_log: Option<&Path>| {
        let mut cmd = Command::new(&exe);
        cmd.args([
            "--exact",
            "crash_matrix_child_driver",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("R3_CRASH_DRIVER_MODE", "run")
        .env("R3_CRASH_DRIVER_BASE", base);
        if let Some(n) = kill_at {
            cmd.env("LD_PRELOAD", &shim_so)
                .env("KILL_AT", n.to_string());
            if let Some(log) = kill_log {
                cmd.env("KILL_LOG", log);
            }
        }
        cmd.output().unwrap()
    };

    for (scenario_name, target_missing, min_points) in [
        ("rollback", false, 44usize),
        ("target-runtime-missing", true, 34usize),
    ] {
        let mut n = 1usize;
        loop {
            let case_dir = tempfile::tempdir().unwrap();
            let base = case_dir.path().join("probe-home");
            let ev = case_dir.path().join("ev");
            setup_matrix_fixture(&base, &ev, target_missing, 0o700);

            let kill_log = case_dir.path().join("kill.log");
            let first = run_driver(&base, Some(n), Some(&kill_log));
            let was_killed = first.status.signal() == Some(libc::SIGKILL);
            let last_op = fs::read_to_string(&kill_log)
                .unwrap_or_default()
                .lines()
                .last()
                .unwrap_or("")
                .to_owned();

            // Exercise double-kill during recovery on representative kill points across backup, staging, rename, and state write.
            if was_killed && matches!(n, 1 | 4 | 11 | 12 | 15 | 26 | 27 | 31 | 32 | 33 | 34 | 40) {
                for k2 in [1usize, 3, 6] {
                    let _ = run_driver(&base, Some(k2), None);
                }
            }

            let mut final_out = None;
            if !was_killed && first.status.success() {
                final_out = Some(first);
            } else {
                for _ in 0..3 {
                    let out = run_driver(&base, None, None);
                    let ok = out.status.success();
                    final_out = Some(out);
                    if ok {
                        break;
                    }
                }
            }
            let final_out = final_out.unwrap();
            assert!(
                final_out.status.success(),
                "{scenario_name} kill point #{n} ({last_op}) never recovered: status={:?} stderr={}",
                final_out.status,
                String::from_utf8_lossy(&final_out.stderr)
            );

            let st = read_service_state(&base.join("runtime/service-state.json")).unwrap();
            assert!(
                matches!(
                    st.update,
                    Some(ServiceUpdate::RolledBack { .. } | ServiceUpdate::Failed { .. })
                ),
                "{scenario_name} kill point #{n} ({last_op}) ended non-terminal: {st:?}"
            );

            let boots = fs::read_to_string(ev.join("boots.log")).unwrap_or_default();
            let active_lines: Vec<&str> =
                boots.lines().filter(|l| l.starts_with("active|")).collect();
            assert!(
                !active_lines.is_empty(),
                "{scenario_name} kill point #{n} ({last_op}) booted 0 active servers"
            );
            for line in active_lines {
                assert_eq!(
                    line, "active|MAIN-OLD|WAL-OLD|SHM-OLD",
                    "{scenario_name} kill point #{n} ({last_op}) booted active server on wrong DB state: {line}"
                );
            }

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
            assert!(
                !base.join("runtime/db-backup/u1").exists(),
                "{scenario_name} kill point #{n} ({last_op}) leaked runtime/db-backup/u1"
            );
            let leftover_staged: Vec<String> = fs::read_dir(base.join("userdata"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".restore-"))
                .collect();
            assert!(
                leftover_staged.is_empty(),
                "{scenario_name} kill point #{n} ({last_op}) left restore staging files in userdata: {leftover_staged:?}"
            );

            if !was_killed {
                break;
            }
            n += 1;
            assert!(n <= 200, "{scenario_name} exceeded 200 kill points");
        }
        assert!(
            n >= min_points,
            "{scenario_name} only exercised {n} kill points (expected >= {min_points})"
        );
    }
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
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dump_path.metadata().is_ok_and(|m| m.len() > 0) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("detached process did not write env dump");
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
    assert!(
        !stale_staged_main.exists() && !stale_staged_wal.exists(),
        "stale .restore-<uuid> staging files in userdata must be cleaned on startup"
    );
    assert!(keep_unrelated.exists());
}
