pub mod backup;
pub mod ipc;
pub mod lock;
pub mod preflight;
pub mod supervisor;

pub use backup::*;
pub use ipc::*;
pub use lock::*;
pub use preflight::*;
pub use supervisor::*;

use crate::{Error, Result};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Debug, Clone)]
pub struct ServicePlan {
    pub program: Vec<String>,
    pub base_dir: String,
    pub log_path: String,
    pub install_bin_dir: Option<String>,
}
fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
fn systemd(value: &str) -> String {
    let escaped = value.replace('%', "%%");
    if escaped
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '\\'))
    {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        escaped
    }
}
pub fn render_systemd(plan: &ServicePlan) -> Result<String> {
    if plan.program.is_empty()
        || plan.program[0]
            .chars()
            .any(|c| c.is_control() || matches!(c, '\'' | '"' | '\\'))
    {
        return Err(Error::Refused("unsupported service executable path"));
    }
    let mut lines = vec![
        "[Unit]".into(),
        "Description=T3 Code server".into(),
        "StartLimitIntervalSec=300".into(),
        "StartLimitBurst=5".into(),
        "".into(),
        "[Service]".into(),
        "Type=simple".into(),
        "WorkingDirectory=%h".into(),
        format!("Environment=T3CODE_HOME={}", systemd(&plan.base_dir)),
    ];
    if let Some(bin) = &plan.install_bin_dir {
        lines.push(format!(
            "Environment=T3CODE_INSTALL_BIN_DIR={}",
            systemd(bin)
        ));
    }
    lines.extend([
        "Environment=T3_BOOT_SERVICE_UNIT=t3code.service".into(),
        format!(
            "ExecStart={}",
            plan.program
                .iter()
                .map(|s| systemd(s))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        "KillMode=mixed".into(),
        "OOMPolicy=continue".into(),
        "Restart=always".into(),
        "RestartSec=5".into(),
        "CPUWeight=1000".into(),
        "IOWeight=1000".into(),
        "MemoryLow=1536M".into(),
        "OOMScoreAdjust=100".into(),
        "ManagedOOMPreference=avoid".into(),
        format!("StandardOutput=append:{}", plan.log_path.replace('%', "%%")),
        format!("StandardError=append:{}", plan.log_path.replace('%', "%%")),
        "".into(),
        "[Install]".into(),
        "WantedBy=default.target".into(),
        "".into(),
    ]);
    Ok(lines.join("\n"))
}
pub fn render_launchd(plan: &ServicePlan, home: &str, path: &str) -> String {
    let mut lines=vec!["<?xml version=\"1.0\" encoding=\"UTF-8\"?>".into(),"<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">".into(),"<plist version=\"1.0\">".into(),"<dict>".into(),"  <key>Label</key>".into(),"  <string>com.t3tools.t3code.service</string>".into(),"  <key>ProgramArguments</key>".into(),"  <array>".into()];
    lines.extend(
        plan.program
            .iter()
            .map(|a| format!("    <string>{}</string>", xml(a))),
    );
    lines.extend([
        "  </array>".into(),
        "  <key>EnvironmentVariables</key>".into(),
        "  <dict>".into(),
        "    <key>PATH</key>".into(),
        format!("    <string>{}</string>", xml(path)),
        "    <key>T3CODE_HOME</key>".into(),
        format!("    <string>{}</string>", xml(&plan.base_dir)),
    ]);
    if let Some(bin) = &plan.install_bin_dir {
        lines.extend([
            "    <key>T3CODE_INSTALL_BIN_DIR</key>".into(),
            format!("    <string>{}</string>", xml(bin)),
        ]);
    }
    lines.extend([
        "    <key>T3_BOOT_SERVICE_UNIT</key>".into(),
        "    <string>com.t3tools.t3code.service.plist</string>".into(),
        "  </dict>".into(),
        "  <key>WorkingDirectory</key>".into(),
        format!("  <string>{}</string>", xml(home)),
        "  <key>RunAtLoad</key>".into(),
        "  <true/>".into(),
        "  <key>KeepAlive</key>".into(),
        "  <true/>".into(),
        "  <key>ThrottleInterval</key>".into(),
        "  <integer>5</integer>".into(),
        "  <key>ExitTimeOut</key>".into(),
        "  <integer>90</integer>".into(),
        "  <key>ProcessType</key>".into(),
        "  <string>Interactive</string>".into(),
        "  <key>StandardOutPath</key>".into(),
        format!("  <string>{}</string>", xml(&plan.log_path)),
        "  <key>StandardErrorPath</key>".into(),
        format!("  <string>{}</string>", xml(&plan.log_path)),
        "</dict>".into(),
        "</plist>".into(),
        "".into(),
    ]);
    lines.join("\n")
}
fn windows_argument(value: &str) -> Result<String> {
    if value.contains(['"', '\0', '\r', '\n']) {
        return Err(Error::Invalid);
    }
    let trailing = value.chars().rev().take_while(|c| *c == '\\').count();
    Ok(format!("\"{value}{}\"", "\\".repeat(trailing)))
}
pub fn render_windows_task(
    plan: &ServicePlan,
    user: &str,
    home: &str,
    conhost: &str,
) -> Result<String> {
    let mut arguments = plan.program.clone();
    arguments.extend([
        "--base-dir".into(),
        plan.base_dir.clone(),
        "--log-file".into(),
        plan.log_path.clone(),
        "--service-unit".into(),
        "t3code-task.xml".into(),
    ]);
    let arguments = arguments
        .iter()
        .map(|a| windows_argument(a))
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    Ok(format!(
        "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n  <RegistrationInfo>\n    <Description>T3 Code server</Description>\n  </RegistrationInfo>\n  <Triggers>\n    <LogonTrigger>\n      <UserId>{user}</UserId>\n    </LogonTrigger>\n    <TimeTrigger>\n      <StartBoundary>2000-01-01T00:00:00</StartBoundary>\n      <Repetition>\n        <Interval>PT1M</Interval>\n      </Repetition>\n    </TimeTrigger>\n  </Triggers>\n  <Principals>\n    <Principal id=\"Author\">\n      <UserId>{user}</UserId>\n      <LogonType>InteractiveToken</LogonType>\n      <RunLevel>LeastPrivilege</RunLevel>\n    </Principal>\n  </Principals>\n  <Settings>\n    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n    <Priority>5</Priority>\n  </Settings>\n  <Actions Context=\"Author\">\n    <Exec>\n      <Command>{conhost}</Command>\n      <Arguments>--headless {arguments}</Arguments>\n      <WorkingDirectory>{home}</WorkingDirectory>\n    </Exec>\n  </Actions>\n</Task>\n",
        user = xml(user),
        conhost = xml(conhost),
        arguments = xml(&arguments),
        home = xml(home)
    ))
}
pub fn service_task_name(domain: &str, user: &str) -> String {
    format!("t3code-{domain}-{user}")
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceState {
    pub protocol: u8,
    pub active_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<ServiceUpdate>,
}
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum ServiceUpdate {
    #[serde(rename_all = "camelCase")]
    Pending {
        id: String,
        from_version: String,
        target_version: String,
        db_path: String,
    },
    #[serde(rename_all = "camelCase")]
    Committed {
        id: String,
        from_version: String,
        target_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    RolledBack {
        id: String,
        from_version: String,
        target_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Failed {
        id: String,
        from_version: String,
        target_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}
pub fn is_exact_service_version(version: &str) -> bool {
    static PATTERN: std::sync::LazyLock<std::result::Result<regex::Regex, regex::Error>> =
        std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-(?:0|[1-9]\d*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$",
            )
        });
    PATTERN
        .as_ref()
        .is_ok_and(|pattern| pattern.is_match(version))
}
pub fn compare_exact_service_versions(left: &str, right: &str) -> Result<std::cmp::Ordering> {
    use std::cmp::Ordering;
    if !is_exact_service_version(left) || !is_exact_service_version(right) {
        return Err(Error::Invalid);
    }
    fn parts(version: &str) -> (&str, Option<&str>) {
        let plain = version.split('+').next().unwrap_or(version);
        plain
            .split_once('-')
            .map_or((plain, None), |(core, pre)| (core, Some(pre)))
    }
    fn numeric(a: &str, b: &str) -> Ordering {
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    }
    let (a, ap) = parts(left);
    let (b, bp) = parts(right);
    for (a, b) in a.split('.').zip(b.split('.')) {
        let order = numeric(a, b);
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    let (ap, bp) = match (ap, bp) {
        (None, None) => return Ok(Ordering::Equal),
        (None, Some(_)) => return Ok(Ordering::Greater),
        (Some(_), None) => return Ok(Ordering::Less),
        (Some(a), Some(b)) => (a, b),
    };
    let mut a = ap.split('.');
    let mut b = bp.split('.');
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ok(Ordering::Equal),
            (None, Some(_)) => return Ok(Ordering::Less),
            (Some(_), None) => return Ok(Ordering::Greater),
            (Some(a), Some(b)) => {
                let an = a.bytes().all(|b| b.is_ascii_digit());
                let bn = b.bytes().all(|b| b.is_ascii_digit());
                let order = match (an, bn) {
                    (true, true) => numeric(a, b),
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    _ => a.cmp(b),
                };
                if order != Ordering::Equal {
                    return Ok(order);
                }
            }
        }
    }
}
pub fn parse_service_state(raw: &str) -> Result<ServiceState> {
    if raw.len() > MAX_IPC_FRAME_BYTES
        || !check_json_nesting_depth(raw.as_bytes(), MAX_IPC_JSON_DEPTH)
    {
        return Err(Error::Refused("service state is invalid or unsupported"));
    }
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|_| Error::Refused("service state is invalid or unsupported"))?;
    let mut state: ServiceState = serde_json::from_value(value.clone())
        .map_err(|_| Error::Refused("service state is invalid or unsupported"))?;
    if state.protocol == 2
        && value.as_object().is_some_and(|m| m.len() == 2)
        && state.update.is_none()
        && is_exact_service_version(&state.active_version)
    {
        state.protocol = 4;
        return Ok(state);
    }
    if !matches!(state.protocol, 3 | 4)
        || !is_exact_service_version(&state.active_version)
        || value.get("update").is_some_and(serde_json::Value::is_null)
    {
        return Err(Error::Refused("service state is invalid or unsupported"));
    }
    if let Some(update) = &state.update {
        let (id, from, to, expected, reason) = match update {
            ServiceUpdate::Pending {
                id,
                from_version,
                target_version,
                db_path,
            } => {
                if db_path.trim().is_empty() || !Path::new(db_path).is_absolute() {
                    return Err(Error::Invalid);
                }
                (id, from_version, target_version, from_version, None)
            }
            ServiceUpdate::Committed {
                id,
                from_version,
                target_version,
                reason,
            } => (
                id,
                from_version,
                target_version,
                target_version,
                reason.as_ref(),
            ),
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
            } => (
                id,
                from_version,
                target_version,
                from_version,
                reason.as_ref(),
            ),
        };
        if id.trim().is_empty()
            || reason.is_some_and(|s| s.trim().is_empty())
            || expected != &state.active_version
            || compare_exact_service_versions(to, from)? != std::cmp::Ordering::Greater
        {
            return Err(Error::Refused("service state is contradictory"));
        }
    }
    state.protocol = 4;
    Ok(state)
}
pub fn read_service_state(path: &Path) -> Result<ServiceState> {
    parse_service_state(&fs::read_to_string(path).map_err(|_| Error::Io)?)
}
pub fn write_service_state(path: &Path, state: &ServiceState) -> Result<()> {
    use std::io::Write;
    let encoded = t3_contracts::stored::to_value(state).map_err(|_| Error::Invalid)?;
    let contents = serde_json::to_string_pretty(&encoded).map_err(|_| Error::Invalid)? + "\n";
    parse_service_state(&contents)?;
    let parent = path.parent().ok_or(Error::Invalid)?;
    fs::create_dir_all(parent).map_err(|_| Error::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|_| Error::Io)?;
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| Error::Io)?;
    temp.write_all(contents.as_bytes()).map_err(|_| Error::Io)?;
    temp.as_file().sync_all().map_err(|_| Error::Io)?;
    temp.persist(path).map_err(|_| Error::Io)?;
    #[cfg(unix)]
    {
        std::fs::File::open(parent)
            .map_err(|_| Error::Io)?
            .sync_all()
            .map_err(|_| Error::Io)?;
    }
    Ok(())
}
pub fn service_task_is_disabled(xml: &str) -> bool {
    xml.split_once("<Settings>")
        .and_then(|(_, tail)| tail.split_once("</Settings>"))
        .is_some_and(|(settings, _)| settings.contains("<Enabled>false</Enabled>"))
}
pub fn disabled_service_task(xml: &str) -> String {
    if service_task_is_disabled(xml) {
        xml.into()
    } else {
        xml.replacen(
            "  </Settings>",
            "    <Enabled>false</Enabled>\n  </Settings>",
            1,
        )
    }
}
pub fn repoint_service_unit(contents: &str, version: &str) -> Result<String> {
    if !is_exact_service_version(version) {
        return Err(Error::Invalid);
    }
    static PATTERNS: std::sync::LazyLock<Vec<regex::Regex>> = std::sync::LazyLock::new(|| {
        [
            r#"(?m)^(ExecStart=.*?[\\/]runtime[\\/]versions[\\/])([^\\/\s"]+)([\\/]t3["\s])"#,
            r#"(<string>[^<]*?[\\/]runtime[\\/]versions[\\/])([^\\/<]+)([\\/]t3</string>\s*<string>__service-launcher</string>)"#,
            r#"(<Arguments>--headless "[^"<]*?[\\/]runtime[\\/]versions[\\/])([^\\/"<]+)([\\/]t3\.exe" "__service-launcher")"#,
        ]
        .into_iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect()
    });
    for pattern in PATTERNS.iter() {
        let Some(captures) = pattern.captures(contents) else {
            continue;
        };
        let (Some(whole), Some(prefix), Some(current), Some(suffix)) = (
            captures.get(0),
            captures.get(1),
            captures.get(2),
            captures.get(3),
        ) else {
            continue;
        };
        if is_exact_service_version(current.as_str())
            && compare_exact_service_versions(current.as_str(), version)
                .is_ok_and(|ord| ord != std::cmp::Ordering::Less)
        {
            return Ok(contents.to_owned());
        }
        let mut out = String::with_capacity(contents.len() + version.len());
        out.push_str(&contents[..whole.start()]);
        out.push_str(prefix.as_str());
        out.push_str(version);
        out.push_str(suffix.as_str());
        out.push_str(&contents[whole.end()..]);
        return Ok(out);
    }
    Ok(contents.to_owned())
}

pub fn read_service_environment(
    base: &Path,
    inherited: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let raw = match fs::read_to_string(base.join("service.env")) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(inherited.clone()),
        Err(_) => return Err(Error::Io),
    };
    let mut result = inherited.clone();
    for (name, value) in parse_environment(&raw) {
        let name = name.trim();
        if name.is_empty()
            || !name
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || i > 0 && b.is_ascii_digit())
            || [
                "PATH",
                "T3CODE_HOME",
                "T3_BOOT_SERVICE_UNIT",
                "T3_SERVICE_LAUNCHER_CONTEXT",
                "T3_SERVICE_LAUNCHER_SOCKET",
                "NODE_CHANNEL_FD",
                "NODE_CHANNEL_SERIALIZATION_MODE",
                "LD_PRELOAD",
                "LD_LIBRARY_PATH",
                "DYLD_INSERT_LIBRARIES",
            ]
            .contains(&name.to_ascii_uppercase().as_str())
        {
            continue;
        }
        result.insert(name.into(), value);
    }
    Ok(result)
}
fn parse_environment(raw: &str) -> Vec<(String, String)> {
    let raw = raw.replace("\r\n", "\n");
    let mut remaining = raw.as_str();
    let mut entries = Vec::new();
    while !remaining.is_empty() {
        remaining = remaining.trim_start();
        if remaining.is_empty() {
            break;
        }
        if remaining.starts_with('#') {
            remaining = remaining.split_once('\n').map_or("", |(_, rest)| rest);
            continue;
        }
        let line_end = remaining.find('\n').unwrap_or(remaining.len());
        let line = &remaining[..line_end];
        let Some(equals) = line.find('=') else {
            remaining = remaining.get(line_end + 1..).unwrap_or("");
            continue;
        };
        let name = line[..equals]
            .trim()
            .strip_prefix("export ")
            .unwrap_or(line[..equals].trim())
            .trim()
            .to_owned();
        let value = remaining[equals + 1..].trim_start_matches([' ', '\t']);
        let quote = value
            .chars()
            .next()
            .filter(|c| matches!(c, '\'' | '"' | '`'));
        if let Some(quote) = quote
            && let Some(end) = value[1..].find(quote)
        {
            let contents = &value[1..end + 1];
            let contents = if quote == '"' {
                contents.replace("\\n", "\n")
            } else {
                contents.to_owned()
            };
            entries.push((name, contents));
            remaining = value[end + 2..]
                .split_once('\n')
                .map_or("", |(_, rest)| rest);
        } else {
            let (end, rest) = value.split_once('\n').unwrap_or((value, ""));
            entries.push((name, end.split('#').next().unwrap_or("").trim().to_owned()));
            remaining = rest;
        }
    }
    entries
}

#[async_trait::async_trait]
pub trait BackupCopy: Send + Sync {
    /// Return false for unsupported/failed cloning; cancellation must abort the owned child.
    async fn try_clone(
        &self,
        source: &Path,
        destination: &Path,
        cancel: t3_process::CancellationToken,
    ) -> Result<bool>;
}
pub struct NativeBackupCopy;
#[async_trait::async_trait]
impl BackupCopy for NativeBackupCopy {
    async fn try_clone(
        &self,
        source: &Path,
        destination: &Path,
        cancel: t3_process::CancellationToken,
    ) -> Result<bool> {
        if cancel.is_cancelled() {
            return Err(Error::Refused("service is stopping"));
        }
        if cfg!(windows) {
            return Ok(false);
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::MetadataExt;
            if fs::metadata(destination).is_ok_and(|m| m.nlink() > 1) {
                return Ok(false);
            }
        }
        let flag = if cfg!(target_os = "macos") {
            "-c"
        } else {
            "--reflink=auto"
        };
        let mut options = t3_process::ProcessOptions::new("cp").args([
            std::ffi::OsStr::new(flag),
            source.as_os_str(),
            destination.as_os_str(),
        ]);
        options.cancellation = cancel.clone();
        options.timeout = None;
        options.check_exit = false;
        options.max_output_bytes = 64 * 1024;
        let result = t3_process::run(options).await;
        if cancel.is_cancelled() {
            return Err(Error::Refused("service is stopping"));
        }
        Ok(result.is_ok_and(|r| r.code == Some(0)))
    }
}
#[async_trait::async_trait]
pub trait TrialHost: Send + Sync {
    /// Start only the selected, preflighted child through the launcher's owned IPC channel.
    async fn start_trial(&self, pending: &ServiceUpdate) -> Result<()>;
}
/// Called by launcher recovery after its current child has stopped. A stop leaves
/// durable pending state untouched; the next launcher start can retry that update.
pub async fn prepare_and_start_trial(
    base: &Path,
    state: &ServiceState,
    copy: &dyn BackupCopy,
    host: &dyn TrialHost,
    cancel: t3_process::CancellationToken,
) -> Result<bool> {
    prepare_and_start_trial_with_uid(
        base,
        state,
        copy,
        host,
        cancel,
        crate::pinned_runtime::current_euid(),
    )
    .await
}

pub async fn prepare_and_start_trial_with_uid(
    base: &Path,
    state: &ServiceState,
    copy: &dyn BackupCopy,
    host: &dyn TrialHost,
    cancel: t3_process::CancellationToken,
    expected_uid: u32,
) -> Result<bool> {
    let pending = state.update.as_ref().ok_or(Error::Invalid)?;
    let ServiceUpdate::Pending { id, db_path, .. } = pending else {
        return Err(Error::Invalid);
    };
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::Invalid);
    }
    let db_path_ref = Path::new(db_path);
    validate_managed_database_path(base, db_path_ref)?;
    let resolved_db = resolve_database_target_path(db_path_ref)?;
    let root = base.join("runtime/db-backup");
    let backup = root.join(id);
    let staging = root.join(format!("{id}.staging"));
    crate::pinned_runtime::ensure_private_directory(&root, expected_uid).map_err(|_| Error::Io)?;
    let backup_complete = if backup.try_exists().map_err(|_| Error::Io)? {
        if !crate::service_launcher::backup::direct_backup_child(&root, &backup)? {
            return Err(Error::Refused("database backup is missing"));
        }
        let has_main = fs::symlink_metadata(backup.join("database"))
            .is_ok_and(|meta| meta.file_type().is_file());
        if !has_main {
            if backup
                .join(".restore-pending")
                .try_exists()
                .map_err(|_| Error::Io)?
            {
                return Err(Error::Refused("database backup is incomplete"));
            }
            fs::remove_dir_all(&backup).map_err(|_| Error::Io)?;
            false
        } else {
            true
        }
    } else {
        false
    };
    if !backup_complete {
        if staging.try_exists().map_err(|_| Error::Io)? {
            if !crate::service_launcher::backup::direct_backup_child(&root, &staging)? {
                return Err(Error::Refused("backup staging is a symbolic link"));
            }
            fs::remove_dir_all(&staging).map_err(|_| Error::Io)?;
        }
        fs::create_dir(&staging).map_err(|_| Error::Io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o700))
                .map_err(|_| Error::Io)?;
        }
        let result = async {
            for suffix in ["", "-wal", "-shm"] {
                if cancel.is_cancelled() {
                    return Err(Error::Refused("service is stopping"));
                }
                let mut src_os = resolved_db.as_os_str().to_os_string();
                src_os.push(suffix);
                let source = std::path::PathBuf::from(src_os);
                if !suffix.is_empty() && !source.try_exists().map_err(|_| Error::Io)? {
                    continue;
                }
                let destination = staging.join(format!("database{suffix}"));
                let cloned = copy
                    .try_clone(&source, &destination, cancel.clone())
                    .await?;
                if cancel.is_cancelled() {
                    return Err(Error::Refused("service is stopping"));
                }
                if !cloned {
                    let target = destination.clone();
                    tokio::task::spawn_blocking(move || fs::copy(source, target))
                        .await
                        .map_err(|_| Error::Service)?
                        .map_err(|_| Error::Io)?;
                }
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&destination)
                    .map_err(|_| Error::Io)?
                    .sync_all()
                    .map_err(|_| Error::Io)?;
            }
            if cancel.is_cancelled() {
                return Err(Error::Refused("service is stopping"));
            }
            fs::rename(&staging, &backup).map_err(|_| Error::Io)?;
            #[cfg(unix)]
            fs::File::open(&root)
                .map_err(|_| Error::Io)?
                .sync_all()
                .map_err(|_| Error::Io)?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let _ = fs::remove_dir_all(&staging);
            if cancel.is_cancelled() {
                return Ok(false);
            }
            return Err(error);
        }
    }
    if cancel.is_cancelled() {
        return Ok(false);
    }
    host.start_trial(pending).await?;
    Ok(true)
}
