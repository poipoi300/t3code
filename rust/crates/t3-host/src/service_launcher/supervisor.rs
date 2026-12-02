use crate::{
    Error, Result,
    pinned_runtime::{
        current_euid, ensure_private_directory, verify_owned_directory, verify_runtime_executable,
    },
    service_launcher::{
        BackupCopy, CURRENT_LAUNCHER_PROTOCOL, DEFAULT_BACKUP_HEADROOM_BYTES, NODE_CHANNEL_FD_ENV,
        NODE_CHANNEL_SERIALIZATION_MODE_ENV, NativeBackupCopy, SERVICE_LAUNCHER_CONTEXT_ENV,
        SERVICE_LAUNCHER_SOCKET_ENV, ServiceChildRole, ServiceLauncherChildMessage,
        ServiceLauncherContext, ServiceLauncherParentMessage, ServiceState, ServiceUpdate,
        TrialHost, acquire_service_selection_lock, compare_exact_service_versions,
        database_backup_blocker, decode_child_message, discard_database_backup_with_uid,
        has_restore_marker, is_exact_service_version, prepare_and_start_trial_with_uid,
        read_bounded_frame, read_service_environment, read_service_state, repoint_service_unit,
        restore_database_backup, validate_managed_database_path, write_json_frame,
        write_service_state,
    },
};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use t3_contracts::log_safe::LogText;
use tokio::io::BufReader;

const SERVICE_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
const EXIT_STATE_DIR_OWNED: i32 = 78;

#[async_trait::async_trait]
pub trait UnitReloader: Send + Sync {
    async fn reload(&self, unit_path: &Path) -> Result<()>;
}

pub struct SystemdUserReloader;
#[async_trait::async_trait]
impl UnitReloader for SystemdUserReloader {
    async fn reload(&self, _unit_path: &Path) -> Result<()> {
        let mut opts =
            t3_process::ProcessOptions::new("systemctl").args(["--user", "daemon-reload"]);
        opts.timeout = Some(Duration::from_secs(30));
        opts.check_exit = true;
        t3_process::run(opts)
            .await
            .map(|_| ())
            .map_err(|_| Error::Service)
    }
}

#[derive(Clone)]
pub struct LauncherOptions {
    pub base_dir: PathBuf,
    pub inherited_env: BTreeMap<String, String>,
    pub log_file: Option<PathBuf>,
    pub service_unit: Option<PathBuf>,
    pub expected_uid: u32,
    pub handoff_delay: Duration,
    pub prepared_timeout: Duration,
    pub shutdown_grace: Duration,
    pub restart_delay: Duration,
    pub state_dir_poll_interval: Duration,
    pub backup_headroom_bytes: u64,
    pub free_bytes_override: Option<u64>,
    pub backup_copy: Arc<dyn BackupCopy>,
    pub unit_reloader: Option<Arc<dyn UnitReloader>>,
}

impl LauncherOptions {
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            inherited_env: std::env::vars().collect(),
            log_file: None,
            service_unit: None,
            expected_uid: current_euid(),
            handoff_delay: Duration::from_secs(2),
            prepared_timeout: Duration::from_secs(30 * 60),
            shutdown_grace: Duration::from_secs(5),
            restart_delay: Duration::from_secs(2),
            state_dir_poll_interval: Duration::from_secs(5),
            backup_headroom_bytes: DEFAULT_BACKUP_HEADROOM_BYTES,
            free_bytes_override: None,
            backup_copy: Arc::new(NativeBackupCopy),
            unit_reloader: None,
        }
    }
}

struct LauncherLog {
    path: Option<PathBuf>,
    expected_uid: u32,
}

impl LauncherLog {
    fn open(path: Option<PathBuf>, expected_uid: u32) -> Self {
        let logger = Self { path, expected_uid };
        logger.tighten_existing_permissions();
        logger.rotate_if_needed();
        logger
    }

    fn tighten_existing_permissions(&self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
            let Some(path) = &self.path else {
                return;
            };
            let Some(parent) = path.parent() else {
                return;
            };
            if ensure_private_directory(parent, self.expected_uid).is_err() {
                return;
            }
            let Ok(file) = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
            else {
                return;
            };
            if let Ok(meta) = file.metadata()
                && meta.is_file()
                && meta.uid() == self.expected_uid
                && meta.permissions().mode() & 0o777 != 0o600
            {
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
        }
    }

    fn rotate_if_needed(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if ensure_private_directory(parent, self.expected_uid).is_err() {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() || meta.len() <= SERVICE_LOG_MAX_BYTES {
            return;
        }
        let mut archive_os = path.as_os_str().to_os_string();
        archive_os.push(".1");
        let archive = PathBuf::from(&archive_os);
        archive_os.push(".tmp");
        let tmp = PathBuf::from(archive_os);
        if fs::copy(path, &tmp)
            .and_then(|_| fs::rename(&tmp, &archive))
            .is_err()
        {
            let _ = fs::remove_file(&tmp);
        }
        if let Ok(file) = fs::OpenOptions::new().write(true).truncate(true).open(path) {
            let _ = file.sync_all();
        }
    }

    /// Writes only static event names and non-secret identifiers (`version`, `updateId`, `role`, `code`).
    fn info(&self, event: &'static str, fields: &[(&'static str, &str)]) {
        self.write_line("INFO", event, fields);
        t3_contracts::log::info!(event = LogText::new(event.to_owned()), "service launcher");
    }

    fn warn(&self, event: &'static str, fields: &[(&'static str, &str)]) {
        self.write_line("WARN", event, fields);
        t3_contracts::log::warn!(event = LogText::new(event.to_owned()), "service launcher");
    }

    fn write_line(
        &self,
        level: &'static str,
        event: &'static str,
        fields: &[(&'static str, &str)],
    ) {
        let Some(path) = &self.path else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if ensure_private_directory(parent, self.expected_uid).is_err() {
            return;
        }
        let mut open = fs::OpenOptions::new();
        open.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let Ok(mut file) = open.open(path) else {
            return;
        };
        let mut map = serde_json::Map::new();
        map.insert(
            "at".into(),
            chrono::Utc::now()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                .into(),
        );
        map.insert("level".into(), level.into());
        map.insert("event".into(), event.into());
        for &(k, v) in fields {
            map.insert(k.into(), v.into());
        }
        let _ = writeln!(file, "{}", serde_json::Value::Object(map));
    }
}

fn entry_binary_name() -> &'static str {
    if cfg!(windows) { "t3.exe" } else { "t3" }
}

pub fn verify_installed_runtime(
    base_dir: &Path,
    version: &str,
    expected_uid: u32,
) -> std::result::Result<PathBuf, String> {
    if !is_exact_service_version(version) {
        return Err("The requested target is not an exact version.".into());
    }
    let runtime_dir = base_dir.join("runtime");
    let versions_dir = runtime_dir.join("versions");
    let version_dir = versions_dir.join(version);
    for dir in [&runtime_dir, &versions_dir, &version_dir] {
        verify_owned_directory(dir, expected_uid).map_err(|e| e.reason.0)?;
    }
    let sentinel = version_dir.join(".install-complete");
    let completed = fs::read_to_string(&sentinel)
        .map_err(|_| format!("Pinned runtime t3@{version} is not installed."))?;
    if completed.trim() != version {
        return Err(format!("Pinned runtime t3@{version} is incomplete."));
    }
    let entry = version_dir.join(entry_binary_name());
    verify_runtime_executable(&entry, expected_uid, !cfg!(windows)).map_err(|e| e.reason.0)?;
    Ok(entry)
}

fn state_dir_is_owned(base_dir: &Path) -> bool {
    let state_dir = base_dir.join("userdata");
    matches!(
        t3_persistence::OwnershipLock::acquire(&state_dir),
        Err(t3_persistence::Error::ServerOwnsDatabase { .. })
    )
}

fn write_stopping_marker(base_dir: &Path, expected_uid: u32) {
    let runtime_dir = base_dir.join("runtime");
    if ensure_private_directory(&runtime_dir, expected_uid).is_err() {
        return;
    }
    let marker = runtime_dir.join(".service-stopping");
    let mut open = fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    if let Ok(mut f) = open.open(marker) {
        let _ = f.write_all(b"stopping\n");
        let _ = f.sync_all();
    }
}

async fn clear_restart_pending_if_satisfied(state_path: &Path, state: &ServiceState) {
    let Some(runtime_dir) = state_path.parent() else {
        return;
    };
    let marker = runtime_dir.join(".restart-pending");
    let Ok(awaited) = fs::read_to_string(&marker) else {
        return;
    };
    let awaited = awaited.trim();
    if !is_exact_service_version(awaited) {
        return;
    }
    let Ok(_guard) = acquire_service_selection_lock(state_path).await else {
        return;
    };
    if let Ok(selected) = read_service_state(state_path)
        && selected.active_version == state.active_version
        && compare_exact_service_versions(awaited, &state.active_version)
            .is_ok_and(|ord| ord != std::cmp::Ordering::Greater)
    {
        let _ = fs::remove_file(&marker);
    }
}

async fn repoint_unit_if_configured(options: &LauncherOptions, version: &str, log: &LauncherLog) {
    let Some(unit_path) = &options.service_unit else {
        return;
    };
    if !unit_path.is_absolute() {
        return;
    }
    let Some(parent) = unit_path.parent() else {
        return;
    };
    if crate::service_launcher::backup::verify_non_world_writable_owned_dir(
        parent,
        options.expected_uid,
    )
    .is_err()
    {
        log.warn("service-unit-parent-unsafe", &[]);
        return;
    }
    let Ok(meta) = fs::symlink_metadata(unit_path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        log.warn("service-unit-not-regular-file", &[]);
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != options.expected_uid || meta.permissions().mode() & 0o022 != 0 {
            log.warn("service-unit-unsafe-permissions", &[]);
            return;
        }
    }
    let Ok(contents) = fs::read_to_string(unit_path) else {
        return;
    };
    let Ok(updated) = repoint_service_unit(&contents, version) else {
        return;
    };
    if updated == contents {
        return;
    }
    let temp = parent.join(format!(".t3-unit-{}", uuid::Uuid::new_v4()));
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o644).custom_flags(libc::O_NOFOLLOW);
    }
    let wrote = open
        .open(&temp)
        .and_then(|mut f| f.write_all(updated.as_bytes()).and_then(|_| f.sync_all()))
        .and_then(|_| fs::rename(&temp, unit_path));
    if wrote.is_err() {
        let _ = fs::remove_file(&temp);
        log.warn("service-unit-write-failed", &[("version", version)]);
        return;
    }
    if let Some(reloader) = &options.unit_reloader {
        let _ = reloader.reload(unit_path).await;
    }
    log.info("service-unit-repointed", &[("version", version)]);
}

struct TrialMarker(std::sync::Mutex<Option<ServiceUpdate>>);
#[async_trait::async_trait]
impl TrialHost for TrialMarker {
    async fn start_trial(&self, pending: &ServiceUpdate) -> Result<()> {
        let mut slot = self.0.lock().map_err(|_| Error::Service)?;
        *slot = Some(pending.clone());
        Ok(())
    }
}

enum NextStep {
    RunActive,
    RunTrial,
    Stopped,
}

#[cfg(unix)]
async fn terminate_child(
    child: &mut tokio::process::Child,
    writer: &mut Option<tokio::net::unix::OwnedWriteHalf>,
    grace: Duration,
) {
    if let Some(w) = writer.as_mut() {
        let _ = write_json_frame(w, &ServiceLauncherParentMessage::Stop).await;
    }
    let half_grace = (grace / 2).max(Duration::from_millis(100));
    if tokio::time::timeout(half_grace, child.wait()).await.is_ok() {
        return;
    }
    if let Some(raw_pid) = child.id().and_then(|id| i32::try_from(id).ok())
        && let Some(pid) = rustix::process::Pid::from_raw(raw_pid)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    if tokio::time::timeout(grace.saturating_sub(half_grace), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

pub struct Launcher;

impl Launcher {
    pub async fn run(
        options: LauncherOptions,
        stop_signal: t3_process::CancellationToken,
    ) -> std::result::Result<(), String> {
        #[cfg(not(unix))]
        {
            let _ = (options, stop_signal);
            return Err("Service launcher IPC is not yet supported on this platform.".into());
        }
        #[cfg(unix)]
        {
            Self::run_unix(options, stop_signal).await
        }
    }

    #[cfg(unix)]
    async fn run_unix(
        options: LauncherOptions,
        stop_signal: t3_process::CancellationToken,
    ) -> std::result::Result<(), String> {
        let runtime_dir = options.base_dir.join("runtime");
        ensure_private_directory(&runtime_dir, options.expected_uid).map_err(|e| e.reason.0)?;
        let _ = fs::remove_file(runtime_dir.join(".service-stopping"));

        let log = LauncherLog::open(options.log_file.clone(), options.expected_uid);
        let state_path = runtime_dir.join("service-state.json");
        let mut state = read_service_state(&state_path).map_err(|error| match error {
            Error::Refused(msg) => format!("Refusing to start service launcher: {msg}."),
            _ => "Could not read runtime/service-state.json.".into(),
        })?;

        clear_restart_pending_if_satisfied(&state_path, &state).await;
        // A crash while a backup was being created or discarded leaves `<id>.partial` or
        // `<id>.discarding`. Neither is ever read; remove them before anything looks at backups.
        crate::service_launcher::backup::sweep_backup_leftovers(
            &options.base_dir,
            options.expected_uid,
        );

        let mut step = match state.update.clone() {
            Some(ServiceUpdate::Pending {
                id,
                target_version,
                db_path,
                ..
            }) => {
                validate_managed_database_path(&options.base_dir, Path::new(&db_path)).map_err(
                    |_| {
                        "Refusing to start service launcher: database path is outside service userdata."
                            .to_owned()
                    },
                )?;
                if let Ok(resolved_db) =
                    crate::service_launcher::resolve_database_target_path(Path::new(&db_path))
                {
                    crate::service_launcher::backup::clean_stale_restore_staging_for_db(
                        &resolved_db,
                        options.expected_uid,
                    );
                }
                let restore_pending = has_restore_marker(&options.base_dir, &id)
                    .map_err(|_| "Could not inspect database restore marker.".to_owned())?;
                if restore_pending {
                    Self::return_to_previous(
                        &options,
                        &state_path,
                        &mut state,
                        false,
                        "rollback-interrupted",
                        "recovery-rollback-interrupted",
                        &log,
                    )
                    .await?;
                    NextStep::RunActive
                } else if verify_installed_runtime(
                    &options.base_dir,
                    &target_version,
                    options.expected_uid,
                )
                .is_err()
                {
                    Self::return_to_previous(
                        &options,
                        &state_path,
                        &mut state,
                        false,
                        "target-runtime-missing",
                        "recovery-target-missing",
                        &log,
                    )
                    .await?;
                    NextStep::RunActive
                } else {
                    NextStep::RunTrial
                }
            }
            other => {
                if let Some(
                    ServiceUpdate::Committed { id, .. }
                    | ServiceUpdate::RolledBack { id, .. }
                    | ServiceUpdate::Failed { id, .. },
                ) = &other
                {
                    let _ = discard_database_backup_with_uid(
                        &options.base_dir,
                        id,
                        options.expected_uid,
                    );
                }
                repoint_unit_if_configured(&options, &state.active_version, &log).await;
                NextStep::RunActive
            }
        };

        loop {
            if stop_signal.is_cancelled() {
                write_stopping_marker(&options.base_dir, options.expected_uid);
                return Ok(());
            }
            match step {
                NextStep::Stopped => {
                    write_stopping_marker(&options.base_dir, options.expected_uid);
                    return Ok(());
                }
                NextStep::RunTrial => {
                    let marker = TrialMarker(std::sync::Mutex::new(None));
                    let prepared = prepare_and_start_trial_with_uid(
                        &options.base_dir,
                        &state,
                        options.backup_copy.as_ref(),
                        &marker,
                        stop_signal.clone(),
                        options.expected_uid,
                    )
                    .await;
                    match prepared {
                        Ok(false) => {
                            write_stopping_marker(&options.base_dir, options.expected_uid);
                            return Ok(());
                        }
                        Err(_) if stop_signal.is_cancelled() => {
                            write_stopping_marker(&options.base_dir, options.expected_uid);
                            return Ok(());
                        }
                        Err(_) => {
                            Self::return_to_previous(
                                &options,
                                &state_path,
                                &mut state,
                                false,
                                "db-backup-failed",
                                "trial-backup-failed",
                                &log,
                            )
                            .await?;
                            step = NextStep::RunActive;
                            continue;
                        }
                        Ok(true) => {}
                    }
                    step = Self::supervise_child(
                        &options,
                        &state_path,
                        &mut state,
                        ServiceChildRole::Trial,
                        &stop_signal,
                        &log,
                    )
                    .await?;
                }
                NextStep::RunActive => {
                    step = Self::supervise_child(
                        &options,
                        &state_path,
                        &mut state,
                        ServiceChildRole::Active,
                        &stop_signal,
                        &log,
                    )
                    .await?;
                }
            }
        }
    }

    #[cfg(unix)]
    async fn supervise_child(
        options: &LauncherOptions,
        state_path: &Path,
        state: &mut ServiceState,
        initial_role: ServiceChildRole,
        stop_signal: &t3_process::CancellationToken,
        log: &LauncherLog,
    ) -> std::result::Result<NextStep, String> {
        let mut role = initial_role;
        let child_version = match role {
            ServiceChildRole::Active => state.active_version.clone(),
            ServiceChildRole::Trial => match &state.update {
                Some(ServiceUpdate::Pending { target_version, .. }) => target_version.clone(),
                _ => return Err("Trial requested without a pending update.".into()),
            },
        };
        let spawned: std::result::Result<(tokio::process::Child, tokio::net::UnixStream), String> =
            (|| {
                let entry = verify_installed_runtime(
                    &options.base_dir,
                    &child_version,
                    options.expected_uid,
                )?;
                let (parent_std, child_std) = std::os::unix::net::UnixStream::pair()
                    .map_err(|_| "IPC transport failed.".to_owned())?;
                parent_std
                    .set_nonblocking(true)
                    .map_err(|_| "IPC transport failed.".to_owned())?;
                let parent_stream = tokio::net::UnixStream::from_std(parent_std)
                    .map_err(|_| "IPC transport failed.".to_owned())?;
                let child_fd: std::os::fd::OwnedFd = child_std.into();
                let child_fd = if std::os::fd::AsRawFd::as_raw_fd(&child_fd) < 3 {
                    rustix::io::fcntl_dupfd_cloexec(&child_fd, 3)
                        .map_err(|_| "IPC transport failed.".to_owned())?
                } else {
                    child_fd
                };
                rustix::io::fcntl_setfd(&child_fd, rustix::io::FdFlags::empty())
                    .map_err(|_| "IPC transport failed.".to_owned())?;
                let raw_child_fd = std::os::fd::AsRawFd::as_raw_fd(&child_fd);

                let unit_label = options
                    .service_unit
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(str::to_owned)
                    .or_else(|| options.inherited_env.get("T3_BOOT_SERVICE_UNIT").cloned());
                let context = ServiceLauncherContext {
                    protocol: CURRENT_LAUNCHER_PROTOCOL,
                    role,
                    child_version: child_version.clone(),
                    service_unit: unit_label.clone(),
                    update: state.update.clone(),
                };
                let context_json = serde_json::to_string(&context)
                    .map_err(|_| "Could not encode service launcher context.".to_owned())?;

                let mut env = read_service_environment(&options.base_dir, &options.inherited_env)
                    .map_err(|_| "Could not read service.env.".to_owned())?;
                env.remove(SERVICE_LAUNCHER_SOCKET_ENV);
                env.insert(NODE_CHANNEL_FD_ENV.into(), raw_child_fd.to_string());
                env.insert(NODE_CHANNEL_SERIALIZATION_MODE_ENV.into(), "json".into());
                env.insert(
                    "T3CODE_HOME".into(),
                    options.base_dir.to_string_lossy().into_owned(),
                );
                if let Some(unit) = unit_label {
                    env.insert("T3_BOOT_SERVICE_UNIT".into(), unit);
                }
                env.insert(SERVICE_LAUNCHER_CONTEXT_ENV.into(), context_json);

                let work_dir = env
                    .get("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_dir())
                    .unwrap_or_else(|| options.base_dir.clone());

                let mut command = tokio::process::Command::new(&entry);
                command
                    .arg("serve")
                    .current_dir(work_dir)
                    .env_clear()
                    .envs(&env)
                    .stdin(Stdio::null())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .kill_on_drop(true);
                let spawn_result = command.spawn();
                drop(child_fd);
                let child =
                    spawn_result.map_err(|_| format!("Could not start t3@{child_version}."))?;
                Ok((child, parent_stream))
            })();
        let (mut child, parent_stream) = match spawned {
            Ok(pair) => pair,
            Err(_) if stop_signal.is_cancelled() => {
                write_stopping_marker(&options.base_dir, options.expected_uid);
                return Ok(NextStep::Stopped);
            }
            Err(_) if role == ServiceChildRole::Trial => {
                Self::return_to_previous(
                    options,
                    state_path,
                    state,
                    false,
                    "candidate-start-failed",
                    "trial-start-failed",
                    log,
                )
                .await?;
                return Ok(NextStep::RunActive);
            }
            Err(err) => return Err(err),
        };

        let role_str = match role {
            ServiceChildRole::Active => "active",
            ServiceChildRole::Trial => "trial",
        };
        log.info(
            "child-started",
            &[("version", &child_version), ("role", role_str)],
        );

        let (read_half, write_half) = parent_stream.into_split();
        let mut reader: Option<BufReader<tokio::net::unix::OwnedReadHalf>> =
            Some(BufReader::new(read_half));
        let mut writer: Option<tokio::net::unix::OwnedWriteHalf> = Some(write_half);
        let mut handoff_deadline: Option<tokio::time::Instant> = None;
        let mut trial_deadline = (role == ServiceChildRole::Trial)
            .then(|| tokio::time::Instant::now() + options.prepared_timeout);

        loop {
            let wait_handoff = async {
                match handoff_deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let wait_trial = async {
                match trial_deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let read_next = async {
                match reader.as_mut() {
                    Some(r) => read_bounded_frame(r).await,
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                () = stop_signal.cancelled() => {
                    write_stopping_marker(&options.base_dir, options.expected_uid);
                    terminate_child(&mut child, &mut writer, options.shutdown_grace).await;
                    return Ok(NextStep::Stopped);
                }
                () = wait_handoff => {
                    terminate_child(&mut child, &mut writer, options.shutdown_grace).await;
                    return Ok(NextStep::RunTrial);
                }
                () = wait_trial => {
                    log.warn("trial-prepared-timeout", &[("version", &child_version)]);
                    terminate_child(&mut child, &mut writer, options.shutdown_grace).await;
                    Self::rollback_trial(
                        options,
                        state_path,
                        state,
                        "prepared-timeout",
                        log,
                    ).await?;
                    return Ok(NextStep::RunActive);
                }
                frame = read_next => {
                    match frame {
                        Ok(Some(raw)) => match decode_child_message(&raw) {
                            Ok(ServiceLauncherChildMessage::RequestUpdate { target_version, db_path }) => {
                                let reply = Self::handle_request_update(
                                    options,
                                    state_path,
                                    state,
                                    role,
                                    &child_version,
                                    &target_version,
                                    &db_path,
                                    log,
                                ).await;
                                let accepted = matches!(reply, ServiceLauncherParentMessage::UpdateAccepted { .. });
                                if let Some(w) = writer.as_mut() {
                                    let _ = write_json_frame(w, &reply).await;
                                }
                                if accepted {
                                    handoff_deadline = Some(tokio::time::Instant::now() + options.handoff_delay);
                                }
                            }
                            Ok(ServiceLauncherChildMessage::Prepared { update_id }) => {
                                let valid = role == ServiceChildRole::Trial
                                    && matches!(
                                        &state.update,
                                        Some(ServiceUpdate::Pending { id, target_version, .. })
                                            if id == &update_id && target_version == &child_version
                                    );
                                if !valid {
                                    log.warn("invalid-prepared-message", &[("version", &child_version)]);
                                    if role == ServiceChildRole::Trial {
                                        terminate_child(&mut child, &mut writer, options.shutdown_grace).await;
                                        Self::rollback_trial(
                                            options,
                                            state_path,
                                            state,
                                            "invalid-prepared",
                                            log,
                                        ).await?;
                                        return Ok(NextStep::RunActive);
                                    }
                                    reader = None;
                                    writer = None;
                                    continue;
                                }
                                let Some(ServiceUpdate::Pending {
                                    id,
                                    from_version,
                                    target_version,
                                    ..
                                }) = state.update.clone()
                                else {
                                    unreachable!()
                                };
                                {
                                    let _lock = acquire_service_selection_lock(state_path)
                                        .await
                                        .map_err(|_| "Could not acquire service selection lock.".to_owned())?;
                                    state.protocol = CURRENT_LAUNCHER_PROTOCOL as u8;
                                    state.active_version = target_version.clone();
                                    state.update = Some(ServiceUpdate::Committed {
                                        id: id.clone(),
                                        from_version,
                                        target_version: target_version.clone(),
                                        reason: None,
                                    });
                                    write_service_state(state_path, state)
                                        .map_err(|_| "Could not persist committed service state.".to_owned())?;
                                }
                                let _ = discard_database_backup_with_uid(
                                    &options.base_dir,
                                    &id,
                                    options.expected_uid,
                                );
                                if let Some(w) = writer.as_mut() {
                                    let _ = write_json_frame(
                                        w,
                                        &ServiceLauncherParentMessage::Committed {
                                            update_id: id.clone(),
                                        },
                                    )
                                    .await;
                                }
                                role = ServiceChildRole::Active;
                                trial_deadline = None;
                                log.info(
                                    "trial-committed",
                                    &[("version", &target_version), ("updateId", &id)],
                                );
                                clear_restart_pending_if_satisfied(state_path, state).await;
                                repoint_unit_if_configured(options, &target_version, log).await;
                            }
                            Err(err) => {
                                log.warn("ipc-message-rejected", &[("reason", err.safe_reason())]);
                                reader = None;
                                writer = None;
                                if role == ServiceChildRole::Trial {
                                    terminate_child(&mut child, &mut writer, options.shutdown_grace).await;
                                    Self::rollback_trial(
                                        options,
                                        state_path,
                                        state,
                                        "ipc-violation",
                                        log,
                                    ).await?;
                                    return Ok(NextStep::RunActive);
                                }
                            }
                        },
                        Ok(None) => {
                            reader = None;
                            writer = None;
                        }
                        Err(err) => {
                            log.warn("ipc-frame-rejected", &[("reason", err.safe_reason())]);
                            reader = None;
                            writer = None;
                            if role == ServiceChildRole::Trial {
                                terminate_child(&mut child, &mut writer, options.shutdown_grace).await;
                                Self::rollback_trial(
                                    options,
                                    state_path,
                                    state,
                                    "ipc-violation",
                                    log,
                                ).await?;
                                return Ok(NextStep::RunActive);
                            }
                        }
                    }
                }
                status = child.wait() => {
                    let code = status.ok().and_then(|s| s.code());
                    let code_str = code.map_or_else(|| "signal".into(), |c| c.to_string());
                    log.info(
                        "child-exited",
                        &[("version", &child_version), ("code", &code_str)],
                    );
                    if stop_signal.is_cancelled() {
                        return Ok(NextStep::Stopped);
                    }
                    if code == Some(EXIT_STATE_DIR_OWNED) {
                        Self::wait_until_state_dir_free(options, state_path, state, stop_signal, log).await?;
                        return Ok(if matches!(state.update, Some(ServiceUpdate::Pending { .. })) {
                            NextStep::RunTrial
                        } else {
                            NextStep::RunActive
                        });
                    }
                    if role == ServiceChildRole::Trial {
                        let reason = format!("candidate-exited:{code_str}");
                        Self::rollback_trial(options, state_path, state, &reason, log).await?;
                        return Ok(NextStep::RunActive);
                    }
                    if matches!(state.update, Some(ServiceUpdate::Pending { .. })) {
                        return Ok(NextStep::RunTrial);
                    }
                    tokio::select! {
                        () = stop_signal.cancelled() => return Ok(NextStep::Stopped),
                        () = tokio::time::sleep(options.restart_delay) => {}
                    }
                    if let Ok(reloaded) = read_service_state(state_path) {
                        *state = reloaded;
                    }
                    return Ok(if matches!(state.update, Some(ServiceUpdate::Pending { .. })) {
                        NextStep::RunTrial
                    } else {
                        NextStep::RunActive
                    });
                }
            }
        }
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    async fn handle_request_update(
        options: &LauncherOptions,
        state_path: &Path,
        state: &mut ServiceState,
        role: ServiceChildRole,
        child_version: &str,
        target_version: &str,
        db_path: &str,
        log: &LauncherLog,
    ) -> ServiceLauncherParentMessage {
        fn reject(reason: impl Into<String>) -> ServiceLauncherParentMessage {
            ServiceLauncherParentMessage::UpdateRejected {
                reason: reason.into(),
            }
        }
        if role != ServiceChildRole::Active
            || matches!(state.update, Some(ServiceUpdate::Pending { .. }))
        {
            return reject("A server update is already in progress.");
        }
        if !is_exact_service_version(target_version) {
            return reject("The requested target is not an exact version.");
        }
        if !compare_exact_service_versions(target_version, child_version)
            .is_ok_and(|ord| ord == std::cmp::Ordering::Greater)
        {
            return reject("Remote updates must select a newer server version.");
        }
        let db = Path::new(db_path);
        if !db.is_absolute() {
            return reject("The requested database path is not absolute.");
        }
        if validate_managed_database_path(&options.base_dir, db).is_err() {
            return reject(
                "The requested database path must reside inside the service data directory.",
            );
        }
        if let Err(reason) =
            verify_installed_runtime(&options.base_dir, target_version, options.expected_uid)
        {
            return reject(reason);
        }
        match database_backup_blocker(
            &options.base_dir,
            db,
            options.backup_headroom_bytes,
            options.free_bytes_override,
            options.expected_uid,
        ) {
            Ok(Some(blocker)) => return reject(blocker),
            Err(_) => return reject("Could not inspect available disk space before updating."),
            Ok(None) => {}
        }

        let Ok(_lock) = acquire_service_selection_lock(state_path).await else {
            return reject("Service selection is locked. Retry when the other operation finishes.");
        };
        let Ok(current_disk) = read_service_state(state_path) else {
            return reject("Could not read runtime/service-state.json.");
        };
        if current_disk.active_version != child_version
            || matches!(current_disk.update, Some(ServiceUpdate::Pending { .. }))
        {
            return reject("Service state changed before the update could start.");
        }
        let update_id = uuid::Uuid::new_v4().to_string();
        let next_state = ServiceState {
            protocol: CURRENT_LAUNCHER_PROTOCOL as u8,
            active_version: child_version.to_owned(),
            update: Some(ServiceUpdate::Pending {
                id: update_id.clone(),
                from_version: child_version.to_owned(),
                target_version: target_version.to_owned(),
                db_path: db_path.to_owned(),
            }),
        };
        if write_service_state(state_path, &next_state).is_err() {
            return reject("Could not persist the pending server update.");
        }
        *state = next_state;
        log.info(
            "update-accepted",
            &[("targetVersion", target_version), ("updateId", &update_id)],
        );
        ServiceLauncherParentMessage::UpdateAccepted { update_id }
    }

    #[cfg(unix)]
    async fn return_to_previous(
        options: &LauncherOptions,
        state_path: &Path,
        state: &mut ServiceState,
        rolled_back: bool,
        reason: &str,
        log_event: &'static str,
        log: &LauncherLog,
    ) -> std::result::Result<(), String> {
        let Some(ServiceUpdate::Pending {
            id,
            from_version,
            target_version,
            db_path,
        }) = state.update.clone()
        else {
            return Ok(());
        };
        if restore_database_backup(
            &options.base_dir,
            &id,
            Path::new(&db_path),
            options.expected_uid,
        )
        .is_err()
        {
            log.warn("trial-rollback-failed", &[("updateId", &id)]);
            return Err("Database rollback failed; keeping pending update for retry.".into());
        }
        let _lock = acquire_service_selection_lock(state_path)
            .await
            .map_err(|_| "Could not acquire service selection lock.".to_owned())?;
        state.protocol = CURRENT_LAUNCHER_PROTOCOL as u8;
        state.active_version = from_version.clone();
        state.update = Some(if rolled_back {
            ServiceUpdate::RolledBack {
                id: id.clone(),
                from_version,
                target_version,
                reason: Some(reason.to_owned()),
            }
        } else {
            ServiceUpdate::Failed {
                id: id.clone(),
                from_version,
                target_version,
                reason: Some(reason.to_owned()),
            }
        });
        write_service_state(state_path, state)
            .map_err(|_| "Could not persist recovery service state.".to_owned())?;
        let _ = discard_database_backup_with_uid(&options.base_dir, &id, options.expected_uid);
        repoint_unit_if_configured(options, &state.active_version, log).await;
        log.warn(log_event, &[("updateId", &id), ("reason", reason)]);
        Ok(())
    }

    #[cfg(unix)]
    async fn rollback_trial(
        options: &LauncherOptions,
        state_path: &Path,
        state: &mut ServiceState,
        reason: &str,
        log: &LauncherLog,
    ) -> std::result::Result<(), String> {
        Self::return_to_previous(
            options,
            state_path,
            state,
            true,
            reason,
            "trial-rolled-back",
            log,
        )
        .await
    }

    #[cfg(unix)]
    async fn wait_until_state_dir_free(
        options: &LauncherOptions,
        state_path: &Path,
        state: &mut ServiceState,
        stop_signal: &t3_process::CancellationToken,
        log: &LauncherLog,
    ) -> std::result::Result<(), String> {
        if let Some(ServiceUpdate::Pending {
            id,
            from_version,
            target_version,
            ..
        }) = state.update.clone()
            && discard_database_backup_with_uid(&options.base_dir, &id, options.expected_uid)
                .is_err()
        {
            let _lock = acquire_service_selection_lock(state_path)
                .await
                .map_err(|_| "Could not acquire service selection lock.".to_owned())?;
            state.active_version = from_version.clone();
            state.update = Some(ServiceUpdate::Failed {
                id: id.clone(),
                from_version,
                target_version,
                reason: Some("state-dir-owned".into()),
            });
            let _ = write_service_state(state_path, state);
            repoint_unit_if_configured(options, &state.active_version, log).await;
        }
        log.warn("state-dir-owned-idling", &[]);
        let mut free_streak = 0usize;
        while free_streak < 2 {
            tokio::select! {
                () = stop_signal.cancelled() => return Ok(()),
                () = tokio::time::sleep(options.state_dir_poll_interval) => {}
            }
            if state_dir_is_owned(&options.base_dir) {
                free_streak = 0;
            } else {
                free_streak += 1;
            }
        }
        Ok(())
    }
}
