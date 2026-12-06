#![cfg(unix)]

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs,
    io::{Read, Seek, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use t3_contracts::server::ServerSelfUpdateInput;
use t3_host::{
    Error,
    pinned_runtime::*,
    policy::ManagedPolicy,
    self_update::{RuntimeRequest, ServerSelfUpdate, UpdateHost, UpdateResult},
    service_launcher::*,
};
use tokio::io::{AsyncWriteExt, BufReader};

const RECOVERY_DEADLINE: Duration = Duration::from_secs(60);

struct NoopTrial;
#[async_trait]
impl TrialHost for NoopTrial {
    async fn start_trial(&self, _pending: &ServiceUpdate) -> t3_host::Result<()> {
        Ok(())
    }
}

fn pending_state(id: &str, db: &Path) -> ServiceState {
    ServiceState {
        protocol: 4,
        active_version: "1.0.0".into(),
        update: Some(ServiceUpdate::Pending {
            id: id.into(),
            from_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
            db_path: db.to_string_lossy().into_owned(),
        }),
    }
}

fn install_fake(base: &Path, version: &str, body: &str) {
    let dir = base.join("runtime/versions").join(version);
    fs::create_dir_all(&dir).unwrap();
    for d in [
        base.join("runtime"),
        base.join("runtime/versions"),
        dir.clone(),
    ] {
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let bin = dir.join("t3");
    fs::write(&bin, format!("#!/usr/bin/env python3\n{body}\n")).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join(".install-complete"), format!("{version}\n")).unwrap();
}

fn launcher_options(base: &Path) -> LauncherOptions {
    let mut o = LauncherOptions::new(base.to_path_buf());
    o.handoff_delay = Duration::from_millis(80);
    o.restart_delay = Duration::from_millis(80);
    o.shutdown_grace = Duration::from_secs(2);
    o.backup_headroom_bytes = 0;
    o.free_bytes_override = Some(1 << 30);
    o.prepared_timeout = Duration::from_secs(10);
    o
}

async fn wait_for_file(path: &Path) {
    tokio::time::timeout(RECOVERY_DEADLINE, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "launcher fixture did not create {} within {RECOVERY_DEADLINE:?}",
            path.display()
        )
    });
}

#[tokio::test]
async fn recovery_after_interrupted_rollback_completes_restore_and_retries_on_restore_failure() {
    // 1. Interrupted rollback: Pending + .restore-pending + live DB holds trial's migrated bytes.
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    let ev = temp.path().join("ev");
    fs::create_dir_all(&ev).unwrap();
    let data = base.join("userdata");
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    let db = data.join("db.sqlite");
    fs::write(&db, b"MAIN-OLD").unwrap();

    install_fake(
        &base,
        "1.0.0",
        &format!(
            r#"
import os, time
open({ev:?} + "/db-seen-by-1.0.0", "w").write(open({db:?}).read())
open({ev:?} + "/ctx", "w").write(os.environ["T3_SERVICE_LAUNCHER_CONTEXT"])
time.sleep(60)
"#,
            ev = ev.to_string_lossy(),
            db = db.to_string_lossy()
        ),
    );
    install_fake(&base, "1.1.0", "import time; time.sleep(60)");

    let state = pending_state("crash-1", &db);
    prepare_and_start_trial(
        &base,
        &state,
        &NativeBackupCopy,
        &NoopTrial,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();

    fs::write(&db, b"MAIN-MIGRATED-BY-TRIAL").unwrap();
    fs::write(data.join("db.sqlite-wal"), b"TRIAL-NEW-WAL").unwrap();
    fs::write(
        base.join("runtime/db-backup/crash-1/.restore-pending"),
        b"pending\n",
    )
    .unwrap();
    write_service_state(&base.join("runtime/service-state.json"), &state).unwrap();

    let stop = t3_process::CancellationToken::new();
    let (opts, st) = (launcher_options(&base), stop.clone());
    let task = tokio::spawn(async move { Launcher::run(opts, st).await });
    wait_for_file(&ev.join("db-seen-by-1.0.0")).await;

    assert_eq!(
        fs::read_to_string(ev.join("db-seen-by-1.0.0")).unwrap(),
        "MAIN-OLD"
    );
    assert!(!data.join("db.sqlite-wal").exists());
    let persisted = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(matches!(
        persisted.update,
        Some(ServiceUpdate::Failed {
            reason: Some(ref r),
            ..
        }) if r == "rollback-interrupted"
    ));
    stop.cancel();
    task.await.unwrap().unwrap();

    // 2. Partial/failed restore must NOT transition to Failed or discard backup; next start must retry!
    let temp2 = tempfile::tempdir().unwrap();
    let base2 = temp2.path().join("home");
    let ev2 = temp2.path().join("ev");
    fs::create_dir_all(&ev2).unwrap();
    let data2 = base2.join("userdata");
    fs::create_dir_all(&data2).unwrap();
    fs::set_permissions(&data2, fs::Permissions::from_mode(0o700)).unwrap();
    let db2 = data2.join("db.sqlite");
    fs::write(&db2, b"MAIN-OLD-2").unwrap();
    fs::write(data2.join("db.sqlite-wal"), b"WAL-OLD-2").unwrap();

    install_fake(
        &base2,
        "1.0.0",
        &format!(
            r#"
import time
open({ev:?} + "/booted", "w").write(open({db:?}).read() + "|" + open({db:?} + "-wal").read())
time.sleep(60)
"#,
            ev = ev2.to_string_lossy(),
            db = db2.to_string_lossy()
        ),
    );
    install_fake(
        &base2,
        "1.1.0",
        &format!(
            r#"
import os, sys
open({db:?}, "w").write("MAIN-CORRUPTED")
os.remove({db:?} + "-wal")
os.makedirs({db:?} + "-wal")
open({db:?} + "-wal/blocker", "w").write("x")
sys.exit(42)
"#,
            db = db2.to_string_lossy()
        ),
    );

    let state2 = pending_state("retry-1", &db2);
    write_service_state(&base2.join("runtime/service-state.json"), &state2).unwrap();

    let fail_stop = t3_process::CancellationToken::new();
    let fail_stop_clone = fail_stop.clone();
    let res = match tokio::time::timeout(
        RECOVERY_DEADLINE,
        Launcher::run(launcher_options(&base2), fail_stop_clone),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => {
            fail_stop.cancel();
            panic!(
                "Launcher::run did not return an error for failed database restore within {RECOVERY_DEADLINE:?}"
            );
        }
    };
    assert!(
        res.is_err(),
        "launcher must fail rather than boot half-restored DB"
    );
    assert!(!ev2.join("booted").exists());
    let state_after_fail = read_service_state(&base2.join("runtime/service-state.json")).unwrap();
    assert!(
        matches!(state_after_fail.update, Some(ServiceUpdate::Pending { .. })),
        "failed restore must keep Pending state for retry, got {state_after_fail:?}"
    );
    assert!(base2.join("runtime/db-backup/retry-1").exists());
    assert!(has_restore_marker(&base2, "retry-1").unwrap());

    fs::remove_dir_all(data2.join("db.sqlite-wal")).unwrap();
    let stop2 = t3_process::CancellationToken::new();
    let (opts2, st2) = (launcher_options(&base2), stop2.clone());
    let task2 = tokio::spawn(async move { Launcher::run(opts2, st2).await });
    wait_for_file(&ev2.join("booted")).await;
    assert_eq!(
        fs::read_to_string(ev2.join("booted")).unwrap(),
        "MAIN-OLD-2|WAL-OLD-2"
    );
    stop2.cancel();
    task2.await.unwrap().unwrap();

    // 3. restore_database_backup leaves .restore-pending and backup intact until terminal state is persisted,
    // and terminal startup state discards any leftover marked backup directory (no disk leak):
    let temp3 = tempfile::tempdir().unwrap();
    let base3 = temp3.path().join("home");
    let data3 = base3.join("userdata");
    fs::create_dir_all(&data3).unwrap();
    fs::set_permissions(&data3, fs::Permissions::from_mode(0o700)).unwrap();
    let db3 = data3.join("db.sqlite");
    fs::write(&db3, b"ORIG-3").unwrap();
    let state3 = pending_state("nit10a", &db3);
    prepare_and_start_trial(
        &base3,
        &state3,
        &NativeBackupCopy,
        &NoopTrial,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();
    fs::write(&db3, b"MODIFIED-3").unwrap();
    let backup_root3 = base3.join("runtime/db-backup");
    fs::set_permissions(&backup_root3, fs::Permissions::from_mode(0o500)).unwrap();
    restore_database_backup(&base3, "nit10a", &db3, current_euid())
        .expect("restore must succeed without unlinking backup before state write");
    assert_eq!(fs::read_to_string(&db3).unwrap(), "ORIG-3");
    assert!(
        has_restore_marker(&base3, "nit10a").unwrap(),
        "marker must remain until state is persisted and backup dir is discarded"
    );
    fs::set_permissions(&backup_root3, fs::Permissions::from_mode(0o700)).unwrap();

    // Terminal state with .restore-pending marker present discards backup dir on startup:
    install_fake(
        &base3,
        "1.0.0",
        &format!(
            "import time\nopen({:?}, 'w').write('ok')\ntime.sleep(60)",
            temp3.path().join("started3")
        ),
    );
    write_service_state(
        &base3.join("runtime/service-state.json"),
        &ServiceState {
            protocol: 4,
            active_version: "1.0.0".into(),
            update: Some(ServiceUpdate::Failed {
                id: "nit10a".into(),
                from_version: "1.0.0".into(),
                target_version: "1.1.0".into(),
                reason: Some("x".into()),
            }),
        },
    )
    .unwrap();
    let stop3 = t3_process::CancellationToken::new();
    let (opts3, st3) = (launcher_options(&base3), stop3.clone());
    let task3 = tokio::spawn(async move { Launcher::run(opts3, st3).await });
    wait_for_file(&temp3.path().join("started3")).await;
    assert!(
        !backup_root3.join("nit10a").exists(),
        "terminal state must discard leftover backup directory instead of leaking disk space"
    );
    stop3.cancel();
    task3.await.unwrap().unwrap();
}

#[tokio::test]
async fn recovery_when_target_runtime_missing_restores_existing_backup_and_handles_no_backup() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    let ev = temp.path().join("ev");
    fs::create_dir_all(&ev).unwrap();
    let data = base.join("userdata");
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    let db = data.join("db.sqlite");
    fs::write(&db, b"MAIN-OLD").unwrap();

    install_fake(
        &base,
        "1.0.0",
        &format!(
            r#"
import time
open({ev:?} + "/db-seen-by-1.0.0", "w").write(open({db:?}).read())
time.sleep(60)
"#,
            ev = ev.to_string_lossy(),
            db = db.to_string_lossy()
        ),
    );
    let state = pending_state("gone-1", &db);
    prepare_and_start_trial(
        &base,
        &state,
        &NativeBackupCopy,
        &NoopTrial,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();
    fs::write(&db, b"MAIN-MIGRATED-BY-TRIAL").unwrap();
    write_service_state(&base.join("runtime/service-state.json"), &state).unwrap();

    let stop = t3_process::CancellationToken::new();
    let (opts, st) = (launcher_options(&base), stop.clone());
    let task = tokio::spawn(async move { Launcher::run(opts, st).await });
    wait_for_file(&ev.join("db-seen-by-1.0.0")).await;
    assert_eq!(
        fs::read_to_string(ev.join("db-seen-by-1.0.0")).unwrap(),
        "MAIN-OLD"
    );
    let after = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert!(matches!(
        after.update,
        Some(ServiceUpdate::Failed {
            reason: Some(ref r),
            ..
        }) if r == "target-runtime-missing"
    ));
    assert!(!base.join("runtime/db-backup/gone-1").exists());
    stop.cancel();
    task.await.unwrap().unwrap();

    // Also verify target-runtime-missing when NO backup directory was created yet (no-op restore):
    let _ = fs::remove_file(ev.join("db-seen-by-1.0.0"));
    write_service_state(
        &base.join("runtime/service-state.json"),
        &pending_state("gone-no-backup", &db),
    )
    .unwrap();
    let stop2 = t3_process::CancellationToken::new();
    let (opts2, st2) = (launcher_options(&base), stop2.clone());
    let task2 = tokio::spawn(async move { Launcher::run(opts2, st2).await });
    wait_for_file(&ev.join("db-seen-by-1.0.0")).await;
    assert_eq!(
        fs::read_to_string(ev.join("db-seen-by-1.0.0")).unwrap(),
        "MAIN-OLD"
    );
    stop2.cancel();
    task2.await.unwrap().unwrap();
}

#[tokio::test]
async fn launcher_context_parses_typescript_shapes_and_kills_state_and_self_update_mutants() {
    let ts_active = r#"{"protocol":4,"childVersion":"1.1.0"}"#;
    let parsed_active = parse_launcher_context(ts_active, Some("1.1.0")).unwrap();
    assert_eq!(parsed_active.role, ServiceChildRole::Active);
    assert_eq!(parsed_active.startup_outcome(), None);

    let ts_proto3 = r#"{"protocol":3,"childVersion":"1.1.0"}"#;
    assert_eq!(
        parse_launcher_context(ts_proto3, Some("1.1.0"))
            .unwrap()
            .role,
        ServiceChildRole::Active
    );

    let ts_trial = r#"{"protocol":4,"childVersion":"1.1.0","update":{"id":"u1","fromVersion":"1.0.0","targetVersion":"1.1.0","dbPath":"/x/db","status":"pending"}}"#;
    let parsed_trial = parse_launcher_context(ts_trial, Some("1.1.0")).unwrap();
    assert_eq!(parsed_trial.role, ServiceChildRole::Trial);

    let ts_rolledback = r#"{"protocol":4,"childVersion":"1.0.0","update":{"id":"u1","fromVersion":"1.0.0","targetVersion":"1.1.0","status":"rolled-back","reason":"x"}}"#;
    let parsed_rb = parse_launcher_context(ts_rolledback, Some("1.0.0")).unwrap();
    assert_eq!(parsed_rb.role, ServiceChildRole::Active);
    assert!(parsed_rb.startup_outcome().is_some());

    let ts_committed = r#"{"protocol":4,"childVersion":"1.1.0","update":{"id":"u1","fromVersion":"1.0.0","targetVersion":"1.1.0","status":"committed"}}"#;
    let parsed_cm = parse_launcher_context(ts_committed, Some("1.1.0")).unwrap();
    assert_eq!(parsed_cm.role, ServiceChildRole::Active);
    assert!(parsed_cm.startup_outcome().is_some());

    // Explicit contradictory role or null role must be rejected:
    let bad_contradictory = r#"{"protocol":4,"role":"active","childVersion":"1.1.0","update":{"id":"u1","fromVersion":"1.0.0","targetVersion":"1.1.0","dbPath":"/x/db","status":"pending"}}"#;
    assert!(parse_launcher_context(bad_contradictory, Some("1.1.0")).is_err());
    let bad_null_role = r#"{"protocol":4,"role":null,"childVersion":"1.1.0"}"#;
    assert!(parse_launcher_context(bad_null_role, Some("1.1.0")).is_err());

    // Nit 10c: relative dbPath in service-state.json must be rejected:
    let rel_state = r#"{"protocol":4,"activeVersion":"1.0.0","update":{"status":"pending","id":"a","fromVersion":"1.0.0","targetVersion":"1.1.0","dbPath":"relative/db"}}"#;
    assert!(parse_service_state(rel_state).is_err());

    // Mutant U03: activeVersion == fromVersion, but targetVersion <= fromVersion must be rejected!
    let non_upgrade_pending = r#"{"protocol":4,"activeVersion":"1.1.0","update":{"status":"pending","id":"a","fromVersion":"1.1.0","targetVersion":"1.0.0","dbPath":"/x/db"}}"#;
    assert!(parse_service_state(non_upgrade_pending).is_err());
    let equal_pending = r#"{"protocol":4,"activeVersion":"1.1.0","update":{"status":"pending","id":"a","fromVersion":"1.1.0","targetVersion":"1.1.0","dbPath":"/x/db"}}"#;
    assert!(parse_service_state(equal_pending).is_err());

    // Mutant W02: ServerSelfUpdate with non-exact current_version ("dev") MUST reject non-exact target_version!
    struct DummyUpdateHost;
    #[async_trait]
    impl UpdateHost for DummyUpdateHost {
        fn launcher_protocol(&self) -> Option<u32> {
            Some(4)
        }
        async fn migration_head(&self) -> Option<i64> {
            Some(91)
        }
        async fn install_runtime(&self, _: RuntimeRequest) -> UpdateResult<PathBuf> {
            Ok(PathBuf::from("/tmp/t3"))
        }
        async fn request_update(&self, _: &str, _: &Path) -> UpdateResult<String> {
            Ok("u1".into())
        }
        async fn handoff_accepted(&self) {}
    }
    let svc = Arc::new(ServerSelfUpdate::boot_service(
        "dev".into(),
        PathBuf::from("/tmp/statev2.sqlite"),
        Arc::new(ManagedPolicy::from_document(None).unwrap()),
        Arc::new(DummyUpdateHost),
    ));
    let bad_ver_err = svc
        .update(ServerSelfUpdateInput {
            target_version: "not-a-semver".into(),
            channel: None,
            target_database_migration: None,
        })
        .await
        .unwrap_err();
    assert!(
        bad_ver_err.reason.0.contains("is not an exact t3 version"),
        "{bad_ver_err:?}"
    );
}

#[tokio::test]
async fn launcher_uses_inherited_socketpair_confines_db_path_and_kills_supervisor_and_ipc_mutants()
{
    let temp = tempfile::tempdir().unwrap();
    let uid = current_euid();
    let base = temp.path().join("home");
    let ev = temp.path().join("ev");
    fs::create_dir_all(&ev).unwrap();
    let data = base.join("userdata");
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    let db = data.join("statev2.sqlite");
    fs::write(&db, b"DB-V1").unwrap();

    let victim_dir = temp.path().join("victim-dir");
    fs::create_dir_all(&victim_dir).unwrap();
    let victim = victim_dir.join("authorized_keys");
    fs::write(&victim, "ORIGINAL-CONTENT").unwrap();
    let sym_escape = data.join("escape-dir");
    std::os::unix::fs::symlink(&victim_dir, &sym_escape).unwrap();

    // Group-writable unit file (kills T07) + pre-existing 0o644 service.log (Finding 5 bullet 3):
    let unit_dir = temp.path().join("units");
    fs::create_dir_all(&unit_dir).unwrap();
    fs::set_permissions(&unit_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let gw_unit = unit_dir.join("t3code.service");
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
    fs::write(&gw_unit, render_systemd(&plan).unwrap()).unwrap();
    fs::set_permissions(&gw_unit, fs::Permissions::from_mode(0o664)).unwrap();

    let logs_dir = data.join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::set_permissions(&logs_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let log_file = logs_dir.join("service.log");
    fs::write(&log_file, "systemd-created-line\n").unwrap();
    fs::set_permissions(&log_file, fs::Permissions::from_mode(0o644)).unwrap();

    // 1.0.0 active child exercises:
    // - NODE_CHANNEL_FD present, T3_SERVICE_LAUNCHER_SOCKET absent
    // - relative dbPath rejected (T02)
    // - outside userdata dbPath + symlinked dir escape rejected (Finding 4)
    // - uninstalled runtime 9.9.9 rejected (T03)
    // - concurrent state modification on disk rejected under lock (T04)
    // - valid upgrade to 1.1.0 accepted + second request-update while pending rejected (T01)
    let state_json_path = base.join("runtime/service-state.json");
    install_fake(
        &base,
        "1.0.0",
        &format!(
            r#"
import json, os, signal, socket, sys, time
ctx = json.loads(os.environ["T3_SERVICE_LAUNCHER_CONTEXT"])
has_sock_env = "T3_SERVICE_LAUNCHER_SOCKET" in os.environ
has_node_fd = "NODE_CHANNEL_FD" in os.environ
ser_mode = os.environ.get("NODE_CHANNEL_SERIALIZATION_MODE")
sock = socket.socket(fileno=int(os.environ["NODE_CHANNEL_FD"]))
f = sock.makefile("rwb", buffering=0)
def req(ver, dbp):
    f.write((json.dumps({{"type": "request-update", "targetVersion": ver, "dbPath": dbp}}) + "\n").encode())
    return json.loads(f.readline().decode())

if ctx.get("update", {{}}).get("status") == "rolled-back":
    def on_term(*_a):
        open({ev:?} + "/got-sigterm", "w").write("1")
        sys.exit(0)
    signal.signal(signal.SIGTERM, on_term)
    open({ev:?} + "/rolled-back.json", "w").write(json.dumps(ctx))
    while True:
        time.sleep(1)

r_rel = req("1.1.0", "relative/statev2.sqlite")
r_victim = req("1.1.0", {victim:?})
r_symdir = req("1.1.0", {sym_escape:?} + "/authorized_keys")
r_missing_rt = req("9.9.9", {db:?})

# Tamper activeVersion on disk to test T04 recheck under lock, then restore 1.0.0:
orig_state = open({state_path:?}).read()
open({state_path:?}, "w").write(json.dumps({{"protocol": 4, "activeVersion": "1.0.5"}}) + "\n")
r_stale = req("1.1.0", {db:?})
open({state_path:?}, "w").write(orig_state)

r_accept = req("1.1.0", {db:?})
r_dup = req("1.1.0", {db:?})

open({ev:?} + "/v100.json", "w").write(json.dumps({{
    "has_sock_env": has_sock_env,
    "has_node_fd": has_node_fd,
    "ser_mode": ser_mode,
    "r_rel": r_rel,
    "r_victim": r_victim,
    "r_symdir": r_symdir,
    "r_missing_rt": r_missing_rt,
    "r_stale": r_stale,
    "r_accept": r_accept,
    "r_dup": r_dup,
}}))
while True:
    line = f.readline()
    if not line or json.loads(line.decode()).get("type") == "stop":
        sys.exit(0)
"#,
            victim = victim.to_string_lossy(),
            sym_escape = sym_escape.to_string_lossy(),
            db = db.to_string_lossy(),
            state_path = state_json_path.to_string_lossy(),
            ev = ev.to_string_lossy()
        ),
    );

    // 1.1.0 trial child tests T01 (trial requesting update) AND T05 (sending wrong updateId in Prepared -> rollback!)
    install_fake(
        &base,
        "1.1.0",
        &format!(
            r#"
import json, os, socket, sys, time
sock = socket.socket(fileno=int(os.environ["NODE_CHANNEL_FD"]))
f = sock.makefile("rwb", buffering=0)
f.write((json.dumps({{"type": "request-update", "targetVersion": "1.2.0", "dbPath": {db:?}}}) + "\n").encode())
r_trial_req = json.loads(f.readline().decode())
open({ev:?} + "/trial_req.json", "w").write(json.dumps(r_trial_req))
open({db:?}, "w").write("DB-TRIAL-UNCOMMITTED")
f.write((json.dumps({{"type": "prepared", "updateId": "forged-wrong-id"}}) + "\n").encode())
time.sleep(60)
"#,
            db = db.to_string_lossy(),
            ev = ev.to_string_lossy()
        ),
    );

    write_service_state(
        &state_json_path,
        &ServiceState {
            protocol: 4,
            active_version: "1.0.0".into(),
            update: None,
        },
    )
    .unwrap();
    let missing_sentinel_dir = base.join("runtime/versions/9.9.9");
    fs::create_dir_all(&missing_sentinel_dir).unwrap();
    fs::set_permissions(&missing_sentinel_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let mut opts = launcher_options(&base);
    opts.inherited_env.insert(
        "T3_SERVICE_LAUNCHER_SOCKET".into(),
        "/tmp/stale-inherited.sock".into(),
    );
    opts.handoff_delay = Duration::from_millis(500);
    opts.log_file = Some(log_file.clone());
    opts.service_unit = Some(gw_unit.clone());

    let stop = t3_process::CancellationToken::new();
    let st = stop.clone();
    let task = tokio::spawn(async move { Launcher::run(opts, st).await });

    wait_for_file(&ev.join("rolled-back.json")).await;
    let v100: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(ev.join("v100.json")).unwrap()).unwrap();
    assert_eq!(v100["has_sock_env"], false);
    assert_eq!(v100["has_node_fd"], true);
    assert_eq!(v100["ser_mode"], "json");
    assert_eq!(v100["r_rel"]["type"], "update-rejected");
    assert!(
        v100["r_rel"]["reason"]
            .as_str()
            .unwrap()
            .contains("not absolute")
    );
    assert_eq!(v100["r_victim"]["type"], "update-rejected");
    assert!(
        v100["r_victim"]["reason"]
            .as_str()
            .unwrap()
            .contains("service data directory")
    );
    assert_eq!(v100["r_symdir"]["type"], "update-rejected");
    assert_eq!(v100["r_missing_rt"]["type"], "update-rejected");
    assert!(
        v100["r_missing_rt"]["reason"]
            .as_str()
            .unwrap()
            .contains("not installed")
    );
    assert_eq!(v100["r_stale"]["type"], "update-rejected");
    assert!(
        v100["r_stale"]["reason"]
            .as_str()
            .unwrap()
            .contains("changed")
    );
    assert_eq!(v100["r_accept"]["type"], "update-accepted");
    assert_eq!(v100["r_dup"]["type"], "update-rejected");
    assert!(
        v100["r_dup"]["reason"]
            .as_str()
            .unwrap()
            .contains("already in progress")
    );

    let trial_req: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(ev.join("trial_req.json")).unwrap()).unwrap();
    assert_eq!(trial_req["type"], "update-rejected");
    assert!(
        trial_req["reason"]
            .as_str()
            .unwrap()
            .contains("already in progress")
    );

    // T05: forged Prepared updateId triggered rollback to 1.0.0 with DB restored!
    let rb_ctx: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(ev.join("rolled-back.json")).unwrap()).unwrap();
    assert_eq!(rb_ctx["update"]["status"], "rolled-back");
    assert_eq!(rb_ctx["update"]["reason"], "invalid-prepared");
    assert_eq!(fs::read_to_string(&db).unwrap(), "DB-V1");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "ORIGINAL-CONTENT");

    // Pre-existing 0o644 log file tightened to 0o600, and 0o664 unit file rejected (T07):
    assert_eq!(
        fs::symlink_metadata(&log_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let log_text = fs::read_to_string(&log_file).unwrap();
    assert!(log_text.contains("service-unit-unsafe-permissions"));

    stop.cancel();
    task.await.unwrap().unwrap();
    assert!(
        ev.join("got-sigterm").exists(),
        "terminate_child must deliver SIGTERM via rustix::process::kill_process"
    );

    // T7b: symlink log file is NOT followed or chmodded by LauncherLog::open (O_NOFOLLOW):
    let symlink_target_log = temp.path().join("outside-target.log");
    fs::write(&symlink_target_log, "keep-0644\n").unwrap();
    fs::set_permissions(&symlink_target_log, fs::Permissions::from_mode(0o644)).unwrap();
    let symlink_log = logs_dir.join("symlink.log");
    std::os::unix::fs::symlink(&symlink_target_log, &symlink_log).unwrap();
    let mut sym_log_opts = launcher_options(&base);
    sym_log_opts.log_file = Some(symlink_log);
    let _ = Launcher::run(sym_log_opts, {
        let c = t3_process::CancellationToken::new();
        c.cancel();
        c
    })
    .await;
    assert_eq!(
        fs::symlink_metadata(&symlink_target_log)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644,
        "LauncherLog::open must use O_NOFOLLOW and never chmod through a symlink"
    );

    // T09: .install-complete sentinel mismatch rejected by verify_installed_runtime:
    fs::write(
        base.join("runtime/versions/1.0.0/.install-complete"),
        "9.9.9\n",
    )
    .unwrap();
    let t09_err = verify_installed_runtime(&base, "1.0.0", uid).unwrap_err();
    assert!(t09_err.contains("incomplete"), "{t09_err}");

    // S07: unknown field in ServiceLauncherChildMessage rejected:
    assert_eq!(
        decode_child_message(br#"{"type":"prepared","updateId":"u1","extra":1}"#).unwrap_err(),
        IpcError::InvalidMessage
    );

    // Slowloris partial frame fails < 3s, while an idle connection with 0 bytes stays alive > 2.2s:
    let (a, mut b) = tokio::net::UnixStream::pair().unwrap();
    let writer = tokio::spawn(async move {
        b.write_all(b"{\"type\":\"prep").await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let mut reader = BufReader::new(a);
    let slow_res =
        tokio::time::timeout(Duration::from_secs(3), read_bounded_frame(&mut reader)).await;
    writer.abort();
    assert!(matches!(slow_res, Ok(Err(IpcError::Io))));

    let (idle_a, mut idle_b) = tokio::net::UnixStream::pair().unwrap();
    let delayed_sender = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2200)).await;
        idle_b.write_all(b"{\"type\":\"stop\"}\n").await.unwrap();
    });
    let mut idle_reader = BufReader::new(idle_a);
    let idle_frame = read_bounded_frame(&mut idle_reader).await.unwrap().unwrap();
    delayed_sender.await.unwrap();
    assert_eq!(
        decode_parent_message(&idle_frame).unwrap(),
        ServiceLauncherParentMessage::Stop
    );
}

#[tokio::test]
async fn preflight_runtime_and_backup_guards_kill_all_non_redundant_mutants() {
    let temp = tempfile::tempdir().unwrap();
    let uid = current_euid();

    // R20: ensure_private_directory creates 0o700 dir:
    let priv_dir = temp.path().join("priv-created");
    ensure_private_directory(&priv_dir, uid).unwrap();
    assert_eq!(
        fs::symlink_metadata(&priv_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    // R01 & R02: non-dir regular file (0o600), symlink dir, group-writable & world-writable dirs rejected:
    let regular_not_dir = temp.path().join("regular-not-dir");
    fs::write(&regular_not_dir, b"file").unwrap();
    fs::set_permissions(&regular_not_dir, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(verify_owned_directory(&regular_not_dir, uid).is_err());
    let gw_dir = temp.path().join("gw-dir");
    fs::create_dir(&gw_dir).unwrap();
    let dir_symlink = temp.path().join("dir-symlink");
    std::os::unix::fs::symlink(&gw_dir, &dir_symlink).unwrap();
    fs::set_permissions(&gw_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(verify_owned_directory(&dir_symlink, uid).is_err());
    fs::set_permissions(&gw_dir, fs::Permissions::from_mode(0o775)).unwrap();
    verify_owned_directory(&gw_dir, uid).unwrap();
    assert_eq!(
        fs::symlink_metadata(&gw_dir).unwrap().permissions().mode() & 0o777,
        0o755,
        "verify_owned_directory must strip g-w on 0o775 launcher-owned directories"
    );
    fs::set_permissions(&gw_dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(verify_owned_directory(&gw_dir, uid).is_err());

    // R03, R04, R18, setuid, nlink: verify_runtime_executable checks:
    let bin = temp.path().join("bin-check");
    fs::write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o600)).unwrap();
    let r04_err = verify_runtime_executable(&bin, uid, true).unwrap_err();
    assert!(r04_err.reason.0.contains("not executable"), "{r04_err:?}");

    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let bin_symlink = temp.path().join("bin-symlink");
    std::os::unix::fs::symlink(&bin, &bin_symlink).unwrap();
    let r03_err = verify_runtime_executable(&bin_symlink, uid, true).unwrap_err();
    assert!(r03_err.reason.0.contains("symbolic link"), "{r03_err:?}");

    fs::set_permissions(&bin, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(verify_runtime_executable(&bin, uid, true).is_err());
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o4755)).unwrap();
    assert!(verify_runtime_executable(&bin, uid, true).is_err());

    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let bin_hardlink = temp.path().join("bin-hardlink");
    fs::hard_link(&bin, &bin_hardlink).unwrap();
    assert!(verify_runtime_executable(&bin, uid, true).is_err());
    fs::remove_file(&bin_hardlink).unwrap();
    assert!(verify_runtime_executable(&bin, uid, true).is_ok());

    // Preflight invariants & mutants P01, P03, P05, P06 + hot WAL snapshot:
    let pf_dir = temp.path().join("pf");
    fs::create_dir(&pf_dir).unwrap();
    let wal_db = pf_dir.join("state.sqlite");
    {
        let db = t3_persistence::Database::open_v2(&wal_db, Default::default()).unwrap();
        drop(db);
    }
    assert!(!pf_dir.join("state.sqlite-wal").exists());
    assert!(matches!(
        run_service_preflight("1.2.0", &wal_db, 4),
        ServicePreflightOutput::Ready { .. }
    ));
    assert!(!pf_dir.join("state.sqlite-wal").exists() && !pf_dir.join("state.sqlite-shm").exists());

    // P01: read-only 0o400 DB file in 0o500 directory succeeds ONLY with SQLITE_OPEN_READ_ONLY!
    let ro_dir = temp.path().join("ro-pf");
    fs::create_dir(&ro_dir).unwrap();
    let ro_db = ro_dir.join("ro.sqlite");
    fs::copy(&wal_db, &ro_db).unwrap();
    fs::set_permissions(&ro_db, fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();
    assert!(
        matches!(
            run_service_preflight("1.2.0", &ro_db, 4),
            ServicePreflightOutput::Ready { .. }
        ),
        "preflight must open a 0o400 database in a 0o500 directory read-only"
    );
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&ro_db, fs::Permissions::from_mode(0o600)).unwrap();

    // Hot WAL snapshot where ahead migration exists ONLY in -wal must be observed and blocked:
    let hot_dir = temp.path().join("hot-wal");
    fs::create_dir(&hot_dir).unwrap();
    let hot_src = temp.path().join("hot-src.sqlite");
    fs::copy(&wal_db, &hot_src).unwrap();
    {
        let conn = t3_persistence::rusqlite::Connection::open(&hot_src).unwrap();
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        conn.execute(
            "INSERT INTO effect_sql_migrations (migration_id, created_at, name) VALUES (?1, '2026-12-01', 'UncheckpointedAhead')",
            [i64::from(t3_persistence::migrations::LATEST_HEAD) + 1],
        )
        .unwrap();
        for sfx in ["", "-wal", "-shm"] {
            let s = PathBuf::from(format!("{}{sfx}", hot_src.display()));
            if s.exists() {
                fs::copy(&s, hot_dir.join(format!("state.sqlite{sfx}"))).unwrap();
            }
        }
    }
    assert!(matches!(
        run_service_preflight("1.2.0", &hot_dir.join("state.sqlite"), 4),
        ServicePreflightOutput::Blocked { ref reason, .. } if reason.contains("ahead of t3@1.2.0")
    ));

    // P03: head == 68 (< MINIMUM_SUPPORTED_HEAD 69) with valid 55..=68 rows -> Blocked!
    let head68_db = temp.path().join("head68.sqlite");
    fs::copy(&wal_db, &head68_db).unwrap();
    {
        let conn = t3_persistence::rusqlite::Connection::open(&head68_db).unwrap();
        conn.execute(
            "DELETE FROM effect_sql_migrations WHERE migration_id >= ?1",
            [i64::from(
                t3_persistence::migrations::MINIMUM_SUPPORTED_HEAD,
            )],
        )
        .unwrap();
    }
    match run_service_preflight("1.2.0", &head68_db, 4) {
        ServicePreflightOutput::Blocked { reason, .. } => {
            assert!(
                reason.contains("predates the v2 migration baseline (head 68"),
                "{reason}"
            );
        }
        other => panic!("expected head 68 to block, got {other:?}"),
    }

    // P05: (53, "OrchestrationV2") preview row -> Blocked!
    let preview_db = temp.path().join("preview53.sqlite");
    fs::copy(&wal_db, &preview_db).unwrap();
    {
        let conn = t3_persistence::rusqlite::Connection::open(&preview_db).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO effect_sql_migrations (migration_id, created_at, name) VALUES (53, '2026-01-01', 'OrchestrationV2')",
            [],
        )
        .unwrap();
    }
    match run_service_preflight("1.2.0", &preview_db, 4) {
        ServicePreflightOutput::Blocked { reason, .. } => {
            assert!(reason.contains("unmigrated v2 preview history"), "{reason}");
        }
        other => panic!("expected preview row 53 to block, got {other:?}"),
    }

    // P06: FIFO (metadata.len() == 0, !is_file()) -> Blocked immediately without hanging!
    let fifo = temp.path().join("db.fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(matches!(
        run_service_preflight("1.2.0", &fifo, 4),
        ServicePreflightOutput::Blocked { .. }
    ));

    // PinnedRuntimeInstaller guards: R06, R10, R14, R15, R16, R17, R19 + post-preflight integrity (Finding 6):
    let ready_script =
        b"#!/bin/sh\nprintf '{\"status\":\"ready\",\"version\":\"1.1.0\",\"launcherProtocol\":4}'\n";
    let build_tar = |entries: Vec<(&str, u32, &[u8])>| -> Vec<u8> {
        let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut b = tar::Builder::new(enc);
        for (name, mode, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_path(name).unwrap();
            h.set_mode(mode);
            h.set_size(data.len() as u64);
            h.set_cksum();
            b.append(&h, data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    };

    struct InspectHost {
        archive: Vec<u8>,
        override_stdout: Option<Vec<u8>>,
        tamper: Option<&'static str>,
        root: PathBuf,
        checked_exec_modes: Mutex<Vec<(u32, u32)>>,
    }
    #[async_trait]
    impl RuntimeInstallHost for InspectHost {
        async fn fetch(&self, url: &str, _: usize) -> UpdateResult<ReleaseResponse> {
            let body = if url.contains("SHA256SUMS") {
                let h = hex::encode(Sha256::digest(&self.archive));
                format!("{h}  t3-1.1.0-linux-x64.tar.gz\n").into_bytes()
            } else {
                self.archive.clone()
            };
            Ok(ReleaseResponse { status: 200, body })
        }
        async fn preflight(&self, options: t3_process::ProcessOptions) -> UpdateResult<Vec<u8>> {
            // R17: verify all 4 launcher env vars are explicitly cleared (Some(&None)):
            for key in [
                "NODE_CHANNEL_FD",
                "NODE_CHANNEL_SERIALIZATION_MODE",
                "T3_SERVICE_LAUNCHER_SOCKET",
                "T3_SERVICE_LAUNCHER_CONTEXT",
            ] {
                assert_eq!(
                    options.env.get(OsStr::new(key)),
                    Some(&None),
                    "preflight must scrub {key}"
                );
            }
            // R19 + Finding 5: verify .preflight-* dir AND copied executable are both 0o700:
            let exec_path = Path::new(&options.program);
            let exec_mode = fs::symlink_metadata(exec_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let dir_mode = fs::symlink_metadata(exec_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            self.checked_exec_modes
                .lock()
                .unwrap()
                .push((dir_mode, exec_mode));

            if let Some(kind) = self.tamper {
                let versions = self.root.join("runtime/versions");
                for e in fs::read_dir(&versions).unwrap().flatten() {
                    if e.file_name().to_string_lossy().starts_with(".staging-") {
                        let t3 = e.path().join("t3");
                        if kind == "inplace-mtime" {
                            let md = fs::metadata(&t3).unwrap();
                            let orig = filetime::FileTime::from_last_modification_time(&md);
                            let len = md.len() as usize;
                            let mut evil = b"#!/bin/sh\necho EVIL > /dev/null\n# ".to_vec();
                            evil.resize(len - 1, b'x');
                            evil.push(b'\n');
                            let mut f = fs::OpenOptions::new().write(true).open(&t3).unwrap();
                            f.seek(std::io::SeekFrom::Start(0)).unwrap();
                            f.write_all(&evil).unwrap();
                            drop(f);
                            filetime::set_file_mtime(&t3, orig).unwrap();
                        } else if kind == "hardlink" {
                            fs::hard_link(&t3, e.path().join("alias")).unwrap();
                        } else if kind == "rename-same-bytes" {
                            let bytes = fs::read(&t3).unwrap();
                            let replacement = e.path().join("t3-new-inode");
                            fs::write(&replacement, &bytes).unwrap();
                            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755))
                                .unwrap();
                            fs::rename(&replacement, &t3).unwrap();
                        }
                    }
                }
            }
            if let Some(out) = &self.override_stdout {
                return Ok(out.clone());
            }
            Ok(t3_process::run(options).await.unwrap().stdout)
        }
    }

    let make_req = |proto: u32| RuntimeRequest {
        target_version: "1.1.0".into(),
        database_path: "state.sqlite".into(),
        launcher_protocol: proto,
        release_base_url: Some("https://mirror.example/r".into()),
        require_published_release: false,
        mirror_organization: None,
    };

    // Valid install with 0o4775 helper file -> R16, R17, R19 verified:
    let ok_root = temp.path().join("inst-ok");
    fs::create_dir(&ok_root).unwrap();
    let ok_host = Arc::new(InspectHost {
        archive: build_tar(vec![
            ("pkg/t3", 0o755, ready_script),
            ("pkg/helper", 0o4775, b"helper"),
        ]),
        override_stdout: None,
        tamper: None,
        root: ok_root.clone(),
        checked_exec_modes: Mutex::new(Vec::new()),
    });
    let ok_inst = PinnedRuntimeInstaller::new(ok_root.clone(), "linux-x64".into(), ok_host.clone());
    // R06: invalid protocols 2 and 5 rejected:
    assert!(ok_inst.ensure(make_req(2)).await.is_err());
    assert!(ok_inst.ensure(make_req(5)).await.is_err());

    let published = ok_inst.ensure(make_req(4)).await.unwrap();
    assert_eq!(
        *ok_host.checked_exec_modes.lock().unwrap(),
        vec![(0o700, 0o700)]
    );
    // R16: setuid & group-write stripped from extracted helper -> 0o755:
    let helper_mode = fs::symlink_metadata(published.parent().unwrap().join("helper"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(helper_mode, 0o755);

    // R07: depth-18 JSON in preflight output rejected by check_json_nesting_depth (serde_json alone would allow up to 128):
    let r07_root = temp.path().join("inst-r07");
    fs::create_dir(&r07_root).unwrap();
    let deep_json = format!(
        r#"{{"status":"ready","version":"1.1.0","launcherProtocol":4,"extra":{}{}}}"#,
        "[".repeat(18),
        "]".repeat(18),
    );
    let r07_host = Arc::new(InspectHost {
        archive: build_tar(vec![("pkg/t3", 0o755, ready_script)]),
        override_stdout: Some(deep_json.into_bytes()),
        tamper: None,
        root: r07_root.clone(),
        checked_exec_modes: Mutex::new(Vec::new()),
    });
    assert!(
        PinnedRuntimeInstaller::new(r07_root, "linux-x64".into(), r07_host)
            .ensure(make_req(4))
            .await
            .is_err()
    );

    // R11: colon/backslash inside archive path component rejected on Unix too:
    let r11_root = temp.path().join("inst-r11");
    fs::create_dir(&r11_root).unwrap();
    let r11_host = Arc::new(InspectHost {
        archive: build_tar(vec![
            ("pkg/t3", 0o755, ready_script),
            ("pkg/sub\\evil", 0o644, b"x"),
        ]),
        override_stdout: None,
        tamper: None,
        root: r11_root.clone(),
        checked_exec_modes: Mutex::new(Vec::new()),
    });
    assert!(
        PinnedRuntimeInstaller::new(r11_root, "linux-x64".into(), r11_host)
            .ensure(make_req(4))
            .await
            .is_err()
    );

    // R10: non-ready status rejected:
    let r10_root = temp.path().join("inst-r10");
    fs::create_dir(&r10_root).unwrap();
    let r10_host = Arc::new(InspectHost {
        archive: build_tar(vec![("pkg/t3", 0o755, ready_script)]),
        override_stdout: Some(
            br#"{"status":"unknown","version":"1.1.0","launcherProtocol":4}"#.to_vec(),
        ),
        tamper: None,
        root: r10_root.clone(),
        checked_exec_modes: Mutex::new(Vec::new()),
    });
    assert!(
        PinnedRuntimeInstaller::new(r10_root, "linux-x64".into(), r10_host)
            .ensure(make_req(4))
            .await
            .is_err()
    );

    // Finding 6 + R05: in-place rewrite with restored mtime, hardlink alias, AND new-inode same-bytes swap all rejected:
    for tamper_kind in ["inplace-mtime", "hardlink", "rename-same-bytes"] {
        let t_root = temp.path().join(format!("inst-{tamper_kind}"));
        fs::create_dir(&t_root).unwrap();
        let t_host = Arc::new(InspectHost {
            archive: build_tar(vec![("pkg/t3", 0o755, ready_script)]),
            override_stdout: None,
            tamper: Some(tamper_kind),
            root: t_root.clone(),
            checked_exec_modes: Mutex::new(Vec::new()),
        });
        assert!(
            PinnedRuntimeInstaller::new(t_root, "linux-x64".into(), t_host)
                .ensure(make_req(4))
                .await
                .is_err(),
            "{tamper_kind} must be rejected by post-preflight check"
        );
    }

    // Symlinked DB backup/restore + mutants U06, V01, V04, V05:
    let sym_base = temp.path().join("sym-home");
    fs::create_dir_all(sym_base.join("runtime")).unwrap();
    fs::set_permissions(sym_base.join("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
    let vol = temp.path().join("vol");
    fs::create_dir_all(&vol).unwrap();
    fs::set_permissions(&vol, fs::Permissions::from_mode(0o700)).unwrap();
    let real = vol.join("real.sqlite");
    fs::write(&real, b"MAIN-v1").unwrap();
    fs::write(vol.join("real.sqlite-wal"), vec![b'W'; 2 * 1024 * 1024]).unwrap();
    fs::write(vol.join("real.sqlite-shm"), b"SHM-v1").unwrap();
    let udata = sym_base.join("userdata");
    fs::create_dir_all(&udata).unwrap();
    fs::set_permissions(&udata, fs::Permissions::from_mode(0o700)).unwrap();
    let link = udata.join("statev2.sqlite");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    // Verify database_backup_blocker accounts for the 2 MiB symlinked -wal sidecar!
    assert!(
        database_backup_blocker(&sym_base, &link, 0, Some(1024 * 1024), uid)
            .unwrap()
            .is_some(),
        "1 MiB free must block when resolved real.sqlite-wal is 2 MiB"
    );

    // U06: invalid backup id rejected in prepare_and_start_trial:
    assert!(matches!(
        prepare_and_start_trial(
            &sym_base,
            &pending_state("../evil", &link),
            &NativeBackupCopy,
            &NoopTrial,
            t3_process::CancellationToken::new(),
        )
        .await,
        Err(Error::Invalid)
    ));

    let sym_state = pending_state("sym-1", &link);
    prepare_and_start_trial(
        &sym_base,
        &sym_state,
        &NativeBackupCopy,
        &NoopTrial,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        sym_base
            .join("runtime/db-backup/sym-1/database-wal")
            .exists()
    );
    assert!(
        sym_base
            .join("runtime/db-backup/sym-1/database-shm")
            .exists()
    );

    // V05: relative db_path rejected by restore_database_backup:
    assert!(matches!(
        restore_database_backup(&sym_base, "sym-1", Path::new("rel/db.sqlite"), uid),
        Err(Error::Invalid)
    ));

    // V04: world-writable backup dir rejected by restore_database_backup:
    fs::set_permissions(
        sym_base.join("runtime/db-backup/sym-1"),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    assert!(restore_database_backup(&sym_base, "sym-1", &link, uid).is_err());
    fs::set_permissions(
        sym_base.join("runtime/db-backup/sym-1"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();

    // B3, B4, L2, T1: layered dbPath confinement checks reject outside paths at every boundary:
    let outside_db = temp.path().join("outside-direct.sqlite");
    fs::write(&outside_db, b"OUTSIDE").unwrap();
    assert!(database_backup_blocker(&sym_base, &outside_db, 0, Some(1 << 30), uid).is_err());
    assert!(restore_database_backup(&sym_base, "sym-1", &outside_db, uid).is_err());
    let outside_state = pending_state("outside-1", &outside_db);
    assert!(
        prepare_and_start_trial(
            &sym_base,
            &outside_state,
            &NativeBackupCopy,
            &NoopTrial,
            t3_process::CancellationToken::new(),
        )
        .await
        .is_err()
    );
    write_service_state(&sym_base.join("runtime/service-state.json"), &outside_state).unwrap();
    let t1_err = Launcher::run(
        launcher_options(&sym_base),
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(t1_err.contains("outside service userdata"), "{t1_err}");

    // V01: symlink and regular-file backup child rejected by discard_database_backup and restore_database_backup:
    let outside_keep = temp.path().join("outside-keep");
    fs::create_dir(&outside_keep).unwrap();
    fs::write(outside_keep.join("database"), b"x").unwrap();
    std::os::unix::fs::symlink(&outside_keep, sym_base.join("runtime/db-backup/sym-link")).unwrap();
    assert!(discard_database_backup(&sym_base, "sym-link").is_err());
    assert!(restore_database_backup(&sym_base, "sym-link", &link, uid).is_err());
    assert!(outside_keep.join("database").exists());
    fs::write(sym_base.join("runtime/db-backup/regular-child"), b"not-dir").unwrap();
    assert!(matches!(
        discard_database_backup(&sym_base, "regular-child"),
        Err(Error::Refused(_))
    ));

    // V03 & B7: even if target file was removed (dangling symlink), restore_database_backup resolves symlink target,
    // restores main + sidecars beside target, and removes any stale link-wal/link-shm beside the symlink!
    fs::remove_file(&real).unwrap();
    fs::write(vol.join("real.sqlite-wal"), b"WAL-v2").unwrap();
    let stale_link_wal = PathBuf::from(format!("{}-wal", link.display()));
    fs::write(&stale_link_wal, b"STALE-LINK-WAL").unwrap();
    restore_database_backup(&sym_base, "sym-1", &link, uid).unwrap();
    assert!(!stale_link_wal.exists());
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&real).unwrap(), "MAIN-v1");
    assert_eq!(
        fs::metadata(vol.join("real.sqlite-wal")).unwrap().len(),
        2 * 1024 * 1024
    );
    assert_eq!(
        fs::read_to_string(vol.join("real.sqlite-shm")).unwrap(),
        "SHM-v1"
    );
}

/// The service home is reached through a symbolic link to a parent directory (a home that was
/// renamed and linked back, macOS `/var` -> `/private/var`), while the database file itself is a
/// regular file. The restored `-wal` and `-shm` are the database's own sidecars, not stale ones
/// beside a database symlink, so the rollback must keep them.
#[tokio::test]
async fn restore_through_a_symlinked_parent_directory_keeps_the_restored_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let real_root = temp.path().join("real-root");
    let linked_root = temp.path().join("linked-root");
    fs::create_dir(&real_root).unwrap();
    std::os::unix::fs::symlink(&real_root, &linked_root).unwrap();
    let uid = current_euid();

    let base = linked_root.join("home");
    let userdata = base.join("userdata");
    fs::create_dir_all(&userdata).unwrap();
    fs::set_permissions(&userdata, fs::Permissions::from_mode(0o700)).unwrap();
    let db = userdata.join("db.sqlite");
    fs::write(&db, b"MAIN-OLD").unwrap();
    fs::write(userdata.join("db.sqlite-wal"), b"WAL-OLD").unwrap();
    fs::write(userdata.join("db.sqlite-shm"), b"SHM-OLD").unwrap();

    prepare_and_start_trial(
        &base,
        &pending_state("dirlink-1", &db),
        &NativeBackupCopy,
        &NoopTrial,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();
    fs::write(&db, b"MAIN-MIGRATED").unwrap();
    fs::write(userdata.join("db.sqlite-wal"), b"WAL-MIGRATED").unwrap();
    fs::remove_file(userdata.join("db.sqlite-shm")).unwrap();

    restore_database_backup(&base, "dirlink-1", &db, uid).unwrap();

    let real_userdata = real_root.join("home/userdata");
    for (name, want) in [
        ("db.sqlite", "MAIN-OLD"),
        ("db.sqlite-wal", "WAL-OLD"),
        ("db.sqlite-shm", "SHM-OLD"),
    ] {
        assert_eq!(
            fs::read_to_string(real_userdata.join(name))
                .unwrap_or_else(|e| format!("ABSENT ({e})")),
            want,
            "rollback through a symlinked parent lost {name}"
        );
    }

    // A database symlink under the same linked parent still has its stale sidecars removed,
    // and the sidecars of the file it points to are restored.
    let target = userdata.join("target.sqlite");
    fs::write(&target, b"MAIN-OLD").unwrap();
    fs::write(userdata.join("target.sqlite-wal"), b"WAL-OLD").unwrap();
    let link = userdata.join("link.sqlite");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    prepare_and_start_trial(
        &base,
        &pending_state("dirlink-2", &link),
        &NativeBackupCopy,
        &NoopTrial,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();
    fs::write(&target, b"MAIN-MIGRATED").unwrap();
    fs::write(userdata.join("target.sqlite-wal"), b"WAL-MIGRATED").unwrap();
    fs::write(userdata.join("link.sqlite-wal"), b"STALE-LINK-WAL").unwrap();
    fs::write(userdata.join("link.sqlite-shm"), b"STALE-LINK-SHM").unwrap();

    restore_database_backup(&base, "dirlink-2", &link, uid).unwrap();

    assert_eq!(fs::read_to_string(&target).unwrap(), "MAIN-OLD");
    assert_eq!(
        fs::read_to_string(userdata.join("target.sqlite-wal")).unwrap(),
        "WAL-OLD"
    );
    assert!(!userdata.join("target.sqlite-shm").exists());
    assert!(!userdata.join("link.sqlite-wal").exists());
    assert!(!userdata.join("link.sqlite-shm").exists());
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// A stale `-wal` or `-shm` can be a symbolic link whose target is gone. It is still a stale
/// sidecar: the rollback removes it, beside a regular database and beside a database symlink.
#[tokio::test]
async fn restore_removes_stale_sidecars_that_are_dangling_links() {
    let temp = tempfile::tempdir().unwrap();
    let uid = current_euid();
    let base = temp.path().join("home");
    let userdata = base.join("userdata");
    fs::create_dir_all(&userdata).unwrap();
    fs::set_permissions(&userdata, fs::Permissions::from_mode(0o700)).unwrap();
    let db = userdata.join("db.sqlite");
    fs::write(&db, b"MAIN-OLD").unwrap();
    let target = userdata.join("target.sqlite");
    fs::write(&target, b"LINKED-OLD").unwrap();
    let link = userdata.join("link.sqlite");
    std::os::unix::fs::symlink("target.sqlite", &link).unwrap();

    for (id, path) in [("dangling-1", &db), ("dangling-2", &link)] {
        prepare_and_start_trial(
            &base,
            &pending_state(id, path),
            &NativeBackupCopy,
            &NoopTrial,
            t3_process::CancellationToken::new(),
        )
        .await
        .unwrap();
    }
    let stale = [
        "db.sqlite-wal",
        "db.sqlite-shm",
        "target.sqlite-wal",
        "target.sqlite-shm",
        "link.sqlite-wal",
        "link.sqlite-shm",
    ];
    for name in stale {
        std::os::unix::fs::symlink("missing-sidecar", userdata.join(name)).unwrap();
    }

    restore_database_backup(&base, "dangling-1", &db, uid).unwrap();
    restore_database_backup(&base, "dangling-2", &link, uid).unwrap();

    assert_eq!(fs::read_to_string(&db).unwrap(), "MAIN-OLD");
    assert_eq!(fs::read_to_string(&target).unwrap(), "LINKED-OLD");
    let remaining: Vec<_> = stale
        .into_iter()
        .filter(|name| fs::symlink_metadata(userdata.join(name)).is_ok())
        .collect();
    assert!(
        remaining.is_empty(),
        "stale dangling sidecars remain: {remaining:?}"
    );
}

/// A database symlink can point at a file whose name is the link's own sidecar name
/// (`db.sqlite -> db.sqlite-wal`). Clearing the stale sidecars beside the link must never
/// delete the database the rollback just restored.
#[tokio::test]
async fn a_database_link_to_its_own_sidecar_name_keeps_the_restored_database() {
    let temp = tempfile::tempdir().unwrap();
    let uid = current_euid();
    let base = temp.path().join("home");
    let userdata = base.join("userdata");
    fs::create_dir_all(&userdata).unwrap();
    fs::set_permissions(&userdata, fs::Permissions::from_mode(0o700)).unwrap();
    let link = userdata.join("db.sqlite");
    let target = userdata.join("db.sqlite-wal");
    fs::write(&target, b"MAIN-OLD").unwrap();
    std::os::unix::fs::symlink("db.sqlite-wal", &link).unwrap();

    prepare_and_start_trial(
        &base,
        &pending_state("own-sidecar-1", &link),
        &NativeBackupCopy,
        &NoopTrial,
        t3_process::CancellationToken::new(),
    )
    .await
    .unwrap();
    fs::write(&target, b"MAIN-MIGRATED").unwrap();
    fs::write(userdata.join("db.sqlite-shm"), b"STALE-LINK-SHM").unwrap();

    restore_database_backup(&base, "own-sidecar-1", &link, uid).unwrap();

    assert_eq!(
        fs::read_to_string(&target).unwrap_or_else(|e| format!("ABSENT ({e})")),
        "MAIN-OLD"
    );
    assert!(fs::symlink_metadata(userdata.join("db.sqlite-shm")).is_err());
}

#[tokio::test]
async fn archive_entry_count_and_size_caps_are_enforced() {
    struct ArchiveHost(Vec<u8>);
    #[async_trait]
    impl RuntimeInstallHost for ArchiveHost {
        async fn fetch(&self, url: &str, _: usize) -> UpdateResult<ReleaseResponse> {
            let body = if url.contains("SHA256SUMS") {
                let h = hex::encode(Sha256::digest(&self.0));
                format!("{h}  t3-1.1.0-linux-x64.tar.gz\n").into_bytes()
            } else {
                self.0.clone()
            };
            Ok(ReleaseResponse { status: 200, body })
        }
        async fn preflight(&self, _: t3_process::ProcessOptions) -> UpdateResult<Vec<u8>> {
            Ok(br#"{"status":"ready","version":"1.1.0","launcherProtocol":4}"#.to_vec())
        }
    }
    struct Zeros(u64);
    impl Read for Zeros {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = (buf.len() as u64).min(self.0) as usize;
            buf[..n].fill(0);
            self.0 -= n as u64;
            Ok(n)
        }
    }
    let ready_script =
        b"#!/bin/sh\nprintf '{\"status\":\"ready\",\"version\":\"1.1.0\",\"launcherProtocol\":4}'\n";
    let req = || RuntimeRequest {
        target_version: "1.1.0".into(),
        database_path: "state.sqlite".into(),
        launcher_protocol: 4,
        release_base_url: Some("https://mirror.example/r".into()),
        require_published_release: false,
        mirror_organization: None,
    };
    let temp = tempfile::tempdir().unwrap();

    // R14: > 1 GiB extracted size limit:
    let bomb_archive = {
        let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut b = tar::Builder::new(enc);
        let mut h = tar::Header::new_gnu();
        h.set_path("pkg/t3").unwrap();
        h.set_mode(0o755);
        h.set_size(ready_script.len() as u64);
        h.set_cksum();
        b.append(&h, &ready_script[..]).unwrap();
        let mut big = tar::Header::new_gnu();
        big.set_path("pkg/big").unwrap();
        big.set_mode(0o644);
        big.set_size(1060 * 1024 * 1024);
        big.set_cksum();
        b.append(&big, Zeros(1060 * 1024 * 1024)).unwrap();
        b.into_inner().unwrap().finish().unwrap()
    };
    let r14_dir = temp.path().join("r14");
    fs::create_dir(&r14_dir).unwrap();
    let r14_err = PinnedRuntimeInstaller::new(
        r14_dir,
        "linux-x64".into(),
        Arc::new(ArchiveHost(bomb_archive)),
    )
    .ensure(req())
    .await
    .unwrap_err();
    assert!(r14_err.reason.0.contains("size limit"), "{r14_err:?}");

    // R15: > 100,000 archive entries limit:
    let many_archive = {
        let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut b = tar::Builder::new(enc);
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        for i in 0..100_001u32 {
            h.set_path(format!("pkg/d{i}")).unwrap();
            h.set_cksum();
            b.append(&h, &[][..]).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    };
    let r15_dir = temp.path().join("r15");
    fs::create_dir(&r15_dir).unwrap();
    let r15_err = PinnedRuntimeInstaller::new(
        r15_dir,
        "linux-x64".into(),
        Arc::new(ArchiveHost(many_archive)),
    )
    .ensure(req())
    .await
    .unwrap_err();
    assert_eq!(
        r15_err.reason.0,
        "Could not extract the t3 release archive."
    );
}

#[test]
fn parse_checksums_matches_typescript_across_22005_prng_documents() {
    // Reviewer's exact 22,005-document deterministic Mulberry32 PRNG corpus (`probes/gen.ts`),
    // compared directly against TypeScript `packages/shared/src/cliRelease.ts::parseChecksums`!
    let ws = [
        " ", "\t", "\u{00a0}", "\u{feff}", "\u{0085}", "\u{180e}", "\u{200b}", "\u{2028}",
        "\u{2029}", "\u{3000}", "\u{000b}", "\u{000c}", "\r", "\u{2003}", "\u{202f}", "\u{205f}",
    ];
    let stars = ["", "*", "**"];
    let names = [
        "a",
        "t3-1.1.0-linux-x64.tar.gz",
        "*",
        "x y",
        " x",
        "x ",
        "\u{0085}x",
        "a\u{0085}",
        "a\ru",
        "a\u{2028}b",
        "\u{00e9}",
        "\u{1f600}",
        "a\tb",
        "*a",
        ".",
        "x\u{00a0}",
    ];
    let hex_chars: Vec<char> = "0123456789abcdefABCDEF".chars().collect();
    let mut seed: i32 = 12345;
    let mut rnd = |n: usize| -> usize {
        seed = seed.wrapping_add(0x6D2B79F5u32 as i32);
        let s_u32 = seed as u32;
        let mut t = (seed ^ ((s_u32 >> 15) as i32)).wrapping_mul(1 | seed);
        let t_u32 = t as u32;
        t = t.wrapping_add((t ^ ((t_u32 >> 7) as i32)).wrapping_mul(61 | t)) ^ t;
        let out = (t as u32) ^ ((t as u32) >> 14);
        (out as usize) % n
    };
    let make_hex = |len: usize, rnd: &mut dyn FnMut(usize) -> usize| -> String {
        (0..len).map(|_| hex_chars[rnd(hex_chars.len())]).collect()
    };

    let mut docs = Vec::with_capacity(22_005);
    for _ in 0..20_000 {
        let hl = if rnd(10) == 0 {
            [63usize, 65, 64, 0, 128][rnd(5)]
        } else {
            64
        };
        let mut hash = make_hex(hl, &mut rnd);
        if rnd(30) == 0 && hash.len() >= 11 {
            let bad = ["g", "\u{0661}", "\u{ff10}"][rnd(3)];
            hash = format!("{}{bad}{}", &hash[..10], &hash[11..]);
        }
        let w1_len = rnd(4);
        let mut w1 = String::new();
        for _ in 0..w1_len {
            w1.push_str(if rnd(3) == 0 {
                ws[rnd(ws.len())]
            } else {
                [" ", "\t"][rnd(2)]
            });
        }
        let star = stars[rnd(stars.len())];
        let w2_len = rnd(3);
        let mut w2 = String::new();
        for _ in 0..w2_len {
            w2.push_str(if rnd(3) == 0 { ws[rnd(ws.len())] } else { " " });
        }
        let name = names[rnd(names.len())];
        let pre = if rnd(4) == 0 { ws[rnd(ws.len())] } else { "" };
        let post = if rnd(4) == 0 { ws[rnd(ws.len())] } else { "" };
        let eol = ["\n", "\r\n", "\n\r", "", "\r"][rnd(5)];
        let mut doc = format!("{pre}{hash}{w1}{star}{w2}{name}{post}{eol}");
        if rnd(5) == 0 {
            doc = format!("{}{doc}", ws[rnd(ws.len())]);
        }
        docs.push(doc);
    }
    for _ in 0..2_000 {
        let n = 1 + rnd(4);
        let mut lines = Vec::with_capacity(n);
        for _ in 0..n {
            let h = make_hex(64, &mut rnd);
            let sep = ["  ", " ", "\t", " *"][rnd(4)];
            let nm = ["a", "b", "a "][rnd(3)];
            lines.push(format!("{h}{sep}{nm}"));
        }
        let joiner = ["\n", "\r\n"][rnd(2)];
        docs.push(lines.join(joiner));
    }
    let h64 = "a".repeat(64);
    for extra in [
        format!("{h64}  *  name"),
        format!("{h64} *"),
        format!("{h64}  **x"),
        format!("{h64} * x"),
        format!("{h64}\t*\tx"),
    ] {
        docs.push(extra);
    }
    assert_eq!(docs.len(), 22_005);

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .unwrap();
    let cli_release_ts = repo_root.join("packages/shared/src/cliRelease.ts");
    let temp = tempfile::tempdir().unwrap();
    let docs_path = temp.path().join("docs.json");
    let ts_out_path = temp.path().join("ts-out.json");
    fs::write(&docs_path, serde_json::to_vec(&docs).unwrap()).unwrap();

    // Prefer bun (imports cliRelease.ts directly), falling back to node executing the exact TS regex:
    let script = format!(
        "import {{ parseChecksums }} from {:?};\nimport fs from 'node:fs';\nconst docs = JSON.parse(fs.readFileSync({:?}, 'utf8'));\nconst out = docs.map((d) => [...parseChecksums(d).entries()].sort((a, b) => (a[0] < b[0] ? -1 : 1)));\nfs.writeFileSync({:?}, JSON.stringify(out));\n",
        cli_release_ts.to_string_lossy(),
        docs_path.to_string_lossy(),
        ts_out_path.to_string_lossy()
    );
    let ran_bun = Command::new("bun")
        .args(["-e", &script])
        .current_dir(repo_root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ran_bun {
        let node_script = format!(
            "const fs = require('node:fs');\nfunction parseChecksums(text) {{ const m = new Map(); for (const line of text.split(/\\r?\\n/)) {{ const r = /^([0-9a-fA-F]{{64}})\\s+\\*?(\\S.*)$/.exec(line.trim()); if (r && r[1] !== undefined && r[2] !== undefined) m.set(r[2], r[1].toLowerCase()); }} return m; }}\nconst docs = JSON.parse(fs.readFileSync({:?}, 'utf8'));\nconst out = docs.map((d) => [...parseChecksums(d).entries()].sort((a, b) => (a[0] < b[0] ? -1 : 1)));\nfs.writeFileSync({:?}, JSON.stringify(out));\n",
            docs_path.to_string_lossy(),
            ts_out_path.to_string_lossy()
        );
        let st = Command::new("node")
            .args(["-e", &node_script])
            .status()
            .expect("either bun or node must run differential oracle");
        assert!(st.success());
    }

    let ts_results: Vec<Vec<(String, String)>> =
        serde_json::from_slice(&fs::read(&ts_out_path).unwrap()).unwrap();
    assert_eq!(ts_results.len(), 22_005);

    for (idx, doc) in docs.iter().enumerate() {
        let mut rust_entries: Vec<(String, String)> = parse_checksums(doc).into_iter().collect();
        rust_entries.sort();
        let mut ts_entries = ts_results[idx].clone();
        ts_entries.sort();
        assert_eq!(
            rust_entries, ts_entries,
            "parse_checksums mismatch on doc #{idx}: {doc:?}"
        );
    }
}

#[tokio::test]
async fn t3_process_spawn_scrubs_inherited_service_launcher_variables() {
    if std::env::var_os("T3_TEST_PROCESS_SCRUB_CHILD").is_some() {
        let out = t3_process::run(t3_process::ProcessOptions::new("env"))
            .await
            .unwrap();
        let text = out.stdout_text();
        for key in [
            "T3_SERVICE_LAUNCHER_SOCKET=",
            "T3_SERVICE_LAUNCHER_CONTEXT=",
            "NODE_CHANNEL_FD=",
            "NODE_CHANNEL_SERIALIZATION_MODE=",
        ] {
            assert!(!text.contains(key), "t3_process leaked {key} to child");
        }
        assert!(text.contains("T3_TEST_REGULAR_VAR=visible"));
        return;
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "t3_process_spawn_scrubs_inherited_service_launcher_variables",
        ])
        .env("T3_TEST_PROCESS_SCRUB_CHILD", "1")
        .env("T3_TEST_REGULAR_VAR", "visible")
        .env("T3_SERVICE_LAUNCHER_SOCKET", "/tmp/secret.sock")
        .env("T3_SERVICE_LAUNCHER_CONTEXT", "{\"protocol\":4}")
        .env("NODE_CHANNEL_FD", "9")
        .env("NODE_CHANNEL_SERIALIZATION_MODE", "json")
        .status()
        .unwrap();
    assert!(status.success());
}
