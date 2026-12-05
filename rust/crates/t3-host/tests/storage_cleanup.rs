use async_trait::async_trait;
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
};
use t3_contracts::{orchestration_v2::OrchestrationV2ThreadShell, settings::*};
use t3_host::{
    Result,
    background::Clock,
    occupancy::{Hold, Occupant, ProcFs, ProcessInspector, Scan, Skipped},
    storage_cleanup::*,
};
use tokio::sync::{Mutex, OwnedMutexGuard};
struct Time(AtomicI64);
impl Clock for Time {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}
/// What the next scans do instead of answering.
enum Fault {
    Fail,
    /// Block until the gate opens, as a scan that never finishes would.
    Hang(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>),
}
/// Opens the gate when dropped, so a failed assertion cannot leave a scan blocked forever and the
/// runtime waiting for it.
struct OpenOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
    }
}
type ScanAction = Box<dyn FnOnce(&Path) + Send>;
/// The process table: no process holds anything until a test sets `occupant`.
#[derive(Default)]
struct Processes {
    occupant: std::sync::Mutex<Option<Occupant>>,
    skipped: std::sync::Mutex<Vec<Skipped>>,
    fault: std::sync::Mutex<Option<Fault>>,
    deadline: std::sync::Mutex<Option<std::time::Duration>>,
    scans: std::sync::Mutex<Vec<std::path::PathBuf>>,
    /// A mount point the scan reports inside every folder it is asked about.
    mount: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// Read the real process table and mounts instead of answering from the fields above.
    real: AtomicBool,
    /// During the next scan, replace the folder with a link to this path, as a process that
    /// races the sweep could.
    swap_for_link_to: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// Set when the host hands out a removal permit.
    permitted: AtomicBool,
    /// Runs once, during the first scan under the permit: the last check before the delete.
    during_final_scan: std::sync::Mutex<Option<ScanAction>>,
}
impl ProcessInspector for Processes {
    fn find_occupant(&self, folder: &Path) -> std::io::Result<Option<Occupant>> {
        Ok(self.scan(folder)?.occupant)
    }
    fn scan(&self, folder: &Path) -> std::io::Result<Scan> {
        self.scans.lock().unwrap().push(folder.into());
        #[cfg(unix)]
        if let Some(target) = self.swap_for_link_to.lock().unwrap().take() {
            std::fs::rename(folder, folder.with_file_name("moved-aside")).unwrap();
            std::os::unix::fs::symlink(target, folder).unwrap();
        }
        if self.permitted.load(Ordering::SeqCst)
            && let Some(act) = self.during_final_scan.lock().unwrap().take()
        {
            act(folder);
        }
        if self.real.load(Ordering::SeqCst) {
            return ProcFs::new().scan(folder);
        }
        match &*self.fault.lock().unwrap() {
            Some(Fault::Fail) => return Err(std::io::Error::other("the process table is gone")),
            Some(Fault::Hang(gate)) => {
                let gate = gate.clone();
                let mut open = gate.0.lock().unwrap();
                while !*open {
                    open = gate.1.wait(open).unwrap();
                }
            }
            None => {}
        }
        let skipped = self.skipped.lock().unwrap().clone();
        Ok(Scan {
            occupant: self.occupant.lock().unwrap().clone(),
            skipped: skipped.len() + 2,
            skipped_own_user: skipped,
            namespaces: 1,
            mounted_inside: self
                .mount
                .lock()
                .unwrap()
                .as_ref()
                .map(|mount| folder.join(mount)),
        })
    }
}
struct Host {
    processes: Arc<Processes>,
    state: Mutex<CleanupSnapshot>,
    lease: Arc<Mutex<()>>,
    open_terminal_on_lease: AtomicBool,
    snapshot_reads: AtomicUsize,
    lease_acquisitions: AtomicUsize,
    lease_requested: tokio::sync::Notify,
    pr_lookups: AtomicUsize,
    pr_path: Mutex<Option<std::path::PathBuf>>,
    disable_after_snapshot_under_lease: AtomicBool,
    lease_change: Mutex<Option<&'static str>>,
    pull_request: Mutex<Option<MergedPullRequest>>,
    unavailable: Mutex<Option<&'static str>>,
    scheduled: Mutex<BTreeSet<t3_contracts::base_schemas::ThreadId>>,
    /// The Git executable every checkout handle runs, when a test observes or races launches.
    git_program: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// Runs once, when the sweep re-reads settings under the permit, before the first command
    /// that follows (`git clean` when tracked changes are the keep rule).
    after_settings: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
#[async_trait]
impl CleanupHost for Host {
    async fn snapshot(&self) -> Result<CleanupSnapshot> {
        self.snapshot_reads.fetch_add(1, Ordering::SeqCst);
        if let Some(source) = *self.unavailable.lock().await {
            return Err(t3_host::Error::Refused(source));
        }
        let mut state = self.state.lock().await;
        let snapshot = state.clone();
        if self.lease_acquisitions.load(Ordering::SeqCst) > 0
            && self
                .disable_after_snapshot_under_lease
                .swap(false, Ordering::SeqCst)
        {
            state.settings.storage_cleanup.worktree_after_days = None;
        }
        Ok(snapshot)
    }
    async fn enabled_scheduled_threads(
        &self,
    ) -> Result<BTreeSet<t3_contracts::base_schemas::ThreadId>> {
        Ok(self.scheduled.lock().await.clone())
    }
    async fn storage_cleanup_settings(&self) -> Result<StorageCleanupSettings> {
        Ok(self.state.lock().await.settings.storage_cleanup.clone())
    }
    async fn acquire_workspace_lease(&self, path: &Path) -> Result<OwnedMutexGuard<()>> {
        self.lease_acquisitions.fetch_add(1, Ordering::SeqCst);
        self.processes.permitted.store(true, Ordering::SeqCst);
        self.lease_requested.notify_one();
        if let Some(change) = self.lease_change.lock().await.take() {
            let mut state = self.state.lock().await;
            match change {
                "unavailable" => {
                    *self.unavailable.lock().await = Some("provider sessions unavailable");
                }
                "ancestor" => {
                    state.threads[1].shell.status =
                        t3_contracts::orchestration_v2::OrchestrationV2ShellThreadStatus::Running
                }
                "settings" => state.settings.storage_cleanup.worktree_after_days = None,
                "thread" => {
                    state.threads[0].shell.active_run_id = Some(t3_contracts::base_schemas::RunId(
                        "started-during-check".into(),
                    ))
                }
                "deletion" => {
                    let id = state.threads[0].shell.id.clone();
                    state.pending_deletion_threads.insert(id);
                }
                _ => unreachable!(),
            }
        }
        if self.open_terminal_on_lease.swap(false, Ordering::SeqCst) {
            self.state.lock().await.terminal_paths.push(path.into());
        }
        Ok(self.lease.clone().lock_owned().await)
    }
    async fn branch_pull_request(
        &self,
        git: &t3_git::Git,
        _: &str,
    ) -> Result<Option<MergedPullRequest>> {
        *self.pr_path.lock().await = Some(git.cwd().into());
        self.pr_lookups.fetch_add(1, Ordering::SeqCst);
        Ok(self.pull_request.lock().await.clone())
    }
    async fn invalidate_git_status(&self, _: &t3_git::RepositoryBinding) {}
    async fn settings(&self) -> Result<ServerSettings> {
        if let Some(act) = self.after_settings.lock().unwrap().take() {
            act();
        }
        Ok(self.snapshot().await?.settings)
    }
    fn git(&self, path: &Path) -> t3_git::Git {
        let git = t3_git::Git::new(path);
        match &*self.git_program.lock().unwrap() {
            Some(program) => git.with_program(program),
            None => git,
        }
    }
    fn process_inspector(&self) -> Arc<dyn ProcessInspector> {
        self.processes.clone()
    }
    fn process_scan_deadline(&self) -> std::time::Duration {
        self.processes
            .deadline
            .lock()
            .unwrap()
            .unwrap_or(std::time::Duration::from_secs(30))
    }
}
fn host() -> Arc<Host> {
    Arc::new(Host {
        processes: Default::default(),
        state: Mutex::new(CleanupSnapshot {
            settings: ServerSettings::default(),
            threads: vec![],
            project_roots: vec![],
            deleted_project_roots: vec![],
            terminal_paths: vec![],
            live_provider_paths: vec![],
            pending_deletion_threads: BTreeSet::new(),
            managed_roots: vec![],
        }),
        lease: Arc::new(Mutex::new(())),
        open_terminal_on_lease: AtomicBool::new(false),
        snapshot_reads: AtomicUsize::new(0),
        lease_acquisitions: AtomicUsize::new(0),
        lease_requested: Default::default(),
        pr_lookups: AtomicUsize::new(0),
        pr_path: Mutex::default(),
        disable_after_snapshot_under_lease: AtomicBool::default(),
        lease_change: Mutex::new(None),
        pull_request: Mutex::new(None),
        unavailable: Mutex::new(None),
        scheduled: Mutex::new(BTreeSet::new()),
        git_program: Default::default(),
        after_settings: Default::default(),
    })
}
fn write_old(path: &Path, bytes: &[u8], at: i64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(at / 1000, 0)).unwrap();
}
const NOW: i64 = 1_800_000_000_000;
fn shell(path: &Path) -> OrchestrationV2ThreadShell {
    let mut value: serde_json::Value = serde_json::from_str(
        include_str!("../../../fixtures/samples/OrchestrationV2ThreadShell.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    for(k,v)in serde_json::json!({"id":"thread","projectId":"project","title":"Thread","branch":"feature","worktreePath":path.to_string_lossy(),"activeRunId":null,"latestRunId":null,"status":"idle","pendingBackgroundTasks":[],"pendingRuntimeRequest":null,"latestUserMessageAt":null,"latestRunRequestedAt":null,"latestRunStartedAt":null,"latestRunCompletedAt":null,"createdAt":"2020-01-01T00:00:00.000Z","updatedAt":"2020-01-01T00:00:00.000Z","archivedAt":null,"settledAt":null,"settledOverride":null,"usageLimitResetAt":null,"limitRecovery":null,"lineage":{"rootThreadId":"thread","parentThreadId":null,"relationshipToParent":null}}).as_object().unwrap(){value[k]=v.clone();}
    serde_json::from_value(value).unwrap()
}
#[tokio::test]
async fn file_retention_is_strict_recursive_only_for_logs_and_dry_run_does_not_publish() {
    let temp = tempfile::tempdir().unwrap();
    let h = host();
    {
        let mut s = h.state.lock().await;
        s.settings.storage_cleanup.logs_after_days = Some(1);
        s.settings.storage_cleanup.browser_artifacts_after_days = Some(1);
    }
    let service = StorageCleanup::new(
        temp.path().into(),
        h.clone(),
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    let mut stream = service.reports().await;
    assert!(stream.recv().await.unwrap().is_none());
    for (name, at) in [
        ("logs/nested/a.log.1", NOW - 86_400_001),
        ("logs/live.log", 0),
        ("logs/a.log.2", NOW - 86_400_000),
        ("logs/x.txt.1", 0),
        ("browser-artifacts/old.png", 0),
        ("browser-artifacts/before-epoch.png", -86_400_000),
        ("browser-artifacts/nested/kept.png", 0),
    ] {
        write_old(&temp.path().join(name), b"abc", at);
    }
    let preview = service.preview().await.unwrap();
    assert_eq!(preview.bytes_freed, WireNumber::Finite(0.into()));
    assert!(temp.path().join("browser-artifacts/old.png").exists());
    assert!(service.latest_report().await.is_none());
    assert!(stream.try_recv().is_err());
    h.snapshot_reads.store(0, Ordering::SeqCst);
    let report = service.run_now().await.unwrap();
    assert_eq!(
        h.snapshot_reads.load(Ordering::SeqCst),
        1,
        "expired files only need fresh settings, not fresh projections"
    );
    assert_eq!(report.bytes_freed, WireNumber::Finite(9.into()));
    assert!(!temp.path().join("logs/nested/a.log.1").exists());
    assert!(!temp.path().join("browser-artifacts/old.png").exists());
    assert!(
        !temp
            .path()
            .join("browser-artifacts/before-epoch.png")
            .exists()
    );
    for name in [
        "logs/live.log",
        "logs/a.log.2",
        "logs/x.txt.1",
        "browser-artifacts/nested/kept.png",
    ] {
        assert!(temp.path().join(name).exists(), "{name}");
    }
    assert_eq!(stream.recv().await.unwrap(), Some(report));
}
#[tokio::test]
async fn junction_or_symlink_cleanup_roots_refuse_outside_deletion() {
    let data = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_old(&outside.path().join("valuable.log.1"), b"keep", 0);
    #[cfg(windows)]
    junction::create(outside.path(), data.path().join("logs")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), data.path().join("logs")).unwrap();
    let h = host();
    h.state
        .lock()
        .await
        .settings
        .storage_cleanup
        .logs_after_days = Some(1);
    let service = StorageCleanup::new(data.path().into(), h, Arc::new(Time(AtomicI64::new(NOW))));
    let report = service.run_now().await.unwrap();
    assert_eq!(report.counts.failed, WireNumber::Finite(0.into()));
    assert_eq!(report.counts.kept, WireNumber::Finite(1.into()));
    assert!(
        report
            .entries
            .iter()
            .any(|e| e.reason.contains("symbolic link"))
    );
    assert_eq!(
        std::fs::read(outside.path().join("valuable.log.1")).unwrap(),
        b"keep"
    );
}
#[tokio::test]
async fn nested_junctions_and_symlink_files_are_not_followed() {
    let data = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_old(&outside.path().join("valuable.log.1"), b"keep", 0);
    std::fs::create_dir(data.path().join("logs")).unwrap();
    #[cfg(windows)]
    junction::create(outside.path(), data.path().join("logs/nested")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), data.path().join("logs/nested")).unwrap();
    let h = host();
    h.state
        .lock()
        .await
        .settings
        .storage_cleanup
        .logs_after_days = Some(1);
    let service = StorageCleanup::new(data.path().into(), h, Arc::new(Time(AtomicI64::new(NOW))));
    service.run_now().await.unwrap();
    assert!(outside.path().join("valuable.log.1").exists());
}
#[test]
fn active_pending_queued_and_limit_recovery_threads_are_kept() {
    let base = shell(Path::new("C:/worktrees/project/feature"));
    let settings = ServerSettings::default();
    assert!(thread_idle(&base, NOW, &settings).unwrap());
    for (status, active) in [
        ("running", false),
        ("starting", false),
        ("preparing", false),
        ("waiting", false),
        ("queued", false),
        ("idle", true),
    ] {
        let mut value = t3_contracts::stored::to_value(&base).unwrap();
        value["status"] = status.into();
        if active {
            value["activeRunId"] = "run".into();
        }
        let thread = serde_json::from_value(value).unwrap();
        assert!(!thread_idle(&thread, NOW, &settings).unwrap());
    }
    let mut value = t3_contracts::stored::to_value(&base).unwrap();
    value["latestUserMessageAt"] = chrono::DateTime::from_timestamp_millis(NOW - 1000)
        .unwrap()
        .to_rfc3339()
        .into();
    let thread = serde_json::from_value(value).unwrap();
    assert!(!thread_idle(&thread, NOW, &settings).unwrap());
}
#[test]
fn activity_ignores_metadata_refreshes_and_merge_requires_exact_head() {
    let mut thread = shell(Path::new("C:/worktrees/project/feature"));
    let activity = activity_at(&thread).unwrap();
    thread.updated_at.0 = "2099-01-01T00:00:00.000Z".into();
    assert_eq!(activity_at(&thread).unwrap(), activity);
    let mut pr = MergedPullRequest {
        state: "merged".into(),
        head_ref: "feature".into(),
        base_ref: "main".into(),
        head_sha: "head".into(),
    };
    assert!(pull_request_merged(
        Some(&pr),
        "feature",
        "main",
        "head",
        false
    ));
    pr.head_sha = "stale".into();
    assert!(!pull_request_merged(
        Some(&pr),
        "feature",
        "main",
        "head",
        false
    ));
    assert!(pull_request_merged(
        Some(&pr),
        "feature",
        "main",
        "head",
        true
    ));
}
async fn git(cwd: &Path, args: &[&str]) {
    git_text(cwd, args).await;
}
async fn git_text(cwd: &Path, args: &[&str]) -> String {
    let mut options = t3_process::ProcessOptions::new("git").args(args.iter().copied());
    options.cwd = Some(cwd.into());
    for (k, v) in [("GIT_CONFIG_GLOBAL", "NUL"), ("GIT_CONFIG_NOSYSTEM", "1")] {
        options.env.insert(k.into(), Some(v.into()));
    }
    t3_process::run(options).await.unwrap().stdout_text()
}
#[tokio::test]
async fn real_linked_worktree_is_removed_only_when_clean_and_inside_managed_roots() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    std::fs::write(repo.join("tracked"), "original\n").unwrap();
    git(&repo, &["add", "tracked"]).await;
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "root",
        ],
    )
    .await;
    let root = temp.path().join("worktrees");
    let path = root.join("repo/feature");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    git(
        &repo,
        &["worktree", "add", "-b", "feature", path.to_str().unwrap()],
    )
    .await;
    let h = host();
    {
        let mut state = h.state.lock().await;
        state.settings.storage_cleanup.worktree_after_days = Some(1);
        state.managed_roots = vec![root];
        state.project_roots = vec![repo.clone()];
        state.threads = vec![CleanupThread {
            shell: shell(&path),
            deleted: false,
            project_path: Some(repo.clone()),
        }];
    }
    let service = StorageCleanup::new(
        temp.path().join("state"),
        h.clone(),
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    let alias = path.parent().unwrap().join("alias");
    #[cfg(windows)]
    junction::create(&path, &alias).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    h.state.lock().await.threads[0].shell.worktree_path = Some(
        t3_contracts::base_schemas::TrimmedNonEmptyString(alias.to_string_lossy().into_owned()),
    );
    let refused = service.run_now().await.unwrap();
    assert!(path.exists());
    assert!(
        refused
            .entries
            .iter()
            .any(|entry| entry.reason.contains("symbolic link"))
    );
    h.state.lock().await.threads[0].shell.worktree_path = Some(
        t3_contracts::base_schemas::TrimmedNonEmptyString(path.to_string_lossy().into_owned()),
    );
    std::fs::write(path.join("untracked"), "keep").unwrap();
    let report = service.run_now().await.unwrap();
    assert!(path.exists());
    assert!(
        report
            .entries
            .iter()
            .any(|e| e.reason.contains("uncommitted"))
    );
    std::fs::remove_file(path.join("untracked")).unwrap();
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        git(&path, &["update-index", flag, "tracked"]).await;
        std::fs::write(path.join("tracked"), "changed behind the index flag\n").unwrap();
        let report = service.run_now().await.unwrap();
        assert!(path.exists());
        assert!(
            report
                .entries
                .iter()
                .any(|entry| entry.reason.contains("hidden from git status")),
            "{flag}"
        );
        std::fs::write(path.join("tracked"), "original\n").unwrap();
        let clear = if flag == "--assume-unchanged" {
            "--no-assume-unchanged"
        } else {
            "--no-skip-worktree"
        };
        git(&path, &["update-index", clear, "tracked"]).await;
    }
    h.state.lock().await.managed_roots = vec![temp.path().join("elsewhere")];
    assert!(
        service
            .run_now()
            .await
            .unwrap()
            .entries
            .iter()
            .any(|e| e.reason.contains("Outside"))
    );
    assert!(path.exists());
    h.state.lock().await.managed_roots = vec![temp.path().join("worktrees")];
    h.open_terminal_on_lease.store(true, Ordering::SeqCst);
    let blocked = service.run_now().await.unwrap();
    assert!(path.exists());
    assert!(
        blocked
            .entries
            .iter()
            .any(|e| e.reason.contains("Open terminal"))
    );
    h.state.lock().await.terminal_paths.clear();
    let report = service.run_now().await.unwrap();
    assert_eq!(report.counts.removed, WireNumber::Finite(1.into()));
    assert!(!path.exists());
    assert_eq!(
        h.state.lock().await.threads[0]
            .shell
            .worktree_path
            .as_ref()
            .unwrap()
            .0,
        path.to_string_lossy()
    );
}

async fn linked_repository(
    temp: &Path,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    Arc<Host>,
    StorageCleanup,
) {
    let repo = temp.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).await;
    std::fs::write(repo.join("tracked"), "base\n").unwrap();
    git(&repo, &["add", "tracked"]).await;
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "root",
        ],
    )
    .await;
    let path = temp.join("worktrees/repo/feature");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    git(
        &repo,
        &["worktree", "add", "-b", "feature", path.to_str().unwrap()],
    )
    .await;
    let h = host();
    {
        let mut state = h.state.lock().await;
        state.managed_roots = vec![temp.join("worktrees")];
        state.project_roots = vec![repo.clone()];
        state.threads = vec![CleanupThread {
            shell: shell(&path),
            deleted: false,
            project_path: Some(repo.clone()),
        }];
        state.settings.storage_cleanup.worktree_after_days = Some(1);
    }
    let service = StorageCleanup::new(
        temp.join("state"),
        h.clone(),
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    (repo, path, h, service)
}

#[tokio::test]
async fn cleanup_refuses_a_checkout_with_local_filter_commands_before_status() {
    let home = tempfile::tempdir().unwrap();
    let (root, path, _, service) = linked_repository(home.path()).await;
    // An inert value, inspected as configuration only. No file uses the filter.
    git(
        &root,
        &["config", "filter.fixture.clean", "fixture-placeholder"],
    )
    .await;
    assert!(
        service
            .run_now()
            .await
            .unwrap()
            .entries
            .iter()
            .any(|entry| entry
                .reason
                .to_ascii_lowercase()
                .contains("repository or branch changed"))
            && path.join(".git").is_file(),
        "accepted repository-local filter commands"
    );
}

#[tokio::test]
async fn cleanup_keeps_staged_gitlinks_without_descending_into_submodules() {
    let home = tempfile::tempdir().unwrap();
    let (_, path, _, service) = linked_repository(home.path()).await;
    let oid = git_text(&path, &["rev-parse", "HEAD"]).await;
    git(
        &path,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},nested", oid.trim()),
        ],
    )
    .await;
    let report = service.run_now().await.unwrap();
    assert!(
        report
            .entries
            .iter()
            .any(|entry| entry.reason.to_lowercase().contains("uncommitted changes")),
        "{report:?}"
    );
    assert!(path.join(".git").exists());
}

#[tokio::test]
async fn cleanup_refuses_an_unregistered_admin_directory_or_a_mismatched_backlink() {
    let home = tempfile::tempdir().unwrap();
    let (root, path, _, service) = linked_repository(home.path()).await;
    let marker = path.join(".git");
    let original = std::fs::read_to_string(&marker).unwrap();
    let admin = std::path::PathBuf::from(original.trim().strip_prefix("gitdir: ").unwrap());
    let dummy = home.path().join("unregistered-admin");
    std::fs::create_dir(&dummy).unwrap();
    std::fs::write(&marker, format!("gitdir: {}\n", dummy.display())).unwrap();
    assert!(
        service
            .run_now()
            .await
            .unwrap()
            .entries
            .iter()
            .any(|entry| entry
                .reason
                .to_ascii_lowercase()
                .contains("repository or branch changed"))
            && path.join(".git").is_file(),
        "accepted an unregistered Git directory"
    );
    std::fs::write(&marker, original).unwrap();
    std::fs::write(admin.join("gitdir"), root.join(".git").to_str().unwrap()).unwrap();
    assert!(
        service
            .run_now()
            .await
            .unwrap()
            .entries
            .iter()
            .any(|entry| entry
                .reason
                .to_ascii_lowercase()
                .contains("repository or branch changed"))
            && path.join(".git").is_file(),
        "accepted a backlink to a different checkout"
    );
}

#[cfg(unix)]
fn fsmonitor_probe(dir: &Path) -> (std::path::PathBuf, String) {
    use std::os::unix::fs::PermissionsExt;
    let marker = dir.join("fsmonitor-ran");
    let script = dir.join("fsmonitor.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\nprintf 'x'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (marker, script.to_string_lossy().into_owned())
}

/// An agent can rewrite its checkout's `.git` pointer. The fake directory names the victim
/// folder as its work tree, holds a branch with an empty tree and runs a command as fsmonitor.
#[cfg(unix)]
#[tokio::test]
async fn cleanup_with_a_fake_gitdir_deletes_nothing_outside_and_runs_no_fsmonitor() {
    let home = tempfile::tempdir().unwrap();
    let (_, path, _, service) = linked_repository(home.path()).await;
    let victim = home.path().join("victim");
    std::fs::create_dir_all(victim.join("nested/.git")).unwrap();
    std::fs::write(victim.join("precious"), "keep").unwrap();
    std::fs::write(victim.join("nested/file"), "keep").unwrap();
    let evil = home.path().join("evil.git");
    git(
        home.path(),
        &["init", "-q", "--bare", evil.to_str().unwrap()],
    )
    .await;
    let (marker, script) = fsmonitor_probe(home.path());
    for (key, value) in [
        ("core.bare", "false"),
        ("core.worktree", victim.to_str().unwrap()),
        ("core.fsmonitor", script.as_str()),
    ] {
        git(&evil, &["config", key, value]).await;
    }
    let tree = {
        let out = tokio::process::Command::new("git")
            .args(["-C", evil.to_str().unwrap(), "mktree"])
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let commit = git_text(
        &evil,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            &tree,
            "-m",
            "empty",
        ],
    )
    .await;
    git(&evil, &["update-ref", "refs/heads/feature", commit.trim()]).await;
    git(&evil, &["symbolic-ref", "HEAD", "refs/heads/feature"]).await;
    std::fs::write(path.join(".git"), format!("gitdir: {}\n", evil.display())).unwrap();
    let report = service.run_now().await.unwrap();
    assert!(
        victim.join("precious").exists() && victim.join("nested/file").exists(),
        "a fake Git directory made cleanup delete an outside folder: {report:?}"
    );
    assert!(
        !marker.exists(),
        "cleanup ran the fake directory's fsmonitor"
    );
    assert!(path.join(".git").is_file(), "{report:?}");
    assert!(
        report.entries.iter().any(|e| e
            .reason
            .to_ascii_lowercase()
            .contains("repository or branch changed")),
        "{report:?}"
    );
}

/// Even a correctly registered checkout must not run its configured fsmonitor command.
#[cfg(unix)]
#[tokio::test]
async fn cleanup_never_runs_a_registered_checkouts_fsmonitor_command() {
    let home = tempfile::tempdir().unwrap();
    let (root, _, _, service) = linked_repository(home.path()).await;
    let (marker, script) = fsmonitor_probe(home.path());
    git(&root, &["config", "core.fsmonitor", &script]).await;
    git(&root, &["config", "core.untrackedCache", "true"]).await;
    let _ = service.run_now().await.unwrap();
    assert!(!marker.exists(), "cleanup ran core.fsmonitor");
}

/// Removing one checkout must not prune the project's other worktree registrations.
#[tokio::test]
async fn removing_a_checkout_never_prunes_other_worktree_registrations() {
    let home = tempfile::tempdir().unwrap();
    let (root, path, _, service) = linked_repository(home.path()).await;
    let stale = home.path().join("worktrees/repo/stale");
    git(
        &root,
        &["worktree", "add", "-b", "stale", stale.to_str().unwrap()],
    )
    .await;
    let stale = dunce::canonicalize(stale).unwrap();
    std::fs::remove_dir_all(&stale).unwrap();
    let report = service.run_now().await.unwrap();
    assert!(!path.exists(), "{report:?}");
    let listed = git_text(&root, &["worktree", "list", "--porcelain"]).await;
    assert!(
        listed
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|path| Path::new(path) == stale),
        "cleanup pruned another registration: {listed}"
    );
}

/// A project with a bare `origin` and the merge-eligibility rules that reach the network.
#[cfg(unix)]
async fn remote_eligibility_fixture(
    temp: &Path,
    with_origin_head: bool,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    StorageCleanup,
) {
    let (repo, path, h, service) = linked_repository(temp).await;
    let remote = temp.join("origin.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare", "-b", "main"]).await;
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )
    .await;
    git(&repo, &["push", "origin", "main"]).await;
    if with_origin_head {
        git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )
        .await;
    } else {
        let _ = tokio::process::Command::new("git")
            .args([
                "-C",
                repo.to_str().unwrap(),
                "symbolic-ref",
                "-d",
                "refs/remotes/origin/HEAD",
            ])
            .output()
            .await;
    }
    {
        let mut state = h.state.lock().await;
        state.settings.storage_cleanup.worktree_after_days = None;
        state.settings.storage_cleanup.worktree_on_merge = true;
        state.settings.storage_cleanup.worktree_unchanged = false;
    }
    // The checkout has a commit beyond main, so only the remote lookup decides.
    git(
        &path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "ahead",
        ],
    )
    .await;
    (repo, remote, path, service)
}

#[cfg(unix)]
fn command_probe(dir: &Path, name: &str, exec: &str) -> (std::path::PathBuf, String) {
    use std::os::unix::fs::PermissionsExt;
    let marker = dir.join(format!("{name}-ran"));
    let script = dir.join(format!("{name}.sh"));
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n{exec}\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (marker, script.to_string_lossy().into_owned())
}

/// A1: `remote.<name>.uploadpack` in the project's config is attacker-writable.
#[cfg(unix)]
#[tokio::test]
async fn eligibility_fetch_never_runs_the_projects_uploadpack_command() {
    let home = tempfile::tempdir().unwrap();
    let (repo, _, path, service) = remote_eligibility_fixture(home.path(), true).await;
    let (marker, script) = command_probe(home.path(), "uploadpack", "exec git-upload-pack \"$@\"");
    git(&repo, &["config", "remote.origin.uploadpack", &script]).await;
    let report = service.run_now().await.unwrap();
    assert!(
        !marker.exists(),
        "cleanup ran remote.origin.uploadpack: {report:?}"
    );
    assert!(path.exists(), "{report:?}");
}

/// A2: transport commands from the project's config (`core.sshCommand`, `core.gitProxy`,
/// `ext::` URLs) must not run while the default branch is looked up.
#[cfg(unix)]
#[tokio::test]
async fn eligibility_lookup_never_runs_transport_commands_from_project_config() {
    let home = tempfile::tempdir().unwrap();
    let (repo, _, path, service) = remote_eligibility_fixture(home.path(), false).await;
    let (ssh, ssh_script) = command_probe(home.path(), "ssh", "exit 1");
    let (proxy, proxy_script) = command_probe(home.path(), "proxy", "exit 1");
    let (ext, ext_script) = command_probe(home.path(), "ext", "exit 1");
    git(&repo, &["config", "core.sshCommand", &ssh_script]).await;
    git(&repo, &["config", "core.gitProxy", &proxy_script]).await;
    git(&repo, &["config", "protocol.ext.allow", "always"]).await;
    git(
        &repo,
        &[
            "config",
            "remote.origin.url",
            "ssh://attacker.invalid/x.git",
        ],
    )
    .await;
    let report = service.run_now().await.unwrap();
    assert!(!ssh.exists(), "cleanup ran core.sshCommand: {report:?}");
    assert!(!proxy.exists(), "cleanup ran core.gitProxy: {report:?}");
    git(
        &repo,
        &[
            "config",
            "remote.origin.url",
            &format!("ext::{ext_script} %S"),
        ],
    )
    .await;
    let report = service.run_now().await.unwrap();
    assert!(!ext.exists(), "cleanup ran an ext:: transport: {report:?}");
    assert!(path.exists(), "{report:?}");
}

/// A3: automatic maintenance in the project must not prune another registration.
#[cfg(unix)]
#[tokio::test]
async fn eligibility_fetch_runs_no_auto_maintenance_that_prunes_other_registrations() {
    let home = tempfile::tempdir().unwrap();
    let (repo, _, path, service) = remote_eligibility_fixture(home.path(), true).await;
    let stale = home.path().join("worktrees/repo/stale");
    git(
        &repo,
        &["worktree", "add", "-b", "stale", stale.to_str().unwrap()],
    )
    .await;
    let stale = dunce::canonicalize(stale).unwrap();
    std::fs::remove_dir_all(&stale).unwrap();
    for (key, value) in [
        ("gc.auto", "1"),
        ("gc.autoDetach", "false"),
        ("maintenance.autoDetach", "false"),
        ("gc.worktreePruneExpire", "now"),
    ] {
        git(&repo, &["config", key, value]).await;
    }
    for i in 0..5 {
        let blob = home.path().join(format!("blob{i}"));
        std::fs::write(&blob, format!("loose {i}")).unwrap();
        git(&repo, &["hash-object", "-w", blob.to_str().unwrap()]).await;
    }
    let report = service.run_now().await.unwrap();
    assert!(path.exists(), "{report:?}");
    let listed = git_text(&repo, &["worktree", "list", "--porcelain"]).await;
    assert!(
        listed
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|path| Path::new(path) == stale),
        "a kept checkout still changed another registration: {listed}"
    );
}

#[tokio::test]
async fn preview_never_fetches_resolves_remote_eligibility_or_takes_a_workspace_lease() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, path, h, service) = linked_repository(temp.path()).await;
    let remote = temp.path().join("origin.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare", "-b", "main"]).await;
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )
    .await;
    git(&repo, &["push", "origin", "main"]).await;
    git(&repo, &["update-ref", "-d", "refs/remotes/origin/main"]).await;
    {
        let mut state = h.state.lock().await;
        state.settings.storage_cleanup.worktree_after_days = None;
        state.settings.storage_cleanup.worktree_on_merge = true;
        state.settings.storage_cleanup.worktree_unchanged = false;
    }
    service.preview().await.unwrap();
    let refs = t3_git::Git::new(&repo)
        .execute(
            &[
                "show-ref",
                "--verify",
                "--quiet",
                "refs/remotes/origin/main",
            ],
            t3_git::ExecuteOptions {
                allow_nonzero: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_ne!(refs.code, Some(0), "preview must not fetch remote refs");
    assert_eq!(h.pr_lookups.load(Ordering::SeqCst), 0);
    h.state
        .lock()
        .await
        .settings
        .storage_cleanup
        .worktree_after_days = Some(1);
    let report = service.preview().await.unwrap();
    assert!(
        report
            .entries
            .iter()
            .any(|e| e.reason.starts_with("Would remove:"))
    );
    assert_eq!(h.lease_acquisitions.load(Ordering::SeqCst), 0);
    assert!(path.exists());
}

#[cfg(windows)]
#[tokio::test]
async fn missing_case_variant_terminal_provider_and_project_paths_prevent_removal() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, h, service) = linked_repository(temp.path()).await;
    let spelling =
        std::path::PathBuf::from(path.to_string_lossy().to_uppercase()).join("missing-child");
    for kind in ["terminal", "provider", "project"] {
        {
            let mut state = h.state.lock().await;
            match kind {
                "terminal" => state.terminal_paths.push(spelling.clone()),
                "provider" => {
                    state.terminal_paths.clear();
                    state.live_provider_paths.push(spelling.clone());
                }
                _ => {
                    state.live_provider_paths.clear();
                    state.project_roots.push(spelling.clone());
                }
            }
        }
        let report = service.run_now().await.unwrap();
        assert!(
            path.exists(),
            "{kind} cwd must protect missing paths: raw={}, canonical root={}, cwd={}",
            path.display(),
            dunce::canonicalize(path.parent().unwrap())
                .unwrap()
                .display(),
            spelling.display()
        );
        assert_eq!(report.counts.removed, WireNumber::Finite(0.into()));
    }
}

#[tokio::test]
async fn orphan_report_includes_second_level_full_clones_but_skips_first_level_checkouts() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("worktrees/first");
    let second = temp.path().join("worktrees/repo/branch");
    for path in [&first, &second] {
        std::fs::create_dir_all(path).unwrap();
        git(path, &["init", "-b", "main"]).await;
        filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(0, 0)).unwrap();
    }
    let h = host();
    {
        let mut state = h.state.lock().await;
        state.managed_roots = vec![temp.path().join("worktrees")];
        state.settings.storage_cleanup.worktree_after_days = Some(1);
    }
    let service = StorageCleanup::new(
        temp.path().join("state"),
        h,
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    let report = service.run_now().await.unwrap();
    assert!(report.entries.iter().any(
        |e| e.path.as_deref() == Some(dunce::canonicalize(&second).unwrap().to_str().unwrap())
    ));
    assert!(
        !report
            .entries
            .iter()
            .any(|e| e.path.as_deref()
                == Some(dunce::canonicalize(&first).unwrap().to_str().unwrap()))
    );
    assert!(first.exists() && second.exists());
}

#[tokio::test]
async fn orphan_report_finds_nested_registered_worktrees_without_deleting_the_container() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, _, h, service) = linked_repository(temp.path()).await;
    let container = temp.path().join("worktrees/other/container");
    let nested = container.join("nested");
    std::fs::create_dir_all(&container).unwrap();
    git(
        &repo,
        &["worktree", "add", "-b", "orphan", nested.to_str().unwrap()],
    )
    .await;
    filetime::set_file_mtime(&nested, filetime::FileTime::from_unix_time(0, 0)).unwrap();
    h.state.lock().await.threads.clear();
    let report = service.run_now().await.unwrap();
    let canonical = dunce::canonicalize(&nested).unwrap();
    let container = dunce::canonicalize(&container).unwrap();
    assert!(report.entries.iter().any(|e| {
        e.path
            .as_deref()
            .is_some_and(|path| Path::new(path) == canonical)
            && e.reason.contains("No thread uses this worktree")
    }));
    assert!(!report.entries.iter().any(|e| {
        e.path
            .as_deref()
            .is_some_and(|path| Path::new(path) == container)
    }));
    assert!(nested.join(".git").is_file());
    assert_eq!(report.counts.removed, WireNumber::Finite(0.into()));
}

#[tokio::test]
async fn worktree_report_entries_preserve_projection_order() {
    let temp = tempfile::tempdir().unwrap();
    let h = host();
    {
        let mut state = h.state.lock().await;
        state.managed_roots = vec![temp.path().join("worktrees")];
        state.settings.storage_cleanup.worktree_after_days = Some(1);
        for id in ["z-first", "a-second"] {
            let path = temp.path().join("worktrees/repo").join(id);
            std::fs::create_dir_all(&path).unwrap();
            let mut row = shell(&path);
            row.id = t3_contracts::base_schemas::ThreadId(id.into());
            row.status = t3_contracts::orchestration_v2::OrchestrationV2ShellThreadStatus::Running;
            state.threads.push(CleanupThread {
                shell: row,
                deleted: false,
                project_path: Some(temp.path().join("project")),
            });
        }
    }
    let service = StorageCleanup::new(
        temp.path().join("state"),
        h,
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    let report = service.run_now().await.unwrap();
    let ids: Vec<_> = report
        .entries
        .iter()
        .filter_map(|e| e.thread_id.as_ref().map(|id| id.0.as_str()))
        .collect();
    assert_eq!(ids, vec!["z-first", "a-second"]);
}

#[tokio::test]
async fn tracked_changes_cleanup_removes_ignored_and_untracked_files_only_after_the_lease_recheck()
{
    for change in [Some("settings"), Some("thread"), Some("deletion"), None] {
        let temp = tempfile::tempdir().unwrap();
        let (_, path, h, service) = linked_repository(temp.path()).await;
        std::fs::write(path.join(".gitignore"), "ignored\n").unwrap();
        std::fs::write(path.join("ignored"), "valuable ignored file").unwrap();
        std::fs::write(path.join("untracked"), "valuable untracked file").unwrap();
        h.state
            .lock()
            .await
            .settings
            .storage_cleanup
            .worktree_keep_when = WorktreeKeepWhen::TrackedChanges;
        *h.lease_change.lock().await = change;
        let report = service.run_now().await.unwrap();
        if change.is_some() {
            assert!(path.exists());
            assert_eq!(
                std::fs::read_to_string(path.join("ignored")).unwrap(),
                "valuable ignored file"
            );
            assert!(path.join("untracked").exists());
            assert_eq!(report.counts.removed, WireNumber::Finite(0.into()));
        } else {
            assert!(!path.exists());
            assert_eq!(report.counts.removed, WireNumber::Finite(1.into()));
        }
    }
}

#[tokio::test]
async fn deleted_owner_keeps_idle_subagents_until_pending_deletion_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, h, service) = linked_repository(temp.path()).await;
    {
        let mut state = h.state.lock().await;
        state.settings.storage_cleanup.worktree_after_days = None;
        state.settings.storage_cleanup.worktree_on_delete = true;
        state.settings.storage_cleanup.worktree_on_merge = false;
        state.settings.storage_cleanup.worktree_unchanged = false;
        state.threads[0].deleted = true;
        let mut child = t3_contracts::stored::to_value(&state.threads[0].shell).unwrap();
        child["id"] = serde_json::json!("child");
        child["lineage"] = serde_json::json!({"rootThreadId":"thread","parentThreadId":"thread","relationshipToParent":"subagent"});
        let project_path = state.threads[0].project_path.clone();
        state.threads.push(CleanupThread {
            shell: serde_json::from_value(child).unwrap(),
            deleted: false,
            project_path,
        });
        state
            .pending_deletion_threads
            .insert(t3_contracts::base_schemas::ThreadId("thread".into()));
    }
    let report = service.run_now().await.unwrap();
    assert!(path.exists());
    assert!(
        report
            .entries
            .iter()
            .any(|e| e.reason.contains("deletion is still pending"))
    );
    h.state.lock().await.pending_deletion_threads.clear();
    let report = service.run_now().await.unwrap();
    assert!(!path.exists());
    assert_eq!(report.counts.removed, WireNumber::Finite(1.into()));
    assert_eq!(report.entries[0].thread_id.as_ref().unwrap().0, "thread");
    assert!(
        h.state
            .lock()
            .await
            .threads
            .iter()
            .all(|t| t.shell.worktree_path.is_some())
    );
}

#[tokio::test]
async fn integrated_branch_cleanup_requires_integration_and_archived_or_settled_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, path, h, service) = linked_repository(temp.path()).await;
    std::fs::write(path.join("feature"), "feature").unwrap();
    git(&path, &["add", "feature"]).await;
    git(
        &path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "feature",
        ],
    )
    .await;
    {
        let mut state = h.state.lock().await;
        state.settings.storage_cleanup.worktree_after_days = None;
        state.settings.storage_cleanup.worktree_on_merge = false;
        state.settings.storage_cleanup.worktree_unchanged = true;
        state.threads[0].shell.archived_at = Some(t3_contracts::wire::WireDateTime(
            "2020-01-01T00:00:00.000Z".into(),
        ));
    }
    service.run_now().await.unwrap();
    assert!(path.exists(), "unintegrated feature commits must survive");
    git(&repo, &["merge", "--ff-only", "feature"]).await;
    let report = service.run_now().await.unwrap();
    assert!(!path.exists());
    assert_eq!(report.counts.removed, WireNumber::Finite(1.into()));
}

#[tokio::test]
async fn settled_subagent_only_inherits_an_idle_ancestor_after_the_grace_period() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, h, service) = linked_repository(temp.path()).await;
    {
        let mut state = h.state.lock().await;
        state.settings.storage_cleanup.worktree_after_days = None;
        state.settings.storage_cleanup.worktree_on_merge = false;
        state.settings.storage_cleanup.worktree_unchanged = false;
        state.settings.storage_cleanup.worktree_settled_after_days = Some(1);
        let mut parent = state.threads[0].clone();
        parent.shell.id = t3_contracts::base_schemas::ThreadId("parent".into());
        parent.shell.worktree_path = None;
        parent.shell.lineage.root_thread_id = t3_contracts::base_schemas::ThreadId("parent".into());
        parent.shell.settled_at = Some(t3_contracts::wire::WireDateTime(
            "2020-01-01T00:00:00.000Z".into(),
        ));
        parent.shell.status =
            t3_contracts::orchestration_v2::OrchestrationV2ShellThreadStatus::Running;
        let mut child = t3_contracts::stored::to_value(&state.threads[0].shell).unwrap();
        child["lineage"] = serde_json::json!({"rootThreadId":"parent","parentThreadId":"parent","relationshipToParent":"subagent"});
        state.threads[0].shell = serde_json::from_value(child).unwrap();
        state.threads.push(parent);
    }
    service.run_now().await.unwrap();
    assert!(path.exists());
    {
        let mut state = h.state.lock().await;
        state.threads[1].shell.status =
            t3_contracts::orchestration_v2::OrchestrationV2ShellThreadStatus::Idle;
        state.threads[1].shell.updated_at = t3_contracts::wire::WireDateTime(
            chrono::DateTime::from_timestamp_millis(NOW)
                .unwrap()
                .to_rfc3339(),
        );
    }
    service.run_now().await.unwrap();
    assert!(
        path.exists(),
        "recent ancestor settlement must keep the worktree"
    );
    h.state.lock().await.threads[1].shell.updated_at =
        t3_contracts::wire::WireDateTime("2020-01-01T00:00:00.000Z".into());
    let report = service.run_now().await.unwrap();
    assert!(!path.exists());
    assert_eq!(report.counts.removed, WireNumber::Finite(1.into()));
}

#[tokio::test]
async fn pull_request_cleanup_requires_the_merged_record_for_the_exact_unintegrated_head() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, path, h, service) = linked_repository(temp.path()).await;
    let remote = temp.path().join("origin.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare", "-b", "main"]).await;
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )
    .await;
    git(&repo, &["push", "origin", "main"]).await;
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    )
    .await;
    std::fs::write(path.join("feature"), "new commit").unwrap();
    git(&path, &["add", "feature"]).await;
    git(
        &path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "feature",
        ],
    )
    .await;
    let head = git_text(&path, &["rev-parse", "HEAD"])
        .await
        .trim()
        .to_owned();
    {
        let mut state = h.state.lock().await;
        state.settings.storage_cleanup.worktree_after_days = None;
        state.settings.storage_cleanup.worktree_on_merge = true;
        state.settings.storage_cleanup.worktree_unchanged = false;
    }
    for (state, sha) in [("open", head.clone()), ("merged", "0".repeat(40))] {
        *h.pull_request.lock().await = Some(MergedPullRequest {
            state: state.into(),
            head_ref: "feature".into(),
            base_ref: "main".into(),
            head_sha: sha,
        });
        service.run_now().await.unwrap();
        assert!(path.exists());
    }
    *h.pull_request.lock().await = Some(MergedPullRequest {
        state: "merged".into(),
        head_ref: "feature".into(),
        base_ref: "main".into(),
        head_sha: head,
    });
    let canonical_path = dunce::canonicalize(&path).unwrap();
    let report = service.run_now().await.unwrap();
    assert!(!path.exists(), "{report:?}");
    assert_eq!(report.counts.removed, WireNumber::Finite(1.into()));
    assert!(h.pr_lookups.load(Ordering::SeqCst) >= 3);
    assert_eq!(
        h.pr_path.lock().await.as_deref(),
        Some(canonical_path.as_path())
    );
}

#[tokio::test]
async fn forced_submodule_removal_keeps_dirty_files_and_unpushed_stored_history() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, path, _, service) = linked_repository(temp.path()).await;
    let source = temp.path().join("submodule-origin");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-b", "main"]).await;
    std::fs::write(source.join("subfile"), "original\n").unwrap();
    git(&source, &["add", "subfile"]).await;
    git(
        &source,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "submodule",
        ],
    )
    .await;
    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source.to_str().unwrap(),
            "nested",
        ],
    )
    .await;
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-am",
            "add submodule",
        ],
    )
    .await;
    git(&path, &["reset", "--hard", "main"]).await;
    git(
        &path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ],
    )
    .await;
    let nested = path.join("nested");
    std::fs::write(nested.join("subfile"), "uncommitted value").unwrap();
    service.run_now().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(nested.join("subfile")).unwrap(),
        "uncommitted value"
    );
    git(&nested, &["add", "subfile"]).await;
    git(
        &nested,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "unpushed",
        ],
    )
    .await;
    let admin = git_text(&nested, &["rev-parse", "--absolute-git-dir"])
        .await
        .trim()
        .to_owned();
    git(&path, &["submodule", "deinit", "--force", "nested"]).await;
    let report = service.run_now().await.unwrap();
    assert!(path.exists());
    assert!(
        report
            .entries
            .iter()
            .any(|e| e.reason.contains("commits not on a remote-tracking ref"))
    );
    git(
        &repo,
        &[
            "--git-dir",
            &admin,
            "reset",
            "--soft",
            "refs/remotes/origin/main",
        ],
    )
    .await;
    git(
        &repo,
        &[
            "--git-dir",
            &admin,
            "reflog",
            "expire",
            "--expire=all",
            "--all",
        ],
    )
    .await;
    let report = service.run_now().await.unwrap();
    assert!(
        !path.exists(),
        "a safe deinitialized submodule requires forced worktree removal"
    );
    assert_eq!(report.counts.removed, WireNumber::Finite(1.into()));
    assert_eq!(
        std::fs::read_to_string(source.join("subfile")).unwrap(),
        "original\n"
    );
}

#[test]
fn worktree_measurement_excludes_shared_hardlinks_and_pnpm_store_blocks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worktree");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("one"), vec![0_u8; 4096]).unwrap();
    std::fs::hard_link(root.join("one"), root.join("two")).unwrap();
    assert_eq!(measure_worktree(&root, false).unwrap(), 0);
    std::fs::remove_file(root.join("two")).unwrap();
    assert!(measure_worktree(&root, false).unwrap() >= 4096);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(root.join("one"))
            .unwrap();
        assert!(
            measure_worktree(&root, false)
                .expect("metadata inspection must not request file read access")
                >= 4096
        );
    }
    let store = temp.path().join("store");
    std::fs::create_dir(&store).unwrap();
    let virtual_store = root.join("node_modules/.pnpm");
    std::fs::create_dir_all(&virtual_store).unwrap();
    std::fs::write(virtual_store.join("package"), vec![0_u8; 8192]).unwrap();
    let manifest = root.join("node_modules/.modules.yaml");
    std::fs::write(
        &manifest,
        serde_json::json!({"storeDir":store.to_string_lossy()}).to_string(),
    )
    .unwrap();
    let shared = measure_worktree(&root, false).unwrap();
    std::fs::remove_dir(&store).unwrap();
    let copied = measure_worktree(&root, false).unwrap();
    assert!(copied >= shared + 8192);
}
#[test]
fn ignored_nested_repositories_are_kept_even_inside_shared_pnpm_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worktree");
    let nested = root.join("node_modules/.pnpm/nested");
    std::fs::create_dir_all(nested.join(".git")).unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir(&store).unwrap();
    std::fs::write(
        root.join("node_modules/.modules.yaml"),
        format!("storeDir: {}\n", store.to_string_lossy()),
    )
    .unwrap();
    assert!(measure_worktree(&root, true).is_err());
    assert!(nested.exists());
}
#[tokio::test]
async fn disabled_worktree_policy_does_not_report_orphans() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worktrees");
    let orphan = root.join("repo/orphan");
    std::fs::create_dir_all(&orphan).unwrap();
    filetime::set_file_mtime(&orphan, filetime::FileTime::from_unix_time(0, 0)).unwrap();
    let h = host();
    h.state.lock().await.managed_roots = vec![root];
    let service = StorageCleanup::new(
        temp.path().join("state"),
        h.clone(),
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    assert!(service.run_now().await.unwrap().entries.is_empty());
    h.state
        .lock()
        .await
        .settings
        .storage_cleanup
        .worktree_after_days = Some(1);
    let report = service.run_now().await.unwrap();
    assert_eq!(report.entries.len(), 1);
    assert!(report.entries[0].reason.contains("No thread"));
    assert!(orphan.exists());
}

#[tokio::test]
async fn scratch_retention_preserves_files_repositories_and_scheduled_work() {
    for case in [
        "remove",
        "local",
        "repository",
        "bare-root",
        "mixed-case",
        "nested",
        "scheduled",
        "not-due",
        "terminal",
        "late-terminal",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let scratch = temp.path().join("scratch");
        let path = scratch.join("quiet-otter");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("notes.md"), "scratch\n").unwrap();
        if case == "bare-root" {
            git(&path, &["init", "--bare"]).await;
        }
        if case == "mixed-case" {
            std::fs::create_dir_all(path.join("nested/.GIT")).unwrap();
        }
        if case == "repository" {
            std::fs::create_dir(path.join(".git")).unwrap();
        }
        if case == "nested" {
            std::fs::create_dir_all(path.join("clone/.git")).unwrap();
        }
        let leftover = scratch.join("leftover");
        std::fs::create_dir(&leftover).unwrap();
        filetime::set_file_mtime(&leftover, filetime::FileTime::from_unix_time(1, 0)).unwrap();
        let h = host();
        {
            let mut state = h.state.lock().await;
            let mut thread = shell(&path);
            thread.branch = None;
            state.project_roots.push(scratch.clone());
            state.threads.push(CleanupThread {
                shell: thread,
                deleted: false,
                project_path: Some(scratch.clone()),
            });
            state.settings.storage_cleanup.worktree_after_days =
                Some(if case == "not-due" { 99999 } else { 1 });
            if case != "local" {
                state.settings.storage_cleanup.worktree_keep_when =
                    WorktreeKeepWhen::TrackedChanges;
            }
            if case == "terminal" {
                state.terminal_paths.push(path.join("missing"));
            }
        }
        if case == "scheduled" {
            h.scheduled.lock().await.insert("thread".into());
        }
        if case == "late-terminal" {
            h.open_terminal_on_lease.store(true, Ordering::SeqCst);
        }
        let service = StorageCleanup::new(
            temp.path().join("userdata"),
            h.clone(),
            Arc::new(Time(AtomicI64::new(NOW))),
        );
        let report = service.run_now().await.unwrap();
        let row = report
            .entries
            .iter()
            .find(|e| e.thread_id.is_some())
            .unwrap();
        assert_eq!(path.exists(), case != "remove", "{case}: {}", row.reason);
        assert!(leftover.exists());
        assert!(
            report.entries.iter().any(|e| e
                .path
                .as_deref()
                .and_then(|p| dunce::canonicalize(p).ok())
                == dunce::canonicalize(&leftover).ok()
                && e.reason == "No thread uses this folder"),
            "{case}"
        );
        assert_eq!(
            h.state.lock().await.threads[0]
                .shell
                .worktree_path
                .as_ref()
                .unwrap()
                .0,
            path.to_string_lossy()
        );
    }
}

#[tokio::test]
async fn cleanup_never_deletes_when_an_authoritative_source_is_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, h, service) = linked_repository(temp.path()).await;
    for source in [
        "provider sessions unavailable",
        "terminals unavailable",
        "pending deletions unavailable",
    ] {
        *h.unavailable.lock().await = Some(source);
        let log = temp.path().join("state/logs/worker.log.1");
        write_old(&log, b"expired", 0);
        h.state
            .lock()
            .await
            .settings
            .storage_cleanup
            .logs_after_days = Some(1);
        let report = service.run_now().await.unwrap();
        assert!(path.join("tracked").exists());
        assert!(!log.exists());
        assert_eq!(report.counts.failed, WireNumber::Finite(1.into()));
        assert_eq!(
            report.entries[0].kind,
            StorageCleanupReportEntryKind::Worktree
        );
        assert_eq!(service.latest_report().await, Some(report));
    }
    *h.unavailable.lock().await = None;
    *h.lease_change.lock().await = Some("unavailable");
    let report = service.run_now().await.unwrap();
    assert!(path.join("tracked").exists());
    assert_eq!(
        report.entries[0].outcome,
        StorageCleanupReportEntryOutcome::Kept
    );
}

#[tokio::test]
async fn lost_git_link_is_kept_for_turn_startup_restoration() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, _, service) = linked_repository(temp.path()).await;
    std::fs::remove_file(path.join(".git")).unwrap();
    std::fs::create_dir(path.join("node_modules")).unwrap();
    let report = service.run_now().await.unwrap();
    assert!(path.join("node_modules").exists());
    assert_eq!(
        report.entries[0].outcome,
        StorageCleanupReportEntryOutcome::Kept
    );
}

#[tokio::test(start_paused = true)]
async fn an_unresponsive_safety_port_refuses_instead_of_hanging_the_sweep() {
    struct Never;
    #[async_trait]
    impl CleanupHost for Never {
        async fn snapshot(&self) -> Result<CleanupSnapshot> {
            std::future::pending().await
        }
        async fn enabled_scheduled_threads(
            &self,
        ) -> Result<BTreeSet<t3_contracts::base_schemas::ThreadId>> {
            unreachable!()
        }
        async fn storage_cleanup_settings(&self) -> Result<StorageCleanupSettings> {
            std::future::pending().await
        }
        async fn acquire_workspace_lease(&self, _: &Path) -> Result<OwnedMutexGuard<()>> {
            unreachable!()
        }
        async fn branch_pull_request(
            &self,
            _: &t3_git::Git,
            _: &str,
        ) -> Result<Option<MergedPullRequest>> {
            unreachable!()
        }
        async fn invalidate_git_status(&self, _: &t3_git::RepositoryBinding) {
            unreachable!()
        }
    }
    let temp = tempfile::tempdir().unwrap();
    write_old(&temp.path().join("logs/keep.log.1"), b"keep", 0);
    let service = StorageCleanup::new(
        temp.path().into(),
        Arc::new(Never),
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(31), service.run_now()).await;
    assert!(outcome.is_ok(), "cleanup must bound its own safety reads");
    assert!(outcome.unwrap().is_err());
    assert!(temp.path().join("logs/keep.log.1").exists());
}

#[tokio::test]
async fn policy_change_during_final_git_checks_keeps_the_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, cleanup) = linked_repository(temp.path()).await;
    host.disable_after_snapshot_under_lease
        .store(true, Ordering::SeqCst);
    cleanup.run_now().await.unwrap();
    assert!(path.exists());
}

#[tokio::test]
async fn intermediate_settlement_ancestor_is_rechecked_for_scratch_and_git() {
    for scratch in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let (_, checkout, host, cleanup) = linked_repository(temp.path()).await;
        let path = if scratch {
            let path = temp.path().join("scratch/child");
            std::fs::create_dir_all(&path).unwrap();
            path
        } else {
            checkout
        };
        {
            let mut state = host.state.lock().await;
            state.settings.storage_cleanup.worktree_after_days = None;
            state.settings.storage_cleanup.worktree_on_merge = false;
            state.settings.storage_cleanup.worktree_unchanged = false;
            state.settings.storage_cleanup.worktree_settled_after_days = Some(1);
            let original = t3_contracts::stored::to_value(&state.threads[0].shell).unwrap();
            let mut outside = state.threads[0].clone();
            let mut child = original.clone();
            child["lineage"] = serde_json::json!({"rootThreadId":"root","parentThreadId":"parent","relationshipToParent":"subagent"});
            child["worktreePath"] = serde_json::json!(path);
            if scratch {
                child["branch"] = serde_json::Value::Null;
            }
            state.threads[0].shell = serde_json::from_value(child).unwrap();
            let mut parent = original.clone();
            parent["id"] = "parent".into();
            parent["worktreePath"] = serde_json::Value::Null;
            parent["lineage"] = serde_json::json!({"rootThreadId":"root","parentThreadId":"root","relationshipToParent":"subagent"});
            outside.shell = serde_json::from_value(parent).unwrap();
            state.threads.push(outside.clone());
            let mut root = original;
            root["id"] = "root".into();
            root["lineage"]["rootThreadId"] = "root".into();
            root["worktreePath"] = serde_json::Value::Null;
            root["settledAt"] = "2020-01-01T00:00:00.000Z".into();
            outside.shell = serde_json::from_value(root).unwrap();
            state.threads.push(outside);
        }
        *host.lease_change.lock().await = Some("ancestor");
        cleanup.run_now().await.unwrap();
        assert!(
            host.lease_acquisitions.load(Ordering::SeqCst) > 0,
            "scratch={scratch}"
        );
        assert!(path.exists(), "scratch={scratch}");
    }
}

#[tokio::test]
async fn automatic_requests_during_removal_publish_one_followup() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    let service = Arc::new(service);
    let held = host.lease.clone().lock_owned().await;
    let mut reports = service.reports().await;
    assert!(reports.recv().await.unwrap().is_none());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let worker = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .run_automatic_until(async {
                    let _ = stopped.await;
                })
                .await;
        })
    };
    host.lease_requested.notified().await;
    for _ in 0..32 {
        service.request_automatic_sweep();
    }
    drop(held);
    let first = reports.recv().await.unwrap().unwrap();
    assert_eq!(first.counts.removed, WireNumber::Finite(1.into()));
    assert!(!path.exists());
    assert_eq!(
        reports.recv().await.unwrap().unwrap().counts.removed,
        WireNumber::Finite(0.into())
    );
    stop.send(()).unwrap();
    worker.await.unwrap();
    assert!(reports.try_recv().is_err());
}

/// What a client reads: the process's name and no pid or path.
const JOB: &str = "A running process is using the checkout: node";

fn job() -> Occupant {
    Occupant {
        pid: 4242,
        name: "node".into(),
        hold: Hold::OpenFile,
        path: "/somewhere/build.log".into(),
    }
}

#[tokio::test]
async fn a_process_inside_a_git_checkout_keeps_it_until_the_process_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    *host.processes.occupant.lock().unwrap() = Some(job());
    let kept = service.run_now().await.unwrap();
    assert!(path.exists());
    assert!(
        kept.entries.iter().any(|entry| entry.reason == JOB),
        "{:?}",
        kept.entries.iter().map(|e| &e.reason).collect::<Vec<_>>()
    );
    // The scan ran under the permit on the canonical checkout, once, right before the removal.
    assert_eq!(
        *host.processes.scans.lock().unwrap(),
        [dunce::canonicalize(&path).unwrap()]
    );
    *host.processes.occupant.lock().unwrap() = None;
    let removed = service.run_now().await.unwrap();
    assert_eq!(removed.counts.removed, WireNumber::Finite(1.into()));
    assert!(!path.exists());
}

#[tokio::test]
async fn a_process_inside_a_scratch_folder_keeps_it_until_the_process_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let scratch = temp.path().join("scratch");
    let path = scratch.join("quiet-otter");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("notes.md"), "scratch\n").unwrap();
    let host = host();
    {
        let mut state = host.state.lock().await;
        let mut thread = shell(&path);
        thread.branch = None;
        state.project_roots.push(scratch.clone());
        state.threads.push(CleanupThread {
            shell: thread,
            deleted: false,
            project_path: Some(scratch.clone()),
        });
        state.settings.storage_cleanup.worktree_after_days = Some(1);
        state.settings.storage_cleanup.worktree_keep_when = WorktreeKeepWhen::TrackedChanges;
    }
    let service = StorageCleanup::new(
        temp.path().join("userdata"),
        host.clone(),
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    *host.processes.occupant.lock().unwrap() = Some(job());
    let kept = service.run_now().await.unwrap();
    assert!(path.join("notes.md").exists());
    assert!(kept.entries.iter().any(|entry| entry.reason == JOB));
    *host.processes.occupant.lock().unwrap() = None;
    service.run_now().await.unwrap();
    assert!(!path.exists());
}

async fn scratch_folder(temp: &Path) -> (std::path::PathBuf, Arc<Host>, StorageCleanup) {
    let scratch = temp.join("scratch");
    let path = scratch.join("quiet-otter");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("notes.md"), "scratch\n").unwrap();
    let host = host();
    {
        let mut state = host.state.lock().await;
        let mut thread = shell(&path);
        thread.branch = None;
        state.project_roots.push(scratch.clone());
        state.threads.push(CleanupThread {
            shell: thread,
            deleted: false,
            project_path: Some(scratch.clone()),
        });
        state.settings.storage_cleanup.worktree_after_days = Some(1);
        state.settings.storage_cleanup.worktree_keep_when = WorktreeKeepWhen::TrackedChanges;
    }
    let service = StorageCleanup::new(
        temp.join("userdata"),
        host.clone(),
        Arc::new(Time(AtomicI64::new(NOW))),
    );
    (path, host, service)
}

fn reasons(report: &StorageCleanupReport) -> Vec<String> {
    report.entries.iter().map(|e| e.reason.clone()).collect()
}

#[tokio::test]
async fn a_preview_keeps_what_the_sweep_would_keep_for_a_running_process() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    *host.processes.occupant.lock().unwrap() = Some(job());
    let preview = service.preview().await.unwrap();
    let entry = preview.entries.iter().find(|e| e.reason == JOB);
    assert!(entry.is_some(), "{:?}", reasons(&preview));
    assert_eq!(
        entry.unwrap().outcome,
        StorageCleanupReportEntryOutcome::Kept
    );
    // Advice takes no permit, and the checkout is untouched.
    assert_eq!(host.lease_acquisitions.load(Ordering::SeqCst), 0);
    assert!(path.exists());
    *host.processes.occupant.lock().unwrap() = None;
    let preview = service.preview().await.unwrap();
    assert!(
        preview
            .entries
            .iter()
            .any(|e| e.reason.starts_with("Would remove:")),
        "{:?}",
        reasons(&preview)
    );
    assert!(path.exists());
}

#[tokio::test]
async fn a_preview_keeps_a_scratch_folder_a_running_process_uses() {
    let temp = tempfile::tempdir().unwrap();
    let (path, host, service) = scratch_folder(temp.path()).await;
    *host.processes.occupant.lock().unwrap() = Some(job());
    let preview = service.preview().await.unwrap();
    assert!(
        preview.entries.iter().any(|e| e.reason == JOB),
        "{:?}",
        reasons(&preview)
    );
    assert!(path.join("notes.md").exists());
    *host.processes.occupant.lock().unwrap() = None;
    let preview = service.preview().await.unwrap();
    assert!(
        preview
            .entries
            .iter()
            .any(|e| e.reason.starts_with("Would remove:"))
    );
}

#[tokio::test]
async fn a_preview_says_so_when_the_process_table_cannot_be_read() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    *host.processes.fault.lock().unwrap() = Some(Fault::Fail);
    let preview = service.preview().await.unwrap();
    assert!(
        preview
            .entries
            .iter()
            .any(|e| e.reason == "Running processes could not be inspected"),
        "{:?}",
        reasons(&preview)
    );
    assert!(path.exists());
}

#[tokio::test]
async fn a_failed_process_scan_keeps_a_git_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    *host.processes.fault.lock().unwrap() = Some(Fault::Fail);
    let kept = service.run_now().await.unwrap();
    assert!(path.exists());
    assert_eq!(kept.counts.removed, WireNumber::Finite(0.into()));
    assert!(
        kept.entries
            .iter()
            .any(|e| e.reason == "Running processes could not be inspected"),
        "{:?}",
        reasons(&kept)
    );
    assert_eq!(host.processes.scans.lock().unwrap().len(), 1);
    *host.processes.fault.lock().unwrap() = None;
    let removed = service.run_now().await.unwrap();
    assert_eq!(removed.counts.removed, WireNumber::Finite(1.into()));
    assert!(!path.exists());
}

#[tokio::test]
async fn a_failed_process_scan_keeps_a_scratch_folder() {
    let temp = tempfile::tempdir().unwrap();
    let (path, host, service) = scratch_folder(temp.path()).await;
    *host.processes.fault.lock().unwrap() = Some(Fault::Fail);
    let kept = service.run_now().await.unwrap();
    assert!(path.join("notes.md").exists());
    assert!(
        kept.entries
            .iter()
            .any(|e| e.reason == "Running processes could not be inspected"),
        "{:?}",
        reasons(&kept)
    );
    *host.processes.fault.lock().unwrap() = None;
    service.run_now().await.unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn a_process_scan_that_does_not_finish_keeps_the_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release = OpenOnDrop(gate.clone());
    *host.processes.fault.lock().unwrap() = Some(Fault::Hang(gate));
    *host.processes.deadline.lock().unwrap() = Some(std::time::Duration::from_millis(50));
    let kept = service.run_now().await.unwrap();
    assert!(path.exists());
    assert!(
        kept.entries
            .iter()
            .any(|e| e.reason == "Running processes could not be inspected in time"),
        "{:?}",
        reasons(&kept)
    );
    // Let the stuck scan return before the next sweep.
    drop(release);
    *host.processes.fault.lock().unwrap() = None;
    let removed = service.run_now().await.unwrap();
    assert_eq!(removed.counts.removed, WireNumber::Finite(1.into()));
    assert!(!path.exists());
}

const MOUNTED: &str = "A filesystem is mounted inside the checkout at data";

#[tokio::test]
async fn a_filesystem_mounted_inside_a_git_checkout_keeps_it_until_it_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    *host.processes.mount.lock().unwrap() = Some("data".into());
    let preview = service.preview().await.unwrap();
    assert!(
        preview.entries.iter().any(|e| e.reason == MOUNTED),
        "{:?}",
        reasons(&preview)
    );
    let kept = service.run_now().await.unwrap();
    assert!(path.exists());
    assert_eq!(kept.counts.removed, WireNumber::Finite(0.into()));
    let entry = kept.entries.iter().find(|e| e.reason == MOUNTED).unwrap();
    assert_eq!(entry.outcome, StorageCleanupReportEntryOutcome::Kept);
    // The checkout itself being a mount point is the same hazard.
    *host.processes.mount.lock().unwrap() = Some("".into());
    let kept = service.run_now().await.unwrap();
    assert!(path.exists());
    assert!(
        kept.entries
            .iter()
            .any(|e| e.reason == "The checkout is a mount point"),
        "{:?}",
        reasons(&kept)
    );
    *host.processes.mount.lock().unwrap() = None;
    let removed = service.run_now().await.unwrap();
    assert_eq!(removed.counts.removed, WireNumber::Finite(1.into()));
    assert!(!path.exists());
}

#[tokio::test]
async fn a_filesystem_mounted_inside_a_scratch_folder_keeps_it_until_it_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let (path, host, service) = scratch_folder(temp.path()).await;
    *host.processes.mount.lock().unwrap() = Some("data".into());
    let preview = service.preview().await.unwrap();
    assert!(
        preview.entries.iter().any(|e| e.reason == MOUNTED),
        "{:?}",
        reasons(&preview)
    );
    let kept = service.run_now().await.unwrap();
    assert!(path.join("notes.md").exists());
    assert!(
        kept.entries.iter().any(|e| e.reason == MOUNTED),
        "{:?}",
        reasons(&kept)
    );
    *host.processes.mount.lock().unwrap() = None;
    service.run_now().await.unwrap();
    assert!(!path.exists());
}

/// The scan before a delete takes a while. A process of this user that replaces the idle folder
/// with a link to another folder in that window must not get the link's target emptied.
#[cfg(unix)]
#[tokio::test]
async fn a_scratch_folder_swapped_for_a_link_during_the_scan_does_not_empty_the_target() {
    let temp = tempfile::tempdir().unwrap();
    let (path, host, service) = scratch_folder(temp.path()).await;
    let project = temp.path().join("home-project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "fn main() {}\n").unwrap();
    std::fs::write(project.join("README.md"), "mine\n").unwrap();
    *host.processes.swap_for_link_to.lock().unwrap() = Some(project.clone());
    let report = service.run_now().await.unwrap();
    assert!(
        project.join("src/lib.rs").exists() && project.join("README.md").exists(),
        "cleanup emptied the folder a link pointed to: {:?}",
        reasons(&report)
    );
    assert!(path.is_symlink(), "the link is not T3's to remove");
    assert_eq!(report.counts.removed, WireNumber::Finite(0.into()));
}

/// The reviewer's case: a same-user process swaps `scratch/`, the folder above the cleanup root,
/// during the final scan. The path then names `elsewhere/quiet-otter`, which nothing checked.
#[cfg(unix)]
async fn swapped_parent_keeps_the_other_tree(swap: fn(&Path, &Path)) {
    let temp = tempfile::tempdir().unwrap();
    let (path, host, service) = scratch_folder(temp.path()).await;
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("quiet-otter/src")).unwrap();
    std::fs::write(elsewhere.join("quiet-otter/src/lib.rs"), "fn main() {}\n").unwrap();
    let scratch = temp.path().join("scratch");
    let moved = temp.path().join("moved-aside");
    let (a, b) = (scratch.clone(), elsewhere.clone());
    *host.processes.during_final_scan.lock().unwrap() = Some(Box::new(move |_| {
        std::fs::rename(&a, &moved).unwrap();
        swap(&a, &b);
    }));
    let report = service.run_now().await.unwrap();
    assert!(
        scratch.join("quiet-otter/src/lib.rs").exists(),
        "cleanup deleted a folder nobody checked: {:?}",
        reasons(&report)
    );
    assert!(
        temp.path()
            .join("moved-aside/quiet-otter/notes.md")
            .exists(),
        "the folder that was checked is untouched"
    );
    assert_eq!(report.counts.removed, WireNumber::Finite(0.into()));
    assert_eq!(report.counts.kept, WireNumber::Finite(1.into()));
    assert_eq!(report.entries[0].reason, "Folder was replaced since check");
    let _ = path;
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_above_a_scratch_folder_swapped_for_a_link_does_not_redirect_the_delete() {
    swapped_parent_keeps_the_other_tree(|scratch, elsewhere| {
        std::os::unix::fs::symlink(elsewhere, scratch).unwrap();
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_above_a_scratch_folder_renamed_into_place_does_not_redirect_the_delete() {
    swapped_parent_keeps_the_other_tree(|scratch, elsewhere| {
        std::fs::rename(elsewhere, scratch).unwrap();
    })
    .await;
}

/// Git resolves the worktree path itself, so the check is made right before `git worktree
/// remove`. A folder renamed in the worktree's place after the last scan, with a `.git` file
/// that names the same registration, is not what was checked and must stay.
#[cfg(unix)]
#[tokio::test]
async fn a_worktree_replaced_after_the_last_scan_is_not_removed() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    let moved = temp.path().join("moved-aside");
    *host.processes.during_final_scan.lock().unwrap() = Some(Box::new(move |folder| {
        std::fs::rename(folder, &moved).unwrap();
        std::fs::create_dir(folder).unwrap();
        std::fs::copy(moved.join(".git"), folder.join(".git")).unwrap();
    }));
    let report = service.run_now().await.unwrap();
    assert!(
        path.join(".git").exists(),
        "cleanup removed a folder nobody checked: {:?}",
        reasons(&report)
    );
    assert!(temp.path().join("moved-aside/tracked").exists());
    assert_eq!(report.counts.removed, WireNumber::Finite(0.into()));
    assert_eq!(report.entries[0].reason, "Folder was replaced since check");
}

/// A Git that records every launch and, when armed, swaps the checkout for another folder while
/// it runs the executor's filter-configuration read for `trigger`, as a same-user process racing
/// the sweep could. The command that follows is then launched on the replacement.
#[cfg(unix)]
struct RacingGit {
    trace: std::path::PathBuf,
    armed: std::path::PathBuf,
}
#[cfg(unix)]
impl RacingGit {
    /// `trigger` is the `-C` folder whose filter read swaps `path`; `replacement_files` is shell
    /// that fills the new folder, which is a different folder from the one that was checked.
    fn install(
        host: &Host,
        temp: &Path,
        trigger: &Path,
        path: &Path,
        replacement_files: &str,
    ) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let trace = temp.join("git-trace.log");
        let armed = temp.join("git-armed");
        let aside = temp.join("moved-aside");
        let script = temp.join("racing-git.sh");
        let q = |p: &Path| format!("'{}'", p.display());
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
dir=
if [ "$1" = "-C" ]; then dir=$2; fi
case " $* " in
  *--get-regexp*) label=filter-config ;;
  *" worktree remove "*) label=worktree-remove ;;
  *" clean "*) label=clean ;;
  *) label=other ;;
esac
echo "start $label" >> {trace}
if [ "$label" = filter-config ] && [ "$dir" -ef {trigger} ] && [ -e {armed} ]; then
  rm {armed}
  echo swap >> {trace}
  mv {path} {aside} && mkdir {path} && {replacement_files}
fi
git "$@"
code=$?
echo "exit $label $code" >> {trace}
exit $code
"#,
                trace = q(&trace),
                armed = q(&armed),
                trigger = q(trigger),
                path = q(path),
                aside = q(&aside),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        *host.git_program.lock().unwrap() = Some(script);
        Self { trace, armed }
    }
    fn arm(&self) -> impl FnOnce() + Send + use<> {
        let armed = self.armed.clone();
        move || std::fs::write(armed, "").unwrap()
    }
    fn trace(&self) -> Vec<String> {
        std::fs::read_to_string(&self.trace)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// The review's R1: the worktree is replaced while Git's executor reads the filter configuration
/// for `git worktree remove`, after the sweep's last identity comparison. The launch must compare
/// again, so the command never runs on the replacement.
#[cfg(unix)]
#[tokio::test]
async fn a_worktree_replaced_during_the_removal_launch_is_not_removed() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, path, host, service) = linked_repository(temp.path()).await;
    let (repo, path) = (repo.canonicalize().unwrap(), path.canonicalize().unwrap());
    let racing = RacingGit::install(
        &host,
        temp.path(),
        &repo,
        &path,
        &format!(
            "cp '{aside}/.git' '{aside}/tracked' '{path}'/",
            aside = temp.path().join("moved-aside").display(),
            path = path.display(),
        ),
    );
    *host.processes.during_final_scan.lock().unwrap() = Some(Box::new({
        let arm = racing.arm();
        move |_| arm()
    }));
    let report = service.run_now().await.unwrap();
    let trace = racing.trace();
    assert!(
        trace.contains(&"swap".to_owned()),
        "the replacement was not made during a filter read: {trace:?}"
    );
    assert!(
        path.join(".git").exists(),
        "git removed the replacement folder; trace {trace:?}, rows {:?}",
        reasons(&report)
    );
    assert!(temp.path().join("moved-aside/tracked").exists());
    assert!(
        !trace.contains(&"start worktree-remove".to_owned()),
        "the removal was launched on a replaced folder: {trace:?}"
    );
    assert_eq!(report.counts.removed, WireNumber::Finite(0.into()));
    assert_eq!(report.entries[0].reason, "Folder was replaced since check");
}

/// The review's unproven concern, made concrete: with tracked changes as the keep rule, `git
/// clean` runs before the final target comparison. A replacement made while its filter read runs
/// passes the repository binding (the `.git` file is the same file) and would be cleaned.
#[cfg(unix)]
#[tokio::test]
async fn a_worktree_replaced_during_the_clean_launch_is_not_cleaned() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    let path = path.canonicalize().unwrap();
    host.state
        .lock()
        .await
        .settings
        .storage_cleanup
        .worktree_keep_when = WorktreeKeepWhen::TrackedChanges;
    let racing = RacingGit::install(
        &host,
        temp.path(),
        &path,
        &path,
        &format!(
            "ln '{aside}/.git' '{path}'/.git && echo precious > '{path}'/precious.txt",
            aside = temp.path().join("moved-aside").display(),
            path = path.display(),
        ),
    );
    *host.after_settings.lock().unwrap() = Some(Box::new(racing.arm()));
    let report = service.run_now().await.unwrap();
    let trace = racing.trace();
    assert!(
        trace.contains(&"swap".to_owned()),
        "the replacement was not made during a filter read: {trace:?}"
    );
    assert!(
        path.join("precious.txt").exists(),
        "git clean ran on the replacement folder; trace {trace:?}, rows {:?}",
        reasons(&report)
    );
    assert!(
        !trace.contains(&"start clean".to_owned()),
        "`git clean` was launched on a replaced folder: {trace:?}"
    );
    assert!(temp.path().join("moved-aside/tracked").exists());
    assert_eq!(report.counts.removed, WireNumber::Finite(0.into()));
    assert_eq!(report.entries[0].reason, "Folder was replaced since check");
}

/// With nothing racing, both destructive commands are launched once and the sweep removes the
/// worktree: the launch comparison adds no false refusal.
#[cfg(unix)]
#[tokio::test]
async fn an_unchanged_worktree_is_cleaned_and_removed_through_the_guarded_launch() {
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    host.state
        .lock()
        .await
        .settings
        .storage_cleanup
        .worktree_keep_when = WorktreeKeepWhen::TrackedChanges;
    // Armed for a folder that is never `-C`, so the stub only records.
    let racing = RacingGit::install(&host, temp.path(), Path::new("/nowhere"), &path, "true");
    let report = service.run_now().await.unwrap();
    let trace = racing.trace();
    assert_eq!(
        report.counts.removed,
        WireNumber::Finite(1.into()),
        "{:?} {trace:?}",
        reasons(&report)
    );
    assert!(!path.exists());
    for command in ["start clean", "exit clean 0", "exit worktree-remove 0"] {
        assert!(trace.contains(&command.to_owned()), "{command}: {trace:?}");
    }
}

#[tokio::test]
async fn the_reason_shows_clients_the_process_name_and_no_control_characters() {
    let temp = tempfile::tempdir().unwrap();
    let (_, _, host, service) = linked_repository(temp.path()).await;
    *host.processes.occupant.lock().unwrap() = Some(Occupant {
        pid: 4242,
        name: "no\nde\u{1b}[2J".into(),
        hold: Hold::OpenFile,
        path: "/somewhere/secret.env".into(),
    });
    let kept = service.run_now().await.unwrap();
    let reason = &kept.entries[0].reason;
    assert_eq!(
        reason,
        "A running process is using the checkout: no\\nde\\u{1b}[2J"
    );
    // A process with no name still gets a reason.
    *host.processes.occupant.lock().unwrap() = Some(Occupant {
        pid: 4242,
        name: String::new(),
        hold: Hold::Root,
        path: "/somewhere".into(),
    });
    let kept = service.run_now().await.unwrap();
    assert_eq!(
        kept.entries[0].reason,
        "A running process is using the checkout"
    );
}

/// Set in the child that runs the namespace half of a test.
const NAMESPACE: &str = "T3_CLEANUP_TEST_NAMESPACE";

/// Runs `inner`, a test of this binary, in a rootless user and mount namespace, where it can
/// mount. A host that does not allow that skips the test.
fn in_new_namespace(inner: &str) {
    let base = tempfile::tempdir().unwrap();
    let (a, b) = (base.path().join("probe-a"), base.path().join("probe-b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let probe = std::process::Command::new("unshare")
        .args(["-Urm", "mount", "--bind"])
        .arg(&a)
        .arg(&b)
        .output();
    if !probe.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: this host does not allow `unshare -Urm` and a bind mount");
        return;
    }
    let output = std::process::Command::new("unshare")
        .arg("-Urm")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", inner, "--nocapture", "--test-threads=1"])
        .env(NAMESPACE, base.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        base.path().join("ran").exists(),
        "the namespace half did not run"
    );
}

fn mount_bind(source: &Path, target: &Path) {
    let status = std::process::Command::new("mount")
        .arg("--bind")
        .arg(source)
        .arg(target)
        .status()
        .unwrap();
    assert!(status.success());
}

fn unmount(target: &Path) {
    assert!(
        std::process::Command::new("umount")
            .arg(target)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn cleanup_never_deletes_through_a_bind_mount_inside_a_checkout() {
    in_new_namespace("a_bind_mount_inside_a_checkout_is_kept_in_the_namespace");
}

/// The namespace half: the real process table and mounts, a mount that points outside.
#[tokio::test]
async fn a_bind_mount_inside_a_checkout_is_kept_in_the_namespace() {
    let Some(base) = std::env::var_os(NAMESPACE).map(std::path::PathBuf::from) else {
        return;
    };
    let precious = |name: &str| {
        let outside = base.join(name);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious.txt"), "not T3's\n").unwrap();
        outside
    };
    // A Git checkout whose ignored `data/` shows a folder outside it.
    let temp = base.join("git");
    std::fs::create_dir_all(&temp).unwrap();
    let (repo, path, host, service) = linked_repository(&temp).await;
    std::fs::write(repo.join(".git/info/exclude"), "data/\n").unwrap();
    std::fs::create_dir(path.join("data")).unwrap();
    let outside = precious("outside-git");
    mount_bind(&outside, &path.join("data"));
    host.processes.real.store(true, Ordering::SeqCst);
    let preview = service.preview().await.unwrap();
    assert!(
        preview.entries.iter().any(|e| e.reason == MOUNTED),
        "{:?}",
        reasons(&preview)
    );
    let kept = service.run_now().await.unwrap();
    assert!(
        kept.entries.iter().any(|e| e.reason == MOUNTED),
        "{:?}",
        reasons(&kept)
    );
    assert!(path.exists());
    assert!(
        outside.join("precious.txt").exists(),
        "cleanup deleted a file outside the checkout"
    );
    unmount(&path.join("data"));
    let removed = service.run_now().await.unwrap();
    assert_eq!(
        removed.counts.removed,
        WireNumber::Finite(1.into()),
        "{:?}",
        reasons(&removed)
    );
    assert!(!path.exists());
    assert!(outside.join("precious.txt").exists());
    // A mount that appears after the scan: the scan reports none, and the walk that deletes still
    // stops at it.
    let temp = base.join("late-case");
    std::fs::create_dir_all(&temp).unwrap();
    let (path, host, service) = scratch_folder(&temp).await;
    std::fs::create_dir(path.join("data")).unwrap();
    let outside = precious("outside-late");
    mount_bind(&outside, &path.join("data"));
    assert!(!host.processes.real.load(Ordering::SeqCst));
    let kept = service.run_now().await.unwrap();
    assert!(
        kept.entries.iter().any(|e| e.reason == MOUNTED),
        "{:?}",
        reasons(&kept)
    );
    assert!(
        outside.join("precious.txt").exists(),
        "cleanup deleted a file outside the scratch folder through a late mount"
    );
    unmount(&path.join("data"));
    // The walk meets the mount after it deleted other folders: the row says the folder is only
    // partly removed, not that it was kept. Folders are walked later names first, so `z` goes.
    let temp = base.join("partial-case");
    std::fs::create_dir_all(&temp).unwrap();
    let (path, host, service) = scratch_folder(&temp).await;
    std::fs::create_dir_all(path.join("a/data")).unwrap();
    std::fs::create_dir_all(path.join("z")).unwrap();
    std::fs::write(path.join("z/file"), "x").unwrap();
    let outside = precious("outside-partial");
    mount_bind(&outside, &path.join("a/data"));
    assert!(!host.processes.real.load(Ordering::SeqCst));
    let report = service.run_now().await.unwrap();
    let entry = &report.entries[0];
    assert_eq!(
        entry.reason,
        "Partially removed: stopped at a mount at a/data"
    );
    assert_eq!(entry.outcome, StorageCleanupReportEntryOutcome::Failed);
    assert_eq!(report.counts.failed, WireNumber::Finite(1.into()));
    assert!(!path.join("z").exists());
    assert!(path.join("notes.md").exists());
    assert!(outside.join("precious.txt").exists());
    unmount(&path.join("a/data"));
    // A scratch folder.
    let temp = base.join("scratch-case");
    std::fs::create_dir_all(&temp).unwrap();
    let (path, host, service) = scratch_folder(&temp).await;
    std::fs::create_dir(path.join("data")).unwrap();
    let outside = precious("outside-scratch");
    mount_bind(&outside, &path.join("data"));
    host.processes.real.store(true, Ordering::SeqCst);
    let kept = service.run_now().await.unwrap();
    assert!(
        kept.entries.iter().any(|e| e.reason == MOUNTED),
        "{:?}",
        reasons(&kept)
    );
    assert!(path.join("notes.md").exists());
    assert!(
        outside.join("precious.txt").exists(),
        "cleanup deleted a file outside the scratch folder"
    );
    unmount(&path.join("data"));
    service.run_now().await.unwrap();
    assert!(!path.exists());
    assert!(outside.join("precious.txt").exists());
    std::fs::write(base.join("ran"), "").unwrap();
}

/// The fields of every event, as `name=value` text, from every test in this binary. Scoped
/// subscribers lose events to tests that cache a callsite's interest at the same time, so one
/// global subscriber serves them all and a test reads the lines that name its own folder.
#[derive(Clone, Default)]
struct Log(Arc<std::sync::Mutex<Vec<String>>>);
impl Log {
    fn install() -> Self {
        static LOG: std::sync::OnceLock<Log> = std::sync::OnceLock::new();
        LOG.get_or_init(|| {
            let log = Log::default();
            tracing::subscriber::set_global_default(log.clone()).unwrap();
            log
        })
        .clone()
    }
    fn lines_naming(&self, folder: &Path) -> Vec<String> {
        let folder = folder.to_string_lossy();
        let lines = self.0.lock().unwrap();
        lines
            .iter()
            .filter(|l| l.contains(&*folder))
            .cloned()
            .collect()
    }
}
impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(Vec<String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={value:?}", field.name()));
            }
        }
        let mut fields = Fields(Vec::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0.join(" "));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn the_log_names_the_process_that_keeps_a_checkout_and_what_the_scan_skipped() {
    let log = Log::install();
    let temp = tempfile::tempdir().unwrap();
    let (_, path, host, service) = linked_repository(temp.path()).await;
    let folder = dunce::canonicalize(&path).unwrap();
    *host.processes.occupant.lock().unwrap() = Some(job());
    service.run_now().await.unwrap();
    let lines = log.lines_naming(&folder);
    assert!(
        lines.iter().any(|line| line.contains("pid=4242")
            && line.contains("name=node")
            && line.contains("has /somewhere/build.log open")),
        "{lines:?}"
    );
    *host.processes.occupant.lock().unwrap() = None;
    *host.processes.skipped.lock().unwrap() = vec![Skipped {
        pid: 77,
        name: "ssh-agent".into(),
    }];
    service.run_now().await.unwrap();
    assert!(!path.exists());
    let lines = log.lines_naming(&folder);
    assert!(
        lines.iter().any(|line| line.contains("skipped=3")
            && line.contains("77 (ssh-agent)")
            && line.contains("namespaces=1")),
        "{lines:?}"
    );
}
