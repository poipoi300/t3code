#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::adapters::{
    config::{ConfigInputs, ServerFlags},
    forge::ForgeAdapter,
    git::GitAdapter,
    storage_cleanup::CleanupAdapter,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const RUN_SCRIPT: &str = r#"#!/bin/sh
set -eu
real_root=$(CDPATH= cd "$CLEANUP_TEST_ROOT" && pwd -P)
if [ "${1-}" = -C ]; then
    case "$2" in
        "$CLEANUP_TEST_ROOT"/*/repo|"$CLEANUP_TEST_ROOT"/*/worktrees/*|"$real_root"/*/repo|"$real_root"/*/worktrees/*)
            printf '%s|%s|%s|%s|%s\n' "$2" "${GIT_DIR-}" "${GIT_WORK_TREE-}" "${GIT_COMMON_DIR-}" "$*" >> "$CLEANUP_TEST_ROOT/git.log"
            ;;
    esac
fi
# A test may hold the first Git call made inside its checkout: it writes `entered`, then waits
# for `release`. Calls from other checkouts and later calls run at once.
if [ -p "$CLEANUP_TEST_ROOT/release" ]; then
    case "$PWD $*" in
        *"$CLEANUP_TEST_ROOT"/held-checkpoint/*|*"$real_root"/held-checkpoint/*)
            if mkdir "$CLEANUP_TEST_ROOT/held" 2>/dev/null; then
                printf '%s\n' "$*" > "$CLEANUP_TEST_ROOT/entered"
                read -r _ < "$CLEANUP_TEST_ROOT/release"
            fi
            ;;
    esac
fi
exec /usr/bin/git "$@"
"#;

const FORGE_SCRIPT: &str = r#"#!/bin/sh
set -eu
printf '%s|%s|%s|%s|%s|%s|%s\n' "${0##*/}" "$PWD" "${GIT_DIR-}" "${GIT_WORK_TREE-}" "${GIT_COMMON_DIR-}" "${GITLAB_HOST-}" "$*" >> "$CLEANUP_TEST_ROOT/forge.log"
case "${0##*/}" in
    gh) printf '%s\n' 'no oauth token found for github.com' >&2; exit 1 ;;
    *) printf '[]\n' ;;
esac
"#;

fn script(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

// The cleanup Git handle resolves git from the process environment. A child test process keeps
// the test PATH private and leaves the rest of libtest's parallel tests alone.
fn isolated_path(test: &str) -> Option<PathBuf> {
    let key = "CLEANUP_TEST_ROOT";
    if let Some(root) = std::env::var_os(key) {
        return Some(root.into());
    }
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    script(&bin.join("git"), RUN_SCRIPT);
    for name in ["glab", "az", "gh"] {
        script(&bin.join(name), FORGE_SCRIPT);
    }
    // Hosted forge lookups must not leave the machine: point every proxy variable at a port that
    // nothing listens on.
    let dead = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", socket.local_addr().unwrap())
    };
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test.split_once("::").unwrap().1, "--nocapture"])
        .env(key, root.path())
        .env(
            "PATH",
            std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap(),
        )
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .envs(
            [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ]
            .map(|name| (name, dead.as_str())),
        )
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_HOST")
        .env_remove("GH_REPO")
        .env_remove("GITLAB_HOST")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    None
}

fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("/usr/bin/git")
        .current_dir(cwd)
        .args([
            "-c",
            "user.name=T3 test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn worktree(home: &Path) -> (PathBuf, PathBuf) {
    let repo = home.join("repo");
    let tree = home.join("worktrees/feature");
    fs::create_dir_all(tree.parent().unwrap()).unwrap();
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["commit", "--allow-empty", "-m", "root"]);
    git(
        &repo,
        &["worktree", "add", "-b", "feature", tree.to_str().unwrap()],
    );
    (repo, tree)
}

async fn domains(home: &Path) -> (LocalServices, Domains, CancellationToken) {
    let userdata = home.join("userdata");
    fs::create_dir_all(&userdata).unwrap();
    fs::write(
        userdata.join("settings.json"),
        json!({
            "storageCleanup": {"worktreeOnDelete": true},
        })
        .to_string(),
    )
    .unwrap();
    let env: BTreeMap<_, _> = [
        "PATH",
        "CLEANUP_TEST_ROOT",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_GLOBAL",
    ]
    .into_iter()
    .map(|key| (key.into(), std::env::var(key).unwrap()))
    .collect();
    let config = resolve(&ConfigInputs {
        flags: ServerFlags {
            base_dir: Some(home.display().to_string()),
            host: Some("127.0.0.1".into()),
            port: Some(0),
            ..Default::default()
        },
        env: env.clone(),
        home: home.into(),
        process_cwd: home.into(),
        bootstrap: None,
        headless: true,
        force_auto_bootstrap: Some(false),
        service_managed: false,
        cli_log_level: None,
        automatic_port: None,
        persisted_observability: Default::default(),
        static_dir: None,
    })
    .unwrap();
    let mut local = LocalServices::open(config, 1, None).await.unwrap();
    let mut domains = Domains::default();
    let shutdown = CancellationToken::new();
    start_domains(
        &mut local,
        &shutdown,
        &mut domains,
        home.into(),
        env,
        &StartOptions {
            native_cleanup: true,
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    (local, domains, shutdown)
}

#[cfg(feature = "cloud")]
#[tokio::test]
async fn cloud_receives_the_descriptor_after_handlers_advertise_their_capabilities() {
    let Some(root) = isolated_path(concat!(
        module_path!(),
        "::cloud_receives_the_descriptor_after_handlers_advertise_their_capabilities"
    )) else {
        return;
    };
    let (mut local, mut domains, shutdown) = domains(&root.join("descriptor")).await;
    let cloud = domains
        .get::<crate::adapters::cloud::CloudAdapter>()
        .unwrap();
    assert_eq!(
        cloud.service.link.descriptor().capabilities.storage_cleanup,
        None
    );

    let handlers = crate::handlers::registry_with(&domains).unwrap();
    finalize_environment_descriptor(&mut local, &domains, &handlers).unwrap();
    let completed = cloud.service.link.descriptor();
    assert_eq!(completed.capabilities.storage_cleanup, Some(true));
    assert_eq!(
        handlers.disposition("orchestration.forceStopThread"),
        Some(true)
    );
    assert_eq!(completed.capabilities.thread_force_stop, Some(true));
    assert_eq!(completed.capabilities.otlp_endpoint_check, Some(true));
    assert_eq!(completed, local.environment);

    shutdown.cancel();
    let errors = domains.shutdown().await;
    assert!(errors.is_empty(), "{errors:?}");
    drop((cloud, handlers, domains));
    local.shutdown().await.unwrap();
}

fn deleted_worktree(home: &Path, project: &Path, tree: &Path) {
    let db =
        t3_persistence::rusqlite::Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    let date = "2020-01-01T00:00:00.000Z";
    let mut thread: Value = serde_json::from_str(
        include_str!("../../../../fixtures/samples/OrchestrationV2AppThread.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let fields = json!({
        "id": "owner", "projectId": "p", "title": "Deleted thread", "worktreePath": tree,
        "branch": "feature", "createdAt": date, "updatedAt": date, "settledAt": null,
        "settledOverride": null, "deletedAt": date, "lineage": {
            "rootThreadId": "owner", "parentThreadId": null, "relationshipToParent": null,
        }
    });
    thread
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    db.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('p','project',?1,'[]',?2,?2)", [project.to_str().unwrap(), date]).unwrap();
    db.execute("INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,deleted_at,payload_json) VALUES ('owner','p','test','codex','full-access','default',?1,?1,?1,?2)", [date, &thread.to_string()]).unwrap();
}

#[tokio::test]
async fn native_cleanup_waits_for_live_git_and_uses_pinned_commands() {
    let Some(root) = isolated_path(concat!(
        module_path!(),
        "::native_cleanup_waits_for_live_git_and_uses_pinned_commands"
    )) else {
        return;
    };
    let home = root.join("worker");
    let (repo, tree) = worktree(&home);
    let canonical_tree = tree.canonicalize().unwrap();
    let (local, mut domains, shutdown) = domains(&home).await;
    deleted_worktree(&home, &repo, &tree);
    let cleanup = domains.get::<CleanupAdapter>().unwrap();
    let git = domains.get::<GitAdapter>().unwrap().at(&tree);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = root.join("live-git");
    script(
        &fixture,
        r#"#!/bin/bash
set -eu
exec 3<>"/dev/tcp/127.0.0.1/$CLEANUP_WORKER_PORT"
exec /usr/bin/git "$@" <&3 >&3
"#,
    );
    let git = git.with_program(fixture).with_environment(BTreeMap::from([(
        "CLEANUP_WORKER_PORT".into(),
        Some(listener.local_addr().unwrap().port().to_string().into()),
    )]));
    let worker = tokio::spawn(async move {
        git.execute(
            &["cat-file", "--batch-check"],
            t3_git::ExecuteOptions::default(),
        )
        .await
    });
    let (socket, _) = tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = BufReader::new(socket);
    socket.write_all(b"HEAD\n").await.unwrap();
    let mut header = String::new();
    socket.read_line(&mut header).await.unwrap();
    assert_eq!(header.split_whitespace().nth(1), Some("commit"), "{header}");
    let trace = root.join("git.log");
    fs::write(&trace, "").unwrap();
    let kept = cleanup.run().await.unwrap();
    let kept = serde_json::to_value(kept).unwrap();
    assert!(
        kept["entries"].as_array().unwrap().iter().any(|entry| {
            entry["path"] == canonical_tree.to_str().unwrap()
                && entry["reason"] == "Workspace is busy"
        }),
        "{kept}"
    );
    assert!(tree.join(".git").is_file());
    assert!(!worker.is_finished());
    assert!(fs::read_to_string(&trace).unwrap().is_empty());

    socket.shutdown().await.unwrap();
    worker.await.unwrap().unwrap();
    let removed = serde_json::to_value(cleanup.run().await.unwrap()).unwrap();
    assert!(!tree.exists(), "{removed}");
    let trace = fs::read_to_string(trace).unwrap();
    assert!(
        trace.lines().any(|line| line.contains(" worktree remove ")),
        "{trace}"
    );
    assert_pinned(&trace);
    shutdown.cancel();
    assert!(domains.shutdown().await.is_empty());
    local.shutdown().await.unwrap();
}

fn assert_pinned(trace: &str) {
    for line in trace.lines() {
        let [cwd, directory, worktree, common, command] =
            line.splitn(5, '|').collect::<Vec<_>>().try_into().unwrap();
        if cwd != worktree {
            assert_eq!(
                Path::new(cwd).canonicalize().unwrap(),
                Path::new(worktree),
                "{line}"
            );
        }
        assert!(
            Path::new(directory).is_absolute() && Path::new(common).is_absolute(),
            "{line}"
        );
        assert!(
            command.contains(&format!(" --git-dir {directory} --work-tree {worktree} ")),
            "{line}"
        );
    }
}

#[tokio::test]
async fn native_cleanup_keeps_checkout_bound_forge_clis_out() {
    let Some(root) = isolated_path(concat!(
        module_path!(),
        "::native_cleanup_keeps_checkout_bound_forge_clis_out"
    )) else {
        return;
    };
    let home = root.join("forges");
    let (repo, tree) = worktree(&home);
    let (local, mut domains, shutdown) = domains(&home).await;
    let forge = domains.get::<ForgeAdapter>().unwrap();
    let source = t3_git::Git::new(&repo)
        .cleanup_checkout(None, None)
        .await
        .unwrap();
    let tree = t3_git::Git::new(&tree)
        .cleanup_checkout(source.recorded_repository().unwrap(), None)
        .await
        .unwrap();
    git(
        &repo,
        &["remote", "add", "origin", "https://gitlab.com/acme/web.git"],
    );
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(
        tree.cwd(),
        &["update-ref", "refs/remotes/origin/feature", "HEAD"],
    );
    git(tree.cwd(), &["branch", "--set-upstream-to=origin/feature"]);
    let mut verdicts = Vec::new();
    for url in [
        "https://gitlab.com/acme/web.git",
        "https://dev.azure.com/acme/project/_git/web",
        "https://forge.example/acme/web.git",
    ] {
        git(&repo, &["remote", "set-url", "origin", url]);
        verdicts.push(forge.cleanup_pull_request(&tree, "feature").await);
    }
    let trace = fs::read_to_string(root.join("forge.log")).unwrap_or_default();
    assert!(
        trace.is_empty(),
        "cleanup launched forge commands:\n{trace}"
    );
    assert!(
        verdicts.iter().all(|v| matches!(v, Ok(None))),
        "{verdicts:?}"
    );
    shutdown.cancel();
    assert!(domains.shutdown().await.is_empty());
    local.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cleanup_waits_for_all_deleted_checkout_owners() {
    let Some(root) = isolated_path(concat!(
        module_path!(),
        "::native_cleanup_waits_for_all_deleted_checkout_owners"
    )) else {
        return;
    };
    let home = root.join("owners");
    let (repo, tree) = worktree(&home);
    let (local, mut domains, shutdown) = domains(&home).await;
    deleted_worktree(&home, &repo, &tree);
    let db =
        t3_persistence::rusqlite::Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.execute(
        "INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,deleted_at,payload_json)
         SELECT 'second',project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,deleted_at,
                json_set(payload_json,'$.id','second','$.lineage.rootThreadId','second')
         FROM orchestration_v2_projection_threads WHERE thread_id='owner'",
        [],
    ).unwrap();
    db.execute(
        "INSERT INTO orchestration_v2_effect_outbox(effect_id,command_id,thread_id,effect_type,payload_json,status,available_at,created_at,updated_at)
         SELECT 'job','cmd','second','test','{}','failed',deleted_at,deleted_at,deleted_at
         FROM orchestration_v2_projection_threads WHERE thread_id='second'",
        [],
    ).unwrap();
    let cleanup = domains.get::<CleanupAdapter>().unwrap();
    let kept = cleanup.run().await.unwrap();
    assert!(tree.exists(), "{kept:?}");
    assert!(
        kept.entries
            .iter()
            .any(|entry| entry.reason == "Thread deletion is still pending"),
        "{kept:?}"
    );
    db.execute(
        "UPDATE orchestration_v2_effect_outbox SET status='succeeded' WHERE effect_id='job'",
        [],
    )
    .unwrap();
    let removed = cleanup.run().await.unwrap();
    assert!(!tree.exists(), "{removed:?}");
    drop(db);
    shutdown.cancel();
    assert!(domains.shutdown().await.is_empty());
    local.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cleanup_fences_checkpoint_repository_work() {
    let Some(root) = isolated_path(concat!(
        module_path!(),
        "::native_cleanup_fences_checkpoint_repository_work"
    )) else {
        return;
    };
    let home = root.join("checkpoints");
    let (_repo, tree) = worktree(&home);
    let (local, mut domains, shutdown) = domains(&home).await;
    let git = domains.get::<GitAdapter>().unwrap().at(&tree);
    let orchestration = domains
        .get::<crate::adapters::orchestration::OrchestrationAdapter>()
        .unwrap();
    let fence = git.try_quiesce_workers().unwrap();
    let result = orchestration.trust_repository(&tree).await;
    assert!(
        result.is_err_and(|error| error.to_string().contains("Storage cleanup")),
        "the checkpoint backend entered a checkout under the native cleanup fence"
    );
    drop(fence);
    orchestration.trust_repository(&tree).await.unwrap();
    shutdown.cancel();
    assert!(domains.shutdown().await.is_empty());
    local.shutdown().await.unwrap();
}

fn mkfifo(path: &Path) {
    let status = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn native_cleanup_waits_for_a_live_checkpoint_backend_worker() {
    let Some(root) = isolated_path(concat!(
        module_path!(),
        "::native_cleanup_waits_for_a_live_checkpoint_backend_worker"
    )) else {
        return;
    };
    let home = root.join("held-checkpoint");
    let (repo, tree) = worktree(&home);
    let canonical_tree = tree.canonicalize().unwrap();
    let (local, mut domains, shutdown) = domains(&home).await;
    deleted_worktree(&home, &repo, &tree);
    let cleanup = domains.get::<CleanupAdapter>().unwrap();
    let orchestration = domains
        .get::<crate::adapters::orchestration::OrchestrationAdapter>()
        .unwrap();
    let (entered, release) = (root.join("entered"), root.join("release"));
    mkfifo(&entered);
    mkfifo(&release);
    // The checkpoint backend builds its own Git handle: its worker is not one of the Git
    // adapter's. The stub holds its first Git call, so the worker stays alive.
    let worker = tokio::spawn({
        let tree = tree.clone();
        async move { orchestration.trust_repository(&tree).await }
    });
    let held = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tokio::task::spawn_blocking(move || fs::read_to_string(entered)),
    )
    .await
    .expect("the checkpoint backend never started a Git worker")
    .unwrap()
    .unwrap();
    assert!(!held.is_empty());
    assert!(!worker.is_finished());
    let kept = serde_json::to_value(cleanup.run().await.unwrap()).unwrap();
    assert!(
        kept["entries"].as_array().unwrap().iter().any(|entry| {
            entry["path"] == canonical_tree.to_str().unwrap()
                && entry["reason"] == "Workspace is busy"
        }),
        "cleanup did not wait for the checkpoint backend's Git worker: {kept}"
    );
    assert!(tree.join(".git").is_file());
    assert!(!worker.is_finished());

    tokio::task::spawn_blocking(move || fs::write(release, "go\n"))
        .await
        .unwrap()
        .unwrap();
    worker.await.unwrap().unwrap();
    let removed = serde_json::to_value(cleanup.run().await.unwrap()).unwrap();
    assert!(!tree.exists(), "{removed}");
    shutdown.cancel();
    assert!(domains.shutdown().await.is_empty());
    local.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cleanup_pins_the_git_reads_of_hosted_forge_lookups() {
    let Some(root) = isolated_path(concat!(
        module_path!(),
        "::native_cleanup_pins_the_git_reads_of_hosted_forge_lookups"
    )) else {
        return;
    };
    let home = root.join("hosted");
    let (repo, tree) = worktree(&home);
    let (local, mut domains, shutdown) = domains(&home).await;
    let forge = domains.get::<ForgeAdapter>().unwrap();
    let source = t3_git::Git::new(&repo)
        .cleanup_checkout(None, None)
        .await
        .unwrap();
    let tree = t3_git::Git::new(&tree)
        .cleanup_checkout(source.recorded_repository().unwrap(), None)
        .await
        .unwrap();
    git(
        &repo,
        &["remote", "add", "origin", "https://github.com/acme/web.git"],
    );
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(
        tree.cwd(),
        &["update-ref", "refs/remotes/origin/feature", "HEAD"],
    );
    git(tree.cwd(), &["branch", "--set-upstream-to=origin/feature"]);
    let trace = root.join("git.log");
    // GitHub and a hosted Bitbucket repository are the two kinds cleanup looks up; a Bitbucket
    // remote without a repository path has no lookup, and must not fall back to unpinned Git.
    for url in [
        "https://github.com/acme/web.git",
        "https://bitbucket.org/acme/web.git",
        "https://bitbucket.org/",
    ] {
        git(&repo, &["remote", "set-url", "origin", url]);
        fs::write(&trace, "").unwrap();
        let _ = forge.cleanup_pull_request(&tree, "feature").await;
        let reads = fs::read_to_string(&trace).unwrap();
        assert!(
            !reads.is_empty(),
            "{url}: the lookup read nothing from the checkout"
        );
        assert_pinned(&reads);
    }
    // The only forge CLI cleanup may run is the GitHub token lookup.
    let forge_log = fs::read_to_string(root.join("forge.log")).unwrap_or_default();
    for line in forge_log.lines() {
        let fields: Vec<_> = line.split('|').collect();
        assert_eq!(
            (fields[0], fields[fields.len() - 1]),
            ("gh", "auth token --hostname=github.com"),
            "{line}"
        );
    }
    shutdown.cancel();
    assert!(domains.shutdown().await.is_empty());
    local.shutdown().await.unwrap();
}

/// Starts the job a user would start in a terminal with `nohup … &`. It keeps writing into its
/// working directory and tells the test its pid on a socket that stays open while it lives.
const JOB_SCRIPT: &str = r#"#!/bin/bash
exec 3<>"/dev/tcp/127.0.0.1/$CLEANUP_JOB_PORT"
echo $$ >&3
while :; do date +%s%N >> background.log; sleep 0.1; done
"#;

struct Job(Option<u32>);
impl Job {
    fn stop(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.stop();
    }
}

#[tokio::test]
async fn native_cleanup_keeps_a_checkout_while_a_terminal_job_still_uses_it() {
    let Some(root) = isolated_path(concat!(
        module_path!(),
        "::native_cleanup_keeps_a_checkout_while_a_terminal_job_still_uses_it"
    )) else {
        return;
    };
    let home = root.join("terminal-job");
    let (repo, tree) = worktree(&home);
    let canonical_tree = tree.canonicalize().unwrap();
    // The job's log is ignored, so only the process check stands between it and `--force`.
    fs::write(tree.join(".gitignore"), "*.log\n").unwrap();
    git(&tree, &["add", ".gitignore"]);
    git(&tree, &["commit", "-m", "ignore logs"]);
    let (local, mut domains, shutdown) = domains(&home).await;
    deleted_worktree(&home, &repo, &tree);
    let cleanup = domains.get::<CleanupAdapter>().unwrap();
    let terminal = domains
        .get::<crate::adapters::terminal::TerminalAdapter>()
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let script = root.join("job.sh");
    self::script(&script, JOB_SCRIPT);
    let input = |data: &str| -> Value {
        json!({"threadId": "terminal-thread", "terminalId": "main", "data": data})
    };
    terminal
        .open(
            serde_json::from_value(json!({
                "threadId": "terminal-thread", "terminalId": "main", "cwd": tree,
                "worktreePath": tree,
            }))
            .unwrap(),
        )
        .await
        .map_err(|_| "terminal.open failed")
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    terminal
        .write(
            serde_json::from_value(input(&format!(
                "CLEANUP_JOB_PORT={port} nohup {} >/dev/null 2>&1 &\r",
                script.display()
            )))
            .unwrap(),
        )
        .await
        .map_err(|_| "terminal.write failed")
        .unwrap();
    let (socket, _) = tokio::time::timeout(std::time::Duration::from_secs(20), listener.accept())
        .await
        .expect("the terminal never started the job")
        .unwrap();
    let mut socket = BufReader::new(socket);
    let mut pid = String::new();
    socket.read_line(&mut pid).await.unwrap();
    let mut job = Job(Some(pid.trim().parse().unwrap()));

    terminal
        .close(
            serde_json::from_value(json!({
                "threadId": "terminal-thread", "terminalId": "main",
            }))
            .unwrap(),
        )
        .await
        .map_err(|_| "terminal.close failed")
        .unwrap();
    // The closed shell is reaped after a short drain; the sweeps that follow wait on it.
    // A sweep never gives up its own verdict, so the loop only waits for the terminal reason to clear.
    let verdict = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let report = serde_json::to_value(cleanup.run().await.unwrap()).unwrap();
            let entry = report["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["path"] == canonical_tree.to_str().unwrap())
                .cloned();
            let terminal_open = entry.as_ref().is_some_and(|entry| {
                entry["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.to_ascii_lowercase().starts_with("open terminal"))
            });
            if !terminal_open {
                break entry;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the closed terminal was never reaped");
    assert!(
        tree.join(".git").is_file(),
        "cleanup removed a checkout a background job still runs in: {verdict:?}"
    );
    // A client reads the process's name; the pid and the path stay in the server's log.
    let verdict = verdict.expect("cleanup did not report the occupied checkout");
    assert_eq!(
        verdict["reason"],
        "A running process is using the checkout: job.sh"
    );
    assert!(!verdict["reason"].as_str().unwrap().contains(pid.trim()));
    assert!(tree.join("background.log").exists());

    // The socket closes when the job exits; the sweep then removes the checkout. The job's last
    // `sleep` may outlive it by a moment, and the kernel gives no event for that.
    job.stop();
    let mut closed = String::new();
    assert_eq!(socket.read_line(&mut closed).await.unwrap(), 0);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while tree.exists() {
            let _ = cleanup.run().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("cleanup kept the checkout after the job exited");
    shutdown.cancel();
    assert!(domains.shutdown().await.is_empty());
    local.shutdown().await.unwrap();
}
