mod common;
use common::{Repository, TestResult};
use t3_git::{DiffFormat, DiffOptions, ExecuteOptions, GitError, OutputMode, checkpoint_ref};

#[tokio::test]
async fn capture_preserves_head_and_user_index_and_uses_exact_ref_identity() -> TestResult {
    let repo = Repository::new().await?;
    assert_eq!(
        checkpoint_ref("scope", 3),
        "refs/t3/orchestration-v2/checkpoints/NWYxNjFjOTE0OTg4MmUwZTEwMTI0YmM1ZGQ1YzExZjA/ordinal/3"
    );
    repo.write("file.txt", "base\n")?;
    repo.write("outside", "base\n")?;
    let head = repo.commit("initial").await?;
    repo.write("file.txt", "staged\n")?;
    repo.command(&["add", "file.txt"]).await?;
    repo.write("file.txt", "unstaged\n")?;
    repo.write("new file [x].txt", "new\n")?;
    repo.write(".gitignore", "ignored\n")?;
    repo.write("ignored", "secret\n")?;
    let index = repo.index()?;
    let reference = checkpoint_ref("capture", 0);
    repo.git.capture_checkpoint(&reference).await?;
    assert_eq!(repo.show(&reference, "file.txt").await?, "unstaged\n");
    assert_eq!(repo.show(&reference, "new file [x].txt").await?, "new\n");
    assert!(
        !repo
            .command(&["ls-tree", "-r", "--name-only", &reference])
            .await?
            .lines()
            .any(|path| path == "ignored")
    );
    assert_eq!(repo.command(&["rev-parse", "HEAD"]).await?.trim(), head);
    assert_eq!(
        repo.command(&["rev-parse", &format!("{reference}^")])
            .await?
            .trim(),
        head
    );
    assert_eq!(repo.index()?, index);
    assert_eq!(
        repo.command(&["show", "-s", "--format=%an <%ae>%n%s", &reference])
            .await?,
        format!("T3 Code <t3code@users.noreply.github.com>\nt3 checkpoint ref={reference}\n")
    );
    assert!(std::fs::read_dir(repo.root().join(".git"))?.all(|entry| {
        !entry
            .expect("directory entry")
            .file_name()
            .to_string_lossy()
            .starts_with("t3-checkpoint-index-")
    }));
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn large_capture_writes_a_pack_instead_of_flushing_loose_blobs() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("base", "base\n")?;
    repo.commit("initial").await?;
    let index = repo.index()?;
    for i in 0..128 {
        repo.write(&format!("file-{i:03}"), format!("content {i}\n"))?;
    }

    let reference = checkpoint_ref("pack", 0);
    let trace = repo.temp.path().join("capture-trace.jsonl");
    let git = repo.git.clone().with_environment(
        [(
            "GIT_TRACE2_EVENT".into(),
            Some(trace.as_os_str().to_owned()),
        )]
        .into(),
    );
    git.capture_checkpoint(&reference).await?;

    let objects = repo.command(&["count-objects", "-v"]).await?;
    assert!(objects.lines().any(|line| line == "count: 5"), "{objects}");
    assert!(
        objects.lines().any(|line| line == "in-pack: 128"),
        "{objects}"
    );
    let events: Vec<serde_json::Value> = std::fs::read_to_string(trace)?
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    // The effective (last) core.fsync names pack metadata instead of relying on Git's
    // platform default to flush the index and reverse index.
    let pack_fsync: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "start")
        .filter_map(|event| event["argv"].as_array())
        .filter(|argv| argv.iter().any(|arg| arg == "pack-objects"))
        .map(|argv| {
            argv.iter()
                .filter_map(|arg| arg.as_str()?.strip_prefix("core.fsync="))
                .next_back()
                .is_some_and(|value| value.split(',').any(|part| part == "pack-metadata"))
        })
        .collect();
    assert_eq!(pack_fsync, [true], "{events:?}");
    let flushes: u64 = events
        .iter()
        .filter(|event| {
            event["event"] == "counter"
                && event["category"] == "fsync"
                && event["name"] == "hardware-flush"
        })
        .filter_map(|event| event["count"].as_u64())
        .sum();
    assert!(flushes <= 8, "128 paths triggered {flushes} Git flushes");
    assert_eq!(repo.index()?, index);
    for i in 0..128 {
        assert_eq!(
            repo.show(&reference, &format!("file-{i:03}")).await?,
            format!("content {i}\n")
        );
    }
    Ok(())
}

/// Holds Git subcommands of a capture at a barrier so a test can act at an exact point.
#[cfg(target_os = "linux")]
mod staging {
    use super::{Repository, TestResult};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };

    pub fn real_git() -> Result<String, Box<dyn std::error::Error>> {
        let output = std::process::Command::new("which").arg("git").output()?;
        Ok(String::from_utf8(output.stdout)?
            .lines()
            .next()
            .ok_or("Git missing")?
            .to_owned())
    }

    /// Runs `git` through the fixture, which waits before each subcommand named in
    /// `before` (comma-separated).
    pub async fn gated(
        git: &t3_git::Git,
        before: &str,
    ) -> Result<(t3_git::Git, TcpListener), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let git = git
            .clone()
            .with_program(env!("CARGO_BIN_EXE_git-filter-fixture"))
            .with_environment(
                [
                    (
                        "T3_GIT_COMMAND_ADDRESS".into(),
                        Some(listener.local_addr()?.to_string().into()),
                    ),
                    ("T3_GIT_COMMAND_BEFORE".into(), Some(before.into())),
                    ("T3_REAL_GIT".into(), Some(real_git()?.into())),
                ]
                .into_iter()
                .collect(),
            );
        Ok((git, listener))
    }

    /// Waits until the capture reaches its next barrier. `release` lets it continue.
    pub async fn hold<T: std::fmt::Debug>(
        listener: &TcpListener,
        capture: &mut JoinHandle<T>,
    ) -> Result<TcpStream, Box<dyn std::error::Error>> {
        let (mut socket, _) = tokio::select! {
            connection = listener.accept() => connection?,
            result = &mut *capture => {
                return Err(format!("capture finished before its barrier: {result:?}").into());
            }
        };
        let mut ready = [0; 5];
        socket.read_exact(&mut ready).await?;
        assert_eq!(&ready, b"ready");
        Ok(socket)
    }

    pub async fn release(mut socket: TcpStream) -> TestResult {
        socket.write_all(b"x").await?;
        Ok(())
    }

    /// Keep files and checkpoint staging directories in the shared pack directory.
    pub fn leftovers(repo: &Repository) -> std::io::Result<Vec<String>> {
        let mut names = std::fs::read_dir(repo.root().join(".git/objects/pack"))?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>, _>>()?;
        names.retain(|name| name.ends_with(".keep") || name.starts_with("t3-checkpoint-objects-"));
        names.sort();
        Ok(names)
    }

    pub fn keeps(repo: &Repository) -> std::io::Result<usize> {
        Ok(leftovers(repo)?
            .iter()
            .filter(|name| name.ends_with(".keep"))
            .count())
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn checkpoints_never_publish_objects_removed_by_concurrent_maintenance() -> TestResult {
    for before in ["commit-tree", "update-ref"] {
        for (count, maintenance, must_capture) in [
            (63, &["repack", "-a", "-d", "-q"][..], true),
            (64, &["gc", "--quiet"][..], true),
            (64, &["repack", "-a", "-d", "-q"][..], true),
            // Pruning loose objects immediately is unsafe for every concurrent writer; the
            // capture may fail, but it must not publish a broken checkpoint.
            (64, &["gc", "--quiet", "--prune=now"][..], false),
        ] {
            let label = format!(
                "{count} paths, `git {}` before {before}",
                maintenance.join(" ")
            );
            let repo = Repository::new().await?;
            repo.write("base", "base\n")?;
            repo.commit("base").await?;
            for i in 0..count {
                repo.write(&format!("file-{i:03}"), format!("race {i}\n"))?;
            }
            let (git, gates) = staging::gated(&repo.git, before).await?;
            let reference = checkpoint_ref("race", 0);
            let target = reference.clone();
            let mut capture = tokio::spawn(async move { git.capture_checkpoint(&target).await });
            let gate = staging::hold(&gates, &mut capture).await?;
            // Maintenance durability is not under test; its flushes only slow the test down.
            repo.command(&[&["-c", "core.fsync=none"][..], maintenance].concat())
                .await?;
            staging::release(gate).await?;
            let captured = capture.await?;
            let published = repo
                .command(&["rev-parse", "--verify", "--quiet", &reference])
                .await
                .is_ok();
            assert_eq!(published, captured.is_ok(), "{label}: {captured:?}");
            if must_capture {
                captured.map_err(|error| format!("{label}: {error:?}"))?;
            }
            if published {
                repo.command(&["fsck", "--no-dangling"])
                    .await
                    .map_err(|error| format!("{label}: published missing objects: {error:?}"))?;
                for i in [0, count - 1] {
                    assert_eq!(
                        repo.show(&reference, &format!("file-{i:03}")).await?,
                        format!("race {i}\n"),
                        "{label}"
                    );
                }
            }
            assert_eq!(staging::leftovers(&repo)?, Vec::<String>::new(), "{label}");
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_pack_keep_held_by_another_writer_is_awaited_adopted_or_respected() -> TestResult {
    use std::io::Write;

    const MARKER: &[u8] = b"t3code checkpoint capture\n";
    for owner in ["live capture", "exited capture", "hand"] {
        let repo = Repository::new().await?;
        repo.write("base", "base\n")?;
        repo.commit("base").await?;
        for i in 0..64 {
            repo.write(&format!("file-{i:03}"), format!("{owner} {i}\n"))?;
        }
        let (git, gates) = staging::gated(&repo.git, "pack-objects,update-ref").await?;
        let reference = checkpoint_ref("kept", 0);
        let target = reference.clone();
        let mut capture = tokio::spawn(async move { git.capture_checkpoint(&target).await });
        let pack_gate = staging::hold(&gates, &mut capture).await?;

        // Name the pack the capture is about to write by packing its staged objects the same way.
        let pack_dir = repo.root().join(".git/objects/pack");
        let [stage] = staging::leftovers(&repo)?
            .try_into()
            .map_err(|names| format!("{owner}: one staging directory expected: {names:?}"))?;
        let probe = repo.temp.path().join("probe");
        std::fs::create_dir(&probe)?;
        let name = repo
            .git
            .execute(
                &[
                    "pack-objects",
                    "--local",
                    "--revs",
                    "--pack-loose-unreachable",
                    "--keep-unreachable",
                    "--non-empty",
                    "--window=0",
                    "--no-write-bitmap-index",
                    probe.join("pack").to_str().ok_or("probe path")?,
                ],
                ExecuteOptions {
                    env: [
                        (
                            "GIT_OBJECT_DIRECTORY".into(),
                            Some(pack_dir.join(&stage).into_os_string()),
                        ),
                        (
                            "GIT_ALTERNATE_OBJECT_DIRECTORIES".into(),
                            Some(repo.root().join(".git/objects").into_os_string()),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                    stdin: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .await?
            .stdout_text();
        let name = name.trim();
        let keep = pack_dir.join(format!("pack-{name}.keep"));
        let mut planted = std::fs::File::create_new(&keep)?;
        planted.write_all(if owner == "hand" {
            b"by hand\n"
        } else {
            MARKER
        })?;
        // A running capture holds the lock on its keep; the kernel drops it when one exits.
        let live = if owner == "live capture" {
            planted.lock()?;
            Some(planted)
        } else {
            None
        };
        staging::release(pack_gate).await?;

        if let Some(live) = live {
            let early = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                staging::hold(&gates, &mut capture),
            )
            .await;
            assert!(
                early.is_err(),
                "the capture went on while a live capture owned its pack keep: {early:?}"
            );
            // That capture installed the identical pack meanwhile, then publishes its ref,
            // removes its keep and exits.
            for extension in ["pack", "rev", "idx"] {
                let file = format!("pack-{name}.{extension}");
                std::fs::hard_link(probe.join(&file), pack_dir.join(&file))?;
            }
            std::fs::remove_file(&keep)?;
            drop(live);
        }
        let publish_gate = staging::hold(&gates, &mut capture).await?;
        assert!(
            keep.exists(),
            "{owner}: the pack is unkept before its ref exists"
        );
        repo.command(&["repack", "-a", "-d", "-q"]).await?;
        staging::release(publish_gate).await?;
        capture
            .await?
            .map_err(|error| format!("{owner}: {error:?}"))?;
        repo.command(&["fsck", "--no-dangling"])
            .await
            .map_err(|error| format!("{owner}: published missing objects: {error:?}"))?;
        assert_eq!(
            repo.show(&reference, "file-063").await?,
            format!("{owner} 63\n")
        );
        assert_eq!(keep.exists(), owner == "hand", "{owner}");
        assert_eq!(
            staging::keeps(&repo)?,
            usize::from(owner == "hand"),
            "{owner}"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
// A spinning capture would starve a single-threaded runtime, so the timeout needs a second worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pack_keep_that_is_not_a_regular_file_fails_the_capture_instead_of_spinning() -> TestResult
{
    for kind in ["dangling symlink", "symlink to a file", "directory"] {
        let repo = Repository::new().await?;
        repo.write("base", "base\n")?;
        repo.commit("base").await?;
        for i in 0..64 {
            repo.write(&format!("file-{i:03}"), format!("{kind} {i}\n"))?;
        }
        let (git, gates) = staging::gated(&repo.git, "pack-objects").await?;
        let reference = checkpoint_ref("odd-keep", 0);
        let target = reference.clone();
        let mut capture = tokio::spawn(async move { git.capture_checkpoint(&target).await });
        let pack_gate = staging::hold(&gates, &mut capture).await?;

        // Name the pack the capture is about to write by packing its staged objects the same way.
        let pack_dir = repo.root().join(".git/objects/pack");
        let [stage] = staging::leftovers(&repo)?
            .try_into()
            .map_err(|names| format!("{kind}: one staging directory expected: {names:?}"))?;
        let probe = repo.temp.path().join("probe");
        std::fs::create_dir(&probe)?;
        let name = repo
            .git
            .execute(
                &[
                    "pack-objects",
                    "--local",
                    "--revs",
                    "--pack-loose-unreachable",
                    "--keep-unreachable",
                    "--non-empty",
                    "--window=0",
                    "--no-write-bitmap-index",
                    probe.join("pack").to_str().ok_or("probe path")?,
                ],
                ExecuteOptions {
                    env: [
                        (
                            "GIT_OBJECT_DIRECTORY".into(),
                            Some(pack_dir.join(&stage).into_os_string()),
                        ),
                        (
                            "GIT_ALTERNATE_OBJECT_DIRECTORIES".into(),
                            Some(repo.root().join(".git/objects").into_os_string()),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                    stdin: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .await?
            .stdout_text();
        let keep = pack_dir.join(format!("pack-{}.keep", name.trim()));
        match kind {
            "dangling symlink" => {
                std::os::unix::fs::symlink(repo.temp.path().join("missing"), &keep)?;
            }
            "symlink to a file" => {
                let elsewhere = repo.temp.path().join("elsewhere.keep");
                std::fs::write(&elsewhere, "t3code checkpoint capture\n")?;
                std::os::unix::fs::symlink(&elsewhere, &keep)?;
            }
            _ => std::fs::create_dir(&keep)?,
        }
        staging::release(pack_gate).await?;

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(20), &mut capture)
            .await
            .map_err(|_| format!("{kind}: the capture never finished"))??;
        assert!(outcome.is_err(), "{kind}: {outcome:?}");
        assert!(!repo.git.has_checkpoint(&reference).await?, "{kind}");
        assert!(
            std::fs::symlink_metadata(&keep).is_ok(),
            "{kind}: the capture removed an entry it did not write"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn large_capture_installs_every_pack_that_user_settings_produce() -> TestResult {
    let repo = Repository::new().await?;
    repo.command(&["config", "pack.packSizeLimit", "1m"])
        .await?;
    repo.command(&["config", "pack.writeReverseIndex", "false"])
        .await?;
    repo.write("base", "base\n")?;
    repo.commit("base").await?;
    // About 4 MiB that does not compress, so the size limit splits the pack.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    for i in 0..64 {
        let contents: Vec<u8> = (0..64 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect();
        repo.write(&format!("noise-{i:03}"), contents)?;
    }
    let reference = checkpoint_ref("split", 0);
    repo.git.capture_checkpoint(&reference).await?;
    let packs: Vec<_> = std::fs::read_dir(repo.root().join(".git/objects/pack"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    let count = |suffix: &str| packs.iter().filter(|name| name.ends_with(suffix)).count();
    assert!(count(".pack") > 1, "{packs:?}");
    assert_eq!(count(".idx"), count(".pack"), "{packs:?}");
    assert_eq!(count(".rev"), 0, "{packs:?}");
    assert_eq!(staging::leftovers(&repo)?, Vec::<String>::new());
    repo.command(&["fsck", "--no-dangling"]).await?;
    assert_eq!(
        repo.command(&["cat-file", "-s", &format!("{reference}:noise-063")])
            .await?
            .trim(),
        "65536"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
const INTERRUPTED_REPO: &str = "T3_GIT_TEST_INTERRUPTED_CAPTURE_REPO";

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_interrupted_capture_leaves_nothing_pinned() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("base", "base\n")?;
    repo.commit("base").await?;
    for i in 0..64 {
        repo.write(&format!("file-{i:03}"), format!("interrupted {i}\n"))?;
    }
    // Keep files that T3 Code did not write are never removed.
    let pack_dir = repo.root().join(".git/objects/pack");
    let foreign = [
        format!("pack-{}.keep", "0".repeat(40)),
        format!("pack-{}.keep", "1".repeat(40)),
    ];
    std::fs::write(pack_dir.join(&foreign[0]), "")?;
    std::fs::write(pack_dir.join(&foreign[1]), "kept by hand\n")?;
    // A staging directory whose capture has not locked it and marked it as its own yet.
    let unowned = "t3-checkpoint-objects-unowned".to_owned();
    std::fs::create_dir(pack_dir.join(&unowned))?;
    std::fs::write(pack_dir.join(&unowned).join("object"), "staged\n")?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let home = repo.temp.path().join("home");
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "interrupted_capture_child",
            "--ignored",
            "--test-threads=1",
        ])
        .env(INTERRUPTED_REPO, repo.root())
        .env("T3_GIT_COMMAND_ADDRESS", listener.local_addr()?.to_string())
        .env("T3_GIT_COMMAND_BEFORE", "update-ref")
        .env("T3_REAL_GIT", staging::real_git()?)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("GIT_CONFIG_GLOBAL", home.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let accepted =
        tokio::time::timeout(std::time::Duration::from_secs(60), listener.accept()).await;
    let Ok(Ok((mut gate, _))) = accepted else {
        child.kill()?;
        return Err(format!("the child capture never reached update-ref: {accepted:?}").into());
    };
    let mut ready = [0; 5];
    tokio::io::AsyncReadExt::read_exact(&mut gate, &mut ready).await?;
    let pinned = staging::leftovers(&repo)?;
    assert_eq!(pinned.len(), 5, "{pinned:?}");

    // While its owner runs, another capture leaves the keep and staging directory alone.
    repo.write("later", "later\n")?;
    repo.git
        .capture_checkpoint(&checkpoint_ref("live", 0))
        .await?;
    assert_eq!(staging::leftovers(&repo)?, pinned);

    child.kill()?;
    child.wait()?;
    drop(gate);
    repo.git
        .capture_checkpoint(&checkpoint_ref("after", 0))
        .await?;
    let mut expected = foreign.to_vec();
    expected.push(unowned);
    expected.sort();
    assert_eq!(staging::leftovers(&repo)?, expected);
    assert!(
        repo.command(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &checkpoint_ref("interrupted", 0)
        ])
        .await
        .is_err()
    );
    repo.command(&["fsck", "--no-dangling"]).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run as the child process of an_interrupted_capture_leaves_nothing_pinned"]
async fn interrupted_capture_child() -> TestResult {
    let Some(root) = std::env::var_os(INTERRUPTED_REPO) else {
        return Ok(());
    };
    // The parent kills this process while the fixture holds update-ref.
    t3_git::Git::new(std::path::PathBuf::from(root))
        .with_program(env!("CARGO_BIN_EXE_git-filter-fixture"))
        .capture_checkpoint(&checkpoint_ref("interrupted", 0))
        .await?;
    Err("the interrupted capture finished".into())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn large_capture_runs_clean_filters_once_per_path() -> TestResult {
    let repo = Repository::new().await?;
    let log = repo.temp.path().join("clean.log");
    repo.command(&[
        "config",
        "filter.count.clean",
        &format!("sh -c 'printf x >> \"$1\"; cat' clean '{}'", log.display()),
    ])
    .await?;
    repo.write(".gitattributes", "*.txt filter=count\n")?;
    repo.commit("base").await?;
    for i in 0..64 {
        repo.write(&format!("file-{i:03}.txt"), format!("filtered {i}\n"))?;
    }
    // Files from the same second as the index Git writes are racily clean, so write-tree
    // would hash them again. Age them past it to count only the passes capture asks for.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let before = std::fs::read(&log).map_or(0, |log| log.len());
    let reference = checkpoint_ref("filtered", 0);
    repo.git.capture_checkpoint(&reference).await?;
    assert_eq!(std::fs::read(&log)?.len() - before, 64);
    let objects = repo.command(&["count-objects", "-v"]).await?;
    assert!(
        objects.lines().any(|line| line == "in-pack: 64"),
        "{objects}"
    );
    assert_eq!(
        repo.show(&reference, "file-063.txt").await?,
        "filtered 63\n"
    );
    Ok(())
}

/// Run under the libc sync tracer (r1/m2-borrowed-sync.sh) to count the pack directory
/// flush in the second capture, whose new paths only reuse blobs from an installed pack.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn capture_of_already_packed_blobs_publishes_after_a_pack_directory_flush() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("base", "base\n")?;
    repo.commit("base").await?;
    for i in 0..64 {
        repo.write(&format!("file-{i:03}"), format!("borrowed {i}\n"))?;
    }
    repo.git
        .capture_checkpoint(&checkpoint_ref("packed", 0))
        .await?;
    // Marks the trace between the two captures.
    std::fs::File::create(repo.temp.path().join("borrowed-capture-starts"))?.sync_all()?;
    for i in 0..64 {
        repo.write(&format!("copy-{i:03}"), format!("borrowed {i}\n"))?;
    }
    let reference = checkpoint_ref("borrowed", 0);
    repo.git.capture_checkpoint(&reference).await?;
    let objects = repo.command(&["count-objects", "-v"]).await?;
    assert!(objects.lines().any(|line| line == "packs: 1"), "{objects}");
    assert_eq!(repo.show(&reference, "copy-063").await?, "borrowed 63\n");
    repo.command(&["fsck", "--no-dangling"]).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn planted_repository_is_refused_before_any_staging_probe() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("pkg/base", "base\n")?;
    repo.commit("real").await?;
    let scope = repo.git.at(repo.root().join("pkg"));
    let _binding = scope.bind_repository().await?.ok_or("unbound scope")?;
    scope
        .execute(&["init", "--initial-branch=planted"], Default::default())
        .await?;
    let marker = repo.temp.path().join("planted-filter-ran");
    scope
        .execute(
            &[
                "config",
                "filter.plant.clean",
                &format!("sh -c 'touch \"$1\"; cat' plant '{}'", marker.display()),
            ],
            Default::default(),
        )
        .await?;
    std::fs::write(scope.cwd().join(".gitattributes"), "* filter=plant\n")?;
    for i in 0..70 {
        std::fs::write(scope.cwd().join(format!("f-{i:03}")), format!("p {i}\n"))?;
    }
    let result = scope
        .capture_checkpoint(&checkpoint_ref("planted", 0))
        .await;
    assert!(
        matches!(result, Err(GitError::RepositoryChanged { .. })),
        "{result:?}"
    );
    assert!(!marker.exists(), "the planted repository's filter ran");
    let planted = scope.cwd().join(".git/objects/pack");
    assert_eq!(std::fs::read_dir(planted)?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn subdirectory_scope_preserves_outside_paths_and_index() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("scope/a", "base\n")?;
    repo.write("outside", "base\n")?;
    repo.commit("initial").await?;
    repo.write("outside", "outside staged\n")?;
    repo.command(&["add", "outside"]).await?;
    repo.write("scope/a", "inside staged\n")?;
    repo.command(&["add", "scope/a"]).await?;
    repo.write("scope/a", "inside working\n")?;
    repo.write("scope/new", "new\n")?;
    let index = repo.index()?;
    let scoped = repo.git.at(repo.root().join("scope"));
    let reference = checkpoint_ref("subdir", 0);
    assert!(scoped.is_repository().await?);
    scoped.capture_checkpoint(&reference).await?;
    assert_eq!(repo.show(&reference, "outside").await?, "base\n");
    assert_eq!(repo.show(&reference, "scope/a").await?, "inside working\n");
    assert_eq!(repo.show(&reference, "scope/new").await?, "new\n");
    assert_eq!(repo.index()?, index);
    repo.write("scope/a", "later\n")?;
    repo.write("scope/newer", "later\n")?;
    assert!(scoped.restore_checkpoint(&reference, false).await?);
    assert_eq!(
        std::fs::read_to_string(repo.root().join("scope/a"))?,
        "inside working\n"
    );
    assert!(!repo.root().join("scope/newer").exists());
    assert_eq!(
        repo.command(&["diff", "--cached", "--name-only"]).await?,
        "outside\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.root().join("outside"))?,
        "outside staged\n"
    );
    Ok(())
}

#[tokio::test]
async fn unborn_and_empty_checkpoints_restore_without_staging() -> TestResult {
    for initial_commit in [false, true] {
        let repo = Repository::new().await?;
        if initial_commit {
            repo.commit("empty").await?;
        }
        std::fs::create_dir(repo.root().join("scope"))?;
        let scoped = repo.git.at(repo.root().join("scope"));
        let reference = checkpoint_ref("empty", 0);
        scoped.capture_checkpoint(&reference).await?;
        repo.write("outside", "keep\n")?;
        repo.command(&["add", "outside"]).await?;
        repo.write("scope/added", "remove\n")?;
        repo.command(&["add", "scope/added"]).await?;
        repo.write("scope/.gitignore", "hidden\n")?;
        repo.write("scope/hidden", "revealed by deleting ignore file\n")?;
        assert!(scoped.restore_checkpoint(&reference, false).await?);
        assert!(repo.root().join("scope").is_dir());
        assert_eq!(std::fs::read_dir(repo.root().join("scope"))?.count(), 0);
        assert_eq!(
            repo.command(&["diff", "--cached", "--name-only"]).await?,
            "outside\n"
        );
        assert!(!scoped.restore_checkpoint("refs/t3/missing", false).await?);
    }
    let repo = Repository::new().await?;
    repo.write("a", "unborn\n")?;
    let reference = checkpoint_ref("unborn", 0);
    repo.git.capture_checkpoint(&reference).await?;
    repo.write("a", "later\n")?;
    assert!(repo.git.restore_checkpoint(&reference, false).await?);
    assert_eq!(repo.command(&["ls-files"]).await?, "");
    assert_eq!(std::fs::read_to_string(repo.root().join("a"))?, "unborn\n");
    Ok(())
}

#[tokio::test]
async fn ignored_subdirectory_includes_tracked_and_staged_additions_only() -> TestResult {
    for unborn in [false, true] {
        let repo = Repository::new().await?;
        repo.write(".gitignore", "scope/\n")?;
        repo.write("scope/tracked", "base\n")?;
        repo.command(&["add", "-f", "scope/tracked"]).await?;
        if !unborn {
            repo.commit("initial").await?;
        }
        repo.write("scope/tracked", "working\n")?;
        repo.write("scope/staged with spaces", "addition\n")?;
        repo.command(&["add", "-f", "scope/staged with spaces"])
            .await?;
        repo.write("scope/ignored", "omit\n")?;
        let index = repo.index()?;
        let reference = checkpoint_ref("ignored", 0);
        repo.git
            .at(repo.root().join("scope"))
            .capture_checkpoint(&reference)
            .await?;
        assert_eq!(repo.show(&reference, "scope/tracked").await?, "working\n");
        assert_eq!(
            repo.show(&reference, "scope/staged with spaces").await?,
            "addition\n"
        );
        assert!(
            !repo
                .command(&["ls-tree", "-r", "--name-only", &reference])
                .await?
                .contains("scope/ignored")
        );
        assert_eq!(repo.index()?, index);
    }
    let repo = Repository::new().await?;
    repo.write(".gitignore", "ignored/\n")?;
    repo.commit("initial").await?;
    repo.write("ignored/a", "omit\n")?;
    assert!(matches!(
        repo.git
            .at(repo.root().join("ignored"))
            .capture_checkpoint(&checkpoint_ref("ignored-empty", 0))
            .await,
        Err(GitError::Unsupported(_))
    ));
    Ok(())
}

#[tokio::test]
async fn manually_flagged_split_missing_and_corrupt_indices_do_not_hide_edits() -> TestResult {
    for mode in [
        "assume-unchanged",
        "skip-worktree",
        "split",
        "missing",
        "invalid",
    ] {
        let repo = Repository::new().await?;
        repo.write("scope/a", "before\n")?;
        repo.write("scope/deleted", "before\n")?;
        repo.write("outside", "before\n")?;
        repo.commit("initial").await?;
        match mode {
            "assume-unchanged" | "skip-worktree" => {
                repo.command(&[
                    "update-index",
                    &format!("--{mode}"),
                    "scope/a",
                    "scope/deleted",
                ])
                .await?;
                repo.command(&["config", "core.ignorestat", "true"]).await?;
            }
            "split" => {
                repo.command(&["config", "core.splitIndex", "true"]).await?;
                repo.command(&["config", "splitIndex.sharedIndexExpire", "now"])
                    .await?;
                repo.command(&["update-index", "--split-index"]).await?;
            }
            "missing" => std::fs::remove_file(repo.root().join(".git/index"))?,
            "invalid" => std::fs::write(repo.root().join(".git/index"), "not an index")?,
            _ => unreachable!(),
        }
        let before = repo.index().ok();
        repo.write("scope/a", "after!\n")?;
        std::fs::remove_file(repo.root().join("scope/deleted"))?;
        let reference = checkpoint_ref(mode, 0);
        repo.git
            .at(repo.root().join("scope"))
            .capture_checkpoint(&reference)
            .await?;
        assert_eq!(
            repo.show(&reference, "scope/a").await?,
            "after!\n",
            "{mode}"
        );
        assert!(
            !repo
                .command(&["ls-tree", "-r", "--name-only", &reference])
                .await?
                .contains("scope/deleted")
        );
        assert_eq!(repo.index().ok(), before, "{mode}");
        if mode == "split" {
            assert!(repo.command(&["ls-files"]).await?.contains("scope/a"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn racy_same_size_same_timestamp_edit_is_captured() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("a", "before\n")?;
    repo.command(&["config", "core.trustctime", "false"])
        .await?;
    let time = filetime::FileTime::from_unix_time(1_700_000_000, 999_000_000);
    filetime::set_file_times(repo.root().join("a"), time, time)?;
    repo.commit("racy file").await?;
    filetime::set_file_times(repo.root().join(".git/index"), time, time)?;
    repo.write("a", "after!\n")?;
    filetime::set_file_times(repo.root().join("a"), time, time)?;
    let reference = checkpoint_ref("racy", 0);
    repo.git.capture_checkpoint(&reference).await?;
    assert_eq!(repo.show(&reference, "a").await?, "after!\n");
    Ok(())
}

#[tokio::test]
async fn sparse_indices_preserve_out_of_cone_entries_and_clear_manual_flags() -> TestResult {
    for non_cone in [false, true] {
        let repo = Repository::new().await?;
        repo.write("scope/in/a", "before\n")?;
        repo.write("scope/in/deleted", "before\n")?;
        repo.write("scope/out/b", "keep out\n")?;
        repo.write("elsewhere/b", "keep\n")?;
        repo.commit("sparse").await?;
        repo.command(&[
            "sparse-checkout",
            "set",
            "--cone",
            "--sparse-index",
            "scope/in",
            "elsewhere",
        ])
        .await?;
        if non_cone {
            repo.command(&[
                "sparse-checkout",
                "set",
                "--no-cone",
                "/scope/in/",
                "/elsewhere/",
            ])
            .await?;
        }
        repo.command(&["update-index", "--skip-worktree", "scope/in/deleted"])
            .await?;
        repo.write("scope/in/a", "working\n")?;
        repo.write("scope/in/new", "new\n")?;
        std::fs::remove_file(repo.root().join("scope/in/deleted"))?;
        let index = repo.index()?;
        let reference = checkpoint_ref("sparse", 0);
        repo.git
            .at(repo.root().join("scope"))
            .capture_checkpoint(&reference)
            .await?;
        assert_eq!(repo.show(&reference, "scope/in/a").await?, "working\n");
        assert_eq!(repo.show(&reference, "scope/out/b").await?, "keep out\n");
        assert!(
            !repo
                .command(&["ls-tree", "-r", "--name-only", &reference])
                .await?
                .contains("scope/in/deleted")
        );
        assert_eq!(repo.index()?, index);
    }
    Ok(())
}

#[tokio::test]
async fn nested_unborn_repos_are_excluded_and_committed_repos_are_gitlinks() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("a", "base\n")?;
    repo.commit("initial").await?;
    repo.command(&["init", "empty nested"]).await?;
    repo.command(&["init", "committed"]).await?;
    repo.write("committed/a", "nested\n")?;
    let nested = repo.git.at(repo.root().join("committed"));
    nested
        .execute(&["add", "."], ExecuteOptions::default())
        .await?;
    nested
        .execute(&["commit", "-m", "nested"], ExecuteOptions::default())
        .await?;
    repo.write("a", "working\n")?;
    let reference = checkpoint_ref("nested", 0);
    repo.git.capture_checkpoint(&reference).await?;
    assert_eq!(repo.show(&reference, "a").await?, "working\n");
    assert!(
        repo.command(&["ls-tree", &reference, "--", "empty nested"])
            .await?
            .is_empty()
    );
    assert!(
        repo.command(&["ls-tree", &reference, "--", "committed"])
            .await?
            .starts_with("160000 commit ")
    );
    Ok(())
}

#[tokio::test]
async fn tracked_submodules_capture_gitlink_not_dirty_contents() -> TestResult {
    let repo = Repository::new().await?;
    let sub = Repository::new().await?;
    sub.write("a", "first\n")?;
    sub.commit("sub initial").await?;
    repo.commit("initial").await?;
    let source = sub.root().to_string_lossy().into_owned();
    repo.command(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        &source,
        "module",
    ])
    .await?;
    repo.commit("add submodule").await?;
    repo.write("module/a", "dirty\n")?;
    let reference = checkpoint_ref("submodules", 0);
    repo.git.capture_checkpoint(&reference).await?;
    assert_eq!(
        repo.command(&["ls-tree", &reference, "module"]).await?,
        repo.command(&["ls-tree", "HEAD", "module"]).await?
    );
    assert_eq!(
        std::fs::read_to_string(repo.root().join("module/a"))?,
        "dirty\n"
    );
    Ok(())
}

#[tokio::test]
async fn capture_honors_filters_but_overrides_safecrlf_and_cleans_failed_scratch() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("a", "base\n")?;
    repo.commit("initial").await?;
    repo.command(&["config", "core.autocrlf", "true"]).await?;
    repo.command(&["config", "core.safecrlf", "true"]).await?;
    repo.write("a", "working\n")?;
    let reference = checkpoint_ref("crlf", 0);
    repo.git.capture_checkpoint(&reference).await?;
    assert_eq!(repo.show(&reference, "a").await?, "working\n");
    repo.write(".gitattributes", "a filter=reject\n")?;
    repo.command(&["config", "filter.reject.clean", "false"])
        .await?;
    repo.command(&["config", "filter.reject.required", "true"])
        .await?;
    assert!(
        repo.git
            .capture_checkpoint(&checkpoint_ref("filter-fails", 0))
            .await
            .is_err()
    );
    assert!(std::fs::read_dir(repo.root().join(".git"))?.all(|entry| {
        !entry
            .expect("directory entry")
            .file_name()
            .to_string_lossy()
            .starts_with("t3-checkpoint-index-")
    }));
    Ok(())
}

#[tokio::test]
async fn refs_listing_pruning_missing_refs_and_head_fallback() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("a", "base\n")?;
    repo.commit("initial").await?;
    let first = checkpoint_ref("refs", 0);
    let second = checkpoint_ref("refs", 1);
    repo.git.capture_checkpoint(&first).await?;
    repo.write("a", "after\n")?;
    repo.git.capture_checkpoint(&second).await?;
    assert!(repo.git.has_checkpoint(&first).await?);
    assert_eq!(repo.git.list_checkpoint_refs().await?.len(), 2);
    let missing = "refs/t3/missing";
    assert!(!repo.git.has_checkpoint(missing).await?);
    assert!(
        repo.git
            .diff_checkpoints(DiffOptions::new(missing, &second))
            .await
            .is_err()
    );
    let mut options = DiffOptions::new(missing, &second);
    options.fallback_from_to_head = true;
    assert!(repo.git.diff_checkpoints(options).await?.contains("+after"));
    assert!(repo.git.restore_checkpoint(missing, true).await?);
    assert_eq!(std::fs::read_to_string(repo.root().join("a"))?, "base\n");
    let foreign = checkpoint_ref("another-home", 0);
    repo.git.capture_checkpoint(&foreign).await?;
    let removed = repo
        .git
        .prune_checkpoint_refs("refs", &[second.clone()].into_iter().collect())
        .await?;
    assert_eq!(removed, vec![first]);
    assert!(repo.git.has_checkpoint(&foreign).await?);
    assert!(repo.git.has_checkpoint(&second).await?);
    assert!(
        repo.git
            .capture_checkpoint("refs/heads/main")
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn diff_uses_repo_paths_literal_pathspecs_and_stable_patch_format() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("scope/a [x]", "one\n")?;
    repo.write("outside", "one\n")?;
    repo.commit("initial").await?;
    let first = checkpoint_ref("diff", 0);
    let second = checkpoint_ref("diff", 1);
    repo.git.capture_checkpoint(&first).await?;
    repo.write("scope/a [x]", "two\n")?;
    repo.write("outside", "two\n")?;
    repo.git.capture_checkpoint(&second).await?;
    repo.command(&["config", "diff.relative", "true"]).await?;
    repo.command(&["config", "diff.noprefix", "true"]).await?;
    repo.command(&["config", "diff.mnemonicPrefix", "true"])
        .await?;
    repo.command(&["config", "diff.suppressBlankEmpty", "true"])
        .await?;
    let paths = vec!["scope/a [x]".into()];
    let mut options = DiffOptions::new(&first, &second);
    options.file_paths = Some(&paths);
    let scoped = repo.git.at(repo.root().join("scope"));
    let patch = scoped.diff_checkpoints(options).await?;
    assert!(patch.contains("diff --git a/scope/a [x] b/scope/a [x]"));
    assert!(!patch.contains("outside"));
    let mut options = DiffOptions::new(&first, &second);
    options.format = DiffFormat::Numstat;
    assert!(
        scoped
            .diff_checkpoints(options)
            .await?
            .contains("1\t1\toutside\0")
    );
    let empty = Vec::new();
    let mut options = DiffOptions::new("missing", "missing");
    options.file_paths = Some(&empty);
    assert_eq!(repo.git.diff_checkpoints(options).await?, "");
    Ok(())
}

#[tokio::test]
async fn raw_diff_truncates_patch_but_numstat_rejects_overflow() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("a", "before\n")?;
    repo.commit("initial").await?;
    let first = checkpoint_ref("budget", 0);
    let second = checkpoint_ref("budget", 1);
    repo.git.capture_checkpoint(&first).await?;
    repo.write("a", "é".repeat(1000))?;
    repo.git.capture_checkpoint(&second).await?;
    let mut options = DiffOptions::new(&first, &second);
    options.max_output_bytes = 128;
    assert_eq!(repo.git.diff_checkpoints(options).await?.len(), 128);
    let mut options = DiffOptions::new(&first, &second);
    options.max_output_bytes = 1;
    options.format = DiffFormat::Numstat;
    assert!(matches!(
        repo.git.diff_checkpoints(options).await,
        Err(GitError::Process(
            t3_process::ProcessError::OutputLimit { .. }
        ))
    ));
    let diff = repo
        .git
        .filtered_checkpoint_diff(&first, &second, false, 150)
        .await?;
    assert!(diff.len() <= 150);
    assert!(diff.ends_with("\n\n[truncated]"));
    assert!(!diff.contains('\u{fffd}'));
    // Error mode is also used when reading branch metadata.
    let error = repo
        .git
        .execute(
            &["status", "--porcelain=2", "--branch", "-z"],
            ExecuteOptions {
                max_output_bytes: 1,
                output_mode: OutputMode::Error,
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(
        error,
        Err(GitError::Process(
            t3_process::ProcessError::OutputLimit { .. }
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn restore_preserves_ignored_files_and_nested_repositories_and_bounds_cleanup() -> TestResult
{
    let repo = Repository::new().await?;
    repo.write("checkpoint.txt", "baseline\n")?;
    repo.commit("initial").await?;
    let reference = checkpoint_ref("clean", 0);
    repo.git.capture_checkpoint(&reference).await?;
    std::fs::write(repo.root().join(".git/info/exclude"), "ignored.txt\n")?;
    repo.write("ignored.txt", "keep\n")?;
    repo.command(&["init", "nested"]).await?;
    repo.write("nested/a", "keep nested\n")?;
    repo.write("untracked/.gitignore", "hidden.txt\n")?;
    repo.write("untracked/hidden.txt", "remove\n")?;
    assert!(repo.git.restore_checkpoint(&reference, false).await?);
    assert_eq!(
        std::fs::read_to_string(repo.root().join("ignored.txt"))?,
        "keep\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.root().join("nested/a"))?,
        "keep nested\n"
    );
    assert!(!repo.root().join("untracked").exists());
    let mut path = String::new();
    for _ in 0..4 {
        repo.write(&format!("{path}.gitignore"), "d/.gitignore\n")?;
        path.push_str("d/");
    }
    repo.write(&format!("{path}.gitignore"), "hidden.txt\n")?;
    repo.write(&format!("{path}hidden.txt"), "still hidden\n")?;
    repo.write("checkpoint.txt", "later\n")?;
    let restored = repo.git.restore_checkpoint(&reference, false).await;
    assert!(
        matches!(restored, Err(GitError::Unavailable(_))),
        "{restored:?}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.root().join("checkpoint.txt"))?,
        "baseline\n"
    );
    assert!(
        repo.command(&["diff", "--cached", "--name-only"])
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_during_clean_filter_kills_tree_and_cleans_private_index() -> TestResult {
    use tokio::io::AsyncReadExt;
    let repo = Repository::new().await?;
    repo.write("a", "before\n")?;
    repo.commit("initial").await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    repo.write(".gitattributes", "a filter=hold\n")?;
    let executable = env!("CARGO_BIN_EXE_git-filter-fixture").replace('\\', "/");
    repo.command(&["config", "filter.hold.clean", &format!("\"{executable}\"")])
        .await?;
    repo.command(&["config", "filter.hold.required", "true"])
        .await?;
    repo.write("a", "working\n")?;
    let index = repo.index()?;
    let token = t3_git::CancellationToken::new();
    let git = repo
        .git
        .clone()
        .with_cancellation(token.clone())
        .with_environment(
            [(
                "T3_GIT_FILTER_ADDRESS".into(),
                Some(listener.local_addr()?.to_string().into()),
            )]
            .into_iter()
            .collect(),
        );
    let reference = checkpoint_ref("cancel", 0);
    let task = tokio::spawn(async move { git.capture_checkpoint(&reference).await });
    let (mut socket, _) = listener.accept().await?;
    let mut greeting = [0; 5];
    socket.read_exact(&mut greeting).await?;
    token.cancel();
    assert!(matches!(
        task.await?,
        Err(GitError::Process(t3_process::ProcessError::Cancelled))
    ));
    assert_eq!(socket.read(&mut greeting).await.unwrap_or(0), 0);
    assert_eq!(repo.index()?, index);
    assert!(std::fs::read_dir(repo.root().join(".git"))?.all(|entry| {
        !entry
            .expect("directory entry")
            .file_name()
            .to_string_lossy()
            .starts_with("t3-checkpoint-index-")
    }));
    Ok(())
}

#[tokio::test]
async fn aborting_capture_waits_for_the_owned_child_before_scratch_cleanup() -> TestResult {
    use tokio::io::AsyncReadExt;
    let repo = Repository::new().await?;
    repo.write("a", "before\n")?;
    repo.commit("initial").await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    repo.write(".gitattributes", "a filter=hold\n")?;
    let executable = env!("CARGO_BIN_EXE_git-filter-fixture").replace('\\', "/");
    repo.command(&["config", "filter.hold.clean", &format!("\"{executable}\"")])
        .await?;
    repo.command(&["config", "filter.hold.required", "true"])
        .await?;
    repo.write("a", "working\n")?;
    let before = repo.index()?;
    let git = repo.git.clone().with_environment(
        [(
            "T3_GIT_FILTER_ADDRESS".into(),
            Some(listener.local_addr()?.to_string().into()),
        )]
        .into_iter()
        .collect(),
    );
    let cleanup = git.clone();
    let task =
        tokio::spawn(async move { git.capture_checkpoint(&checkpoint_ref("abort", 0)).await });
    let (mut socket, _) = listener.accept().await?;
    let mut greeting = [0; 5];
    socket.read_exact(&mut greeting).await?;
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());
    cleanup.drain_operations().await;
    assert_eq!(socket.read(&mut greeting).await.unwrap_or(0), 0);
    assert_eq!(repo.index()?, before);
    assert!(std::fs::read_dir(repo.root().join(".git"))?.all(|entry| {
        !entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .starts_with("t3-checkpoint-index-")
    }));
    Ok(())
}

#[tokio::test]
async fn full_diff_budget_and_numstat_support_patches_over_ten_megabytes() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("large", "before\n")?;
    repo.commit("initial").await?;
    let from = checkpoint_ref("large", 0);
    let to = checkpoint_ref("large", 1);
    repo.git.capture_checkpoint(&from).await?;
    repo.write("large", "x".repeat(t3_git::DIFF_MAX_BYTES + 1024))?;
    repo.git.capture_checkpoint(&to).await?;
    let mut options = DiffOptions::new(&from, &to);
    options.format = DiffFormat::Numstat;
    let files = t3_git::parse_numstat(&repo.git.diff_checkpoints(options).await?);
    assert_eq!(files.len(), 1);
    assert_eq!((files[0].additions, files[0].deletions), (1, 1));
    let raw = repo
        .git
        .diff_checkpoints(DiffOptions::new(&from, &to))
        .await?;
    assert_eq!(raw.len(), t3_git::DIFF_MAX_BYTES);
    assert!(!raw.ends_with(t3_git::TRUNCATED_MARKER));
    let query = repo
        .git
        .filtered_checkpoint_diff(&from, &to, true, t3_git::DIFF_MAX_BYTES)
        .await?;
    assert_eq!(query.len(), t3_git::DIFF_MAX_BYTES);
    assert!(query.ends_with(t3_git::TRUNCATED_MARKER));
    Ok(())
}

#[tokio::test]
async fn injected_git_config_is_preserved_and_bare_repository_protection_is_appended() -> TestResult
{
    let repo = Repository::new().await?;
    for count in ["1", "+1", "  1"] {
        let git = repo.git.clone().with_environment(
            [
                ("GIT_CONFIG_COUNT".into(), Some(count.into())),
                ("GIT_CONFIG_KEY_0".into(), Some("t3.test".into())),
                ("GIT_CONFIG_VALUE_0".into(), Some("preserved".into())),
            ]
            .into_iter()
            .collect(),
        );
        assert_eq!(
            git.execute(&["config", "--get", "t3.test"], ExecuteOptions::default())
                .await?
                .stdout_text(),
            "preserved\n"
        );
        assert_eq!(
            git.execute(
                &["config", "--get", "safe.bareRepository"],
                ExecuteOptions::default()
            )
            .await?
            .stdout_text(),
            "explicit\n"
        );
    }
    for count in ["", "0", "+0", "-00"] {
        let git = repo.git.clone().with_environment(
            [("GIT_CONFIG_COUNT".into(), Some(count.into()))]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            git.execute(
                &["config", "--get", "safe.bareRepository"],
                ExecuteOptions::default()
            )
            .await?
            .stdout_text(),
            "explicit\n"
        );
    }
    let invalid = repo.git.clone().with_environment(
        [("GIT_CONFIG_COUNT".into(), Some("invalid".into()))]
            .into_iter()
            .collect(),
    );
    assert!(invalid.is_repository().await.is_err());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn capture_and_restore_override_disabled_long_path_support() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("a", "base\n")?;
    repo.commit("initial").await?;
    repo.command(&["config", "core.longpaths", "false"]).await?;
    let nested = format!("{}/{}/{}", "a".repeat(90), "b".repeat(90), "c".repeat(90));
    let file = format!("{nested}/file");
    repo.write(&file, "snapshot\n")?;
    let reference = checkpoint_ref("long-paths", 0);
    repo.git.capture_checkpoint(&reference).await?;
    assert_eq!(
        repo.command(&[
            "-c",
            "core.longpaths=true",
            "show",
            &format!("{reference}:{file}")
        ])
        .await?,
        "snapshot\n"
    );
    repo.write(&file, "changed\n")?;
    repo.write(&format!("{nested}/new"), "remove\n")?;
    assert!(repo.git.restore_checkpoint(&reference, false).await?);
    assert_eq!(
        std::fs::read_to_string(repo.root().join(file))?,
        "snapshot\n"
    );
    assert!(!repo.root().join(nested).join("new").exists());
    Ok(())
}

#[tokio::test]
async fn noncone_sparse_checkout_refuses_fresh_index_rebuild() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("included/a", "before\n")?;
    repo.write("excluded/a", "keep\n")?;
    repo.commit("initial").await?;
    repo.command(&["sparse-checkout", "set", "--no-cone", "/included/"])
        .await?;
    std::fs::remove_file(repo.root().join(".git/index"))?;
    let reference = checkpoint_ref("no-cone-missing", 0);
    assert!(matches!(
        repo.git.capture_checkpoint(&reference).await,
        Err(GitError::Unsupported(_))
    ));
    assert!(!repo.git.has_checkpoint(&reference).await?);
    assert!(!repo.root().join(".git/index").exists());
    Ok(())
}

#[tokio::test]
async fn nested_recovery_is_bounded_by_commands_and_candidates_not_a_wall_clock_budget()
-> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let repo = Repository::new().await?;
    repo.write("a", "base\n")?;
    repo.commit("base").await?;
    repo.command(&["init", "empty nested"]).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let git = repo
        .git
        .clone()
        .with_program(env!("CARGO_BIN_EXE_git-gate-fixture"))
        .with_environment(
            [(
                "T3_GIT_GATE_ADDRESS".into(),
                Some(listener.local_addr()?.to_string().into()),
            )]
            .into_iter()
            .collect(),
        );
    let reference = checkpoint_ref("delayed-nested", 0);
    let captured = reference.clone();
    let task = tokio::spawn(async move { git.capture_checkpoint(&captured).await });
    let (mut socket, _) = listener.accept().await?;
    let mut greeting = [0; 5];
    socket.read_exact(&mut greeting).await?;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(6)).await;
    tokio::time::resume();
    socket.write_all(b"x").await?;
    task.await??;
    assert_eq!(repo.show(&reference, "a").await?, "base\n");
    assert!(
        repo.command(&["ls-tree", &reference, "--", "empty nested"])
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn checkpoint_ref_writes_and_prunes_never_follow_symbolic_refs() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("a", "base\n")?;
    let head = repo.commit("base").await?;
    let reference = checkpoint_ref("sym-capture", 0);
    repo.command(&["symbolic-ref", &reference, "refs/heads/main"])
        .await?;
    repo.write("a", "working\n")?;
    repo.git.capture_checkpoint(&reference).await?;
    assert_eq!(repo.command(&["rev-parse", "HEAD"]).await?.trim(), head);
    let foreign = checkpoint_ref("foreign-scope", 0);
    repo.git.capture_checkpoint(&foreign).await?;
    let alias = checkpoint_ref("sym-prune", 0);
    repo.command(&["symbolic-ref", &alias, &foreign]).await?;
    repo.git
        .prune_checkpoint_refs("sym-prune", &Default::default())
        .await?;
    assert!(repo.git.has_checkpoint(&foreign).await?);
    assert!(!repo.git.has_checkpoint(&alias).await?);
    let lock = repo.root().join(format!(".git/{foreign}.lock"));
    std::fs::write(&lock, "owned test lock")?;
    repo.git
        .delete_checkpoint_refs(&[&foreign, &reference])
        .await?;
    assert!(repo.git.has_checkpoint(&foreign).await?);
    assert!(
        !repo.git.has_checkpoint(&reference).await?,
        "a locked ref must not prevent pruning other refs"
    );
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn internal_file_symlinks_keep_git_symlink_semantics() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("target", "inside\n")?;
    repo.commit("base").await?;
    let link = repo.root().join("link");
    match std::os::windows::fs::symlink_file("target", &link) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(1314) => {
            eprintln!("symlink unavailable: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    repo.command(&["config", "core.symlinks", "true"]).await?;
    let reference = checkpoint_ref("file-link", 0);
    repo.git.capture_checkpoint(&reference).await?;
    assert!(
        repo.command(&["ls-tree", &reference, "--", "link"])
            .await?
            .starts_with("120000 blob ")
    );
    assert!(repo.git.restore_checkpoint(&reference, false).await?);
    assert_eq!(std::fs::read_link(&link)?, std::path::Path::new("target"));
    assert_eq!(std::fs::read(repo.root().join("target"))?, b"inside\n");
    Ok(())
}

#[tokio::test]
async fn ref_pruning_batches_deletions_and_sparse_help_is_cached_per_program() -> TestResult {
    let repo = Repository::new().await?;
    repo.write("included/a", "base\n")?;
    repo.write("excluded/b", "keep\n")?;
    repo.commit("base").await?;
    repo.command(&[
        "sparse-checkout",
        "set",
        "--cone",
        "--sparse-index",
        "included",
    ])
    .await?;
    let executable = repo.temp.path().join(if cfg!(windows) {
        "unique-git.exe"
    } else {
        "unique-git"
    });
    std::fs::copy(env!("CARGO_BIN_EXE_git-gate-fixture"), &executable)?;
    let trace = repo.temp.path().join("trace.json");
    let git = repo.git.clone().with_program(executable).with_environment(
        [(
            "GIT_TRACE2_EVENT".into(),
            Some(trace.as_os_str().to_owned()),
        )]
        .into(),
    );
    let references = [
        checkpoint_ref("process-counts", 0),
        checkpoint_ref("process-counts", 1),
    ];
    for reference in &references {
        git.capture_checkpoint(reference).await?;
    }
    let starts = |text: &str| -> Vec<Vec<String>> {
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["event"] == "start")
            .filter_map(|event| serde_json::from_value(event["argv"].clone()).ok())
            .collect()
    };
    let commands = starts(&std::fs::read_to_string(&trace)?);
    let probes = commands
        .iter()
        .filter(|args| args.windows(2).any(|args| args == ["add", "-h"]))
        .count();
    std::fs::write(&trace, "")?;
    git.delete_checkpoint_refs(&references).await?;
    let deletion = starts(&std::fs::read_to_string(&trace)?);
    assert_eq!(
        deletion.len(),
        2,
        "one identity validation plus one batched deletion"
    );
    assert_eq!(
        deletion
            .iter()
            .filter(|args| args.iter().any(|arg| arg == "update-ref"))
            .count(),
        1
    );
    assert_eq!(
        deletion
            .iter()
            .filter(|args| args.iter().any(|arg| arg == "--absolute-git-dir"))
            .count(),
        1
    );
    assert_eq!(
        probes, 1,
        "sparse capability must be probed once per program"
    );
    for reference in &references {
        assert!(!repo.git.has_checkpoint(reference).await?);
    }
    Ok(())
}
