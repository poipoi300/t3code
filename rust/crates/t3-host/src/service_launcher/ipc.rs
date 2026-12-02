use crate::{
    pinned_runtime::{LauncherSearch, current_euid, repoint_launchers},
    self_update::{LauncherClient, UpdateResult, update_error},
    service_launcher::{ServiceUpdate, compare_exact_service_versions, is_exact_service_version},
};
use async_trait::async_trait;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use t3_contracts::server::{ServerSelfUpdateOutcome, ServerSelfUpdateOutcomeStatus};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Mutex, Notify, oneshot},
};

pub const MIN_LAUNCHER_PROTOCOL: u32 = 3;
pub const CURRENT_LAUNCHER_PROTOCOL: u32 = 4;
pub const MAX_IPC_FRAME_BYTES: usize = 16 * 1024;
pub const MAX_IPC_JSON_DEPTH: usize = 16;

pub const SERVICE_LAUNCHER_CONTEXT_ENV: &str = "T3_SERVICE_LAUNCHER_CONTEXT";
pub const SERVICE_LAUNCHER_SOCKET_ENV: &str = "T3_SERVICE_LAUNCHER_SOCKET";
pub const NODE_CHANNEL_FD_ENV: &str = "NODE_CHANNEL_FD";
pub const NODE_CHANNEL_SERIALIZATION_MODE_ENV: &str = "NODE_CHANNEL_SERIALIZATION_MODE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcError {
    FrameTooLarge,
    NestingTooDeep,
    InvalidMessage,
    UnauthorizedPeer,
    UnsafeSocketPermissions,
    UnsupportedProtocol,
    Disconnected,
    Io,
}

impl IpcError {
    pub fn safe_reason(self) -> &'static str {
        match self {
            Self::FrameTooLarge => "IPC message exceeds the maximum allowed size.",
            Self::NestingTooDeep => "IPC message exceeds the maximum allowed nesting depth.",
            Self::InvalidMessage => "IPC message is malformed.",
            Self::UnauthorizedPeer => "IPC peer user does not match the service owner.",
            Self::UnsafeSocketPermissions => "IPC socket or directory has unsafe permissions.",
            Self::UnsupportedProtocol => "Unsupported service launcher protocol.",
            Self::Disconnected => "The service launcher disconnected.",
            Self::Io => "IPC transport failed.",
        }
    }
}

/// Checks JSON nesting depth in a single non-recursive pass before `serde_json` runs.
pub fn check_json_nesting_depth(bytes: &[u8], max_depth: usize) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > max_depth {
                    return false;
                }
            }
            b'}' | b']' => {
                let Some(next) = depth.checked_sub(1) else {
                    return false;
                };
                depth = next;
            }
            _ => {}
        }
    }
    !in_string && depth == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceChildRole {
    Active,
    Trial,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceLauncherContext {
    pub protocol: u32,
    pub role: ServiceChildRole,
    pub child_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<ServiceUpdate>,
}

impl ServiceLauncherContext {
    pub fn startup_outcome(&self) -> Option<ServerSelfUpdateOutcome> {
        if self.role != ServiceChildRole::Active {
            return None;
        }
        let update = self.update.as_ref()?;
        let (status, id, from_version, target_version, reason) = match update {
            ServiceUpdate::Pending { .. } => return None,
            ServiceUpdate::Committed {
                id,
                from_version,
                target_version,
                reason,
            } => (
                ServerSelfUpdateOutcomeStatus::Committed,
                id,
                from_version,
                target_version,
                reason,
            ),
            ServiceUpdate::RolledBack {
                id,
                from_version,
                target_version,
                reason,
            } => (
                ServerSelfUpdateOutcomeStatus::RolledBack,
                id,
                from_version,
                target_version,
                reason,
            ),
            ServiceUpdate::Failed {
                id,
                from_version,
                target_version,
                reason,
            } => (
                ServerSelfUpdateOutcomeStatus::Failed,
                id,
                from_version,
                target_version,
                reason,
            ),
        };
        Some(ServerSelfUpdateOutcome {
            id: id.clone().into(),
            status,
            from_version: from_version.clone().into(),
            target_version: target_version.clone().into(),
            reason: reason.clone().map(Into::into),
        })
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawServiceLauncherContext {
    protocol: u32,
    #[serde(default)]
    role: Option<ServiceChildRole>,
    child_version: String,
    #[serde(default)]
    service_unit: Option<String>,
    #[serde(default)]
    update: Option<ServiceUpdate>,
}

pub fn parse_launcher_context(
    raw: &str,
    expected_child_version: Option<&str>,
) -> std::result::Result<ServiceLauncherContext, &'static str> {
    if raw.len() > MAX_IPC_FRAME_BYTES
        || !check_json_nesting_depth(raw.as_bytes(), MAX_IPC_JSON_DEPTH)
    {
        return Err("The service launcher supplied invalid startup context.");
    }
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|_| "The service launcher supplied invalid startup context.")?;
    let Some(protocol) = value.get("protocol").and_then(|v| v.as_u64()) else {
        return Err("The service launcher supplied invalid startup context.");
    };
    if !matches!(protocol, 3 | 4) {
        return Err("Unsupported service launcher protocol.");
    }
    if value.get("update").is_some_and(serde_json::Value::is_null)
        || value.get("role").is_some_and(serde_json::Value::is_null)
    {
        return Err("The service launcher supplied invalid startup context.");
    }
    let raw_context: RawServiceLauncherContext = serde_json::from_value(value)
        .map_err(|_| "The service launcher supplied invalid startup context.")?;
    let derived_role = match &raw_context.update {
        Some(ServiceUpdate::Pending { .. }) => ServiceChildRole::Trial,
        _ => ServiceChildRole::Active,
    };
    let context = ServiceLauncherContext {
        protocol: raw_context.protocol,
        role: raw_context.role.unwrap_or(derived_role),
        child_version: raw_context.child_version,
        service_unit: raw_context.service_unit,
        update: raw_context.update,
    };
    if !is_exact_service_version(&context.child_version) {
        return Err("The service launcher supplied invalid startup context.");
    }
    if let Some(expected) = expected_child_version
        && context.child_version != expected
    {
        return Err("The service launcher started a different t3 version.");
    }
    if context
        .service_unit
        .as_ref()
        .is_some_and(|s| s.trim().is_empty())
    {
        return Err("The service launcher supplied invalid startup context.");
    }
    match (&context.role, &context.update) {
        (
            ServiceChildRole::Trial,
            Some(ServiceUpdate::Pending {
                id,
                from_version,
                target_version,
                db_path,
            }),
        ) => {
            if id.trim().is_empty()
                || db_path.trim().is_empty()
                || target_version != &context.child_version
                || !compare_exact_service_versions(target_version, from_version)
                    .is_ok_and(|ord| ord == std::cmp::Ordering::Greater)
            {
                return Err("The service launcher supplied invalid startup context.");
            }
        }
        (ServiceChildRole::Trial, _) => {
            return Err("The service launcher supplied invalid startup context.");
        }
        (ServiceChildRole::Active, Some(ServiceUpdate::Pending { .. })) => {
            return Err("The service launcher supplied invalid startup context.");
        }
        (ServiceChildRole::Active, Some(update)) => {
            let (id, from, to, expected_active, reason) = match update {
                ServiceUpdate::Pending { .. } => unreachable!(),
                ServiceUpdate::Committed {
                    id,
                    from_version,
                    target_version,
                    reason,
                } => (id, from_version, target_version, target_version, reason),
                ServiceUpdate::RolledBack {
                    id,
                    from_version,
                    target_version,
                    reason,
                }
                | ServiceUpdate::Failed {
                    id,
                    from_version,
                    target_version,
                    reason,
                } => (id, from_version, target_version, from_version, reason),
            };
            if id.trim().is_empty()
                || reason.as_ref().is_some_and(|r| r.trim().is_empty())
                || expected_active != &context.child_version
                || !compare_exact_service_versions(to, from)
                    .is_ok_and(|ord| ord == std::cmp::Ordering::Greater)
            {
                return Err("The service launcher supplied invalid startup context.");
            }
        }
        (ServiceChildRole::Active, None) => {}
    }
    Ok(context)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ServiceLauncherChildMessage {
    #[serde(rename_all = "camelCase")]
    RequestUpdate {
        target_version: String,
        db_path: String,
    },
    #[serde(rename_all = "camelCase")]
    Prepared { update_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ServiceLauncherParentMessage {
    #[serde(rename_all = "camelCase")]
    UpdateAccepted {
        update_id: String,
    },
    #[serde(rename_all = "camelCase")]
    UpdateRejected {
        reason: String,
    },
    #[serde(rename_all = "camelCase")]
    Committed {
        update_id: String,
    },
    Stop,
}

pub fn decode_child_message(
    frame: &[u8],
) -> std::result::Result<ServiceLauncherChildMessage, IpcError> {
    if frame.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge);
    }
    if !check_json_nesting_depth(frame, MAX_IPC_JSON_DEPTH) {
        return Err(IpcError::NestingTooDeep);
    }
    let msg: ServiceLauncherChildMessage =
        serde_json::from_slice(frame).map_err(|_| IpcError::InvalidMessage)?;
    match &msg {
        ServiceLauncherChildMessage::RequestUpdate {
            target_version,
            db_path,
        } if target_version.trim().is_empty() || db_path.trim().is_empty() => {
            Err(IpcError::InvalidMessage)
        }
        ServiceLauncherChildMessage::Prepared { update_id } if update_id.trim().is_empty() => {
            Err(IpcError::InvalidMessage)
        }
        _ => Ok(msg),
    }
}

pub fn decode_parent_message(
    frame: &[u8],
) -> std::result::Result<ServiceLauncherParentMessage, IpcError> {
    if frame.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge);
    }
    if !check_json_nesting_depth(frame, MAX_IPC_JSON_DEPTH) {
        return Err(IpcError::NestingTooDeep);
    }
    let msg: ServiceLauncherParentMessage =
        serde_json::from_slice(frame).map_err(|_| IpcError::InvalidMessage)?;
    match &msg {
        ServiceLauncherParentMessage::UpdateAccepted { update_id }
        | ServiceLauncherParentMessage::Committed { update_id }
            if update_id.trim().is_empty() =>
        {
            Err(IpcError::InvalidMessage)
        }
        ServiceLauncherParentMessage::UpdateRejected { reason } if reason.trim().is_empty() => {
            Err(IpcError::InvalidMessage)
        }
        _ => Ok(msg),
    }
}

pub async fn read_bounded_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> std::result::Result<Option<Vec<u8>>, IpcError> {
    let first = reader.fill_buf().await.map_err(|_| IpcError::Io)?;
    if first.is_empty() {
        return Ok(None);
    }
    let mut buf = Vec::with_capacity(256);
    let read = tokio::time::timeout(
        Duration::from_secs(2),
        (&mut *reader)
            .take((MAX_IPC_FRAME_BYTES + 1) as u64)
            .read_until(b'\n', &mut buf),
    )
    .await
    .map_err(|_| IpcError::Io)?
    .map_err(|_| IpcError::Io)?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_IPC_FRAME_BYTES || !buf.ends_with(b"\n") {
        if !buf.ends_with(b"\n") && buf.len() > MAX_IPC_FRAME_BYTES {
            return Err(IpcError::FrameTooLarge);
        }
        if buf.len() > MAX_IPC_FRAME_BYTES {
            return Err(IpcError::FrameTooLarge);
        }
        return Err(IpcError::InvalidMessage);
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    if buf.is_empty() {
        return Err(IpcError::InvalidMessage);
    }
    if !check_json_nesting_depth(&buf, MAX_IPC_JSON_DEPTH) {
        return Err(IpcError::NestingTooDeep);
    }
    Ok(Some(buf))
}

pub async fn write_json_frame<W: AsyncWrite + Unpin, T: serde::Serialize>(
    writer: &mut W,
    message: &T,
) -> std::result::Result<(), IpcError> {
    let mut encoded = serde_json::to_vec(message).map_err(|_| IpcError::InvalidMessage)?;
    if encoded.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge);
    }
    encoded.push(b'\n');
    writer.write_all(&encoded).await.map_err(|_| IpcError::Io)?;
    writer.flush().await.map_err(|_| IpcError::Io)?;
    Ok(())
}

#[cfg(unix)]
pub struct IpcServer {
    dir: PathBuf,
    socket_path: PathBuf,
    listener: tokio::net::UnixListener,
    expected_uid: u32,
    expected_pid: Option<u32>,
}

#[cfg(unix)]
impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_dir(&self.dir);
    }
}

#[cfg(unix)]
impl IpcServer {
    pub fn bind(base_dir: &Path, expected_uid: u32) -> std::result::Result<Self, IpcError> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let runtime_dir = base_dir.join("runtime");
        let _ = DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&runtime_dir);
        use fs::DirBuilder;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let dir_name = format!(".ipc-{}", &nonce[..16]);
        let candidate_in_runtime = runtime_dir.join(&dir_name);
        let dir = if candidate_in_runtime.join("s").as_os_str().len() <= 96 {
            verify_strict_dir(&runtime_dir, expected_uid, false)?;
            candidate_in_runtime
        } else if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.join(&dir_name).join("s").as_os_str().len() <= 96)
            && verify_strict_dir(&xdg, expected_uid, true).is_ok()
        {
            xdg.join(&dir_name)
        } else {
            std::env::temp_dir().join(format!("t3ipc-{}", &nonce[..16]))
        };
        DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|_| IpcError::Io)?;
        verify_strict_dir(&dir, expected_uid, true)?;
        let socket_path = dir.join("s");
        let listener = match tokio::net::UnixListener::bind(&socket_path) {
            Ok(listener) => listener,
            Err(_) => {
                let _ = fs::remove_dir(&dir);
                return Err(IpcError::Io);
            }
        };
        if fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).is_err() {
            let _ = fs::remove_file(&socket_path);
            let _ = fs::remove_dir(&dir);
            return Err(IpcError::UnsafeSocketPermissions);
        }
        let meta = match fs::symlink_metadata(&socket_path) {
            Ok(meta) => meta,
            Err(_) => {
                let _ = fs::remove_file(&socket_path);
                let _ = fs::remove_dir(&dir);
                return Err(IpcError::Io);
            }
        };
        if meta.uid() != expected_uid || meta.permissions().mode() & 0o777 != 0o600 {
            let _ = fs::remove_file(&socket_path);
            let _ = fs::remove_dir(&dir);
            return Err(IpcError::UnsafeSocketPermissions);
        }
        Ok(Self {
            dir,
            socket_path,
            listener,
            expected_uid,
            expected_pid: None,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn with_expected_peer_uid(mut self, expected_uid: u32) -> Self {
        self.expected_uid = expected_uid;
        self
    }

    pub fn with_expected_peer_pid(mut self, expected_pid: u32) -> Self {
        self.expected_pid = Some(expected_pid);
        self
    }

    pub fn set_expected_peer_pid(&mut self, expected_pid: u32) {
        self.expected_pid = Some(expected_pid);
    }

    pub async fn accept_verified(&self) -> std::result::Result<tokio::net::UnixStream, IpcError> {
        let (stream, _) = self.listener.accept().await.map_err(|_| IpcError::Io)?;
        let cred = stream.peer_cred().map_err(|_| IpcError::UnauthorizedPeer)?;
        if cred.uid() != self.expected_uid {
            return Err(IpcError::UnauthorizedPeer);
        }
        if let Some(expected_pid) = self.expected_pid
            && cred.pid().and_then(|pid| u32::try_from(pid).ok()) != Some(expected_pid)
        {
            return Err(IpcError::UnauthorizedPeer);
        }
        Ok(stream)
    }

    pub async fn accept_verified_for_pid(
        &self,
        expected_pid: u32,
    ) -> std::result::Result<tokio::net::UnixStream, IpcError> {
        loop {
            let (stream, _) = self.listener.accept().await.map_err(|_| IpcError::Io)?;
            let Ok(cred) = stream.peer_cred() else {
                continue;
            };
            if cred.uid() == self.expected_uid
                && cred.pid().and_then(|pid| u32::try_from(pid).ok()) == Some(expected_pid)
            {
                return Ok(stream);
            }
        }
    }
}

#[cfg(unix)]
pub fn verify_strict_dir(
    path: &Path,
    expected_uid: u32,
    require_owner_only: bool,
) -> std::result::Result<(), IpcError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = fs::symlink_metadata(path).map_err(|_| IpcError::UnsafeSocketPermissions)?;
    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != expected_uid {
        return Err(IpcError::UnsafeSocketPermissions);
    }
    let mode = meta.permissions().mode() & 0o777;
    if require_owner_only {
        if mode & 0o077 != 0 {
            return Err(IpcError::UnsafeSocketPermissions);
        }
    } else if mode & 0o022 != 0 {
        return Err(IpcError::UnsafeSocketPermissions);
    }
    Ok(())
}

#[cfg(unix)]
pub async fn connect_verified_socket(
    socket_path: &Path,
    expected_uid: u32,
) -> std::result::Result<tokio::net::UnixStream, IpcError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let parent = socket_path
        .parent()
        .ok_or(IpcError::UnsafeSocketPermissions)?;
    verify_strict_dir(parent, expected_uid, true)?;
    let before =
        fs::symlink_metadata(socket_path).map_err(|_| IpcError::UnsafeSocketPermissions)?;
    if before.file_type().is_symlink()
        || !before.file_type().is_socket()
        || before.uid() != expected_uid
        || (before.permissions().mode() & 0o077 != 0)
    {
        return Err(IpcError::UnsafeSocketPermissions);
    }
    let stream = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::UnixStream::connect(socket_path),
    )
    .await
    .map_err(|_| IpcError::Disconnected)?
    .map_err(|_| IpcError::Disconnected)?;
    let cred = stream.peer_cred().map_err(|_| IpcError::UnauthorizedPeer)?;
    if cred.uid() != expected_uid {
        return Err(IpcError::UnauthorizedPeer);
    }
    let after = fs::symlink_metadata(socket_path).map_err(|_| IpcError::UnsafeSocketPermissions)?;
    if after.dev() != before.dev()
        || after.ino() != before.ino()
        || after.uid() != expected_uid
        || (after.permissions().mode() & 0o077 != 0)
    {
        return Err(IpcError::UnsafeSocketPermissions);
    }
    Ok(stream)
}

#[cfg(unix)]
pub fn verify_inherited_stream(
    stream: tokio::net::UnixStream,
    expected_uid: u32,
) -> std::result::Result<tokio::net::UnixStream, IpcError> {
    let cred = stream.peer_cred().map_err(|_| IpcError::UnauthorizedPeer)?;
    if cred.uid() != expected_uid {
        return Err(IpcError::UnauthorizedPeer);
    }
    Ok(stream)
}

struct ClientChannels {
    #[cfg(unix)]
    writer: Mutex<Option<tokio::net::unix::OwnedWriteHalf>>,
    request_lock: Mutex<()>,
    pending_request: std::sync::Mutex<Option<oneshot::Sender<UpdateResult<String>>>>,
    pending_commit: std::sync::Mutex<Option<oneshot::Sender<UpdateResult<String>>>>,
    connected: AtomicBool,
    stop_requested: AtomicBool,
    stop_notify: Notify,
    handoff: AtomicBool,
}

pub struct NativeLauncherClient {
    context: Option<ServiceLauncherContext>,
    channels: Option<Arc<ClientChannels>>,
    reader_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for NativeLauncherClient {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.reader_task.lock()
            && let Some(handle) = slot.take()
        {
            handle.abort();
        }
    }
}

impl NativeLauncherClient {
    pub fn unmanaged() -> Self {
        Self {
            context: None,
            channels: None,
            reader_task: std::sync::Mutex::new(None),
        }
    }

    pub fn managed(&self) -> bool {
        self.context.is_some() && self.channels.is_some()
    }

    pub fn stop_requested(&self) -> bool {
        self.channels
            .as_ref()
            .is_some_and(|c| c.stop_requested.load(Ordering::SeqCst))
    }

    pub async fn wait_stop(&self) {
        let Some(channels) = &self.channels else {
            std::future::pending::<()>().await;
            return;
        };
        loop {
            let notified = channels.stop_notify.notified();
            if channels.stop_requested.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    pub async fn from_environment(
        env: &BTreeMap<String, String>,
        current_version: &str,
    ) -> std::result::Result<Arc<Self>, String> {
        Self::from_environment_with_uid(env, current_version, current_euid()).await
    }

    pub async fn from_environment_with_uid(
        env: &BTreeMap<String, String>,
        current_version: &str,
        expected_uid: u32,
    ) -> std::result::Result<Arc<Self>, String> {
        Self::from_environment_and_inherited_stream(env, None, current_version, expected_uid).await
    }

    #[cfg(unix)]
    pub async fn from_environment_and_inherited_stream(
        env: &BTreeMap<String, String>,
        inherited_stream: Option<tokio::net::UnixStream>,
        current_version: &str,
        expected_uid: u32,
    ) -> std::result::Result<Arc<Self>, String> {
        let stream = if let Some(sock) = env
            .get(SERVICE_LAUNCHER_SOCKET_ENV)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(
                connect_verified_socket(Path::new(sock), expected_uid)
                    .await
                    .map_err(|e| e.safe_reason().to_owned())?,
            )
        } else if let Some(inherited) = inherited_stream {
            Some(
                verify_inherited_stream(inherited, expected_uid)
                    .map_err(|e| e.safe_reason().to_owned())?,
            )
        } else {
            None
        };

        let Some(stream) = stream else {
            return Ok(Arc::new(Self::unmanaged()));
        };
        let raw_ctx = env
            .get(SERVICE_LAUNCHER_CONTEXT_ENV)
            .ok_or_else(|| "The service launcher supplied invalid startup context.".to_owned())?;
        let context =
            parse_launcher_context(raw_ctx, Some(current_version)).map_err(str::to_owned)?;
        Ok(Self::from_stream_and_context(stream, context))
    }

    #[cfg(not(unix))]
    pub async fn from_environment_and_inherited_stream(
        _env: &BTreeMap<String, String>,
        _inherited_stream: Option<()>,
        _current_version: &str,
        _expected_uid: u32,
    ) -> std::result::Result<Arc<Self>, String> {
        Ok(Arc::new(Self::unmanaged()))
    }

    #[cfg(unix)]
    pub fn from_stream_and_context(
        stream: tokio::net::UnixStream,
        context: ServiceLauncherContext,
    ) -> Arc<Self> {
        let (read_half, write_half) = stream.into_split();
        let channels = Arc::new(ClientChannels {
            writer: Mutex::new(Some(write_half)),
            request_lock: Mutex::new(()),
            pending_request: std::sync::Mutex::new(None),
            pending_commit: std::sync::Mutex::new(None),
            connected: AtomicBool::new(true),
            stop_requested: AtomicBool::new(false),
            stop_notify: Notify::new(),
            handoff: AtomicBool::new(false),
        });
        let reader_channels = channels.clone();
        let handle = tokio::spawn(async move {
            let mut reader = BufReader::new(read_half);
            loop {
                match read_bounded_frame(&mut reader).await {
                    Ok(Some(frame)) => match decode_parent_message(&frame) {
                        Ok(ServiceLauncherParentMessage::UpdateAccepted { update_id }) => {
                            if let Ok(mut slot) = reader_channels.pending_request.lock()
                                && let Some(tx) = slot.take()
                            {
                                let _ = tx.send(Ok(update_id));
                            }
                        }
                        Ok(ServiceLauncherParentMessage::UpdateRejected { reason }) => {
                            if let Ok(mut slot) = reader_channels.pending_request.lock()
                                && let Some(tx) = slot.take()
                            {
                                let _ = tx.send(Err(update_error(reason)));
                            }
                        }
                        Ok(ServiceLauncherParentMessage::Committed { update_id }) => {
                            if let Ok(mut slot) = reader_channels.pending_commit.lock()
                                && let Some(tx) = slot.take()
                            {
                                let _ = tx.send(Ok(update_id));
                            }
                        }
                        Ok(ServiceLauncherParentMessage::Stop) => {
                            reader_channels.stop_requested.store(true, Ordering::SeqCst);
                            reader_channels.stop_notify.notify_waiters();
                        }
                        Err(err) => {
                            fail_pending(&reader_channels, err.safe_reason());
                            break;
                        }
                    },
                    Ok(None) => {
                        fail_pending(&reader_channels, "The service launcher disconnected.");
                        break;
                    }
                    Err(err) => {
                        fail_pending(&reader_channels, err.safe_reason());
                        break;
                    }
                }
            }
            reader_channels.connected.store(false, Ordering::SeqCst);
            if let Ok(mut writer) = reader_channels.writer.try_lock() {
                *writer = None;
            }
        });
        Arc::new(Self {
            context: Some(context),
            channels: Some(channels),
            reader_task: std::sync::Mutex::new(Some(handle)),
        })
    }

    #[cfg(unix)]
    async fn send_child_message(&self, msg: &ServiceLauncherChildMessage) -> UpdateResult<()> {
        let Some(channels) = &self.channels else {
            return Err(update_error("The service launcher is not connected."));
        };
        if !channels.connected.load(Ordering::SeqCst) {
            return Err(update_error("The service launcher disconnected."));
        }
        let mut guard = channels.writer.lock().await;
        let Some(writer) = guard.as_mut() else {
            return Err(update_error("The service launcher disconnected."));
        };
        if let Err(err) = write_json_frame(writer, msg).await {
            *guard = None;
            channels.connected.store(false, Ordering::SeqCst);
            return Err(update_error(err.safe_reason()));
        }
        Ok(())
    }
}

fn fail_pending(channels: &ClientChannels, reason: &str) {
    if let Ok(mut slot) = channels.pending_request.lock()
        && let Some(tx) = slot.take()
    {
        let _ = tx.send(Err(update_error(reason)));
    }
    if let Ok(mut slot) = channels.pending_commit.lock()
        && let Some(tx) = slot.take()
    {
        let _ = tx.send(Err(update_error(reason)));
    }
}

#[async_trait]
impl LauncherClient for NativeLauncherClient {
    fn protocol(&self) -> Option<u32> {
        self.context
            .as_ref()
            .filter(|_| self.managed())
            .map(|ctx| ctx.protocol)
    }

    fn startup_outcome(&self) -> Option<ServerSelfUpdateOutcome> {
        self.context
            .as_ref()
            .and_then(ServiceLauncherContext::startup_outcome)
    }

    async fn prepare_trial(
        &self,
        base_dir: &Path,
        search: &LauncherSearch,
    ) -> UpdateResult<Option<ServerSelfUpdateOutcome>> {
        let Some(ctx) = &self.context else {
            return Ok(None);
        };
        if ctx.role != ServiceChildRole::Trial {
            return Ok(None);
        }
        let Some(ServiceUpdate::Pending {
            id,
            from_version,
            target_version,
            ..
        }) = &ctx.update
        else {
            return Err(update_error(
                "The service launcher supplied invalid startup context.",
            ));
        };
        let Some(channels) = &self.channels else {
            return Err(update_error("The service launcher is not connected."));
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut slot = channels
                .pending_commit
                .lock()
                .map_err(|_| update_error("The service launcher state is unavailable."))?;
            *slot = Some(tx);
        }
        #[cfg(unix)]
        if let Err(err) = self
            .send_child_message(&ServiceLauncherChildMessage::Prepared {
                update_id: id.clone(),
            })
            .await
        {
            if let Ok(mut slot) = channels.pending_commit.lock() {
                *slot = None;
            }
            return Err(err);
        }
        let ack_id = match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(ack_id))) => ack_id,
            Ok(Ok(Err(err))) => return Err(err),
            Ok(Err(_)) => {
                return Err(update_error(
                    "The service launcher closed before committing the trial.",
                ));
            }
            Err(_) => {
                if let Ok(mut slot) = channels.pending_commit.lock() {
                    *slot = None;
                }
                return Err(update_error(
                    "The service launcher did not commit the prepared trial within 30 seconds.",
                ));
            }
        };
        if ack_id != *id {
            return Err(update_error(
                "The service launcher acknowledged a different trial update.",
            ));
        }
        let _ = repoint_launchers(base_dir, target_version, search);
        let _ = (base_dir, search);
        Ok(Some(ServerSelfUpdateOutcome {
            id: id.clone().into(),
            status: ServerSelfUpdateOutcomeStatus::Committed,
            from_version: from_version.clone().into(),
            target_version: target_version.clone().into(),
            reason: None,
        }))
    }

    async fn request_update(&self, version: &str, database: &Path) -> UpdateResult<String> {
        let Some(channels) = &self.channels else {
            return Err(update_error(
                "Remote updates require the T3 Code background service. Run `t3 service install` on the server machine.",
            ));
        };
        let _guard = channels.request_lock.lock().await;
        let (tx, rx) = oneshot::channel();
        {
            let mut slot = channels
                .pending_request
                .lock()
                .map_err(|_| update_error("The service launcher state is unavailable."))?;
            *slot = Some(tx);
        }
        #[cfg(unix)]
        if let Err(err) = self
            .send_child_message(&ServiceLauncherChildMessage::RequestUpdate {
                target_version: version.to_owned(),
                db_path: database.to_string_lossy().into_owned(),
            })
            .await
        {
            if let Ok(mut slot) = channels.pending_request.lock() {
                *slot = None;
            }
            return Err(err);
        }
        #[cfg(not(unix))]
        {
            let _ = (version, database);
            return Err(update_error("The service launcher is not connected."));
        }
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(update_error("The service launcher disconnected.")),
            Err(_) => {
                if let Ok(mut slot) = channels.pending_request.lock() {
                    *slot = None;
                }
                Err(update_error(
                    "The service launcher did not respond within 30 seconds.",
                ))
            }
        }
    }

    async fn handoff_accepted(&self) {
        if let Some(channels) = &self.channels {
            channels.handoff.store(true, Ordering::SeqCst);
        }
    }
}
