#![allow(clippy::unwrap_used)]

use super::*;
use crate::services::{DomainContext, Domains};
use std::collections::BTreeMap;
use t3_provider::secrets::{OnePassword, SecretResolver};

/// `(secretProviderSettings, secretReferences, secretSourceCheck, otlpEndpointCheck,
/// secretRequestReferences)`.
async fn advertised(local: &LocalServices) -> [Option<bool>; 5] {
    let config = local.get_config().await.unwrap();
    [
        config.secret_provider_settings,
        config.secret_references,
        config.environment.capabilities.secret_source_check,
        config.environment.capabilities.otlp_endpoint_check,
        config.secret_request_references,
    ]
}

#[tokio::test]
async fn each_secret_feature_is_advertised_only_with_its_service() {
    let home = tempfile::tempdir().unwrap();
    let mut local = LocalServices::open(
        resolve(&ConfigInputs {
            flags: ServerFlags {
                base_dir: Some(home.path().to_string_lossy().into_owned()),
                ..Default::default()
            },
            env: BTreeMap::new(),
            home: home.path().into(),
            process_cwd: home.path().into(),
            bootstrap: None,
            headless: true,
            force_auto_bootstrap: Some(false),
            service_managed: false,
            cli_log_level: None,
            automatic_port: None,
            persisted_observability: Default::default(),
            static_dir: None,
        })
        .unwrap(),
        0,
        None,
    )
    .await
    .unwrap();

    let domains = Domains::default();
    let handlers = crate::handlers::registry_with(&domains).unwrap();
    local.advertise_secret_features(&domains, &handlers);
    assert_eq!(advertised(&local).await, [None; 5], "no service started");

    // An answer handler with no resolver to read references through.
    let mut handlers = crate::registry::HandlerRegistry::default();
    handlers
        .register::<t3_contracts::rpc::WsSecretsAnswerRequestRpc, _, _>(|_, _| async { Ok(()) })
        .unwrap();
    assert_eq!(handlers.disposition("secrets.answerRequest"), Some(true));
    local.advertise_secret_features(&domains, &handlers);
    assert_eq!(
        advertised(&local).await,
        [None; 5],
        "secrets.answerRequest served without a resolver"
    );

    let mut domains = Domains::default();
    domains
        .insert(Arc::new(SecretResolver::new(OnePassword::new(
            BTreeMap::new(),
        ))))
        .unwrap();
    let handlers = crate::handlers::registry_with(&domains).unwrap();
    local.advertise_secret_features(&domains, &handlers);
    assert_eq!(
        advertised(&local).await,
        [Some(true), Some(true), None, None, None],
        "a resolver without the check or answer handlers"
    );

    let mut domains = Domains::default();
    let telemetry = crate::adapters::telemetry::TelemetryAdapter::start(
        &DomainContext {
            local: &local,
            database: local.database().clone(),
            shutdown: Default::default(),
            account_home: home.path().into(),
            environment: BTreeMap::new(),
        },
        false,
    )
    .await
    .unwrap();
    domains.insert_runtime(telemetry).unwrap();
    let handlers = crate::handlers::registry_with(&domains).unwrap();
    local.advertise_secret_features(&domains, &handlers);
    assert_eq!(
        advertised(&local).await,
        [None, None, None, Some(true), None],
        "telemetry without a resolver"
    );

    assert!(domains.shutdown().await.is_empty());
    drop(domains);
    local.shutdown().await.unwrap();
}
