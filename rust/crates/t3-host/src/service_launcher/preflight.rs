use std::{fs, path::Path, time::Duration};
use t3_persistence::{
    migrations::{LATEST_HEAD, MANIFEST, MINIMUM_SUPPORTED_HEAD},
    rusqlite::{self, OpenFlags},
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ServicePreflightOutput {
    #[serde(rename_all = "camelCase")]
    Ready {
        version: String,
        launcher_protocol: u32,
    },
    #[serde(rename_all = "camelCase")]
    Blocked { version: String, reason: String },
}

pub fn run_service_preflight(
    version: &str,
    database_path: &Path,
    launcher_protocol: i64,
) -> ServicePreflightOutput {
    if launcher_protocol != 3 && launcher_protocol != 4 {
        return ServicePreflightOutput::Blocked {
            version: version.into(),
            reason: format!(
                "This server's background service launcher predates remote updates (protocol {launcher_protocol}). Run `t3 update` once on the server machine to upgrade the service launcher."
            ),
        };
    }
    let protocol = launcher_protocol as u32;
    let metadata = match fs::metadata(database_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if fs::symlink_metadata(database_path).is_ok() {
                return blocked(
                    version,
                    "Could not inspect the server database before updating.",
                );
            }
            return ServicePreflightOutput::Ready {
                version: version.into(),
                launcher_protocol: protocol,
            };
        }
        Err(_) => {
            return blocked(
                version,
                "Could not inspect the server database before updating.",
            );
        }
    };
    if !metadata.is_file() {
        return blocked(
            version,
            "Could not inspect the server database before updating.",
        );
    }
    if metadata.len() == 0 {
        return ServicePreflightOutput::Ready {
            version: version.into(),
            launcher_protocol: protocol,
        };
    }
    match inspect_database(version, database_path) {
        Ok(()) => ServicePreflightOutput::Ready {
            version: version.into(),
            launcher_protocol: protocol,
        },
        Err(reason) => blocked(version, reason),
    }
}

fn blocked(version: &str, reason: impl Into<String>) -> ServicePreflightOutput {
    ServicePreflightOutput::Blocked {
        version: version.into(),
        reason: reason.into(),
    }
}

fn sqlite_immutable_uri(path: &Path) -> String {
    #[cfg(unix)]
    {
        use std::{fmt::Write as _, os::unix::ffi::OsStrExt};
        let bytes = path.as_os_str().as_bytes();
        let mut escaped = String::with_capacity(bytes.len() + 16);
        for &b in bytes {
            match b {
                b'%' => escaped.push_str("%25"),
                b'?' => escaped.push_str("%3f"),
                b'#' => escaped.push_str("%23"),
                b if b.is_ascii_alphanumeric()
                    || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':') =>
                {
                    escaped.push(b as char);
                }
                b => {
                    let _ = write!(escaped, "%{b:02x}");
                }
            }
        }
        format!("file:{escaped}?immutable=1")
    }
    #[cfg(not(unix))]
    {
        let raw = path.to_string_lossy().replace('\\', "/");
        let escaped = raw
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        if !escaped.starts_with('/') {
            format!("file:///{escaped}?immutable=1")
        } else {
            format!("file:{escaped}?immutable=1")
        }
    }
}

fn inspect_database(version: &str, database_path: &Path) -> std::result::Result<(), String> {
    let inspect_err = || "Could not inspect the server database before updating.".to_owned();
    let resolved = crate::service_launcher::resolve_database_target_path(database_path)
        .map_err(|_| inspect_err())?;
    let mut wal_os = resolved.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_exists = Path::new(&wal_os).exists();
    let base_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if !wal_exists && base_flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY) {
        rusqlite::Connection::open_with_flags(
            sqlite_immutable_uri(&resolved),
            base_flags | OpenFlags::SQLITE_OPEN_URI,
        )
    } else {
        rusqlite::Connection::open_with_flags(&resolved, base_flags)
    }
    .map_err(|_| inspect_err())?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let _ = conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_VDBE_OP, 1_000_000);
    let ledger_exists: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM sqlite_schema WHERE type = 'table' AND name = 'effect_sql_migrations'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| inspect_err())?;
    let has_other_tables: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM sqlite_schema WHERE type = 'table' AND name <> 'effect_sql_migrations'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| inspect_err())?;
    if !ledger_exists {
        if !has_other_tables {
            return Ok(());
        }
        return Err(format!(
            "This database predates the v2 migration baseline (head 0, minimum {MINIMUM_SUPPORTED_HEAD}). Run `t3 update` locally on the server machine first."
        ));
    }
    let mut stmt = conn
        .prepare("SELECT migration_id, name FROM effect_sql_migrations ORDER BY migration_id")
        .map_err(|_| inspect_err())?;
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|_| inspect_err())?
        .collect::<rusqlite::Result<_>>()
        .map_err(|_| inspect_err())?;
    if rows.is_empty() && !has_other_tables {
        return Ok(());
    }
    if rows.iter().any(|(id, _)| *id < 0) {
        return Err(inspect_err());
    }
    let ahead: Vec<String> = rows
        .iter()
        .filter(|(id, _)| *id > i64::from(LATEST_HEAD))
        .map(|(id, _)| id.to_string())
        .collect();
    if !ahead.is_empty() {
        return Err(format!(
            "Database has migration(s) {} ahead of t3@{version} (max {LATEST_HEAD}); refusing to downgrade database target.",
            ahead.join(", ")
        ));
    }
    let head = rows.last().map_or(0u32, |(id, _)| *id as u32);
    if rows
        .iter()
        .any(|(id, name)| matches!(*id, 53 | 54) && name == "OrchestrationV2")
    {
        return Err(
            "Database has an unmigrated v2 preview history that requires local reconciliation."
                .into(),
        );
    }
    if head < MINIMUM_SUPPORTED_HEAD {
        return Err(format!(
            "This database predates the v2 migration baseline (head {head}, minimum {MINIMUM_SUPPORTED_HEAD}). Run `t3 update` locally on the server machine first."
        ));
    }
    let divergent: Vec<String> = MANIFEST
        .iter()
        .filter_map(|&(id, expected_name)| {
            if id < 55 || id > head {
                return None;
            }
            let recorded = rows.iter().find(|(rid, _)| *rid == i64::from(id));
            if recorded.is_some_and(|(_, name)| name == expected_name) {
                return None;
            }
            Some(format!(
                "{id}_{expected_name} (recorded: {})",
                recorded.map_or("nothing", |(_, name)| name.as_str())
            ))
        })
        .collect();
    if !divergent.is_empty() {
        return Err(format!(
            "Database migration history diverges from t3@{version}: {}.",
            divergent.join(", ")
        ));
    }
    Ok(())
}
