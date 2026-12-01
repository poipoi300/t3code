use crate::{Error, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub struct SelectionLockGuard {
    lock_dir: PathBuf,
    owner: String,
}

impl Drop for SelectionLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.lock_dir.join(&self.owner));
        let _ = fs::remove_dir(&self.lock_dir);
    }
}

fn boot_epoch_seconds() -> i64 {
    i64::try_from(sysinfo::System::boot_time()).unwrap_or(0)
}

fn process_is_dead(pid: i32) -> Result<bool> {
    if pid <= 0 {
        return Err(Error::Invalid);
    }
    #[cfg(target_os = "linux")]
    if !Path::new(&format!("/proc/{pid}")).exists() {
        return Ok(true);
    }
    let mut system = sysinfo::System::new();
    let sys_pid = sysinfo::Pid::from_u32(pid as u32);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[sys_pid]), true);
    Ok(system.process(sys_pid).is_none())
}

pub async fn acquire_service_selection_lock(selection_path: &Path) -> Result<SelectionLockGuard> {
    acquire_service_selection_lock_with_timeout(selection_path, Duration::from_secs(30)).await
}

pub async fn acquire_service_selection_lock_with_timeout(
    selection_path: &Path,
    timeout: Duration,
) -> Result<SelectionLockGuard> {
    let directory = selection_path.parent().ok_or(Error::Invalid)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .map_err(|_| Error::Io)?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(directory).map_err(|_| Error::Io)?;

    let mut lock_os = selection_path.as_os_str().to_os_string();
    lock_os.push(".selection-lock");
    let lock = PathBuf::from(lock_os);
    let owner = format!(
        "{}.{}.{}",
        std::process::id(),
        boot_epoch_seconds(),
        uuid::Uuid::new_v4()
    );
    let mut candidate_os = lock.as_os_str().to_os_string();
    candidate_os.push(format!(".{owner}"));
    let candidate = PathBuf::from(candidate_os);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&candidate)
            .map_err(|_| Error::Io)?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(candidate.join(&owner))
            .map_err(|_| Error::Io)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(&candidate).map_err(|_| Error::Io)?;
        fs::write(candidate.join(&owner), b"").map_err(|_| Error::Io)?;
    }

    let deadline = Instant::now() + timeout;
    let result = async {
        loop {
            match fs::rename(&candidate, &lock) {
                Ok(()) => {
                    return Ok(SelectionLockGuard {
                        lock_dir: lock,
                        owner,
                    });
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(_) => return Err(Error::Io),
            }
            let owners = match fs::read_dir(&lock) {
                Ok(entries) => entries
                    .filter_map(|entry| entry.ok().and_then(|e| e.file_name().into_string().ok()))
                    .collect::<Vec<_>>(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err(Error::Io),
            };
            if owners.len() == 1 {
                let previous = &owners[0];
                let mut parts = previous.split('.');
                let pid = parts
                    .next()
                    .and_then(|s| s.parse::<i32>().ok())
                    .filter(|p| *p > 0)
                    .ok_or(Error::Refused("invalid service selection lock owner"))?;
                let owner_boot = parts.next().and_then(|s| s.parse::<i64>().ok());
                let current_boot = boot_epoch_seconds();
                let from_earlier_boot =
                    owner_boot.is_some_and(|ob| current_boot > 0 && (ob - current_boot).abs() > 60);
                let dead = if from_earlier_boot {
                    true
                } else {
                    process_is_dead(pid)?
                };
                if dead {
                    let _ = fs::remove_file(lock.join(previous));
                }
            }
            let _ = fs::remove_dir(&lock);
            if Instant::now() >= deadline {
                return Err(Error::Refused("service selection is locked"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    .await;
    let _ = fs::remove_dir_all(&candidate);
    result
}
