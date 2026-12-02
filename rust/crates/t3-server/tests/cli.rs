#![cfg(feature = "local-services")]
#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

fn command(root: &Path) -> Command {
    program(root, env!("CARGO_BIN_EXE_t3"))
}

fn program(root: &Path, executable: &str) -> Command {
    let mut command = Command::new(executable);
    command.env_clear().current_dir(root).kill_on_drop(true);
    for key in [
        "PATH",
        "SystemRoot",
        "COMSPEC",
        "TEMP",
        "TMP",
        "SYSTEMDRIVE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("USERPROFILE", root.join("account"))
        .env("HOME", root.join("account"));
    command.env("TOKIO_WORKER_THREADS", "2");
    command
}

async fn output(root: &Path, args: &[&str]) -> std::process::Output {
    tokio::time::timeout(Duration::from_secs(60), command(root).args(args).output())
        .await
        .expect("CLI command did not finish")
        .expect("launch t3")
}
fn stdout(output: &std::process::Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}
fn stderr(output: &std::process::Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

async fn launch(mut command: Command) -> (Child, String, String) {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut connection = None;
    let mut token = None;
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(value) = line.strip_prefix("Connection string: ") {
                connection = Some(value.to_owned());
            }
            if let Some(value) = line.strip_prefix("Token: ") {
                token = Some(value.to_owned());
            }
            if line.starts_with("App link: ") {
                return;
            }
        }
        panic!("server exited before announcing access details");
    })
    .await
    .expect("server did not announce readiness");
    // The server is still writing the QR code that follows the app link. A reader that went away
    // would make that write fail, so keep reading until the server exits.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    (child, connection.unwrap(), token.unwrap())
}

#[tokio::test]
async fn help_version_and_syntax_errors_do_not_create_state() {
    let root = TempDir::new().unwrap();
    let help = output(root.path(), &["--help"]).await;
    assert!(help.status.success(), "{}", stderr(&help));
    for name in [
        "serve",
        "pair",
        "auth",
        "environment",
        "browser",
        "project",
        "thread",
        "status",
        "service",
        "policy",
        "theme",
        "trace",
        "triage",
    ] {
        assert!(stdout(&help).contains(name), "missing {name}");
    }
    let version = output(root.path(), &["--version"]).await;
    assert!(version.status.success());
    assert!(stdout(&version).contains(env!("CARGO_PKG_VERSION")));
    assert!(output(root.path(), &["serve", "-v"]).await.status.success());
    for args in [
        vec!["serve", "--port", "65536"],
        vec!["serve", "--port", "-1"],
        vec!["serve", "--mode", "other"],
        vec!["serve", "--host"],
        vec!["pair", "--scope", "everything"],
        vec!["pair", "--ttl", "banana"],
        vec!["thread", "send"],
        vec!["not-a-command"],
        vec!["serve", "--unknown"],
    ] {
        let result = output(root.path(), &args).await;
        assert_eq!(
            result.status.code(),
            Some(1),
            "{args:?}: {}",
            stderr(&result)
        );
        assert!(result.stdout.is_empty(), "{args:?}");
        assert!(!result.stderr.is_empty());
    }
    assert!(!root.path().join("account").exists());
    let invalid_env = command(root.path())
        .env("T3CODE_PORT", "invalid")
        .args(["serve", "--port", "0"])
        .output()
        .await
        .unwrap();
    assert_eq!(invalid_env.status.code(), Some(1));
    assert!(invalid_env.stdout.is_empty());
    assert!(!root.path().join("account").exists());
}

#[tokio::test]
async fn every_unassembled_command_is_recognized_and_fails_explicitly() {
    let root = TempDir::new().unwrap();
    let cases: &[&[&str]] = &[
        &["app", "."],
        &["acp-mcp-bridge"],
        &["acp-mcp-call", "tool", "{}"],
        &[
            "auth",
            "pairing",
            "create",
            "--scope",
            "orchestration:read",
            "--ttl",
            "1h",
            "--label",
            "phone",
            "--base-url",
            "https://example.com",
            "--json",
        ],
        &["auth", "pairing", "list", "--json"],
        &["auth", "pairing", "revoke", "id"],
        &[
            "auth",
            "session",
            "issue",
            "--subject",
            "bot",
            "--label",
            "bot",
            "--ttl",
            "30d",
            "--scope",
            "access:read",
            "--token-only",
            "--json",
        ],
        &["auth", "session", "list", "--json"],
        &["auth", "session", "revoke", "id"],
        &[
            "environment",
            "link",
            "http://127.0.0.1:1",
            "--url",
            "https://example.com",
            "--pairing-code",
            "code",
            "--access",
            "full-access",
        ],
        &["environment", "list", "--json"],
        &["environment", "unlink", "id"],
        &["browser", "setup"],
        &["project", "add", ".", "--title", "Title"],
        &["project", "remove", "id", "--force"],
        &["project", "rename", "id", "Title"],
        &["thread", "list", "--project", ".", "--json"],
        &[
            "thread",
            "start",
            ".",
            "hello",
            "--title",
            "Title",
            "--provider",
            "replay",
            "--model",
            "replay",
            "--worktree",
            "main",
            "--branch",
            "test",
            "--wait",
            "--json",
        ],
        &["thread", "send", "id", "hello", "--wait", "--json"],
        &["thread", "show", "id", "--messages", "2", "--json"],
        &["up", "--connect", "--no-lan", "--yes", "--headless"],
        &["connect"],
        &["connect", "login", "--headless"],
        &["connect", "link", "--publish-only"],
        &["connect", "status", "--json"],
        &["connect", "publish", "--disable"],
        &["connect", "unlink"],
        &["connect", "logout"],
        &["service", "install", "--allow-downgrade"],
        &["service", "update", "--allow-downgrade"],
        &["service", "restart"],
        &["service", "uninstall"],
        &["service", "status"],
        &["service", "protect", "--undo", "--yes"],
        &[
            "update",
            "0.1.0",
            "--channel",
            "preview",
            "--allow-downgrade",
            "-y",
        ],
        &["install"],
        &["uninstall", "-y"],
        &["doctor", "--fix", "--dry-run"],
        &["policy", "show"],
        &["policy", "check", "policy.json"],
        &["policy", "templates", ".", "--policy", "policy.json"],
        &["theme", "set", "dark", "--id", "dark"],
        &["theme", "clear"],
        &["theme", "show"],
        &["trace", "summary", "--since", "15 minutes", "--limit", "5"],
        &["triage", "--agent", "codex", "--model", "luna"],
        &["__document-text", "file", "docx"],
        &["__speech-worker", "discover", "module"],
        &["__claude-history", "method", "session", "{}"],
        &["__ssh-helper", "pick-port", "ports", "3773", "20"],
        &["__ssh-helper", "wait-ready", "3773", "1000", "100"],
        &["__ssh-helper", "runtime-port", "runtime"],
        &["__ssh-helper", "update-remaining", "marker"],
        &["--completions", "powershell"],
        &["--completions", "pwsh"],
        &["--wizard"],
        &["thread", "list", "--no-json"],
        &[
            "environment",
            "link",
            "http://127.0.0.1:1",
            "--pairing-code",
            "code",
            "--access",
            "auto-accept-edits",
        ],
        &["serve", "--tailscale-serve"],
        &["serve", "--lan"],
        &["pair", "--tailscale"],
    ];
    for args in cases {
        let result = output(root.path(), args).await;
        assert_eq!(
            result.status.code(),
            Some(69),
            "{args:?}: {}",
            stderr(&result)
        );
        assert!(result.stdout.is_empty(), "{args:?}");
        assert!(
            stderr(&result).contains("not yet available in the Rust server"),
            "{args:?}"
        );
    }
    assert!(!root.path().join("account").exists());
}

/// `t3 serve` with a dev URL (flag or `VITE_DEV_SERVER_URL`) starts dev mode: Replay (dev), the loopback redirect to the dev URL. `t3 pair` prints the dev URL's pairing
/// link as TypeScript does, plus one on the server's own origin for the desktop and mobile apps.
#[tokio::test]
async fn serve_with_a_dev_url_starts_dev_mode_and_pairs_on_both_origins() {
    for from_env in [false, true] {
        let root = TempDir::new().unwrap();
        let home = root.path().join("server");
        let home_text = home.to_str().unwrap();
        let dev = "http://127.0.0.1:5733";
        let mut cmd = command(root.path());
        cmd.args([
            "serve",
            "--home-dir",
            home_text,
            "--host",
            "127.0.0.1",
            "--port",
            "0",
        ]);
        if from_env {
            cmd.env("VITE_DEV_SERVER_URL", dev);
        } else {
            cmd.args(["--dev-url", dev]);
        }
        let (mut child, origin, startup) = launch(cmd).await;
        assert!(
            !origin.contains("5733"),
            "serve announces the server origin: {origin}"
        );
        // An explicit home keeps `userdata`; only an implicit one moves dev state to `dev`.
        let runtime: Value = serde_json::from_slice(
            &std::fs::read(home.join("userdata/server-runtime.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(runtime["devUrl"], format!("{dev}/"));
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let shell = http
            .get(format!("{origin}/threads/x?y=1"))
            .send()
            .await
            .unwrap();
        assert_eq!(shell.status(), 302);
        assert_eq!(shell.headers()["location"], format!("{dev}/threads/x?y=1"));
        assert_eq!(
            http.post(format!("{origin}/api/auth/browser-session"))
                .json(&json!({"credential": startup}))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let settings = std::fs::read_to_string(home.join("userdata/settings.json")).unwrap();
        assert!(settings.contains("devReplay"), "{settings}");

        let pair = output(root.path(), &["pair", "--home-dir", home_text]).await;
        assert!(pair.status.success(), "{}", stderr(&pair));
        let text = stdout(&pair);
        let token = text
            .lines()
            .find_map(|line| line.strip_prefix("Token: "))
            .unwrap();
        assert!(
            text.contains(&format!("Pairing URL: {dev}/pair#token={token}")),
            "{text}"
        );
        assert!(
            text.contains(&format!("Server pairing URL: {origin}/pair#token={token}")),
            "{text}"
        );
        assert_eq!(
            http.post(format!("{origin}/api/auth/browser-session"))
                .json(&json!({"credential": token}))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
}

#[tokio::test]
async fn ephemeral_server_and_pair_tokens_work_through_real_http() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("server");
    let home_text = home.to_str().unwrap();
    let mut cmd = command(root.path());
    cmd.args([
        "serve",
        "--home-dir",
        home_text,
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--no-browser",
        "--log-ws-events=false",
    ]);
    cmd.env("T3CODE_PORT", "1")
        .env("T3CODE_HOST", "not-a-host")
        .env("T3CODE_NO_BROWSER", "false");
    let (mut child, origin, startup) = launch(cmd).await;
    assert_ne!(origin.rsplit(':').next().unwrap(), "0");
    let runtime: Value =
        serde_json::from_slice(&std::fs::read(home.join("userdata/server-runtime.json")).unwrap())
            .unwrap();
    assert_eq!(runtime["origin"], origin);
    assert_eq!(runtime["pid"], child.id().unwrap());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut descriptor: Value = http
        .get(format!("{origin}/.well-known/t3/environment"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        http.post(format!("{origin}/api/auth/browser-session"))
            .json(&json!({"credential": startup}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let pair = command(root.path())
        .env("T3CODE_PORT", "invalid")
        .env("VITE_DEV_SERVER_URL", "invalid")
        .env("T3CODE_BOOTSTRAP_FD", "invalid")
        .args([
            "pair",
            "--home-dir",
            home_text,
            "--ttl",
            "15 minutes",
            "--label",
            "CLI test",
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:read",
        ])
        .output()
        .await
        .unwrap();
    assert!(pair.status.success(), "{}", stderr(&pair));
    let text = stdout(&pair);
    assert!(text.starts_with("Pairing with "));
    assert!(text.contains("█"));
    let token = text
        .lines()
        .find_map(|line| line.strip_prefix("Token: "))
        .unwrap();
    assert!(text.contains(&format!("Pairing URL: {origin}/pair#token={token}")));
    let path = home.join("userdata/statev2.sqlite");
    let db =
        tokio::task::spawn_blocking(move || t3_server::adapters::persistence::Database::open(path))
            .await
            .unwrap()
            .unwrap();
    let credential = token.to_owned();
    let (created, expires, label, scopes): (String, String, String, String) = db.reader(move |connection| {
        Ok(connection.query_row("SELECT created_at,expires_at,label,scopes FROM auth_pairing_links WHERE credential=?1", [credential], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?)
    }).await.unwrap();
    db.close().await.unwrap();
    let millis = |raw| t3_auth::clock::epoch(&t3_contracts::wire::WireDateTime(raw)).unwrap();
    assert_eq!(millis(expires.clone()) - millis(created), 900_000);
    assert!(text.contains(&format!("Expires: {expires}")));
    assert_eq!(label, "CLI test");
    assert_eq!(
        serde_json::from_str::<Value>(&scopes).unwrap(),
        json!(["orchestration:read"])
    );
    let paired = http
        .post(format!("{origin}/api/auth/browser-session"))
        .json(&json!({"credential": token}))
        .send()
        .await
        .unwrap();
    assert_eq!(paired.status(), 200);
    let body: Value = paired.json().await.unwrap();
    assert_eq!(body["permissions"], json!(["orchestration:read"]));
    assert_eq!(
        http.post(format!("{origin}/api/auth/browser-session"))
            .json(&json!({"credential": token}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let absent = output(root.path(), &["pair", "--home-dir", home_text]).await;
    assert_eq!(absent.status.code(), Some(1));
    assert!(stderr(&absent).contains("No running T3 Code server found."));
    descriptor["orchestrationProtocolVersion"] = json!(1);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let impostor = listener.local_addr().unwrap();
    let cancellation = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let app = axum::Router::new().route(
        "/.well-known/t3/environment",
        axum::routing::get(move || {
            let descriptor = descriptor.clone();
            async move { axum::Json(descriptor) }
        }),
    );
    let task = tokio::spawn(
        axum::serve(listener, app)
            .with_graceful_shutdown(cancellation.clone().cancelled_owned())
            .into_future(),
    );
    let mismatched = root.path().join("mismatched");
    std::fs::create_dir_all(mismatched.join("userdata")).unwrap();
    let mut state = runtime;
    state["pid"] = json!(std::process::id());
    state["origin"] = json!(format!("http://{impostor}"));
    state["port"] = json!(impostor.port());
    std::fs::write(
        mismatched.join("userdata/server-runtime.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    let incompatible = output(
        root.path(),
        &["pair", "--home-dir", mismatched.to_str().unwrap()],
    )
    .await;
    assert_eq!(incompatible.status.code(), Some(1));
    assert!(stderr(&incompatible).contains("speaks orchestration protocol 1"));
    assert!(!mismatched.join("userdata/statev2.sqlite").exists());
    assert!(incompatible.stdout.is_empty());
    cancellation.cancel();
    task.await.unwrap().unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let result = std::process::Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", stderr(&result));
}

#[tokio::test]
async fn explicit_home_then_worktree_then_ambient_home_precedence() {
    let root = TempDir::new().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "--initial-branch=main"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=CLI Test",
            "-c",
            "user.email=cli@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    );
    let worktree = root.path().join("worktree");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "cli-test",
            worktree.to_str().unwrap(),
        ],
    );
    let nested = worktree.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let ambient = root.path().join("ambient");
    let explicit = root.path().join("explicit");
    for (cwd, flag, expected) in [
        (repo.as_path(), None, ambient.clone()),
        (nested.as_path(), None, worktree.join(".t3")),
        (nested.as_path(), Some("--home-dir"), explicit.clone()),
        (nested.as_path(), Some("--base-dir"), explicit.clone()),
    ] {
        let mut cmd = command(root.path());
        cmd.current_dir(cwd).env("T3CODE_HOME", &ambient).args([
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
        ]);
        if let Some(flag) = flag {
            cmd.arg(flag).arg(&explicit);
        }
        let (mut child, _, _) = launch(cmd).await;
        let runtime: Value = serde_json::from_slice(
            &std::fs::read(expected.join("userdata/server-runtime.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(runtime["pid"], child.id().unwrap(), "{expected:?}");
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
    assert!(!root.path().join("account/.t3").exists());
    let mut default = command(root.path());
    default.args([
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--no-auto-bootstrap-project-from-cwd",
        "--no-no-browser",
    ]);
    let (mut child, _, _) = launch(default).await;
    assert!(
        root.path()
            .join("account/.t3/userdata/statev2.sqlite")
            .is_file()
    );
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}

#[tokio::test]
async fn status_reads_settings_without_opening_a_database() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("status");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("service.env"),
        "export T3CODE_LAN = \"true\" # local access\nT3CODE_HOST=127.0.0.1 # bind\n",
    )
    .unwrap();
    let result = output(
        root.path(),
        &["status", "--home-dir", home.to_str().unwrap(), "--json"],
    )
    .await;
    assert!(result.status.success(), "{}", stderr(&result));
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["connect"], Value::Null);
    assert_eq!(value["service"]["supported"], false);
    assert_eq!(
        value["lan"],
        json!({"enabled":true,"inheritedDefault":false,"hostOverride":"127.0.0.1"})
    );
    assert!(!home.join("userdata").exists());
    std::fs::write(
        home.join("service.env"),
        "T3CODE_LAN=true\nT3CODE_LAN=off\nT3CODE_HOST=\"first\\nsecond\" # note\n",
    )
    .unwrap();
    let multiline = output(
        root.path(),
        &["status", "--home-dir", home.to_str().unwrap(), "--json"],
    )
    .await;
    assert!(multiline.status.success(), "{}", stderr(&multiline));
    let value: Value = serde_json::from_slice(&multiline.stdout).unwrap();
    assert_eq!(value["lan"]["enabled"], false);
    assert_eq!(value["lan"]["hostOverride"], "first\nsecond");
    std::fs::write(home.join("service.env"), "T3CODE_LAN=invalid\n").unwrap();
    let invalid = output(
        root.path(),
        &["status", "--home-dir", home.to_str().unwrap(), "--json"],
    )
    .await;
    assert_eq!(invalid.status.code(), Some(1));
    assert!(invalid.stdout.is_empty());
}

#[cfg(any(unix, all(windows, target_env = "msvc")))]
#[tokio::test]
async fn desktop_bootstrap_closed_and_malformed_descriptors() {
    let root = TempDir::new().unwrap();
    let ordinary = output(root.path(), &["status"]).await;
    let closed = output(root.path(), &["--bootstrap-fd", "999999", "status"]).await;
    assert_eq!(closed.status.code(), ordinary.status.code());
    assert_eq!(stdout(&closed), stdout(&ordinary));
    let input = root.path().join("malformed");
    std::fs::write(&input, b"{\"private-fixture\":\"malformed\"}\n").unwrap();
    let result = command(root.path())
        .args(["--bootstrap-fd", "0", "status"])
        .stdin(std::fs::File::open(input).unwrap())
        .output()
        .await
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(
        stderr(&result).contains("Failed to decode bootstrap envelope from file descriptor 0.")
    );
    assert!(!stderr(&result).contains("private-fixture"));
}

#[cfg(unix)]
#[tokio::test]
async fn desktop_bootstrap_socket_starts_server_and_authenticates_without_eof() {
    use std::{
        io::Write,
        os::{fd::OwnedFd, unix::net::UnixStream},
    };
    let root = TempDir::new().unwrap();
    let home = root.path().join("desktop");
    let (mut parent, inherited) = UnixStream::pair().unwrap();
    let mut cmd = program(root.path(), "/bin/sh");
    cmd.args([
        "-c",
        r#"exec 3<&0; exec 0</dev/null; exec "$@""#,
        "launcher",
        env!("CARGO_BIN_EXE_t3"),
        "--bootstrap-fd",
        "3",
        "serve",
        "--port",
        "0",
    ])
    .stdin(Stdio::from(OwnedFd::from(inherited)));
    let secret = "desktop-private-fixture";
    writeln!(
        parent,
        "{}",
        json!({"mode":"desktop","noBrowser":true,"port":3773,"host":"127.0.0.1",
        "desktopBootstrapToken":"superseded-fixture","desktopBootstrapSecret":secret,"t3Home":home,
        "tailscaleServeEnabled":false,"tailscaleServePort":443})
    )
    .unwrap();
    let (mut child, origin, announced) = launch(cmd).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    assert!(home.join("userdata/server-runtime.json").is_file());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let token = t3_auth::pairing::current_desktop_token(secret, now).unwrap();
    let exchange = |value: &str| {
        client
            .post(format!("{origin}/api/auth/browser-session"))
            .json(&json!({"credential":value}))
            .send()
    };
    assert!(exchange(&token).await.unwrap().status().is_success());
    assert!(
        !exchange("superseded-fixture")
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert_ne!(announced, token);
    assert_ne!(announced, secret);
    assert_ne!(announced, "superseded-fixture");
    child.kill().await.unwrap();
}

/// `t3 serve | head -n 5`, or a supervisor that stops reading: the reader of the server's stdout
/// is gone. The TypeScript server drops what it cannot write to stdout and keeps serving
/// (`apps/server/src/bin.ts`), so this one must not stop either.
#[cfg(unix)]
#[tokio::test]
async fn a_server_whose_stdout_reader_went_away_keeps_serving() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("server");
    let mut cmd = command(root.path());
    cmd.args([
        "serve",
        "--home-dir",
        home.to_str().unwrap(),
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--no-browser",
        "--log-ws-events=false",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    // The reader is gone before the server has anything to write: every write to stdout fails.
    drop(child.stdout.take());
    let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut seen = Vec::new();
    // The server says so when it cannot write its access details. A server that stopped instead
    // closes its stderr without that line.
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(line) = log.next_line().await.unwrap() {
            let announced = line.contains("could not be written to stdout");
            seen.push(line);
            if announced {
                return;
            }
        }
        panic!(
            "the server stopped when stdout was closed:\n{}",
            seen.join("\n")
        );
    })
    .await
    .expect("server did not reach its access details");
    assert!(
        child.try_wait().unwrap().is_none(),
        "the server exited after a failed write to stdout"
    );
    let runtime: Value =
        serde_json::from_slice(&std::fs::read(home.join("userdata/server-runtime.json")).unwrap())
            .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let origin = runtime["origin"].as_str().unwrap();
    let environment = http
        .get(format!("{origin}/.well-known/t3/environment"))
        .send()
        .await
        .unwrap();
    assert!(environment.status().is_success());
    // The access details are only for the reader that left: the log must not carry them.
    assert!(
        !seen.iter().any(|line| line.contains("Token: ")),
        "{seen:?}"
    );
    child.kill().await.unwrap();
}

/// Runs `t3 <args>` after the reader of its stdout, its stderr or both has gone away, as in
/// `t3 pair | head -n 1`: every write to that stream fails with a broken pipe. The reader is
/// closed before the process has anything to say.
#[cfg(unix)]
async fn run_without_reader(
    root: &Path,
    args: &[&str],
    stdout_closed: bool,
    stderr_closed: bool,
) -> std::process::ExitStatus {
    let mut cmd = command(root);
    cmd.args(args)
        .stdout(if stdout_closed {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(if stderr_closed {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = cmd.spawn().unwrap();
    drop(child.stdout.take());
    drop(child.stderr.take());
    tokio::time::timeout(Duration::from_secs(60), child.wait())
        .await
        .expect("CLI command did not finish")
        .unwrap()
}

/// The TypeScript CLI drops what it cannot write to stdout (`apps/server/src/bin.ts`), so
/// `t3 pair | head -n 1` and `t3 --help | head -n 1` end like any other run, with no panic.
#[cfg(unix)]
#[tokio::test]
async fn commands_whose_stdout_reader_went_away_still_succeed() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("server");
    std::fs::create_dir(root.path().join("status-home")).unwrap();
    let status_home = root.path().join("status-home");
    for args in [
        vec!["--help"],
        vec!["--version"],
        vec!["help"],
        vec!["status", "--home-dir", status_home.to_str().unwrap()],
        vec![
            "status",
            "--home-dir",
            status_home.to_str().unwrap(),
            "--json",
        ],
    ] {
        let status = run_without_reader(root.path(), &args, true, false).await;
        assert_eq!(status.code(), Some(0), "t3 {args:?}: {status:?}");
    }
    // `pair` mints its token through a running server of the same home.
    let mut serve = command(root.path());
    serve.args([
        "serve",
        "--home-dir",
        home.to_str().unwrap(),
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--no-browser",
        "--log-ws-events=false",
    ]);
    let (mut server, _, _) = launch(serve).await;
    let status = run_without_reader(
        root.path(),
        &["pair", "--home-dir", home.to_str().unwrap()],
        true,
        false,
    )
    .await;
    assert_eq!(status.code(), Some(0), "t3 pair: {status:?}");
    server.kill().await.unwrap();
}

/// A reader of stderr that went away does not change how a command ends: the error goes
/// nowhere and the exit code says what happened.
#[cfg(unix)]
#[tokio::test]
async fn commands_whose_stderr_reader_went_away_keep_their_exit_code() {
    let root = TempDir::new().unwrap();
    for (args, code) in [
        (vec!["pair", "--scope", "everything"], 1),
        (vec!["--wizard"], 69),
        (vec!["status", "--home-dir", "/nonexistent/t3-home"], 0),
    ] {
        let status = run_without_reader(root.path(), &args, false, true).await;
        assert_eq!(status.code(), Some(code), "t3 {args:?}: {status:?}");
    }
}

/// A supervisor that closes the server's stderr, or `t3 serve 2>&1 >out | head -n 1`: the
/// TypeScript server ignores stderr errors as it does stdout (`apps/server/src/bin.ts`), and the
/// log layer must not panic and stop the server before it is ready.
#[cfg(unix)]
#[tokio::test]
async fn a_server_whose_stderr_reader_went_away_keeps_serving() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("server");
    let mut cmd = command(root.path());
    cmd.args([
        "serve",
        "--home-dir",
        home.to_str().unwrap(),
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--no-browser",
        "--log-ws-events=false",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    // The reader is gone before the server logs anything: every write to stderr fails.
    drop(child.stderr.take());
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            let ready = line.starts_with("App link: ");
            seen.push(line);
            if ready {
                return;
            }
        }
        panic!(
            "the server stopped when stderr was closed ({:?}):\n{}",
            child.try_wait(),
            seen.join("\n")
        );
    })
    .await
    .expect("server did not announce readiness");
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    assert!(
        child.try_wait().unwrap().is_none(),
        "the server exited after a failed write to stderr"
    );
    let runtime: Value =
        serde_json::from_slice(&std::fs::read(home.join("userdata/server-runtime.json")).unwrap())
            .unwrap();
    let origin = runtime["origin"].as_str().unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let environment = http
        .get(format!("{origin}/.well-known/t3/environment"))
        .send()
        .await
        .unwrap();
    assert!(environment.status().is_success());
    child.kill().await.unwrap();
}

/// One row of the effect outbox, as the server left it.
#[cfg(all(unix, feature = "orchestration"))]
#[derive(Debug)]
struct EffectRow {
    id: String,
    status: String,
    attempts: i64,
    owner: Option<String>,
    completed_at: Option<String>,
}

/// `eprintln!` panics when stderr is a closed pipe. The effect worker's log lines ran on the task
/// that processes the outbox, so a server whose stderr reader went away stopped running effects
/// at the first line it wrote and kept answering requests. The server below starts with a stderr
/// nobody reads, finds an effect it cannot decode ahead of one it can, and must still run the
/// second.
#[cfg(all(unix, feature = "orchestration"))]
#[tokio::test]
async fn the_effect_worker_keeps_processing_when_stderr_has_no_reader() {
    use t3_persistence::{Database, OpenOptions, rusqlite::Connection};
    let root = TempDir::new().unwrap();
    let home = root.path().join("server");
    let database = home.join("userdata/statev2.sqlite");
    drop(Database::open_v2(&database, OpenOptions::default()).unwrap());
    {
        let seed = Connection::open(&database).unwrap();
        for (id, created, payload) in [
            (
                "a-undecodable",
                "2020-01-01T00:00:00.000Z",
                r#"{"type":"no-such-effect"}"#,
            ),
            (
                "b-cleanup",
                "2020-01-01T00:00:01.000Z",
                r#"{"type":"terminal.cleanup"}"#,
            ),
        ] {
            seed.execute(
                "INSERT INTO orchestration_v2_effect_outbox (effect_id, command_id, thread_id,
                    effect_type, payload_json, status, attempt_count, available_at, created_at,
                    updated_at) VALUES (?1, ?1, ?1, 'terminal.cleanup', ?2, 'pending', 0,
                    ?3, ?3, ?3)",
                (id, payload, created),
            )
            .unwrap();
        }
    }
    // The read end is closed before the server exists: its first write to stderr fails.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut cmd = command(root.path());
    cmd.args([
        "serve",
        "--home-dir",
        home.to_str().unwrap(),
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--no-browser",
        "--log-ws-events=false",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::from(writer));
    let mut child = cmd.spawn().unwrap();
    drop(cmd);
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.starts_with("App link: ") {
                return;
            }
        }
        panic!(
            "the server stopped before it was ready: {:?}",
            child.try_wait()
        );
    })
    .await
    .expect("server did not announce readiness");
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    // Read both rows together. The wait ends once the effect behind the undecodable one (of
    // another thread: a thread's effects run in order) has been claimed and run, whatever its
    // outcome; each row is then asserted for the evidence it should hold. The undecodable row was
    // claimed (one attempt, still `running` under the server's lease: a claim nobody can finish
    // blocks only its own thread). A row that sits `cancelled` with no attempt, or `pending`
    // untouched, shows no claim and no processing at all.
    let rows = |database: &std::path::Path| {
        Connection::open(database)
            .unwrap()
            .prepare(
                "SELECT effect_id, status, attempt_count, lease_owner, completed_at
                 FROM orchestration_v2_effect_outbox ORDER BY effect_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok(EffectRow {
                    id: row.get(0)?,
                    status: row.get(1)?,
                    attempts: row.get(2)?,
                    owner: row.get(3)?,
                    completed_at: row.get(4)?,
                })
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let settled = |rows: &[EffectRow]| {
        let [_, next] = rows else { return false };
        next.attempts >= 1 && next.status != "running"
    };
    let rows = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let current = rows(&database);
            if settled(&current) {
                return current;
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "the server exited while its effects were waiting: {current:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the effect worker stopped processing effects once stderr was closed");
    let [poison, next] = &rows[..] else {
        panic!("{rows:?}")
    };
    assert_eq!(poison.id, "a-undecodable");
    assert_eq!(poison.status, "running", "{poison:?}");
    assert_eq!(poison.attempts, 1, "{poison:?}");
    assert!(
        poison.owner.is_some(),
        "the claim names its worker: {poison:?}"
    );
    assert!(poison.completed_at.is_none(), "{poison:?}");
    assert_eq!(next.id, "b-cleanup");
    assert!(next.attempts >= 1, "the next effect was claimed: {next:?}");
    assert_ne!(next.status, "cancelled", "{next:?}");
    child.kill().await.unwrap();
}

/// The desktop reads these lines from the server's output to wait past its readiness budget
/// while a large database migrates (`packages/shared/src/databaseMigrationLog.ts`, written by
/// `Migrations.ts`). A new database runs the baseline, so the started line is followed by the
/// finished line.
#[tokio::test]
async fn serve_logs_the_migration_markers_the_desktop_waits_for() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("server");
    let mut cmd = command(root.path());
    cmd.args([
        "serve",
        "--home-dir",
        home.to_str().unwrap(),
        "--host",
        "127.0.0.1",
        "--port",
        "0",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let log = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let mut readers = Vec::new();
    let streams: [Box<dyn tokio::io::AsyncRead + Unpin + Send>; 2] = [
        Box::new(child.stdout.take().unwrap()),
        Box::new(child.stderr.take().unwrap()),
    ];
    for stream in streams {
        let log = log.clone();
        readers.push(tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut log = log.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        }));
    }
    // Ready once the pairing output is complete.
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if log.lock().unwrap().contains("App link: ") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("server did not announce readiness");
    child.kill().await.unwrap();
    for reader in readers {
        let _ = reader.await;
    }
    let log = log.lock().unwrap().clone();
    let started = log.find("Running database migrations");
    let finished = log.find("Migrations ran successfully");
    assert!(
        started.is_some() && finished.is_some() && started < finished,
        "{log}"
    );
}

/// A supervising desktop keeps the server's stdin open after the envelope. When that parent dies,
/// the pipe closes and the server must stop instead of staying behind with its port and home. A
/// parent that closes the stream after the line (Electron) must not stop it.
#[cfg(unix)]
#[tokio::test]
async fn the_server_stops_when_its_supervisor_closes_stdin_only_if_asked() {
    use tokio::io::AsyncWriteExt;
    for exit_on_close in [true, false] {
        let root = TempDir::new().unwrap();
        let home = root.path().join("desktop");
        let mut cmd = command(root.path());
        cmd.args(["--bootstrap-fd", "0", "serve", "--port", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if exit_on_close {
            cmd.env("T3CODE_DESKTOP_EXIT_ON_STDIN_CLOSE", "1");
        }
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let envelope = json!({"mode":"desktop","noBrowser":true,"port":3773,"host":"127.0.0.1",
            "desktopBootstrapToken":"fixture","t3Home":home,
            "tailscaleServeEnabled":false,"tailscaleServePort":443});
        stdin
            .write_all(format!("{envelope}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
        // Ready once the server published its runtime file; the pipe is still open.
        let runtime = home.join("userdata/server-runtime.json");
        tokio::time::timeout(Duration::from_secs(60), async {
            while !runtime.is_file() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("server did not publish its runtime file");
        drop(stdin);
        let exited = tokio::time::timeout(
            Duration::from_secs(if exit_on_close { 30 } else { 2 }),
            child.wait(),
        )
        .await;
        if exit_on_close {
            let status = exited.expect("the server outlived its supervisor").unwrap();
            assert!(status.success(), "{status:?}");
        } else {
            assert!(exited.is_err(), "closing stdin alone stopped the server");
            child.kill().await.unwrap();
        }
    }
}

#[tokio::test]
async fn service_preflight_cli_validates_protocol_and_database_without_creating_state() {
    let root = TempDir::new().unwrap();
    let db = root.path().join("statev2.sqlite");

    let ready = output(
        root.path(),
        &[
            "__service-preflight",
            "--database-path",
            db.to_str().unwrap(),
            "--launcher-protocol",
            "4",
        ],
    )
    .await;
    assert!(ready.status.success(), "{}", stderr(&ready));
    let parsed: Value = serde_json::from_str(stdout(&ready).trim()).unwrap();
    assert_eq!(
        parsed,
        json!({
            "status": "ready",
            "version": env!("CARGO_PKG_VERSION"),
            "launcherProtocol": 4,
        })
    );
    assert!(!root.path().join("account").exists());

    for bad_proto in ["1", "2", "5"] {
        let blocked = output(
            root.path(),
            &[
                "__service-preflight",
                "--database-path",
                db.to_str().unwrap(),
                "--launcher-protocol",
                bad_proto,
            ],
        )
        .await;
        assert!(blocked.status.success(), "{}", stderr(&blocked));
        let parsed: Value = serde_json::from_str(stdout(&blocked).trim()).unwrap();
        assert_eq!(parsed["status"], "blocked");
        assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
        assert!(
            parsed["reason"]
                .as_str()
                .unwrap()
                .contains("predates remote updates")
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn service_launcher_cli_supervises_serve_over_ipc_and_commits_trial_on_ready() {
    use std::os::unix::fs::PermissionsExt;

    let root = TempDir::new().unwrap();
    let home = root.path().join("service-home");
    let version = env!("CARGO_PKG_VERSION");
    let version_dir = home.join("runtime/versions").join(version);
    std::fs::create_dir_all(&version_dir).unwrap();
    std::fs::set_permissions(home.join("runtime"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(
        home.join("runtime/versions"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    std::fs::set_permissions(&version_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let installed_bin = version_dir.join("t3");
    std::fs::copy(env!("CARGO_BIN_EXE_t3"), &installed_bin).unwrap();
    std::fs::set_permissions(&installed_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        version_dir.join(".install-complete"),
        format!("{version}\n"),
    )
    .unwrap();

    // Seed a pending trial from 0.0.1 -> CARGO_PKG_VERSION so `t3 __service-launcher` backs up DB,
    // starts `t3 serve` in `trial` role, receives `prepared` over Unix IPC, commits `service-state.json`,
    // and `t3 serve` publishes `bootServiceManaged: true`!
    std::fs::create_dir_all(home.join("userdata")).unwrap();
    let db_path = home.join("userdata/statev2.sqlite");
    std::fs::write(&db_path, b"").unwrap();
    std::fs::write(
        home.join("service.env"),
        "T3CODE_LAN=false\nT3CODE_PORT=0\n",
    )
    .unwrap();
    std::fs::write(
        home.join("runtime/service-state.json"),
        serde_json::to_string_pretty(&json!({
            "protocol": 4,
            "activeVersion": "0.0.1",
            "update": {
                "id": "cli-trial-1",
                "status": "pending",
                "fromVersion": "0.0.1",
                "targetVersion": version,
                "dbPath": db_path,
            }
        }))
        .unwrap()
            + "\n",
    )
    .unwrap();

    let log_path = home.join("userdata/logs/launcher.log");
    let mut launcher = command(root.path())
        .args([
            "__service-launcher",
            "--base-dir",
            home.to_str().unwrap(),
            "--log-file",
            log_path.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let runtime_file = home.join("userdata/server-runtime.json");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !runtime_file.is_file() {
            if let Some(status) = launcher.try_wait().unwrap() {
                panic!("launcher exited early with {status:?}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("launcher child did not publish server-runtime.json");

    let runtime_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&runtime_file).unwrap()).unwrap();
    assert_eq!(runtime_json["serviceManaged"], true);
    assert_eq!(runtime_json["serverVersion"], version);

    let committed_state: Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("runtime/service-state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(committed_state["activeVersion"], version);
    assert_eq!(committed_state["update"]["status"], "committed");
    assert_eq!(committed_state["update"]["id"], "cli-trial-1");

    // Unknown/old launcher protocol in T3_SERVICE_LAUNCHER_CONTEXT over NODE_CHANNEL_FD is refused cleanly by `t3 serve`,
    // whereas legacy T3_SERVICE_LAUNCHER_SOCKET without NODE_CHANNEL_FD is ignored.
    let sock_dir = root.path().join("ignored-sock");
    std::fs::create_dir(&sock_dir).unwrap();
    std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = sock_dir.join("s");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let py_bad_proto = format!(
        r#"
import os, socket, subprocess, sys
a, b = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
os.set_inheritable(b.fileno(), True)
env = dict(os.environ)
env["NODE_CHANNEL_FD"] = str(b.fileno())
env["T3_SERVICE_LAUNCHER_CONTEXT"] = {ctx:?}
p = subprocess.run([{t3:?}, "serve", "--host", "127.0.0.1", "--port", "0"], env=env, pass_fds=(b.fileno(),), capture_output=True, text=True)
sys.stderr.write(p.stderr)
sys.exit(p.returncode)
"#,
        ctx = json!({"protocol": 2, "role": "active", "childVersion": version}).to_string(),
        t3 = env!("CARGO_BIN_EXE_t3"),
    );
    let bad_serve = program(root.path(), "python3")
        .args(["-c", &py_bad_proto])
        .output()
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    drop(listener);
    assert_eq!(bad_serve.status.code(), Some(1));
    assert!(stderr(&bad_serve).contains("Unsupported service launcher protocol"));

    // Send SIGTERM to launcher and verify clean stop + .service-stopping marker.
    if let Some(pid) = launcher.id() {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
    let exit = tokio::time::timeout(Duration::from_secs(30), launcher.wait())
        .await
        .expect("launcher did not stop on SIGTERM")
        .unwrap();
    assert!(exit.success(), "{exit:?}");
    assert!(home.join("runtime/.service-stopping").is_file());
}

#[cfg(unix)]
#[tokio::test]
async fn typescript_service_launcher_supervises_rust_serve_over_node_channel_fd() {
    use std::os::unix::fs::PermissionsExt;

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .unwrap();
    let ts_launcher = repo_root.join("apps/server/src/serviceLauncher.ts");
    assert!(
        ts_launcher.is_file(),
        "missing TypeScript serviceLauncher at {}",
        ts_launcher.display()
    );
    let node_status = std::process::Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("`node` must be available in PATH for TS serviceLauncher integration test");
    assert!(
        node_status.success(),
        "`node --version` failed with {node_status:?}"
    );

    let root = TempDir::new().unwrap();
    std::fs::create_dir_all(root.path().join("account")).unwrap();
    let home = root.path().join("ts-service-home");
    let version = env!("CARGO_PKG_VERSION");
    let version_dir = home.join("runtime/versions").join(version);
    std::fs::create_dir_all(&version_dir).unwrap();
    for dir in [
        home.join("runtime"),
        home.join("runtime/versions"),
        version_dir.clone(),
    ] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let installed_bin = version_dir.join("t3");
    std::fs::copy(env!("CARGO_BIN_EXE_t3"), &installed_bin).unwrap();
    std::fs::set_permissions(&installed_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        version_dir.join(".install-complete"),
        format!("{version}\n"),
    )
    .unwrap();

    std::fs::create_dir_all(home.join("userdata/logs")).unwrap();
    let db_path = home.join("userdata/statev2.sqlite");
    std::fs::write(&db_path, b"").unwrap();
    std::fs::write(
        home.join("service.env"),
        "T3CODE_LAN=false\nT3CODE_PORT=0\n",
    )
    .unwrap();
    std::fs::write(
        home.join("runtime/service-state.json"),
        serde_json::to_string_pretty(&json!({
            "protocol": 4,
            "activeVersion": "0.0.1",
            "update": {
                "id": "ts-parent-rust-child-1",
                "status": "pending",
                "fromVersion": "0.0.1",
                "targetVersion": version,
                "dbPath": db_path,
            }
        }))
        .unwrap()
            + "\n",
    )
    .unwrap();

    let log_path = home.join("userdata/logs/ts-launcher.log");
    let ts_launcher_url = format!("file://{}", ts_launcher.display());
    let runner = format!(
        "import {{ main }} from {:?};\nawait main({{ baseDir: {:?}, logFile: {:?} }});\n",
        ts_launcher_url,
        home.to_string_lossy(),
        log_path.to_string_lossy(),
    );
    let mut ts_proc = program(root.path(), "node")
        .args(["--input-type=module", "-e", &runner])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let runtime_file = home.join("userdata/server-runtime.json");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !runtime_file.is_file() {
            if let Some(status) = ts_proc.try_wait().unwrap() {
                let mut err_buf = String::new();
                if let Some(mut se) = ts_proc.stderr.take() {
                    use tokio::io::AsyncReadExt;
                    let _ = se.read_to_string(&mut err_buf).await;
                }
                panic!("TS launcher exited early with {status:?}: {err_buf}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("Rust t3 serve did not become ready under TS serviceLauncher");

    let runtime_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&runtime_file).unwrap()).unwrap();
    assert_eq!(runtime_json["serviceManaged"], true);
    assert_eq!(runtime_json["serverVersion"], version);

    let committed_state: Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("runtime/service-state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(committed_state["activeVersion"], version);
    assert_eq!(committed_state["update"]["status"], "committed");
    assert_eq!(committed_state["update"]["id"], "ts-parent-rust-child-1");

    if let Some(raw_pid) = ts_proc.id().and_then(|id| i32::try_from(id).ok())
        && let Some(pid) = rustix::process::Pid::from_raw(raw_pid)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    let _ = tokio::time::timeout(Duration::from_secs(15), ts_proc.wait()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn device_agent_spawner_and_commands_scrub_launcher_ipc_variables() {
    use t3_device::io::{
        Command as DeviceCommand, Commands, NativeCommands, NativeSpawner, Secret, Spawner,
    };

    let root = TempDir::new().unwrap();
    let dump_file = root.path().join("spawned-device-env.txt");
    let launcher_vars = [
        ("T3_SERVICE_LAUNCHER_SOCKET", "/tmp/launcher.sock"),
        ("T3_SERVICE_LAUNCHER_CONTEXT", "{\"protocol\":4}"),
        ("NODE_CHANNEL_FD", "9"),
        ("NODE_CHANNEL_SERIALIZATION_MODE", "json"),
    ];

    // 1. NativeCommands::run with explicit env map built like t3_device::local::device_environment:
    let mut cmd = DeviceCommand::new("/usr/bin/env", std::iter::empty::<&str>());
    for (k, v) in std::env::vars() {
        cmd.env.insert(k, Some(Secret::new(v)));
    }
    cmd.env
        .insert("DEVICE_KEEP_MARKER".into(), Some(Secret::new("present")));
    for (k, v) in launcher_vars {
        cmd.env.insert(k.into(), Some(Secret::new(v)));
    }
    let out = NativeCommands.run(cmd).await.unwrap();
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("DEVICE_KEEP_MARKER=present"));
    for (k, _) in launcher_vars {
        assert!(
            !out.stdout.lines().any(|l| l.starts_with(&format!("{k}="))),
            "NativeCommands leaked {k} through explicit env map: {}",
            out.stdout
        );
    }

    // 2. NativeSpawner::spawn (exact path LocalDeviceHost::ensure uses to start the device hub/agent):
    let mut spawn_cmd = DeviceCommand::new(
        "/bin/sh",
        ["-c".to_owned(), format!("/usr/bin/env > {:?}", dump_file)],
    );
    for (k, v) in std::env::vars() {
        spawn_cmd.env.insert(k, Some(Secret::new(v)));
    }
    spawn_cmd
        .env
        .insert("DEVICE_SPAWNER_KEEP".into(), Some(Secret::new("ok")));
    for (k, v) in launcher_vars {
        spawn_cmd.env.insert(k.into(), Some(Secret::new(v)));
    }
    let mut child = NativeSpawner.spawn(spawn_cmd).await.unwrap();
    child.exited().await.unwrap();
    let dumped = std::fs::read_to_string(&dump_file).unwrap();
    assert!(dumped.contains("DEVICE_SPAWNER_KEEP=ok"), "{dumped}");
    for (k, _) in launcher_vars {
        assert!(
            !dumped.lines().any(|l| l.starts_with(&format!("{k}="))),
            "NativeSpawner leaked {k} through explicit env map: {dumped}"
        );
    }
}
