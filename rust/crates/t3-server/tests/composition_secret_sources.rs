//! Secret sources and endpoint checks as a Settings page drives them: the native client paired
//! with a started server. Fakes sit at the edge only: a fake `op` on the server's PATH and a
//! loopback OTLP receiver. One test per binary, because it reads the log lines of every task.
#![cfg(all(
    unix,
    feature = "local-services",
    feature = "host",
    feature = "workspace",
    feature = "providers"
))]
#![allow(clippy::unwrap_used, clippy::expect_used)]
mod c_support;

use c_support::pair;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};
use t3_server::{
    adapters::config::{ConfigInputs, ServerFlags},
    runtime::RunningServer,
};

struct Server {
    runtime: RunningServer,
    base: String,
    http: reqwest::Client,
    admin: String,
}

/// A server whose PATH holds a fake 1Password CLI with one readable reference.
async fn start(home: &Path) -> Server {
    use std::os::unix::fs::PermissionsExt;
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        bin.join("op"),
        "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = \"op://vault/item/field\" ] && { printf %s s3cret-value; exit 0; }; done\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(bin.join("op"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let runtime = t3_server::runtime::start(ConfigInputs {
        flags: ServerFlags {
            base_dir: Some(home.to_string_lossy().into_owned()),
            host: Some("127.0.0.1".into()),
            port: Some(0),
            ..Default::default()
        },
        env: BTreeMap::from([("PATH".to_owned(), bin.to_string_lossy().into_owned())]),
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
    .await
    .unwrap();
    let base = format!("http://{}", runtime.address);
    let http = reqwest::Client::new();
    let admin = pair(&http, &base, &runtime.pairing_credential).await;
    Server {
        runtime,
        base,
        http,
        admin,
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);
impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}
impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A loopback OTLP receiver answering `status` to every export.
async fn receiver(status: &'static str) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await;
            let response =
                format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    address
}

type NativeClient = t3_client::composition::ClientRuntime<t3_platform::NativePlatform>;

/// The native client paired with `scopes`, connected, with its configuration.
async fn native_client(
    server: &Server,
    home: &Path,
    scopes: &[&str],
) -> (NativeClient, t3_client::types::EnvironmentId) {
    let grant = server
        .http
        .post(format!("{}/api/auth/pairing-token", server.base))
        .header("cookie", &server.admin)
        .json(&json!({"scopes": scopes}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let platform = t3_platform::NativePlatform::open(t3_platform::NativeConfig::new(
        home,
        Box::new(t3_platform::EphemeralSecretStore::default()),
    ))
    .await
    .unwrap();
    let client = NativeClient::new(
        platform,
        Default::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        std::rc::Rc::new(|task| {
            tokio::task::spawn_local(task);
        }),
    );
    let environment = client
        .pair(t3_client::connection::PairingInput {
            host: Some(server.base.clone()),
            pairing_code: Some(grant["credential"].as_str().unwrap().into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let connected = client.client(&environment).expect("paired client");
    tokio::time::timeout(std::time::Duration::from_secs(30), connected.ready())
        .await
        .expect("connection startup")
        .expect("connected");
    (client, environment)
}

fn saved_settings(home: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(home.join("userdata/settings.json")).unwrap())
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn a_native_session_drives_secret_references_and_endpoint_checks() {
    use t3_client::ClientError;
    use t3_contracts::rpc::{WsServerCheckOtlpEndpointRpc, WsServerCheckSecretSourceRpc};

    // Every server and client task runs on this thread, so this sees their log lines.
    let logs = Captured::default();
    let writer = logs.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    tokio::task::LocalSet::new()
        .run_until(async {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path();
            let server = start(home).await;
            let accepting = receiver("200 OK").await;
            let refusing = receiver("401 Unauthorized").await;
            let client_home = tempfile::tempdir().unwrap();
            let (client, environment) = native_client(
                &server,
                client_home.path(),
                &["orchestration:read", "settings:write", "providers:manage"],
            )
            .await;

            let config = client.settings().environments()[0]
                .config
                .clone()
                .expect("configuration");
            assert_eq!(config.secret_provider_settings, Some(true));
            assert_eq!(config.secret_references, Some(true));
            assert_eq!(
                config.environment.capabilities.secret_source_check,
                Some(true)
            );
            assert_eq!(
                config.environment.capabilities.otlp_endpoint_check,
                Some(true)
            );
            let descriptor = server
                .http
                .get(format!("{}/.well-known/t3/environment", server.base))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(descriptor["capabilities"]["secretSourceCheck"], true);
            assert_eq!(descriptor["capabilities"]["otlpEndpointCheck"], true);

            let bound = client.settings_sessions().bind(&environment).unwrap();
            bound
                .update_settings(json!({"secretProviders": {"vault": {
                    "kind": "one_password", "label": "Team vault", "config": {"account": "acct"}
                }}}))
                .await
                .unwrap();

            let check = async |reference: &str| {
                let input = serde_json::from_value(
                    json!({"source": {"provider": "vault", "reference": reference}}),
                )
                .unwrap();
                let result = bound
                    .send::<WsServerCheckSecretSourceRpc>(input)
                    .await
                    .unwrap();
                serde_json::to_value(result).unwrap()
            };
            let resolved = check("op://vault/item/field").await;
            assert_eq!(resolved, json!({"_tag": "Resolved"}));
            let missing = check("op://vault/item/missing").await;
            assert_eq!(missing["_tag"], "Failed");
            assert!(!missing.to_string().contains("s3cret-value"), "{missing}");

            // A Source Control token saved as a reference stays a reference on disk.
            let reference = json!({"provider": "vault", "reference": "op://vault/item/field"});
            bound
                .update_settings(json!({"sourceControlHosts": {"github": {
                    "tokens": {"github.com": reference}
                }}}))
                .await
                .unwrap();
            let saved = saved_settings(home);
            assert_eq!(
                saved["sourceControlHosts"]["github"]["tokens"]["github.com"],
                reference
            );
            assert!(!saved.to_string().contains("s3cret-value"), "{saved}");

            let probe = async |address: std::net::SocketAddr| {
                let input = serde_json::from_value(json!({
                    "signal": "traces",
                    "url": format!("http://user:endpoint-password@{address}/v1/traces")
                }))
                .unwrap();
                let result = bound
                    .send::<WsServerCheckOtlpEndpointRpc>(input)
                    .await
                    .unwrap();
                serde_json::to_value(result).unwrap()
            };
            let accepted = probe(accepting).await;
            assert_eq!(accepted["_tag"], "Accepted", "{accepted}");
            let rejected = probe(refusing).await;
            assert_eq!(rejected, json!({"_tag": "Rejected", "status": 401}));
            let url = format!("http://{accepting}/v1/traces");
            bound
                .update_settings(json!({"observability": {"otlpTracesUrl": url}}))
                .await
                .unwrap();
            assert_eq!(saved_settings(home)["observability"]["otlpTracesUrl"], url);

            // Removing the provider also unsets the reference that read from it.
            bound
                .update_settings(json!({"secretProviders": {"vault": null}}))
                .await
                .unwrap();
            let saved = saved_settings(home);
            assert!(saved["secretProviders"].get("vault").is_none(), "{saved}");
            assert!(!saved.to_string().contains("op://vault"), "{saved}");

            // A session without the grants is refused by the client before sending.
            let reader_home = tempfile::tempdir().unwrap();
            let (reader, environment) =
                native_client(&server, reader_home.path(), &["orchestration:read"]).await;
            let reading = reader.settings_sessions().bind(&environment).unwrap();
            let refused = reading
                .update_settings(json!({"observability": {"otlpTracesUrl": url}}))
                .await;
            assert!(
                matches!(refused, Err(ClientError::PermissionDenied { .. })),
                "{refused:?}"
            );
            let refused = reading
                .send::<WsServerCheckSecretSourceRpc>(
                    serde_json::from_value(json!({"source": reference})).unwrap(),
                )
                .await;
            assert!(
                matches!(refused, Err(ClientError::PermissionDenied { .. })),
                "{refused:?}"
            );
            server.runtime.shutdown().await.unwrap();
        })
        .await;

    let logs = logs.text();
    assert!(
        logs.contains("RPC methods served"),
        "the capture sees the server"
    );
    for private in ["s3cret-value", "endpoint-password"] {
        assert!(!logs.contains(private), "{private} was logged");
    }
}
