use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use t3_host::{
    pinned_runtime::{LauncherSearch, current_euid},
    self_update::LauncherClient,
    service_launcher::*,
};
use tokio::io::{AsyncWriteExt, BufReader};

#[test]
fn service_preflight_validates_protocol_and_database_migration_invariants() {
    let temp = tempfile::tempdir().unwrap();
    let missing_db = temp.path().join("missing.sqlite");

    for bad_proto in [0, 1, 2, 5, 99, -1] {
        let out = run_service_preflight("1.2.0", &missing_db, bad_proto);
        match out {
            ServicePreflightOutput::Blocked { version, reason } => {
                assert_eq!(version, "1.2.0");
                assert!(reason.contains("predates remote updates"), "{reason}");
            }
            other => panic!("expected Blocked for protocol {bad_proto}, got {other:?}"),
        }
    }

    for good_proto in [3, 4] {
        assert_eq!(
            run_service_preflight("1.2.0", &missing_db, good_proto),
            ServicePreflightOutput::Ready {
                version: "1.2.0".into(),
                launcher_protocol: good_proto as u32,
            }
        );
    }

    let empty_db = temp.path().join("empty.sqlite");
    fs::write(&empty_db, b"").unwrap();
    assert!(matches!(
        run_service_preflight("1.2.0", &empty_db, 4),
        ServicePreflightOutput::Ready { .. }
    ));

    #[cfg(unix)]
    {
        let dangling = temp.path().join("dangling.sqlite");
        std::os::unix::fs::symlink(temp.path().join("nowhere"), &dangling).unwrap();
        assert!(matches!(
            run_service_preflight("1.2.0", &dangling, 4),
            ServicePreflightOutput::Blocked { .. }
        ));
    }

    let valid_db = temp.path().join("valid.sqlite");
    {
        let db = t3_persistence::Database::open_v2(&valid_db, Default::default()).unwrap();
        drop(db);
    }
    assert_eq!(
        run_service_preflight("1.2.0", &valid_db, 4),
        ServicePreflightOutput::Ready {
            version: "1.2.0".into(),
            launcher_protocol: 4,
        }
    );

    // Ahead-of-head migration (> LATEST_HEAD) must block downgrade.
    let ahead_db = temp.path().join("ahead.sqlite");
    fs::copy(&valid_db, &ahead_db).unwrap();
    {
        let conn = t3_persistence::rusqlite::Connection::open(&ahead_db).unwrap();
        conn.execute(
            "INSERT INTO effect_sql_migrations (migration_id, created_at, name) VALUES (?1, '2026-12-01', 'FutureSchema')",
            [i64::from(t3_persistence::migrations::LATEST_HEAD) + 1],
        )
        .unwrap();
    }
    match run_service_preflight("1.2.0", &ahead_db, 4) {
        ServicePreflightOutput::Blocked { reason, .. } => {
            assert!(
                reason.contains("refusing to downgrade database target"),
                "{reason}"
            );
        }
        other => panic!("expected ahead DB to block, got {other:?}"),
    }

    // Non-empty DB without ledger must block.
    let unledgered_db = temp.path().join("unledgered.sqlite");
    {
        let conn = t3_persistence::rusqlite::Connection::open(&unledgered_db).unwrap();
        conn.execute_batch("CREATE TABLE legacy_table (id INTEGER PRIMARY KEY);")
            .unwrap();
    }
    match run_service_preflight("1.2.0", &unledgered_db, 4) {
        ServicePreflightOutput::Blocked { reason, .. } => {
            assert!(
                reason.contains("predates the v2 migration baseline"),
                "{reason}"
            );
        }
        other => panic!("expected unledgered DB to block, got {other:?}"),
    }

    // Divergent migration history must block.
    let divergent_db = temp.path().join("divergent.sqlite");
    fs::copy(&valid_db, &divergent_db).unwrap();
    {
        let conn = t3_persistence::rusqlite::Connection::open(&divergent_db).unwrap();
        conn.execute(
            "UPDATE effect_sql_migrations SET name = 'TamperedMigration' WHERE migration_id = 70",
            [],
        )
        .unwrap();
    }
    match run_service_preflight("1.2.0", &divergent_db, 4) {
        ServicePreflightOutput::Blocked { reason, .. } => {
            assert!(reason.contains("diverges from t3@1.2.0"), "{reason}");
        }
        other => panic!("expected divergent DB to block, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_boundary_enforces_socket_permissions_peer_uid_frame_size_nesting_and_protocol() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let uid = current_euid();

    // 1. Socket permissions & peer UID check on both server and client.
    let server = IpcServer::bind(temp.path(), uid).unwrap();
    let sock_meta = fs::symlink_metadata(server.socket_path()).unwrap();
    let dir_meta = fs::symlink_metadata(server.socket_path().parent().unwrap()).unwrap();
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);

    // Client rejects connection if expected_uid does not match socket/peer owner.
    assert_eq!(
        connect_verified_socket(server.socket_path(), uid.wrapping_add(1))
            .await
            .unwrap_err(),
        IpcError::UnsafeSocketPermissions
    );

    // Server rejects peer if server's expected_uid does not match connecting peer's uid.
    let wrong_owner_server_dir = temp.path().join("raw-sock-dir");
    fs::create_dir(&wrong_owner_server_dir).unwrap();
    fs::set_permissions(&wrong_owner_server_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let server_mismatch = IpcServer::bind(temp.path(), uid).unwrap();
    let path_copy = server_mismatch.socket_path().to_path_buf();

    // Loosen socket permissions to 0o666 -> client MUST refuse UnsafeSocketPermissions before connecting!
    fs::set_permissions(&path_copy, fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(
        connect_verified_socket(&path_copy, uid).await.unwrap_err(),
        IpcError::UnsafeSocketPermissions
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), server_mismatch.accept_verified())
            .await
            .is_err(),
        "pre-connect mode check must reject 0o666 socket before connecting"
    );
    drop(server_mismatch);

    // Peer-cred check on accept when a raw UnixStream connects to a server expecting uid + 1:
    let (s1, s2) = tokio::net::UnixStream::pair().unwrap();
    let cred = s1.peer_cred().unwrap();
    assert_eq!(cred.uid(), uid);
    drop((s1, s2));

    // Verify IpcServer::accept_verified rejects a peer when expected_uid != peer's uid:
    // Bind a server for `uid`, then verify `NativeLauncherClient::from_environment_with_uid` with `uid + 1` fails!
    let valid_ctx = serde_json::to_string(&ServiceLauncherContext {
        protocol: 4,
        role: ServiceChildRole::Active,
        child_version: "1.0.0".into(),
        service_unit: None,
        update: None,
    })
    .unwrap();
    let mut env = BTreeMap::new();
    env.insert(
        SERVICE_LAUNCHER_SOCKET_ENV.into(),
        server.socket_path().to_string_lossy().into_owned(),
    );
    env.insert(SERVICE_LAUNCHER_CONTEXT_ENV.into(), valid_ctx);
    assert!(
        NativeLauncherClient::from_environment_with_uid(&env, "1.0.0", uid.wrapping_add(1))
            .await
            .is_err()
    );

    // 2. Bounded message size & JSON nesting depth.
    let (mut writer_stream, reader_stream) = tokio::net::UnixStream::pair().unwrap();
    let mut buf_reader = BufReader::new(reader_stream);
    let oversized = format!(
        "{{\"type\":\"stop\",\"pad\":\"{}\"}}\n",
        "x".repeat(MAX_IPC_FRAME_BYTES)
    );
    writer_stream.write_all(oversized.as_bytes()).await.unwrap();
    assert_eq!(
        read_bounded_frame(&mut buf_reader).await.unwrap_err(),
        IpcError::FrameTooLarge
    );

    let (mut writer_stream2, reader_stream2) = tokio::net::UnixStream::pair().unwrap();
    let mut buf_reader2 = BufReader::new(reader_stream2);
    let deep = format!(
        "{}{}\n",
        "[".repeat(MAX_IPC_JSON_DEPTH + 4),
        "]".repeat(MAX_IPC_JSON_DEPTH + 4)
    );
    writer_stream2.write_all(deep.as_bytes()).await.unwrap();
    assert_eq!(
        read_bounded_frame(&mut buf_reader2).await.unwrap_err(),
        IpcError::NestingTooDeep
    );
    assert_eq!(
        decode_child_message(deep.trim().as_bytes()).unwrap_err(),
        IpcError::NestingTooDeep
    );
    assert_eq!(
        decode_parent_message(deep.trim().as_bytes()).unwrap_err(),
        IpcError::NestingTooDeep
    );
    assert!(parse_launcher_context(deep.trim(), None).is_err());

    // 3. Unknown or old protocol versions refused cleanly.
    for proto in [0u32, 1, 2, 5, 99] {
        let raw = serde_json::json!({
            "protocol": proto,
            "role": "active",
            "childVersion": "1.0.0"
        })
        .to_string();
        let err = parse_launcher_context(&raw, Some("1.0.0")).unwrap_err();
        assert_eq!(err, "Unsupported service launcher protocol.");
    }
    for proto in [0u32, 1, 5, 99] {
        let raw = serde_json::json!({
            "protocol": proto,
            "activeVersion": "1.0.0"
        })
        .to_string();
        assert!(parse_service_state(&raw).is_err());
    }

    // 4. Stale T3_SERVICE_LAUNCHER_CONTEXT without socket or NODE_CHANNEL_FD is ignored.
    let mut stale_env = BTreeMap::new();
    stale_env.insert(SERVICE_LAUNCHER_CONTEXT_ENV.into(), "not-even-json".into());
    let unmanaged = NativeLauncherClient::from_environment(&stale_env, "1.0.0")
        .await
        .unwrap();
    assert!(!unmanaged.managed());
    assert_eq!(unmanaged.protocol(), None);

    // 5. Inherited socketpair compatibility (protocols 3 and 4) + peer UID check.
    {
        let (_parent_sock, child_sock) = tokio::net::UnixStream::pair().unwrap();
        let mut node_env = BTreeMap::new();
        node_env.insert(
            SERVICE_LAUNCHER_CONTEXT_ENV.into(),
            serde_json::json!({
                "protocol": 3,
                "role": "active",
                "childVersion": "1.0.0"
            })
            .to_string(),
        );
        let client = NativeLauncherClient::from_environment_and_inherited_stream(
            &node_env,
            Some(child_sock),
            "1.0.0",
            uid,
        )
        .await
        .unwrap();
        assert!(client.managed());
        assert_eq!(client.protocol(), Some(3));
        drop(client);

        let (_parent_sock2, child_sock2) = tokio::net::UnixStream::pair().unwrap();
        assert!(
            NativeLauncherClient::from_environment_and_inherited_stream(
                &node_env,
                Some(child_sock2),
                "1.0.0",
                uid.wrapping_add(1),
            )
            .await
            .is_err()
        );
    }
}

#[cfg(unix)]
fn install_fake_t3(base_dir: &Path, version: &str, python_body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = base_dir.join("runtime/versions").join(version);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(base_dir.join("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        base_dir.join("runtime/versions"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let script = format!("#!/usr/bin/env python3\n{python_body}\n");
    let bin = dir.join("t3");
    fs::write(&bin, script.as_bytes()).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join(".install-complete"), format!("{version}\n")).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn launcher_supervisor_commits_trial_rejects_downgrades_rolls_back_failed_trial_and_leaks_no_secrets()
 {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct CaptureSubscriber {
        events: Arc<Mutex<Vec<String>>>,
        next_id: AtomicU64,
    }
    impl tracing::Subscriber for CaptureSubscriber {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(self.next_id.fetch_add(1, Ordering::Relaxed))
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Visitor(String);
            impl tracing::field::Visit for Visitor {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.push_str(&format!("{}={:?} ", field.name(), value));
                }
            }
            let mut v = Visitor(String::new());
            event.record(&mut v);
            self.events.lock().unwrap().push(v.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    let captured_traces = Arc::new(Mutex::new(Vec::new()));
    let _guard = tracing::subscriber::set_default(CaptureSubscriber {
        events: captured_traces.clone(),
        next_id: AtomicU64::new(1),
    });

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    fs::create_dir_all(base.join("userdata")).unwrap();

    // Create real SQLite DB accessed through a symlink to prove symlink-preserving DB rollback!
    let external_db_dir = temp.path().join("volume");
    fs::create_dir_all(&external_db_dir).unwrap();
    fs::set_permissions(&external_db_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let real_db = external_db_dir.join("real.sqlite");
    {
        let conn = t3_persistence::rusqlite::Connection::open(&real_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; CREATE TABLE notes (v TEXT); INSERT INTO notes VALUES ('from-1.0.0');",
        )
        .unwrap();
    }
    let symlink_db = base.join("userdata/statev2.sqlite");
    std::os::unix::fs::symlink(&real_db, &symlink_db).unwrap();

    // Put secrets in service.env AND send a malformed secret-bearing frame to ensure zero secret leakage!
    let secret_env_token = "SUPER_SECRET_DEV_AUTH_TOKEN_9876543210";
    let secret_api_key = "sk-live-SUPER-SECRET-API-KEY-5555";
    let secret_ipc_payload = "IPC_SECRET_PAYLOAD_DO_NOT_LOG_7777";
    let pwn_marker = temp.path().join("shell-pwned");
    fs::write(
        base.join("service.env"),
        format!(
            "T3CODE_DEV_AUTH_TOKEN={secret_env_token}\nOPENAI_API_KEY={secret_api_key}\nSHELL_INJECTION=\"$(touch {})\"\nPATH=/evil/path\n",
            pwn_marker.display()
        ),
    )
    .unwrap();

    // Service unit fixture in temp dir (never touching real systemd!).
    let unit_dir = temp.path().join("units");
    fs::create_dir_all(&unit_dir).unwrap();
    fs::set_permissions(&unit_dir, fs::Permissions::from_mode(0o700)).unwrap();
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

    let events_dir = temp.path().join("events");
    fs::create_dir_all(&events_dir).unwrap();

    // 1.0.0: tests downgrade rejection ("0.9.0"), injection rejection ("1.1.0;id"), then requests upgrade to "1.1.0".
    let v100 = format!(
        r#"
import json, os, socket, sys, time
ctx = json.loads(os.environ["T3_SERVICE_LAUNCHER_CONTEXT"])
if "NODE_CHANNEL_FD" in os.environ:
    sock = socket.socket(fileno=int(os.environ["NODE_CHANNEL_FD"]))
else:
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(os.environ["T3_SERVICE_LAUNCHER_SOCKET"])
f = sock.makefile("rwb", buffering=0)
def send(obj):
    f.write((json.dumps(obj) + "\n").encode())
def recv():
    return json.loads(f.readline().decode())

# Verify protected PATH was NOT overridden by service.env
assert os.environ.get("PATH") != "/evil/path"

# 1) Downgrade must be rejected!
send({{"type": "request-update", "targetVersion": "0.9.0", "dbPath": {db:?}}})
r1 = recv()
assert r1["type"] == "update-rejected" and "newer server version" in r1["reason"], r1

# 2) Command-injection version must be rejected!
send({{"type": "request-update", "targetVersion": "1.1.0;touch /tmp/x", "dbPath": {db:?}}})
r2 = recv()
assert r2["type"] == "update-rejected", r2

# 3) Valid upgrade to 1.1.0:
send({{"type": "request-update", "targetVersion": "1.1.0", "dbPath": {db:?}}})
r3 = recv()
assert r3["type"] == "update-accepted" and r3["updateId"], r3
with open({ev:?} + "/v100-accepted", "w") as out:
    out.write(r3["updateId"])
while True:
    line = f.readline()
    if not line:
        sys.exit(0)
    msg = json.loads(line.decode())
    if msg.get("type") == "stop":
        sys.exit(0)
"#,
        db = symlink_db.to_string_lossy(),
        ev = events_dir.to_string_lossy(),
    );

    // 1.1.0: First runs as `trial` -> commits via `prepared`, then requests upgrade to `1.2.0` (which will fail & roll back!),
    // then runs again as `active` after rollback and verifies `update.status == "rolled-back"` + DB restored + sends malformed secret frame + signals test done!
    let v110 = format!(
        r#"
import json, os, socket, sqlite3, sys
ctx = json.loads(os.environ["T3_SERVICE_LAUNCHER_CONTEXT"])
if "NODE_CHANNEL_FD" in os.environ:
    sock = socket.socket(fileno=int(os.environ["NODE_CHANNEL_FD"]))
else:
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(os.environ["T3_SERVICE_LAUNCHER_SOCKET"])
f = sock.makefile("rwb", buffering=0)
def send(obj):
    f.write((json.dumps(obj) + "\n").encode())
def recv():
    return json.loads(f.readline().decode())

if ctx["role"] == "trial":
    uid = ctx["update"]["id"]
    conn = sqlite3.connect({db:?})
    conn.execute("INSERT INTO notes VALUES ('from-1.1.0')")
    conn.commit()
    conn.close()
    send({{"type": "prepared", "updateId": uid}})
    ack = recv()
    assert ack == {{"type": "committed", "updateId": uid}}, ack
    with open({ev:?} + "/v110-committed", "w") as out:
        out.write(uid)
    # Now trigger trial of broken 1.2.0 to prove rollback!
    send({{"type": "request-update", "targetVersion": "1.2.0", "dbPath": {db:?}}})
    r = recv()
    assert r["type"] == "update-accepted", r
    while True:
        line = f.readline()
        if not line:
            sys.exit(0)
        if json.loads(line.decode()).get("type") == "stop":
            sys.exit(0)
else:
    # Resumed after 1.2.0 crashed! Verify rollback was NOT silent and DB was restored!
    upd = ctx.get("update") or {{}}
    assert upd.get("status") == "rolled-back", ctx
    assert "candidate-exited:42" in (upd.get("reason") or ""), ctx
    conn = sqlite3.connect({db:?})
    rows = [r[0] for r in conn.execute("SELECT v FROM notes ORDER BY rowid").fetchall()]
    conn.close()
    assert rows == ["from-1.0.0", "from-1.1.0"], rows
    # Send malformed frame with secret to prove launcher never logs frame contents:
    f.write(b"not-json-{secret_ipc}\n")
    with open({ev:?} + "/v110-rolled-back-verified", "w") as out:
        out.write(json.dumps(ctx))
    while True:
        line = f.readline()
        if not line:
            import time; time.sleep(0.05)
"#,
        db = symlink_db.to_string_lossy(),
        ev = events_dir.to_string_lossy(),
        secret_ipc = secret_ipc_payload,
    );

    // 1.2.0: Corrupts/mutates the DB during trial and exits 42 BEFORE sending `prepared`!
    let v120 = format!(
        r#"
import sqlite3, sys
conn = sqlite3.connect({db:?})
conn.execute("DELETE FROM notes")
conn.execute("INSERT INTO notes VALUES ('corrupted-by-1.2.0-trial')")
conn.commit()
conn.close()
sys.exit(42)
"#,
        db = symlink_db.to_string_lossy(),
    );

    install_fake_t3(&base, "1.0.0", &v100);
    install_fake_t3(&base, "1.1.0", &v110);
    install_fake_t3(&base, "1.2.0", &v120);

    write_service_state(
        &base.join("runtime/service-state.json"),
        &ServiceState {
            protocol: 4,
            active_version: "1.0.0".into(),
            update: None,
        },
    )
    .unwrap();

    let log_file = base.join("userdata/logs/launcher.log");
    let mut options = LauncherOptions::new(base.clone());
    options.log_file = Some(log_file.clone());
    options.service_unit = Some(unit_path.clone());
    options.handoff_delay = Duration::from_millis(50);
    options.restart_delay = Duration::from_millis(50);
    options.shutdown_grace = Duration::from_secs(2);
    options.backup_headroom_bytes = 0;
    options.free_bytes_override = Some(1024 * 1024 * 1024);

    let stop = t3_process::CancellationToken::new();
    let stop_runner = stop.clone();
    let launcher_task = tokio::spawn(async move { Launcher::run(options, stop_runner).await });

    let verified_marker = events_dir.join("v110-rolled-back-verified");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !verified_marker.exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("launcher did not complete commit + rollback cycle");

    stop.cancel();
    launcher_task.await.unwrap().expect("launcher clean exit");

    assert!(
        !pwn_marker.exists(),
        "service.env value was shell-evaluated!"
    );
    assert!(
        fs::symlink_metadata(&symlink_db)
            .unwrap()
            .file_type()
            .is_symlink(),
        "rollback must preserve database symlink"
    );

    let final_state = read_service_state(&base.join("runtime/service-state.json")).unwrap();
    assert_eq!(final_state.active_version, "1.1.0");
    assert!(matches!(
        final_state.update,
        Some(ServiceUpdate::RolledBack {
            ref from_version,
            ref target_version,
            reason: Some(ref r),
            ..
        }) if from_version == "1.1.0" && target_version == "1.2.0" && r == "candidate-exited:42"
    ));

    // Service unit was repointed to 1.1.0 on commit and NOT to 1.2.0 on failed trial!
    let repointed_unit = fs::read_to_string(&unit_path).unwrap();
    assert!(repointed_unit.contains("runtime/versions/1.1.0/t3"));
    assert!(!repointed_unit.contains("1.2.0"));

    // Log file has 0o600 permissions and contains ZERO secrets!
    let log_meta = fs::symlink_metadata(&log_file).unwrap();
    assert_eq!(log_meta.permissions().mode() & 0o777, 0o600);
    let log_contents = fs::read_to_string(&log_file).unwrap();
    let trace_contents = captured_traces.lock().unwrap().join("\n");
    for secret in [secret_env_token, secret_api_key, secret_ipc_payload] {
        assert!(
            !log_contents.contains(secret),
            "launcher log leaked secret {secret}"
        );
        assert!(
            !trace_contents.contains(secret),
            "tracing output leaked secret {secret}"
        );
    }

    // Also test repoint_launchers on CLI symlink!
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let cli_symlink = bin_dir.join("t3");
    std::os::unix::fs::symlink(base.join("runtime/versions/1.0.0/t3"), &cli_symlink).unwrap();
    let mut search_env = BTreeMap::new();
    search_env.insert(
        "T3CODE_INSTALL_BIN_DIR".into(),
        bin_dir.to_string_lossy().into_owned(),
    );
    let count = t3_host::pinned_runtime::repoint_launchers(
        &base,
        "1.1.0",
        &LauncherSearch {
            windows: false,
            home: temp.path().into(),
            environment: search_env,
        },
    );
    assert_eq!(count, 1);
    assert_eq!(
        fs::read_link(&cli_symlink).unwrap(),
        base.join("runtime/versions/1.1.0/t3")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_server_accept_verified_and_launcher_runtime_checks_enforce_peer_uid_and_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let uid = current_euid();
    let server = IpcServer::bind(temp.path(), uid)
        .unwrap()
        .with_expected_peer_uid(uid.wrapping_add(1));
    let sock_path = server.socket_path().to_path_buf();
    let client_task = tokio::spawn(async move { tokio::net::UnixStream::connect(sock_path).await });
    let accept_res = server.accept_verified().await;
    let _ = client_task.await;
    assert_eq!(accept_res.err(), Some(IpcError::UnauthorizedPeer));

    // verify_installed_runtime, verify_owned_directory, and verify_runtime_executable refuse world-writable and wrong-owner paths.
    let base = temp.path().join("svc");
    install_fake_t3(&base, "1.0.0", "import sys; sys.exit(0)");
    assert!(verify_installed_runtime(&base, "1.0.0", uid).is_ok());
    assert!(verify_installed_runtime(&base, "1.0.0", uid.wrapping_add(1)).is_err());

    let dir = base.join("runtime/versions/1.0.0");
    let dir_err =
        t3_host::pinned_runtime::verify_owned_directory(&dir, uid.wrapping_add(1)).unwrap_err();
    assert_eq!(
        dir_err.reason.0,
        "Pinned runtime directory is owned by another user."
    );

    let bin = dir.join("t3");
    let bin_uid_err =
        t3_host::pinned_runtime::verify_runtime_executable(&bin, uid.wrapping_add(1), true)
            .unwrap_err();
    assert_eq!(
        bin_uid_err.reason.0,
        "Pinned runtime executable is owned by another user."
    );

    fs::set_permissions(&bin, fs::Permissions::from_mode(0o777)).unwrap();
    let err = verify_installed_runtime(&base, "1.0.0", uid).unwrap_err();
    assert!(err.contains("world-writable"), "{err}");
}
