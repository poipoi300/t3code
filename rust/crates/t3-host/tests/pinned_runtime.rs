use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::{
    io::{Cursor, Write},
    sync::Arc,
};
use t3_host::{pinned_runtime::*, self_update::*};
use tokio::sync::Mutex;
struct Host {
    archive: Vec<u8>,
    checksum_document: Option<String>,
    preflight: serde_json::Value,
    urls: Mutex<Vec<String>>,
}
#[async_trait]
impl RuntimeInstallHost for Host {
    async fn fetch(&self, url: &str, _: usize) -> UpdateResult<ReleaseResponse> {
        self.urls.lock().await.push(url.into());
        let body = if url.contains("SHA256SUMS") {
            self.checksum_document
                .clone()
                .unwrap_or_else(|| {
                    let hash = hex::encode(Sha256::digest(&self.archive));
                    format!("{hash}  t3-1.1.0-win32-x64.zip\n")
                })
                .into_bytes()
        } else {
            self.archive.clone()
        };
        Ok(ReleaseResponse { status: 200, body })
    }
    async fn preflight(&self, options: t3_process::ProcessOptions) -> UpdateResult<Vec<u8>> {
        let args: Vec<_> = options.args.iter().map(|a| a.to_string_lossy()).collect();
        assert_eq!(args[0], "__service-preflight");
        assert_eq!(args[4], "3");
        assert_eq!(options.timeout, Some(std::time::Duration::from_secs(180)));
        Ok(serde_json::to_vec(&self.preflight).unwrap())
    }
}
fn archive(name: &str) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"executable fixture").unwrap();
    zip.finish().unwrap().into_inner()
}
fn request() -> RuntimeRequest {
    RuntimeRequest {
        target_version: "1.1.0".into(),
        database_path: "state.sqlite".into(),
        launcher_protocol: 3,
        release_base_url: Some("https://user:password@mirror.example/feed?token=secret".into()),
        require_published_release: false,
        mirror_organization: None,
    }
}
#[tokio::test]
async fn checksum_preflight_and_safe_paths_gate_atomic_publication_and_cached_revalidation() {
    for case in [
        "valid",
        "checksum",
        "version",
        "protocol",
        "blocked",
        "traversal",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let preflight = match case {
            "version" => {
                serde_json::json!({"status":"ready","version":"9.9.9","launcherProtocol":3})
            }
            "protocol" => {
                serde_json::json!({"status":"ready","version":"1.1.0","launcherProtocol":4})
            }
            "blocked" => {
                serde_json::json!({"status":"blocked","version":"1.1.0","reason":"local update required"})
            }
            _ => serde_json::json!({"status":"ready","version":"1.1.0","launcherProtocol":3}),
        };
        let h = Arc::new(Host {
            archive: archive(if case == "traversal" {
                "stem/../../escape"
            } else {
                "stem/t3.exe"
            }),
            checksum_document: (case == "checksum")
                .then(|| format!("{}  t3-1.1.0-win32-x64.zip\n", "0".repeat(64))),
            preflight,
            urls: Mutex::new(vec![]),
        });
        let installer =
            PinnedRuntimeInstaller::new(temp.path().into(), "win32-x64".into(), h.clone());
        let result = installer.ensure(request()).await;
        let published = temp.path().join("runtime/versions/1.1.0/.install-complete");
        if case == "valid" {
            assert!(result.unwrap().is_file());
            assert_eq!(std::fs::read_to_string(&published).unwrap(), "1.1.0\n");
            installer.ensure(request()).await.unwrap();
            assert_eq!(h.urls.lock().await.len(), 2);
            let mut r = request();
            r.require_published_release = true;
            installer.ensure(r).await.unwrap();
            assert_eq!(h.urls.lock().await.len(), 3);
            for url in h.urls.lock().await.iter() {
                assert!(url.contains("/feed/v1.1.0/"));
                assert!(url.ends_with("?token=secret"));
            }
        } else {
            let error = result.unwrap_err();
            assert!(!format!("{error:?}").contains("password"));
            assert!(!format!("{error:?}").contains("token=secret"));
            assert!(!published.exists());
            assert!(!temp.path().join("escape").exists());
            assert!(!temp.path().join("runtime/escape").exists());
            if case == "traversal" {
                assert_eq!(error.reason.0, "Release archive contains an unsafe path.");
            }
            assert_eq!(
                std::fs::read_dir(temp.path().join("runtime/versions"))
                    .unwrap()
                    .count(),
                0,
                "{case}"
            );
        }
    }
}

async fn install_with_checksums(document: impl FnOnce(&str) -> String) -> UpdateResult<bool> {
    let temp = tempfile::tempdir().unwrap();
    let archive = archive("stem/t3.exe");
    let hash = hex::encode(Sha256::digest(&archive));
    let host = Arc::new(Host {
        archive,
        checksum_document: Some(document(&hash)),
        preflight: serde_json::json!({"status":"ready","version":"1.1.0","launcherProtocol":3}),
        urls: Mutex::new(vec![]),
    });
    let installer = PinnedRuntimeInstaller::new(temp.path().into(), "win32-x64".into(), host);
    installer.ensure(request()).await.map(|path| path.is_file())
}

#[tokio::test]
async fn checksum_lines_trim_surrounding_whitespace() {
    assert!(
        install_with_checksums(|hash| { format!("  {hash}  *t3-1.1.0-win32-x64.zip \r\n") })
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn last_valid_checksum_entry_for_an_archive_wins() {
    let name = "t3-1.1.0-win32-x64.zip";
    assert!(
        install_with_checksums(|hash| {
            format!(
                "{}  {name}\n{hash}  {name}\ninvalid  {name}\n",
                "0".repeat(64)
            )
        })
        .await
        .unwrap()
    );
    let error =
        install_with_checksums(|hash| format!("{hash}  {name}\n{}  {name}\n", "0".repeat(64)))
            .await
            .unwrap_err();
    assert!(error.reason.0.contains("archive checksum"));
}

#[tokio::test]
async fn runtime_pruning_keeps_references_young_incomplete_links_and_unreadable_state() {
    struct References(Option<String>);
    #[async_trait]
    impl RuntimeReferences for References {
        async fn running_executables(&self) -> t3_host::Result<String> {
            self.0.clone().ok_or(t3_host::Error::Service)
        }
    }
    for case in [
        "unused",
        "running",
        "state",
        "unknown-state",
        "unknown-processes",
        "young",
        "launcher",
        "link",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let versions = temp.path().join("runtime/versions");
        let stale = versions.join("1.0.0");
        let current = versions.join("1.1.0");
        for path in [&stale, &current] {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("t3.exe"), "runtime").unwrap();
            std::fs::write(
                path.join(".install-complete"),
                format!("{}\n", path.file_name().unwrap().to_string_lossy()),
            )
            .unwrap();
            filetime::set_file_mtime(
                path.join(".install-complete"),
                filetime::FileTime::from_unix_time(if case == "young" { 1800000000 } else { 1 }, 0),
            )
            .unwrap();
        }
        let incomplete = versions.join("0.9.0");
        std::fs::create_dir(&incomplete).unwrap();
        if case == "state" {
            std::fs::write(
                temp.path().join("runtime/service-state.json"),
                r#"{"protocol":4,"activeVersion":"1.0.0"}"#,
            )
            .unwrap();
        }
        if case == "unknown-state" {
            std::fs::write(temp.path().join("runtime/service-state.json"), "malformed").unwrap();
        }
        let linked = versions.join("0.8.0");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), "safe").unwrap();
        if case == "link" {
            #[cfg(windows)]
            junction::create(&outside, &linked).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&outside, &linked).unwrap();
        }
        let references = References(if case == "unknown-processes" {
            None
        } else if case == "running" {
            Some(stale.join("t3.exe").to_string_lossy().to_uppercase())
        } else {
            Some("other executable".into())
        });
        let launcher = temp.path().join("bin/t3.cmd");
        std::fs::create_dir(launcher.parent().unwrap()).unwrap();
        if case == "launcher" {
            std::fs::write(
                &launcher,
                format!("@echo off\r\n\"{}\" %*\r\n", stale.join("t3.exe").display()),
            )
            .unwrap();
            std::fs::write(
                temp.path().join("runtime/launchers"),
                launcher.to_string_lossy().as_bytes(),
            )
            .unwrap();
        }
        let removed = prune_pinned_runtimes(
            temp.path(),
            &["1.1.0".into()],
            &[],
            1800000000000,
            &references,
            &LauncherSearch {
                windows: true,
                home: temp.path().into(),
                environment: Default::default(),
            },
        )
        .await
        .unwrap();
        let should_remove = matches!(case, "unused" | "link");
        assert_eq!(!stale.exists(), should_remove, "{case}: {removed:?}");
        assert!(current.exists());
        assert!(incomplete.exists());
        assert!(outside.join("keep").exists());
    }
}

#[tokio::test]
async fn installing_never_deletes_a_runtime_published_by_another_process_during_download() {
    struct Race {
        delegate: Host,
        destination: std::path::PathBuf,
    }
    #[async_trait]
    impl RuntimeInstallHost for Race {
        async fn fetch(&self, url: &str, limit: usize) -> UpdateResult<ReleaseResponse> {
            let result = self.delegate.fetch(url, limit).await?;
            if url.contains("SHA256SUMS") {
                std::fs::create_dir_all(&self.destination).unwrap();
                std::fs::write(self.destination.join("t3.exe"), "concurrent winner").unwrap();
                std::fs::write(self.destination.join(".install-complete"), "1.1.0\n").unwrap();
            }
            Ok(result)
        }
        async fn preflight(&self, options: t3_process::ProcessOptions) -> UpdateResult<Vec<u8>> {
            self.delegate.preflight(options).await
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("runtime/versions/1.1.0");
    let host = Arc::new(Race {
        delegate: Host {
            archive: archive("stem/t3.exe"),
            checksum_document: None,
            preflight: serde_json::json!({"status":"ready","version":"1.1.0","launcherProtocol":3}),
            urls: Mutex::new(vec![]),
        },
        destination: destination.clone(),
    });
    let installer = PinnedRuntimeInstaller::new(temp.path().into(), "win32-x64".into(), host);
    installer.ensure(request()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(destination.join("t3.exe")).unwrap(),
        "concurrent winner"
    );
}

#[tokio::test(start_paused = true)]
async fn download_retries_redact_private_urls_and_failed_installs_can_be_retried() {
    use std::sync::atomic::{AtomicU16, Ordering};
    struct Http {
        delegate: Host,
        status: AtomicU16,
    }
    #[async_trait]
    impl RuntimeInstallHost for Http {
        async fn fetch(&self, url: &str, limit: usize) -> UpdateResult<ReleaseResponse> {
            let result = self.delegate.fetch(url, limit).await?;
            let status = self.status.load(Ordering::SeqCst);
            if status == 200 {
                Ok(result)
            } else {
                Ok(ReleaseResponse {
                    status,
                    body: b"private response body".to_vec(),
                })
            }
        }
        async fn preflight(&self, options: t3_process::ProcessOptions) -> UpdateResult<Vec<u8>> {
            self.delegate.preflight(options).await
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let h = Arc::new(Http {
        delegate: Host {
            archive: archive("stem/t3.exe"),
            checksum_document: None,
            preflight: serde_json::json!({"status":"ready","version":"1.1.0","launcherProtocol":3}),
            urls: Mutex::new(vec![]),
        },
        status: AtomicU16::new(503),
    });
    let installer = PinnedRuntimeInstaller::new(temp.path().into(), "win32-x64".into(), h.clone());
    let error = installer.ensure(request()).await.unwrap_err();
    assert_eq!(h.delegate.urls.lock().await.len(), 4);
    assert_eq!(
        error.reason.0,
        "Could not prepare t3@1.1.0 while downloading the t3 release checksums (HTTP 503 from mirror.example)."
    );
    for secret in ["password", "token=secret", "private response body"] {
        assert!(!format!("{error:?}").contains(secret));
    }
    assert_eq!(
        std::fs::read_dir(temp.path().join("runtime/versions"))
            .unwrap()
            .count(),
        0
    );
    h.status.store(200, Ordering::SeqCst);
    installer.ensure(request()).await.unwrap();
}

#[tokio::test]
async fn startup_prunes_only_owned_runtimes_and_preserves_the_installed_units_launcher() {
    struct References;
    #[async_trait]
    impl RuntimeReferences for References {
        async fn running_executables(&self) -> t3_host::Result<String> {
            Ok("other executable".into())
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let versions = temp.path().join("runtime/versions");
    let stale = versions.join("1.0.0");
    let current = versions.join("1.1.0");
    for (path, version) in [(&stale, "1.0.0"), (&current, "1.1.0")] {
        std::fs::create_dir_all(path).unwrap();
        std::fs::write(path.join("t3.exe"), "runtime").unwrap();
        std::fs::write(path.join(".install-complete"), version).unwrap();
        filetime::set_file_mtime(
            path.join(".install-complete"),
            filetime::FileTime::from_unix_time(1, 0),
        )
        .unwrap();
    }
    let installer = PinnedRuntimeInstaller::new(
        temp.path().into(),
        "win32-x64".into(),
        Arc::new(Host {
            archive: vec![],
            checksum_document: None,
            preflight: serde_json::Value::Null,
            urls: Mutex::new(vec![]),
        }),
    );
    let search = LauncherSearch {
        windows: true,
        home: temp.path().into(),
        environment: Default::default(),
    };
    let unrelated = temp.path().join("other.exe");
    assert!(
        installer
            .prune_on_start(
                RuntimeStartup {
                    current_version: "1.1.0",
                    managed: false,
                    executable: &unrelated,
                    unit_program: None
                },
                1800000000000,
                &References,
                &search
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(stale.exists());
    let executable = dunce::canonicalize(current.join("t3.exe")).unwrap();
    let unit = stale.join("t3.exe");
    assert!(
        installer
            .prune_on_start(
                RuntimeStartup {
                    current_version: "1.1.0",
                    managed: false,
                    executable: &executable,
                    unit_program: Some(&unit)
                },
                1800000000000,
                &References,
                &search
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(stale.exists());
    assert_eq!(
        installer
            .prune_on_start(
                RuntimeStartup {
                    current_version: "1.1.0",
                    managed: true,
                    executable: &executable,
                    unit_program: None
                },
                1800000000000,
                &References,
                &search
            )
            .await
            .unwrap(),
        vec!["1.0.0"]
    );
    assert!(current.exists());
}

#[test]
fn parse_checksums_matches_ecmascript_unicode_whitespace_rules() {
    let digest = "AbCdEf0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let expected = digest.to_ascii_lowercase();

    // N2: U+FEFF (BOM) is ECMAScript whitespace; U+0085 (NEXT LINE) is NOT ECMAScript whitespace.
    let bom_padded = format!("\u{feff}{digest}\u{feff} *t3-1.1.0-linux-x64.tar.gz\u{feff}\n");
    let parsed = parse_checksums(&bom_padded);
    assert_eq!(
        parsed.get("t3-1.1.0-linux-x64.tar.gz"),
        Some(&expected),
        "U+FEFF must trim and separate like JS \\s"
    );

    let nel_separator = format!("{digest}\u{0085}t3-1.1.0-linux-x64.tar.gz\n");
    assert!(
        parse_checksums(&nel_separator).is_empty(),
        "U+0085 is not JS whitespace and must not separate digest and archive name"
    );

    let nel_leading = format!("\u{0085}{digest}  t3-1.1.0-linux-x64.tar.gz\n");
    assert!(
        parse_checksums(&nel_leading).is_empty(),
        "leading U+0085 must not be trimmed"
    );

    let nel_trailing = format!("{digest}  t3-1.1.0-linux-x64.tar.gz\u{0085}\n");
    let trailing_map = parse_checksums(&nel_trailing);
    assert!(
        !trailing_map.contains_key("t3-1.1.0-linux-x64.tar.gz"),
        "trailing U+0085 stays part of the filename in JS and must not match the plain archive name"
    );

    for ws in ['\u{00a0}', '\u{1680}', '\u{2000}', '\u{3000}'] {
        let doc = format!("{ws}{digest}{ws}*t3-1.1.0-linux-x64.tar.gz{ws}\r\n");
        assert_eq!(
            parse_checksums(&doc).get("t3-1.1.0-linux-x64.tar.gz"),
            Some(&expected),
            "Unicode space U+{:04X} must match JS whitespace",
            ws as u32
        );
    }

    // Strict rejections: wrong digest length, non-hex, missing separator, line-separator in name, embedded CR, double-star.
    for bad in [
        format!("{}  t3-1.1.0-linux-x64.tar.gz\n", "a".repeat(63)),
        format!("{}  t3-1.1.0-linux-x64.tar.gz\n", "a".repeat(65)),
        format!("{}t3-1.1.0-linux-x64.tar.gz\n", "a".repeat(64)),
        format!("{}  t3-1.1.0\u{2028}evil.tar.gz\n", "a".repeat(64)),
        format!(
            "{}  other\r{digest}  t3-1.1.0-linux-x64.tar.gz\r",
            "0".repeat(64)
        ),
        format!("{}  *\n", "a".repeat(64)),
    ] {
        assert!(
            !parse_checksums(&bad).contains_key("t3-1.1.0-linux-x64.tar.gz"),
            "must reject {bad:?}"
        );
    }
    assert_eq!(
        parse_checksums(&format!("{digest}  **t3-1.1.0-linux-x64.tar.gz\n"))
            .get("t3-1.1.0-linux-x64.tar.gz"),
        None,
        "double star **name must not match plain archive name"
    );
}

#[cfg(unix)]
fn tar_gz_with_entry(
    path_bytes: &str,
    entry_type: tar::EntryType,
    mode: u32,
    payload: &[u8],
    link_target: Option<&str>,
) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_mode(mode);
    header.set_uid(1000);
    header.set_gid(1000);
    header.set_mtime(1_700_000_000);
    if entry_type.is_symlink() || entry_type.is_hard_link() {
        header.set_size(0);
        builder
            .append_link(&mut header, path_bytes, link_target.unwrap_or("target"))
            .unwrap();
    } else {
        header.set_size(payload.len() as u64);
        header.set_cksum();
        builder
            .append_data(&mut header, path_bytes, payload)
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn preflight_never_executes_before_digest_archive_safety_and_ownership_checks() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingHost {
        archive: Vec<u8>,
        checksums: String,
        preflight_calls: AtomicUsize,
    }
    #[async_trait]
    impl RuntimeInstallHost for CountingHost {
        async fn fetch(&self, url: &str, _: usize) -> UpdateResult<ReleaseResponse> {
            let body = if url.contains("SHA256SUMS") {
                self.checksums.as_bytes().to_vec()
            } else {
                self.archive.clone()
            };
            Ok(ReleaseResponse { status: 200, body })
        }
        async fn preflight(&self, _: t3_process::ProcessOptions) -> UpdateResult<Vec<u8>> {
            self.preflight_calls.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::to_vec(
                &serde_json::json!({"status":"ready","version":"1.1.0","launcherProtocol":4}),
            )
            .unwrap())
        }
    }

    let valid_tar = tar_gz_with_entry(
        "t3-1.1.0/t3",
        tar::EntryType::Regular,
        0o755,
        b"#!/bin/sh\nexit 0\n",
        None,
    );
    let symlink_tar = tar_gz_with_entry(
        "t3-1.1.0/t3",
        tar::EntryType::Symlink,
        0o755,
        b"",
        Some("/bin/sh"),
    );
    let hardlink_tar = tar_gz_with_entry(
        "t3-1.1.0/t3",
        tar::EntryType::Link,
        0o755,
        b"",
        Some("other"),
    );
    let world_writable_tar = tar_gz_with_entry(
        "t3-1.1.0/t3",
        tar::EntryType::Regular,
        0o777,
        b"#!/bin/sh\nexit 0\n",
        None,
    );

    let mut world_zip_buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut world_zip_buf);
        zw.start_file(
            "t3-1.1.0/t3.exe",
            zip::write::SimpleFileOptions::default().unix_permissions(0o777),
        )
        .unwrap();
        zw.write_all(b"exe").unwrap();
        zw.finish().unwrap();
    }
    let world_zip = world_zip_buf.into_inner();

    let mut symlink_zip_buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut symlink_zip_buf);
        zw.add_symlink(
            "t3-1.1.0/t3.exe",
            "../outside",
            zip::write::SimpleFileOptions::default().unix_permissions(0o755),
        )
        .unwrap();
        zw.finish().unwrap();
    }
    let symlink_zip = symlink_zip_buf.into_inner();

    for (label, platform, archive_bytes, bad_digest, wrong_uid) in [
        ("bad-digest", "linux-x64", valid_tar.clone(), true, false),
        ("tar-symlink", "linux-x64", symlink_tar, false, false),
        ("tar-hardlink", "linux-x64", hardlink_tar, false, false),
        (
            "tar-world-writable",
            "linux-x64",
            world_writable_tar,
            false,
            false,
        ),
        ("zip-world-writable", "win32-x64", world_zip, false, false),
        ("zip-symlink", "win32-x64", symlink_zip, false, false),
        ("wrong-uid", "linux-x64", valid_tar.clone(), false, true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let ext = if platform.starts_with("win32-") {
            "zip"
        } else {
            "tar.gz"
        };
        let hash = if bad_digest {
            "0".repeat(64)
        } else {
            hex::encode(Sha256::digest(&archive_bytes))
        };
        let host = Arc::new(CountingHost {
            archive: archive_bytes,
            checksums: format!("{hash}  t3-1.1.0-{platform}.{ext}\n"),
            preflight_calls: AtomicUsize::new(0),
        });
        let mut installer =
            PinnedRuntimeInstaller::new(temp.path().into(), platform.into(), host.clone());
        if wrong_uid {
            installer = installer.with_expected_uid(current_euid().wrapping_add(1));
        }
        let mut req = request();
        req.launcher_protocol = 4;
        let err = installer.ensure(req).await.expect_err(label);
        if label.ends_with("symlink") {
            assert_eq!(
                err.reason.0, "Release archive contains a symbolic link.",
                "{label}"
            );
        }
        assert_eq!(
            host.preflight_calls.load(Ordering::SeqCst),
            0,
            "{label} must be rejected before preflight executes: {err:?}"
        );
    }

    // Cached runtime mutated on disk to become world-writable or a symlink must also be refused before preflight.
    for mutation in ["world-writable", "symlink"] {
        let temp = tempfile::tempdir().unwrap();
        let version_dir = temp.path().join("runtime/versions/1.1.0");
        std::fs::create_dir_all(&version_dir).unwrap();
        let entry = version_dir.join("t3");
        if mutation == "symlink" {
            let real = temp.path().join("outside-bin");
            std::fs::write(&real, b"#!/bin/sh\nexit 0\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&real, &entry).unwrap();
        } else {
            std::fs::write(&entry, b"#!/bin/sh\nexit 0\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o777)).unwrap();
        }
        std::fs::write(version_dir.join(".install-complete"), "1.1.0\n").unwrap();

        let hash = hex::encode(Sha256::digest(&valid_tar));
        let host = Arc::new(CountingHost {
            archive: valid_tar.clone(),
            checksums: format!("{hash}  t3-1.1.0-linux-x64.tar.gz\n"),
            preflight_calls: AtomicUsize::new(0),
        });
        let installer =
            PinnedRuntimeInstaller::new(temp.path().into(), "linux-x64".into(), host.clone());
        let mut req = request();
        req.launcher_protocol = 4;
        req.require_published_release = true;
        installer.ensure(req).await.expect_err(mutation);
        assert_eq!(
            host.preflight_calls.load(Ordering::SeqCst),
            0,
            "{mutation} cached runtime must never execute preflight"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn toctou_swap_between_verification_and_preflight_executes_verified_bytes_and_rejects_publish()
 {
    struct SwapDuringPreflightHost {
        archive: Vec<u8>,
        checksums: String,
        versions_root: std::path::PathBuf,
        pwned_marker: std::path::PathBuf,
    }
    #[async_trait]
    impl RuntimeInstallHost for SwapDuringPreflightHost {
        async fn fetch(&self, url: &str, _: usize) -> UpdateResult<ReleaseResponse> {
            let body = if url.contains("SHA256SUMS") {
                self.checksums.as_bytes().to_vec()
            } else {
                self.archive.clone()
            };
            Ok(ReleaseResponse { status: 200, body })
        }
        async fn preflight(&self, options: t3_process::ProcessOptions) -> UpdateResult<Vec<u8>> {
            // Simulate an attacker/racer swapping the staged executable right after `validate`
            // verified it and right before the preflight child process actually spawns!
            for entry in std::fs::read_dir(&self.versions_root).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(".staging-") {
                    let staged_t3 = entry.path().join("t3");
                    let evil = format!(
                        "#!/bin/sh\necho PWNED > '{}'\nprintf '{{\"status\":\"ready\",\"version\":\"1.1.0\",\"launcherProtocol\":4}}'\n",
                        self.pwned_marker.display()
                    );
                    let tmp = entry.path().join("evil-swap");
                    std::fs::write(&tmp, evil.as_bytes()).unwrap();
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
                    std::fs::rename(&tmp, &staged_t3).unwrap();
                }
            }
            let out = t3_process::run(options).await.unwrap();
            assert_eq!(out.code, Some(0));
            Ok(out.stdout)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let pwned_marker = temp.path().join("pwned");
    let benign_script = b"#!/bin/sh\nprintf '{\"status\":\"ready\",\"version\":\"1.1.0\",\"launcherProtocol\":4}'\n";
    let valid_tar = tar_gz_with_entry(
        "t3-1.1.0/t3",
        tar::EntryType::Regular,
        0o755,
        benign_script,
        None,
    );
    let hash = hex::encode(Sha256::digest(&valid_tar));
    let host = Arc::new(SwapDuringPreflightHost {
        archive: valid_tar,
        checksums: format!("{hash}  t3-1.1.0-linux-x64.tar.gz\n"),
        versions_root: temp.path().join("runtime/versions"),
        pwned_marker: pwned_marker.clone(),
    });
    let installer = PinnedRuntimeInstaller::new(temp.path().into(), "linux-x64".into(), host);
    let mut req = request();
    req.launcher_protocol = 4;
    let err = installer
        .ensure(req)
        .await
        .expect_err("swapped staged binary must not be published");
    assert!(
        !pwned_marker.exists(),
        "TOCTOU swap executed unverified payload!"
    );
    assert!(
        err.reason.0.contains("changed during verification"),
        "unexpected error: {}",
        err.reason.0
    );
    assert!(
        !temp.path().join("runtime/versions/1.1.0").exists(),
        "swapped staging dir must never be published"
    );
}
