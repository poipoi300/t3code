mod common;
use common::{Repository, TestResult};
use t3_git::{ExecuteOptions, checkpoint_ref};

#[cfg(unix)]
#[tokio::test]
async fn a_repository_binding_preserves_newlines_in_checkout_paths() -> TestResult {
    let repo = Repository::new().await?;
    let relocated = repo.temp.path().join("checkout\nwith-newline");
    std::fs::rename(repo.root(), &relocated)?;
    let binding = repo
        .git
        .at(&relocated)
        .bind_repository()
        .await?
        .expect("binding");
    assert_eq!(binding.top_level, relocated.canonicalize()?);
    assert_eq!(binding.git_dir, relocated.join(".git").canonicalize()?);
    Ok(())
}

#[tokio::test]
async fn refusing_a_cloned_destination_keeps_the_previous_repository_binding() -> TestResult {
    let repo = Repository::new().await?;
    let previous = repo.git.bind_repository().await?.expect("binding");
    let git_directory = repo.root().join(".git");
    let saved = repo.temp.path().join("original.git");
    std::fs::rename(&git_directory, &saved)?;
    repo.git
        .execute(
            &["init", "--initial-branch=other"],
            ExecuteOptions::default(),
        )
        .await?;
    let mut wrong_destination = t3_git::FileId::directory(repo.root())?;
    wrong_destination.inode = wrong_destination.inode.wrapping_add(1);
    let replacement = t3_git::FileId::directory(&git_directory)?;
    assert!(matches!(
        repo.git
            .bind_cloned_repository(wrong_destination, replacement)
            .await,
        Err(t3_git::GitError::RepositoryChanged { .. })
    ));
    assert!(matches!(
        repo.git.bind_repository().await,
        Err(t3_git::GitError::RepositoryChanged { .. })
    ));
    std::fs::rename(&git_directory, repo.temp.path().join("replacement.git"))?;
    std::fs::rename(saved, git_directory)?;
    assert_eq!(repo.git.bind_repository().await?, Some(previous));
    Ok(())
}

async fn planted_repository_is_refused(operation: &str) -> TestResult {
    let mut failures = Vec::new();
    for git_file in [false, true] {
        let repo = Repository::new().await?;
        repo.write("pkg/f", "real checkpoint\n")?;
        repo.commit("real").await?;
        let scope = repo.git.at(repo.root().join("pkg"));
        let reference = checkpoint_ref("bound-scope", 0);
        scope.capture_checkpoint(&reference).await?;
        scope.status().await?;
        let mut init = vec!["init", "--initial-branch=planted"];
        let outside = repo.temp.path().join("planted.git");
        let outside_text = outside.to_string_lossy();
        if git_file {
            init.extend(["--separate-git-dir", &outside_text]);
        }
        scope.execute(&init, ExecuteOptions::default()).await?;
        let user_edit = "user's real uncommitted edit\n";
        std::fs::write(scope.cwd().join("f"), "x".repeat(user_edit.len()))?;
        std::fs::write(scope.cwd().join(".gitattributes"), "f filter=plant\n")?;
        scope
            .execute(&["add", "f", ".gitattributes"], ExecuteOptions::default())
            .await?;
        scope
            .execute(&["commit", "-m", "planted"], ExecuteOptions::default())
            .await?;
        scope
            .execute(
                &["update-ref", &reference, "HEAD"],
                ExecuteOptions::default(),
            )
            .await?;
        let marker = repo.temp.path().join("helper-ran");
        let script = repo.temp.path().join("helper.sh");
        let marker_path = marker.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &script,
            format!(
                "printf '%s\\n' \"$1\" >> '{marker_path}'\nif [ \"$1\" = clean ] || [ \"$1\" = smudge ]; then cat; fi\n"
            ),
        )?;
        let script_path = script.to_string_lossy().replace('\\', "/");
        for (key, command) in [
            ("core.fsmonitor", format!("sh '{script_path}' fsmonitor")),
            ("filter.plant.clean", format!("sh '{script_path}' clean")),
            ("filter.plant.smudge", format!("sh '{script_path}' smudge")),
        ] {
            scope
                .execute(&["config", key, &command], ExecuteOptions::default())
                .await?;
        }
        std::fs::write(scope.cwd().join("f"), user_edit)?;
        let timestamp = filetime::FileTime::from_unix_time(2_000_000_000, 0);
        filetime::set_file_times(scope.cwd().join("f"), timestamp, timestamp)?;
        std::fs::write(scope.cwd().join("notes.txt"), "user notes\n")?;
        let result = match operation {
            "capture" => {
                scope
                    .capture_checkpoint(&checkpoint_ref("bound-scope", 1))
                    .await
            }
            "restore" => scope
                .restore_checkpoint(&reference, false)
                .await
                .map(|_| ()),
            "status" => scope.status().await.map(|_| ()),
            _ => unreachable!(),
        };
        let unchanged = std::fs::read_to_string(scope.cwd().join("f"))
            .ok()
            .as_deref()
            == Some("user's real uncommitted edit\n")
            && std::fs::read_to_string(scope.cwd().join("notes.txt"))
                .ok()
                .as_deref()
                == Some("user notes\n");
        if !result
            .as_ref()
            .is_err_and(|error| error.to_string().contains("repository identity changed"))
            || marker.exists()
            || !unchanged
        {
            failures.push(format!(
                "git_file={git_file}: {result:?}, marker={}, unchanged={unchanged}",
                marker.exists()
            ));
        }
        if operation == "status" {
            scope
                .execute(
                    &["-c", "core.fsmonitor=false", "status", "--porcelain"],
                    ExecuteOptions::default(),
                )
                .await?;
            assert!(
                marker.exists(),
                "unbound status must exercise the planted filter"
            );
        }
    }
    assert!(failures.is_empty(), "{operation}: {failures:#?}");
    Ok(())
}

#[tokio::test]
async fn capture_refuses_a_valid_planted_repository_and_git_file() -> TestResult {
    planted_repository_is_refused("capture").await
}

#[tokio::test]
async fn restore_refuses_a_valid_planted_repository_and_git_file() -> TestResult {
    planted_repository_is_refused("restore").await
}

#[tokio::test]
async fn status_refuses_a_valid_planted_repository_and_git_file() -> TestResult {
    planted_repository_is_refused("status").await
}

#[tokio::test]
async fn checkpoint_commands_disable_the_real_repository_fsmonitor() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("pkg/f", "checkpoint\n")?;
    repo.commit("real").await?;
    let trace = repo.temp.path().join("git-trace.jsonl");
    let trace_env = std::collections::BTreeMap::from([(
        "GIT_TRACE2_EVENT".into(),
        Some(trace.as_os_str().to_owned()),
    )]);
    let scope = repo
        .git
        .at(repo.root().join("pkg"))
        .with_environment(trace_env);
    let marker = repo.temp.path().join("fsmonitor-ran");
    let marker_path = marker.to_string_lossy().replace('\\', "/");
    let command = format!("sh -c 'echo ran >> \"{marker_path}\"'");
    repo.command(&["config", "core.fsmonitor", &command])
        .await?;
    let common_marker = repo.temp.path().join("filter-common-dir");
    let common_marker_path = common_marker.to_string_lossy().replace('\\', "/");
    let filter =
        format!("sh -c 'printf \"%s\" \"$GIT_COMMON_DIR\" > \"{common_marker_path}\"; cat'");
    repo.command(&["config", "filter.bound.clean", &filter])
        .await?;
    repo.write("pkg/.gitattributes", "f filter=bound\n")?;
    repo.write("pkg/f", "checkpoint with filter\n")?;
    let reference = checkpoint_ref("real-config", 0);
    scope.capture_checkpoint(&reference).await?;
    assert_eq!(
        std::fs::canonicalize(std::fs::read_to_string(common_marker)?)?,
        std::fs::canonicalize(repo.root().join(".git"))?,
    );
    repo.write("pkg/f", "dirty\n")?;
    repo.write("pkg/junk", "junk\n")?;
    assert!(scope.restore_checkpoint(&reference, false).await?);
    scope.status().await?;
    assert!(!marker.exists(), "checkpoint/status invoked core.fsmonitor");
    let mut pinned = 0;
    for line in std::fs::read_to_string(trace)?.lines() {
        let event: serde_json::Value = serde_json::from_str(line)?;
        if event["event"] != "start" {
            continue;
        }
        let args: Vec<_> = event["argv"]
            .as_array()
            .expect("argv")
            .iter()
            .filter_map(|arg| arg.as_str())
            .collect();
        assert!(args.contains(&"core.fsmonitor=false"), "{args:?}");
        if !args.contains(&"--absolute-git-dir") {
            assert!(
                args.contains(&"--git-dir") && args.contains(&"--work-tree"),
                "{args:?}"
            );
            pinned += 1;
        }
    }
    assert!(pinned > 0);
    repo.command(&["status", "--porcelain"]).await?;
    assert!(
        marker.exists(),
        "the fsmonitor fixture must run without the override"
    );
    Ok(())
}

#[tokio::test]
async fn legitimate_submodules_and_nested_worktrees_keep_their_repository_identity() -> TestResult {
    for worktree in [false, true] {
        let repo = Repository::new().await?;
        repo.write("pkg/f", "real checkpoint\n")?;
        let head = repo.commit("real").await?;
        let scope = repo.git.at(repo.root().join("pkg"));
        let reference = checkpoint_ref("legitimate", 0);
        scope.capture_checkpoint(&reference).await?;
        if worktree {
            repo.command(&["worktree", "add", "-b", "nested", "pkg/nested", "HEAD"])
                .await?;
        } else {
            let source = Repository::new().await?;
            source.write("f", "submodule\n")?;
            source.commit("source").await?;
            repo.command(&[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &source.root().to_string_lossy(),
                "pkg/nested",
            ])
            .await?;
            repo.command(&["commit", "-m", "submodule"]).await?;
        }
        let nested = repo.git.at(scope.cwd().join("nested"));
        let nested_reference = checkpoint_ref("nested", 0);
        nested.capture_checkpoint(&nested_reference).await?;
        std::fs::write(nested.cwd().join("junk"), "nested junk\n")?;
        repo.write("pkg/f", "dirty\n")?;
        scope
            .capture_checkpoint(&checkpoint_ref("legitimate", 1))
            .await?;
        assert!(scope.restore_checkpoint(&reference, false).await?);
        assert_eq!(
            std::fs::read_to_string(nested.cwd().join("junk"))?,
            "nested junk\n"
        );
        assert!(scope.status().await?.is_repo);
        assert!(nested.status().await?.is_repo);
        assert!(nested.restore_checkpoint(&nested_reference, false).await?);
        assert!(!nested.cwd().join("junk").exists());
        if worktree {
            assert_eq!(repo.command(&["rev-parse", "HEAD"]).await?.trim(), head);
        }
    }
    Ok(())
}

#[tokio::test]
async fn persisted_identity_refuses_a_repository_planted_before_first_scope_read() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("pkg/f", "real\n")?;
    repo.commit("real").await?;
    let identity = repo.git.bind_repository().await?.expect("bound repository");
    let saved = serde_json::to_vec(&identity)?;
    let scope = repo.git.at(repo.root().join("pkg"));
    scope.execute(&["init"], ExecuteOptions::default()).await?;
    let result = scope
        .with_repository_binding(serde_json::from_slice(&saved)?)
        .await;
    assert!(matches!(
        result,
        Err(t3_git::GitError::RepositoryChanged { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn linked_worktree_binding_refuses_gitdir_and_commondir_redirection() -> TestResult {
    for common in [false, true] {
        let repo = Repository::new().await?;
        repo.write("f", "real\n")?;
        repo.commit("real").await?;
        let checkout = repo.temp.path().join("checkout");
        repo.command(&[
            "worktree",
            "add",
            "-b",
            "linked",
            &checkout.to_string_lossy(),
        ])
        .await?;
        let scope = repo.git.at(&checkout);
        let identity = scope.bind_repository().await?.expect("worktree identity");
        let other = Repository::new().await?;
        let path = if common {
            identity.git_dir.join("commondir")
        } else {
            checkout.join(".git")
        };
        std::fs::write(
            &path,
            format!(
                "{}{}\n",
                if common { "" } else { "gitdir: " },
                other.root().join(".git").display()
            ),
        )?;
        let error = scope
            .status()
            .await
            .expect_err("changed repository must be refused");
        assert!(
            matches!(error, t3_git::GitError::RepositoryChanged { .. }),
            "{error:?}"
        );
        let t3_git::GitError::RepositoryChanged { path: changed, .. } = error else {
            unreachable!()
        };
        assert_eq!(
            std::fs::canonicalize(changed)?,
            std::fs::canonicalize(path)?
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_recreated_git_handle_cannot_forget_the_scope_identity() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("pkg/f", "real\n")?;
    repo.commit("real").await?;
    let scope = repo.git.at(repo.root().join("pkg"));
    scope.bind_repository().await?.expect("repository");
    scope.execute(&["init"], ExecuteOptions::default()).await?;
    let environment = std::collections::BTreeMap::from([
        (
            "GIT_CONFIG_GLOBAL".into(),
            Some(repo.temp.path().join("no-global").into_os_string()),
        ),
        (
            "GIT_CONFIG_SYSTEM".into(),
            Some(repo.temp.path().join("no-system").into_os_string()),
        ),
        ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
        ("GIT_CONFIG_COUNT".into(), Some("0".into())),
    ]);
    let fresh = t3_git::Git::new(scope.cwd()).with_environment(environment);
    let result = fresh.status().await;
    assert!(matches!(
        result,
        Err(t3_git::GitError::RepositoryChanged { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn persisted_handles_revalidate_discovery_before_each_operation() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("pkg/f", "real\n")?;
    repo.commit("real").await?;
    let identity = repo.git.bind_repository().await?.expect("repository");
    let scope = repo
        .git
        .at(repo.root().join("pkg"))
        .with_repository_binding(identity)
        .await?;
    let other = repo.temp.path().join("other-worktree");
    std::fs::create_dir(&other)?;
    repo.command(&["config", "core.worktree", &other.to_string_lossy()])
        .await?;
    assert!(matches!(
        scope.status().await,
        Err(t3_git::GitError::RepositoryChanged { .. })
    ));
    assert!(matches!(
        scope.resolve_checkpoint("HEAD").await,
        Err(t3_git::GitError::RepositoryChanged { .. })
    ));
    assert!(matches!(
        scope
            .capture_checkpoint(&checkpoint_ref("changed-top-level", 0))
            .await,
        Err(t3_git::GitError::RepositoryChanged { .. })
    ));
    assert!(matches!(
        scope.restore_checkpoint("HEAD", false).await,
        Err(t3_git::GitError::RepositoryChanged { .. })
    ));
    Ok(())
}

/// A clean-filter helper that records each run in `marker` and passes content through.
fn marker_filter(repo: &Repository, name: &str) -> std::io::Result<(std::path::PathBuf, String)> {
    let marker = repo.temp.path().join(format!("{name}-ran"));
    let script = repo.temp.path().join(format!("{name}.sh"));
    let marker_path = marker.to_string_lossy().replace('\\', "/");
    std::fs::write(
        &script,
        format!("printf '%s\\n' \"$1\" >> '{marker_path}'\ncat\n"),
    )?;
    let command = format!("sh '{}' clean", script.to_string_lossy().replace('\\', "/"));
    Ok((marker, command))
}

/// Re-review 4 F4: the real `.git` moved aside and a repository created at the same path, with a
/// clean filter on `f` that records each run. Returns the filter's marker.
async fn replace_git_directory_at_the_same_path(
    repo: &Repository,
) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    std::fs::rename(repo.root().join(".git"), repo.temp.path().join("real.git"))?;
    repo.command(&["init", "--initial-branch=planted"]).await?;
    let (marker, command) = marker_filter(repo, "swapped")?;
    repo.command(&["config", "filter.plant.clean", &command])
        .await?;
    repo.write(".gitattributes", "f filter=plant\n")?;
    repo.write("f", "changed after the swap\n")?;
    Ok(marker)
}

fn refused_as_changed<T>(result: &Result<T, t3_git::GitError>) -> bool {
    matches!(result, Err(t3_git::GitError::RepositoryChanged { .. }))
}

#[tokio::test]
async fn a_saved_binding_refuses_a_reused_file_id() -> TestResult {
    let repo = Repository::new().await?;
    let identity = repo.git.bind_repository().await?.expect("repository");
    let saved = serde_json::to_value(&identity)?;
    let birth = common::fixture_birth_time(&identity.git_dir)?;
    for entry in ["git_entry", "git_dir", "common_dir"] {
        assert_eq!(
            saved["ids"][entry].get("birth_time"),
            birth.map(|value| serde_json::json!(value)).as_ref(),
            "{entry}",
        );
    }
    let Some((seconds, nanos)) = birth else {
        eprintln!("Skipping birth-time comparison: the fixture filesystem has no birth time");
        return Ok(());
    };
    // Simulate a replacement with the same paths and file IDs, within the same second.
    for entry in ["git_entry", "git_dir", "common_dir"] {
        let mut stale = saved.clone();
        stale["ids"][entry]["birth_time"] = serde_json::json!([seconds, nanos ^ 1]);
        let result = repo
            .git
            .clone()
            .with_repository_binding(serde_json::from_value(stale)?)
            .await;
        assert!(
            refused_as_changed(&result),
            "{entry}: {:?}",
            result.map(|_| ())
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_git_directory_replaced_at_the_same_path_is_refused_in_process() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("f", "real\n")?;
    repo.commit("real").await?;
    let identity = repo.git.bind_repository().await?.expect("repository");
    let marker = replace_git_directory_at_the_same_path(&repo).await?;
    let capture = repo
        .git
        .capture_checkpoint(&checkpoint_ref("swapped", 0))
        .await;
    assert!(refused_as_changed(&capture), "{capture:?}");
    let rebound = repo.git.clone().with_repository_binding(identity).await;
    assert!(refused_as_changed(&rebound), "{:?}", rebound.map(|_| ()));
    assert!(!marker.exists(), "the replaced repository's filter ran");
    Ok(())
}

const CHILD_SCOPE: &str = "T3_GIT_TEST_REPLACED_SCOPE";
const CHILD_BINDING: &str = "T3_GIT_TEST_REPLACED_BINDING";

/// A server restart: a fresh process (empty binding cache) with the saved binding.
#[tokio::test]
async fn a_git_directory_replaced_at_the_same_path_is_refused_after_a_restart() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("f", "real\n")?;
    repo.commit("real").await?;
    let saved = serde_json::to_string(&repo.git.bind_repository().await?.expect("repository"))?;
    let marker = replace_git_directory_at_the_same_path(&repo).await?;
    let output = fresh_process_capture(repo.root(), &repo.temp.path().join("home"), &saved)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("child: repository changed"), "{stdout}");
    assert!(!marker.exists(), "the replaced repository's filter ran");
    Ok(())
}

fn fresh_process_capture(
    scope: &std::path::Path,
    home: &std::path::Path,
    saved: &str,
) -> std::io::Result<std::process::Output> {
    std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "fresh_process_capture_with_a_saved_binding",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_SCOPE, scope)
        .env(CHILD_BINDING, saved)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home)
        .env("GIT_CONFIG_GLOBAL", home.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .output()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn overlay_copy_up_keeps_binding() -> TestResult {
    use std::{io::ErrorKind, os::unix::fs::PermissionsExt, process::Command};

    const CHILD_ROOT: &str = "T3_GIT_TEST_OVERLAY_ROOT";
    const SKIP: &str = "Skipping overlayfs binding test";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        check_overlay_binding(std::path::Path::new(&root)).await?;
        println!("{OVERLAY_CHECKS_DONE}");
        return Ok(());
    }
    // Set to make an unavailable overlay environment fail instead of skip.
    let skip = |reason: &str| -> TestResult {
        assert!(
            std::env::var_os("T3_GIT_TEST_REQUIRE_OVERLAY").is_none(),
            "{SKIP}: {reason}"
        );
        eprintln!("{SKIP}: {reason}");
        Ok(())
    };

    let repo = Repository::new().await?;
    repo.write("f", "original\n")?;
    repo.commit("original").await?;
    std::fs::create_dir(repo.root().join("sub"))?;
    std::fs::create_dir(repo.root().join("fresh"))?;
    let root = repo.temp.path().canonicalize()?;
    repo.write(".git/info/exclude", "/linked/\n/locked/\n")?;
    // A linked checkout in the lower layer, with its pointers rewritten to the merged view,
    // so its `.git` file is copied up and an unbound worker sees the lower-layer common
    // directory.
    repo.command(&["worktree", "add", "--detach", "linked"])
        .await?;
    std::fs::write(
        repo.root().join("linked/.git"),
        format!(
            "gitdir: {}\n",
            root.join("merged/.git/worktrees/linked").display()
        ),
    )?;
    std::fs::write(
        repo.root().join(".git/worktrees/linked/gitdir"),
        format!("{}\n", root.join("merged/linked/.git").display()),
    )?;
    // A repository whose `.git` its owner can use but not list or open for reading.
    let locked_git = repo.root().join("locked/.git");
    repo.command(&["init", "--quiet", "locked"]).await?;
    std::fs::set_permissions(&locked_git, std::fs::Permissions::from_mode(0o300))?;
    filetime::set_file_times(
        repo.root().join(".git"),
        filetime::FileTime::from_unix_time(1_600_000_000, 123_456_789),
        filetime::FileTime::from_unix_time(1_600_000_001, 987_654_321),
    )?;
    for name in ["upper", "work", "merged", "readonly", "empty"] {
        std::fs::create_dir(root.join(name))?;
    }

    // Only mount inside the private namespace. The mounts disappear with the child.
    let output = Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "sh",
            "-ec",
            r#"
# Exit 0 when overlayfs is unavailable here and 1 for any other mount failure.
mount_overlay() {
    if output=$(mount -t overlay overlay -o "$1" "$2" 2>&1); then
        return 0
    fi
    case "$output" in
        *"permission denied"*|*"unknown filesystem type"*|*"Operation not permitted"*|*"not supported"*|*"wrong fs type"*|*"mount: not found"*)
            printf '%s\n' "$output" ;;
        *) printf '%s\n' "$output" >&2; exit 1 ;;
    esac
    return 2
}
root=$T3_GIT_TEST_OVERLAY_ROOT
if ! reason=$(mount_overlay "lowerdir=$root/repo,upperdir=$root/upper,workdir=$root/work,userxattr" "$root/merged"); then
    printf 'Skipping overlayfs binding test: %s\n' "$reason"
    exit 0
fi
if reason=$(mount_overlay "ro,lowerdir=$root/repo:$root/empty,userxattr" "$root/readonly"); then
    export T3_GIT_TEST_OVERLAY_READONLY=1
else
    printf 'Read-only overlay unavailable: %s\n' "$reason"
fi
if command -v setpriv >/dev/null; then
    # Run the checks without capabilities, so permissions apply as to an ordinary user.
    # The mounts keep the credentials they were created with.
    export T3_GIT_TEST_OVERLAY_UNPRIVILEGED=1
    exec setpriv --bounding-set=-all --inh-caps=-all "$@"
fi
printf 'Unprivileged overlay checks unavailable: setpriv not found\n'
exec "$@"
"#,
            "overlay-test",
        ])
        .arg(std::env::current_exe()?)
        .args([
            "--exact",
            "overlay_copy_up_keeps_binding",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ROOT, &root)
        .env("LC_ALL", "C")
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("home"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .output();
    // Overlayfs creates its private work directory with mode 000, and the locked `.git` is
    // unreadable in both layers. The namespace has ended, so let TempDir remove them.
    for path in [
        root.join("work/work"),
        locked_git,
        root.join("upper/locked/.git"),
    ] {
        if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            && error.kind() != ErrorKind::NotFound
        {
            return Err(error.into());
        }
    }
    let output = match output {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return skip("unshare is unavailable");
        }
        result => result?,
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    // User namespaces can be disabled, limited to zero, or denied by an LSM (for example,
    // Ubuntu's AppArmor restriction fails the uid_map write).
    if !output.status.success()
        && stderr.starts_with("unshare: ")
        && [
            "Operation not permitted",
            "Invalid argument",
            "No space left on device",
        ]
        .iter()
        .any(|reason| stderr.contains(reason))
    {
        return skip(&stderr);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    print!("{stdout}");
    if let Some(reason) = stdout.strip_prefix(SKIP) {
        return skip(reason.trim_start_matches(": ").trim_end());
    }
    // A child that ran no test also exits successfully.
    assert!(stdout.contains(OVERLAY_CHECKS_DONE), "{stdout}");
    Ok(())
}

#[cfg(target_os = "linux")]
const OVERLAY_CHECKS_DONE: &str = "overlay binding checks: done";

#[cfg(target_os = "linux")]
fn run_git(dir: &std::path::Path, args: &[&str]) -> std::io::Result<()> {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()?;
    assert!(status.success(), "{args:?}");
    Ok(())
}

#[cfg(target_os = "linux")]
async fn check_overlay_binding(root: &std::path::Path) -> TestResult {
    use std::os::unix::fs::MetadataExt;

    let scope = root.join("merged");
    let entry = scope.join(".git");
    let home = root.join("home");
    let git = t3_git::Git::new(&scope);
    let before = entry.metadata()?;
    assert!(!root.join("upper/.git").exists());
    let ctime = |m: &std::fs::Metadata| (m.ctime(), m.ctime_nsec());

    // An unbound worker in the linked checkout keys the common directory before copy-up.
    let linked = t3_git::Git::new(scope.join("linked"));
    let linked_worker = linked.clone().with_worker_fence(&git).admit_worker()?;
    assert!(!root.join("upper/.git").exists());

    // Cleanup refuses a record or source without ids before reading, so nothing is copied up.
    let legacy = t3_git::RepositoryBinding {
        version: t3_git::REPOSITORY_BINDING_VERSION,
        top_level: scope.clone(),
        git_dir: entry.clone(),
        common_dir: entry.clone(),
        ids: None,
    };
    assert!(refused_as_changed(
        &git.cleanup_checkout(None, Some(&legacy)).await
    ));
    assert!(refused_as_changed(
        &linked.cleanup_checkout(Some(&legacy), None).await
    ));
    for copied in ["upper/.git", "upper/linked"] {
        assert!(
            !root.join(copied).exists(),
            "a refused cleanup copied up {copied}"
        );
    }

    let mut wrong_destination = t3_git::FileId::directory(&scope)?;
    wrong_destination.inode = wrong_destination.inode.wrapping_add(1);
    let git_directory = t3_git::FileId::directory(&entry)?;
    assert!(refused_as_changed(
        &git.bind_cloned_repository(wrong_destination, git_directory)
            .await
    ));
    let mut wrong_git_directory = git_directory;
    wrong_git_directory.inode = wrong_git_directory.inode.wrapping_add(1);
    assert!(refused_as_changed(
        &git.bind_cloned_repository(t3_git::FileId::directory(&scope)?, wrong_git_directory)
            .await
    ));
    assert!(
        !root.join("upper/.git").exists(),
        "a refused clone binding copied up .git"
    );

    let binding = git.bind_repository().await?.expect("repository");
    let after = entry.metadata()?;
    assert!(root.join("upper/.git").is_dir(), "binding did not copy up");
    assert!(!root.join("upper/.git/config").exists());
    let timestamps = |m: &std::fs::Metadata| {
        (
            m.atime(),
            m.atime_nsec(),
            m.mtime(),
            m.mtime_nsec(),
            m.mode(),
        )
    };
    assert_eq!(timestamps(&after), timestamps(&before));
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));

    let saved = serde_json::to_value(&binding)?;
    let birth = filetime::FileTime::from_system_time(after.created()?);
    for entry in ["git_entry", "git_dir", "common_dir"] {
        assert_eq!(
            saved["ids"][entry]["birth_time"],
            serde_json::json!([birth.unix_seconds(), birth.nanoseconds()]),
            "{entry}"
        );
    }

    let bound = git.clone().with_repository_binding(binding.clone()).await?;
    assert!(
        bound.try_quiesce_workers().is_none(),
        "copy-up let the fence admit cleanup beside a linked checkout's worker"
    );
    drop(linked_worker);

    // Comparing with a recorded identity never writes it: from the cache, from a saved
    // binding, for cleanup, or for a linked checkout that shares its common directory.
    // The first linked cleanup copies up that checkout's own Git directory.
    let linked_entry = scope.join("linked/.git");
    let pointer = std::fs::read(&linked_entry)?;
    linked.cleanup_checkout(Some(&binding), None).await?;
    assert!(
        root.join("upper/linked/.git").is_file(),
        "cleanup did not copy up the linked checkout's .git file"
    );
    assert_eq!(std::fs::read(&linked_entry)?, pointer);
    let unchanged = entry.metadata()?;
    assert_eq!(git.bind_repository().await?, Some(binding.clone()));
    t3_git::Git::new(scope.join("sub"))
        .with_repository_binding(binding.clone())
        .await?;
    git.cleanup_checkout(None, Some(&binding)).await?;
    linked.cleanup_checkout(Some(&binding), None).await?;
    let recreated = serde_json::to_value(linked.bind_recreated_worktree(&binding).await?)?;
    let linked_birth = filetime::FileTime::from_system_time(linked_entry.metadata()?.created()?);
    assert_eq!(
        recreated["ids"]["git_entry"]["birth_time"],
        serde_json::json!([linked_birth.unix_seconds(), linked_birth.nanoseconds()])
    );
    // Only the recorded entries are copied up, not the pointer files a binding watches.
    let linked_admin = root.join("upper/.git/worktrees/linked");
    assert!(linked_admin.is_dir());
    for name in ["commondir", "gitdir"] {
        assert!(!linked_admin.join(name).exists(), "{name} was copied up");
    }
    assert_eq!(
        ctime(&entry.metadata()?),
        ctime(&unchanged),
        "validation wrote metadata"
    );

    for args in [
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "copy up",
        ][..],
        &["gc", "--prune=now"],
        &[
            "fetch",
            "--no-tags",
            &root.join("repo").to_string_lossy(),
            "HEAD",
        ],
    ] {
        git.execute(args, ExecuteOptions::default()).await?;
        assert_eq!(
            git.bind_repository().await?,
            Some(binding.clone()),
            "{args:?}"
        );
    }

    let output = fresh_process_capture(&scope, &home, &saved.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("child: bound, capture Ok("), "{stdout}");

    assert_old_overlay_binding_refused(&scope, &home, saved.clone())?;
    let mut old_without_birth_time = saved.clone();
    for entry in ["git_entry", "git_dir", "common_dir"] {
        old_without_birth_time["ids"][entry]
            .as_object_mut()
            .expect("file identity")
            .remove("birth_time");
    }
    assert_old_overlay_binding_refused(&scope, &home, old_without_birth_time)?;

    // A `.git` directory that its owner can use but not read (mode 0300) is still copied up:
    // the access time is written through the O_PATH descriptor, which needs no read access.
    if overlay_section(
        "T3_GIT_TEST_OVERLAY_UNPRIVILEGED",
        "unprivileged overlay checks",
    ) {
        let locked = scope.join("locked");
        let error = std::fs::File::open(locked.join(".git")).expect_err("unreadable .git");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let binding = t3_git::Git::new(&locked)
            .bind_repository()
            .await?
            .expect("locked repository");
        let copied = root.join("upper/locked/.git");
        assert!(copied.is_dir(), "the locked .git was not copied up");
        assert_eq!(copied.symlink_metadata()?.mode() & 0o7777, 0o300);
        let birth =
            filetime::FileTime::from_system_time(locked.join(".git").metadata()?.created()?);
        let saved = serde_json::to_value(&binding)?;
        for entry in ["git_entry", "git_dir", "common_dir"] {
            assert_eq!(
                saved["ids"][entry]["birth_time"],
                serde_json::json!([birth.unix_seconds(), birth.nanoseconds()]),
                "{entry}"
            );
        }
    }

    // `vcs.init` records a folder from the lower layer, then creating `.git` in it copies
    // the folder up before the new repository is bound.
    let fresh = scope.join("fresh");
    let destination = t3_git::FileId::directory(&fresh)?;
    std::fs::create_dir(fresh.join(".git"))?;
    let git_directory = t3_git::FileId::directory(&fresh.join(".git"))?;
    run_git(&fresh, &["init", "--quiet"])?;
    t3_git::Git::new(&fresh)
        .bind_cloned_repository(destination, git_directory)
        .await?;

    // Neither the cache nor the saved identity may accept a repository re-created at the same
    // path or run its filter. A disk-backed upper layer usually gives the new `.git` the
    // bound inode (the lane's 200-recycle probe); a_saved_binding_refuses_a_reused_file_id
    // covers that case deterministically.
    let bound_entry = entry.metadata()?;
    std::fs::remove_dir_all(&entry)?;
    let filter_ran = root.join("filter-ran");
    run_git(&scope, &["init", "--quiet", "--initial-branch=replacement"])?;
    let replacement = entry.metadata()?;
    println!(
        "replacement reused the device and inode: {}",
        (replacement.dev(), replacement.ino()) == (bound_entry.dev(), bound_entry.ino())
    );
    run_git(
        &scope,
        &[
            "config",
            "filter.plant.clean",
            &format!("touch '{}'; cat", filter_ran.display()),
        ],
    )?;
    std::fs::write(scope.join(".gitattributes"), "f filter=plant\n")?;
    std::fs::write(scope.join("f"), "replacement\n")?;
    assert!(refused_as_changed(&git.bind_repository().await));
    let output = fresh_process_capture(&scope, &home, &saved.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("child: repository changed"), "{stdout}");
    assert!(!filter_ran.exists(), "the replacement's clean filter ran");

    if !overlay_section("T3_GIT_TEST_OVERLAY_READONLY", "read-only overlay checks") {
        return Ok(());
    }
    let readonly_scope = root.join("readonly");
    let readonly = t3_git::Git::new(&readonly_scope);
    let binding = readonly
        .bind_repository()
        .await?
        .expect("read-only repository");
    let saved = serde_json::to_value(&binding)?;
    for entry in ["git_entry", "git_dir", "common_dir"] {
        assert!(saved["ids"][entry].get("birth_time").is_none(), "{entry}");
    }
    readonly.clone().with_repository_binding(binding).await?;
    let output = fresh_process_capture(&readonly_scope, &home, &saved.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("child: bound, capture"), "{stdout}");
    assert_old_overlay_binding_refused(&readonly_scope, &home, saved)?;
    Ok(())
}

/// Whether an optional part of the overlay test can run. A missing part fails the test when
/// `T3_GIT_TEST_REQUIRE_OVERLAY` is set.
#[cfg(target_os = "linux")]
fn overlay_section(variable: &str, name: &str) -> bool {
    if std::env::var_os(variable).is_some() {
        return true;
    }
    assert!(
        std::env::var_os("T3_GIT_TEST_REQUIRE_OVERLAY").is_none(),
        "{name} are unavailable"
    );
    eprintln!("Skipping the {name}");
    false
}

#[cfg(target_os = "linux")]
fn assert_old_overlay_binding_refused(
    scope: &std::path::Path,
    home: &std::path::Path,
    mut saved: serde_json::Value,
) -> TestResult {
    // Reproduce the v3 shape from before bindings prepared the overlay entry.
    for entry in ["git_entry", "git_dir", "common_dir"] {
        saved["ids"][entry]
            .as_object_mut()
            .expect("file identity")
            .remove("overlayfs");
    }
    let output = fresh_process_capture(scope, home, &saved.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("child: repository changed"), "{stdout}");
    Ok(())
}

#[tokio::test]
#[ignore = "run as the child process of a_git_directory_replaced_at_the_same_path_is_refused_after_a_restart"]
async fn fresh_process_capture_with_a_saved_binding() -> TestResult {
    let (Ok(scope), Ok(saved)) = (std::env::var(CHILD_SCOPE), std::env::var(CHILD_BINDING)) else {
        return Ok(());
    };
    let identity: t3_git::RepositoryBinding = serde_json::from_str(&saved)?;
    match t3_git::Git::new(scope)
        .with_repository_binding(identity)
        .await
    {
        Err(t3_git::GitError::RepositoryChanged { .. }) => println!("child: repository changed"),
        Err(error) => println!("child: other error {error}"),
        Ok(git) => {
            let capture = git
                .capture_checkpoint(&checkpoint_ref("restarted", 0))
                .await;
            println!("child: bound, capture {capture:?}");
        }
    }
    Ok(())
}

/// Old bindings cannot prove the repository is the same one and require explicit trust.
#[tokio::test]
async fn a_binding_saved_in_the_earlier_format_is_refused_not_rebound() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("f", "real\n")?;
    repo.commit("real").await?;
    let identity = repo.git.bind_repository().await?.expect("repository");
    let earlier = serde_json::json!({
        "top_level": identity.top_level,
        "git_dir": identity.git_dir,
        "common_dir": identity.common_dir,
    });
    let mut version_two = serde_json::to_value(&identity)?;
    version_two["version"] = serde_json::json!(2);
    for entry in ["git_entry", "git_dir", "common_dir"] {
        version_two["ids"][entry]
            .as_object_mut()
            .expect("file identity")
            .remove("birth_time");
    }
    let mut missing_ids = earlier.clone();
    missing_ids["version"] = serde_json::json!(identity.version);
    for saved in [earlier, version_two, missing_ids] {
        let result = repo
            .git
            .clone()
            .with_repository_binding(serde_json::from_value(saved)?)
            .await;
        let Err(t3_git::GitError::RepositoryChanged { detail, .. }) = result else {
            panic!("expected a refusal, got {:?}", result.map(|_| ()));
        };
        assert!(detail.contains("earlier version"), "{detail}");
    }
    Ok(())
}

/// Only an overlay entry that could not be copied up is recorded without birth time. A
/// current record that lacks the birth time this filesystem reports, such as version 2 ids
/// labelled version 3, would otherwise downgrade the check to device and inode.
#[tokio::test]
async fn a_current_binding_without_the_reported_birth_time_is_refused() -> TestResult {
    let repo = Repository::new().await?;
    repo.commit("root").await?;
    let identity = repo.git.bind_repository().await?.expect("repository");
    if common::fixture_birth_time(&identity.git_dir)?.is_none() {
        eprintln!("Skipping: the fixture filesystem has no birth time");
        return Ok(());
    }
    let saved = serde_json::to_value(&identity)?;
    if saved["ids"]["git_dir"].get("overlayfs").is_some() {
        // That is the record of a failed copy-up, which overlay_copy_up_keeps_binding covers.
        eprintln!("Skipping: the fixture is on kernel overlayfs");
        return Ok(());
    }
    let all = ["git_entry", "git_dir", "common_dir"];
    for stripped in [&all[..1], &all[1..2], &all[2..], &all[..]] {
        let mut record = saved.clone();
        for entry in stripped {
            record["ids"][entry]
                .as_object_mut()
                .expect("file identity")
                .remove("birth_time");
        }
        let record: t3_git::RepositoryBinding = serde_json::from_value(record)?;
        assert_eq!(record.version, t3_git::REPOSITORY_BINDING_VERSION);
        let bound = repo
            .git
            .clone()
            .with_repository_binding(record.clone())
            .await;
        assert!(
            refused_as_changed(&bound),
            "{stripped:?}: {:?}",
            bound.map(|_| ())
        );
        let cleanup = repo.git.cleanup_checkout(None, Some(&record)).await;
        assert!(
            refused_as_changed(&cleanup),
            "{stripped:?}: {:?}",
            cleanup.map(|_| ())
        );
    }
    repo.git.with_repository_binding(identity).await?;
    Ok(())
}

/// Re-review 4 F5: a repository planted at a submodule path is not run by the automatic status
/// reads, which still report the submodule's changed commit.
#[tokio::test]
async fn status_reads_do_not_run_a_repository_planted_at_a_submodule_path() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("f", "real\n")?;
    repo.commit("real").await?;
    let source = Repository::new().await?;
    source.write("f", "submodule\n")?;
    source.commit("source").await?;
    repo.command(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        &source.root().to_string_lossy(),
        "sub",
    ])
    .await?;
    repo.command(&["commit", "-m", "submodule"]).await?;
    // The submodule's `.git` pointer replaced by a repository with a recording clean filter.
    let sub = repo.root().join("sub");
    std::fs::remove_file(sub.join(".git"))?;
    let planted = repo.git.at(&sub);
    planted
        .execute(
            &["init", "--initial-branch=planted"],
            ExecuteOptions::default(),
        )
        .await?;
    let (marker, command) = marker_filter(&repo, "submodule")?;
    planted
        .execute(
            &["config", "filter.plant.clean", &command],
            ExecuteOptions::default(),
        )
        .await?;
    std::fs::write(sub.join(".gitattributes"), "f filter=plant\n")?;
    planted
        .execute(&["add", "f", ".gitattributes"], ExecuteOptions::default())
        .await?;
    planted
        .execute(&["commit", "-m", "planted"], ExecuteOptions::default())
        .await?;
    // Stat-dirty, so a status inside the submodule must run the filter to compare contents.
    let timestamp = filetime::FileTime::from_unix_time(2_000_000_000, 0);
    filetime::set_file_times(sub.join("f"), timestamp, timestamp)?;
    std::fs::remove_file(&marker)?;

    let status = repo.git.status().await?;
    let details = repo
        .git
        .status_details_local(t3_git::LocalStatusOptions::default())
        .await?;
    assert!(!marker.exists(), "a status read ran the planted repository");
    assert!(
        status.files.iter().any(|file| file.path == "sub"),
        "the changed submodule commit must still be reported: {:?}",
        status.files
    );
    assert!(details.has_working_tree_changes);
    // The fixture is live: the same status without the setting runs the planted filter.
    repo.command(&[
        "-c",
        "core.fsmonitor=false",
        "status",
        "--porcelain=2",
        "--branch",
        "-z",
    ])
    .await?;
    assert!(
        marker.exists(),
        "the planted filter must run without the setting"
    );
    Ok(())
}

#[tokio::test]
async fn only_the_recorded_project_can_bind_a_recreated_linked_checkout() -> TestResult {
    let project = Repository::new().await?;
    project.commit("base").await?;
    let other = Repository::new().await?;
    let source = project.git.bind_repository().await?.expect("project");
    let wrong = other.git.bind_repository().await?.expect("other project");
    let folder = project.temp.path().join("linked");
    let moved = project.temp.path().join("old");
    let name = folder.to_str().expect("fixture path");
    project
        .command(&["worktree", "add", "-b", "initial", name])
        .await?;
    let checkout = project.git.at(&folder);
    let first = checkout
        .bind_repository()
        .await?
        .expect("original worktree");
    project
        .command(&["worktree", "move", name, moved.to_str().expect("old path")])
        .await?;
    project
        .command(&["worktree", "add", "-b", "recreated", name])
        .await?;
    assert!(checkout.bind_recreated_worktree(&wrong).await.is_err());
    for earlier in [
        t3_git::RepositoryBinding {
            version: 2,
            ..source.clone()
        },
        t3_git::RepositoryBinding {
            ids: None,
            ..source.clone()
        },
    ] {
        let result = checkout.bind_recreated_worktree(&earlier).await;
        assert!(refused_as_changed(&result), "{earlier:?}: {result:?}");
    }
    assert!(
        checkout.bind_repository().await.is_err(),
        "original identity must stay pinned"
    );
    let second = checkout.bind_recreated_worktree(&source).await?;
    assert_ne!(first, second);
    assert_eq!(checkout.bind_repository().await?, Some(second));
    Ok(())
}

/// Cleanup accepts only current records, like a saved binding or the source of a recreated
/// worktree. (The overlay test checks that a refused record copies nothing up.)
#[tokio::test]
async fn cleanup_refuses_a_source_or_record_saved_in_an_earlier_format() -> TestResult {
    let repo = Repository::new().await?;
    repo.commit("root").await?;
    let sibling = repo.temp.path().join("linked");
    repo.command(&["worktree", "add", "-b", "linked", sibling.to_str().unwrap()])
        .await?;
    let source = repo.git.bind_repository().await?.expect("project binding");
    let linked = t3_git::Git::new(&sibling);
    let earlier = t3_git::RepositoryBinding {
        version: 2,
        ..source.clone()
    };
    let missing_ids = t3_git::RepositoryBinding {
        ids: None,
        ..source.clone()
    };
    for old in [&earlier, &missing_ids] {
        let result = linked.cleanup_checkout(Some(old), None).await;
        assert!(refused_as_changed(&result), "source {old:?}");
        let result = repo.git.cleanup_checkout(None, Some(old)).await;
        assert!(refused_as_changed(&result), "record {old:?}");
    }
    linked.cleanup_checkout(Some(&source), None).await?;
    repo.git.cleanup_checkout(None, Some(&source)).await?;
    Ok(())
}

/// The environment pins are checked on their own, past the two-way link check: a wrapper
/// records what each child Git process inherits, and every command must carry the registered
/// administrative directory and work tree, so helpers Git spawns cannot rediscover a repository.
#[cfg(unix)]
#[tokio::test]
async fn cleanup_commands_carry_git_dir_and_git_work_tree_pins_in_their_environment() -> TestResult
{
    use std::os::unix::fs::PermissionsExt;
    let repo = Repository::new().await?;
    repo.commit("root").await?;
    let sibling = repo.temp.path().join("linked");
    repo.command(&["worktree", "add", "-b", "linked", sibling.to_str().unwrap()])
        .await?;
    let project = repo.git.cleanup_checkout(None, None).await?;
    let source = project
        .recorded_repository()
        .flatten()
        .expect("project binding")
        .clone();
    let linked = t3_git::Git::new(&sibling)
        .cleanup_checkout(Some(&source), None)
        .await?;
    let pinned = linked.recorded_repository().flatten().expect("pin").clone();
    let log = repo.temp.path().join("env.log");
    let wrapper = repo.temp.path().join("git-wrapper.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s|%s\\n' \"$GIT_DIR\" \"$GIT_WORK_TREE\" >> '{}'\nexec git \"$@\"\n",
            log.display()
        ),
    )?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    let linked = linked.with_program(&wrapper);
    linked
        .execute(&["rev-parse", "HEAD"], ExecuteOptions::default())
        .await?;
    let logged = std::fs::read_to_string(&log)?;
    assert!(!logged.is_empty(), "wrapper was not used");
    let expected = format!(
        "{}|{}",
        pinned.git_dir.display(),
        pinned.top_level.display()
    );
    for line in logged.lines() {
        assert_eq!(line, expected, "a cleanup child lacked the pins");
    }
    Ok(())
}

/// A guard that destructive callers use to re-check their target runs after the cleanup mode's
/// own filter-configuration launch and right before the command: it sees the filter read in the
/// trace and not the command, and a refusal starts no command.
#[cfg(unix)]
#[tokio::test]
async fn a_launch_guard_runs_after_the_filter_read_and_a_refusal_starts_no_command() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    let repo = Repository::new().await?;
    repo.commit("root").await?;
    let project = repo.git.cleanup_checkout(None, None).await?;
    let log = repo.temp.path().join("trace.log");
    let wrapper = repo.temp.path().join("git-trace.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n*--get-regexp*) echo filter-config >> '{log}' ;;\n*) echo command >> '{log}' ;;\nesac\nexec git \"$@\"\n",
            log = log.display()
        ),
    )?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    let git = project.with_program(&wrapper);
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let guard_log = log.clone();
    let guard_seen = seen.clone();
    let allowed = ExecuteOptions {
        before_launch: Some(Arc::new(move || {
            guard_seen
                .lock()
                .unwrap()
                .push(std::fs::read_to_string(&guard_log).unwrap_or_default());
            Ok(())
        })),
        ..Default::default()
    };
    git.execute(&["rev-parse", "HEAD"], allowed).await?;
    assert_eq!(
        *seen.lock().unwrap(),
        ["filter-config\n"],
        "the guard ran once, after the filter read and before the command"
    );
    assert_eq!(std::fs::read_to_string(&log)?, "filter-config\ncommand\n");

    std::fs::remove_file(&log)?;
    let refused = ExecuteOptions {
        before_launch: Some(Arc::new(|| Err("the folder changed"))),
        ..Default::default()
    };
    let error = git
        .execute(&["rev-parse", "HEAD"], refused)
        .await
        .expect_err("a refusing guard stops the launch");
    assert!(
        matches!(error, t3_git::GitError::LaunchRefused("the folder changed")),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&log)?,
        "filter-config\n",
        "only the filter read ran; the command never started"
    );
    Ok(())
}
