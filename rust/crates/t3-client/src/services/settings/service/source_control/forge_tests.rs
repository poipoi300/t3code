//! Host settings forms, sign-in failures and the writer/review-guide model rules, over a
//! localhost fake environment.
#![allow(clippy::unwrap_used)]

use std::rc::Rc;

use futures::{executor::LocalPool, task::LocalSpawnExt};
use serde_json::{Value, json};
use t3_contracts::{
    orchestration_v2::OrchestrationV2CreationSource,
    secret_reference::{SecretProviderId, SecretReference},
    settings_secret_value::SettingsSecretValue,
    source_control::SourceControlProviderKind,
};

use super::*;
use crate::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        environment::{EnvironmentPlatform, FakeEnvironment},
    },
};

const UPDATE: &str = "server.updateSettings";
const WRITE: &[&str] = &["orchestration:read", "settings:write"];
const FIXTURE_SECRET: &str = "fixture-only-bitbucket-token";

struct Fixture {
    pool: LocalPool,
    server: FakeEnvironment,
    runtime: ClientRuntime<EnvironmentPlatform>,
    id: EnvironmentId,
}

impl Fixture {
    fn new(scopes: &[&str]) -> Self {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("forge", spawn.clone());
        server.set_permissions(scopes);
        for method in [
            "sourceControl.signInStart",
            "sourceControl.signInWait",
            "sourceControl.appAccess",
        ] {
            server.register(method, CallKind::Unary);
        }
        server.edit_config(|config| {
            config["settings"]["sourceControlHosts"]["bitbucket"] =
                json!({"accessToken": "••••••", "email": "me@example.test", "apiToken": ""});
            config["secretReferences"] = json!(true);
            config["settings"]["secretProviders"] = json!({
                "vault": {"kind":"one_password","label":"Personal vault","config":{"account":"my.1password.com"}}
            });
        });
        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let id = pool.run_until(runtime.pair(server.pairing())).unwrap();
        pool.run_until_stalled();
        Self {
            pool,
            server,
            runtime,
            id,
        }
    }

    fn token(&mut self, value: SettingsSecretValue) -> Result<(), ForgeEditFailure> {
        self.server.reply(
            UPDATE,
            Ok(serde_json::to_value(ServerSettings::default()).unwrap()),
        );
        let bound = self.runtime.settings_sessions().bind(&self.id).unwrap();
        let edit = self.runtime.settings().edit_forge_credentials(
            self.id.clone(),
            bound,
            SourceControlProviderKind("github".into()),
            ForgeCredentialEdit::Token {
                host: "github.com".into(),
                value,
            },
        );
        let outcome = self.pool.run_until(edit);
        self.pool.run_until_stalled();
        outcome
    }

    fn edit(
        &mut self,
        provider: &str,
        fields: Vec<(&str, HostFieldEdit)>,
    ) -> Result<(), ForgeEditFailure> {
        self.server.reply(
            UPDATE,
            Ok(serde_json::to_value(ServerSettings::default()).unwrap()),
        );
        let bound = self.runtime.settings_sessions().bind(&self.id).unwrap();
        let edit = self.runtime.settings().edit_forge_credentials(
            self.id.clone(),
            bound,
            SourceControlProviderKind(provider.into()),
            ForgeCredentialEdit::Fields(
                fields
                    .into_iter()
                    .map(|(key, edit)| (key.to_owned(), edit))
                    .collect(),
            ),
        );
        let outcome = self.pool.run_until(edit);
        self.pool.run_until_stalled();
        outcome
    }
}

fn secret(value: &str) -> HostFieldEdit {
    HostFieldEdit::Secret(SettingsSecretValue::Literal(value.into()))
}

fn reference() -> SecretReference {
    SecretReference {
        provider: SecretProviderId("vault".into()),
        reference: "op://Private/Bitbucket/token".into(),
    }
}

#[test]
fn bitbucket_and_gitcafe_forms_follow_their_schemas() {
    let bitbucket = host_settings_fields("bitbucket");
    assert_eq!(
        bitbucket
            .iter()
            .map(|field| (field.key, field.title, field.secret))
            .collect::<Vec<_>>(),
        [
            ("accessToken", "Access token", true),
            ("email", "Atlassian account email", false),
            ("apiToken", "API token", true),
        ]
    );
    assert_eq!(bitbucket[1].placeholder, Some("you@example.com"));
    assert_eq!(
        bitbucket[2].description,
        "Reaches every repository your Atlassian account can. Give it read and write access to repositories and pull requests, and read:user:bitbucket."
    );
    let gitcafe = host_settings_fields("gitcafe");
    assert_eq!(gitcafe.len(), 1);
    assert_eq!((gitcafe[0].key, gitcafe[0].secret), ("token", true));
    assert_eq!(
        gitcafe[0].description,
        "A git.cafe token, used before CAFE_TOKEN and the cafe login, so GitCafe works without the CLI signed in."
    );
    for other in [
        "github",
        "gitlab",
        "forgejo",
        "azure-devops",
        "cursor-origin",
    ] {
        assert!(host_settings_fields(other).is_empty(), "{other}");
    }
}

#[test]
fn a_saved_secret_is_only_ever_its_presence() {
    let mut settings = ServerSettings::default();
    settings.source_control_hosts.insert(
        "bitbucket".into(),
        serde_json::from_value(json!({
            "accessToken": "••••••",
            "email": "me@example.test",
            "apiToken": {"provider": "vault", "reference": "op://Private/Bitbucket/token"},
        }))
        .unwrap(),
    );
    let values = host_form_values(&settings, "bitbucket");
    assert!(values["accessToken"] == HostFieldValue::Stored);
    assert!(values["email"] == HostFieldValue::Text("me@example.test".into()));
    assert!(values["apiToken"] == HostFieldValue::Reference(reference()));
    // A plain string in a secret field never becomes text the form could show.
    settings.source_control_hosts.insert(
        "gitcafe".into(),
        serde_json::from_value(json!({"token": FIXTURE_SECRET})).unwrap(),
    );
    assert!(host_form_values(&settings, "gitcafe")["token"] == HostFieldValue::Stored);
    assert!(
        host_form_values(&ServerSettings::default(), "gitcafe")["token"] == HostFieldValue::Empty
    );
}

#[test]
fn a_host_form_save_sends_only_the_changed_fields() {
    let mut fx = Fixture::new(WRITE);
    fx.edit(
        "bitbucket",
        vec![("email", HostFieldEdit::Text("  you@example.com ".into()))],
    )
    .unwrap();
    assert_eq!(
        fx.server.calls(UPDATE),
        [json!({"patch": {"sourceControlHosts": {"bitbucket": {"email": "you@example.com"}}}})]
    );
}

#[test]
fn a_host_form_secret_is_sent_as_typed_or_as_its_reference() {
    let mut fx = Fixture::new(WRITE);
    fx.edit("bitbucket", vec![("apiToken", secret(FIXTURE_SECRET))])
        .unwrap();
    fx.edit(
        "gitcafe",
        vec![(
            "token",
            HostFieldEdit::Secret(SettingsSecretValue::Reference(reference())),
        )],
    )
    .unwrap();
    fx.edit(
        "bitbucket",
        vec![
            ("accessToken", secret("")),
            ("email", HostFieldEdit::Text(String::new())),
        ],
    )
    .unwrap();
    let calls = fx.server.calls(UPDATE);
    assert_eq!(
        calls[0]["patch"]["sourceControlHosts"],
        json!({"bitbucket": {"apiToken": FIXTURE_SECRET}})
    );
    assert_eq!(
        calls[1]["patch"]["sourceControlHosts"],
        json!({"gitcafe": {"token": {"provider": "vault", "reference": "op://Private/Bitbucket/token"}}})
    );
    assert_eq!(
        calls[2]["patch"]["sourceControlHosts"],
        json!({"bitbucket": {"accessToken": "", "email": ""}})
    );
}

#[test]
fn a_host_form_refuses_fields_its_schema_does_not_have() {
    let mut fx = Fixture::new(WRITE);
    for (provider, fields) in [
        // Another host's field, a GitHub-only map and an unknown key.
        ("bitbucket", vec![("token", secret(FIXTURE_SECRET))]),
        ("bitbucket", vec![("tokens", secret(FIXTURE_SECRET))]),
        ("gitcafe", vec![("apiToken", secret(FIXTURE_SECRET))]),
        // A secret sent as text, and text sent as a secret.
        (
            "bitbucket",
            vec![("apiToken", HostFieldEdit::Text(FIXTURE_SECRET.into()))],
        ),
        ("bitbucket", vec![("email", secret("me@example.test"))]),
        // A valid field beside an invalid one sends neither.
        (
            "bitbucket",
            vec![
                ("email", HostFieldEdit::Text("me@example.test".into())),
                ("hosts", secret("")),
            ],
        ),
        // No host form at all, and nothing to save.
        ("github", vec![("token", secret(FIXTURE_SECRET))]),
        ("bitbucket", vec![]),
    ] {
        let outcome = fx.edit(provider, fields);
        assert!(
            matches!(outcome, Err(ForgeEditFailure::Failed)),
            "{provider}"
        );
    }
    assert!(fx.server.calls(UPDATE).is_empty());
}

fn text(value: &str) -> HostFieldEdit {
    HostFieldEdit::Text(value.into())
}

fn reference_to(provider: &str, path: &str) -> HostFieldEdit {
    HostFieldEdit::Secret(SettingsSecretValue::Reference(SecretReference {
        provider: SecretProviderId(provider.into()),
        reference: path.into(),
    }))
}

/// What the server's schema would not store, or would read as something else, never leaves.
#[test]
fn a_host_form_refuses_values_its_schema_would_not_store() {
    let mut fx = Fixture::new(WRITE);
    let long_secret = "x".repeat(SECRET_MAX_BYTES + 1);
    let huge_secret = "x".repeat(1 << 20);
    let long_email = format!("{}@example.test", "a".repeat(EMAIL_MAX_CHARS));
    let cases: Vec<(&str, &str, HostFieldEdit)> = vec![
        // A reference to a provider the server doesn't have, or outside its syntax.
        (
            "unknown provider",
            "token",
            reference_to("missing-provider", "op://Private/Bitbucket/token"),
        ),
        (
            "bad slug",
            "token",
            reference_to("-vault", "op://Private/Bitbucket/token"),
        ),
        (
            "bad syntax",
            "token",
            reference_to("vault", "not-op://invalid/ref"),
        ),
        (
            "line break",
            "token",
            reference_to("vault", "op://Private/Bitbucket/token\r\nx"),
        ),
        // The masked marker reads as "keep the stored secret".
        ("marker", "token", secret(REDACTED)),
        ("padded marker", "token", secret(&format!("  {REDACTED} "))),
        // Oversized, or with a line break.
        ("long", "token", secret(&long_secret)),
        ("huge", "token", secret(&huge_secret)),
        ("crlf", "token", secret("abc\r\ndef")),
    ];
    for (case, key, edit) in cases {
        let outcome = fx.edit("gitcafe", vec![(key, edit)]);
        assert!(matches!(outcome, Err(ForgeEditFailure::Failed)), "{case}");
    }
    for (case, email) in [
        ("crlf", "me@example.test\r\nBcc: x@example.test"),
        // A control character that is not whitespace.
        ("bell", "me\u{7}@example.test"),
        ("no address", "not an email"),
        ("two @", "me@x@example.test"),
        ("no domain", "me@"),
        ("marker", REDACTED),
        ("long", long_email.as_str()),
    ] {
        let outcome = fx.edit("bitbucket", vec![("email", text(email))]);
        assert!(matches!(outcome, Err(ForgeEditFailure::Failed)), "{case}");
    }
    for (case, value) in [
        ("marker", SettingsSecretValue::Literal(REDACTED.into())),
        ("huge", SettingsSecretValue::Literal(huge_secret.clone())),
        (
            "unknown provider",
            SettingsSecretValue::Reference(SecretReference {
                provider: SecretProviderId("missing-provider".into()),
                reference: "op://Private/GitHub/token".into(),
            }),
        ),
    ] {
        assert!(
            matches!(fx.token(value), Err(ForgeEditFailure::Failed)),
            "github {case}"
        );
    }
    assert!(fx.server.calls(UPDATE).is_empty());
    // The bounds themselves still pass, and a cleared email is allowed.
    fx.edit(
        "gitcafe",
        vec![("token", secret(&"x".repeat(SECRET_MAX_BYTES)))],
    )
    .unwrap();
    fx.edit("bitbucket", vec![("email", text(""))]).unwrap();
    fx.token(SettingsSecretValue::Literal(FIXTURE_SECRET.into()))
        .unwrap();
    assert_eq!(fx.server.calls(UPDATE).len(), 3);
}

#[test]
fn a_host_form_needs_settings_write() {
    let mut fx = Fixture::new(&["orchestration:read"]);
    let outcome = fx.edit("gitcafe", vec![("token", secret(FIXTURE_SECRET))]);
    assert!(matches!(outcome, Err(ForgeEditFailure::Failed)));
    assert!(fx.server.calls(UPDATE).is_empty());
}

#[test]
fn a_host_form_save_on_a_replaced_session_sends_nothing() {
    let mut fx = Fixture::new(WRITE);
    let bound = fx.runtime.settings_sessions().bind(&fx.id).unwrap();
    fx.pool.run_until(fx.runtime.reconnect(&fx.id)).unwrap();
    fx.pool.run_until_stalled();
    let edit = fx.runtime.settings().edit_forge_credentials(
        fx.id.clone(),
        bound,
        SourceControlProviderKind("gitcafe".into()),
        ForgeCredentialEdit::Fields(vec![("token".into(), secret(FIXTURE_SECRET))]),
    );
    assert!(matches!(
        fx.pool.run_until(edit),
        Err(ForgeEditFailure::SessionChanged)
    ));
    fx.pool.run_until_stalled();
    assert!(fx.server.calls(UPDATE).is_empty());
}

#[test]
fn a_lost_host_form_reply_may_have_applied() {
    let mut fx = Fixture::new(WRITE);
    let _held = fx.server.defer_reply(UPDATE);
    let bound = fx.runtime.settings_sessions().bind(&fx.id).unwrap();
    let edit = fx.runtime.settings().edit_forge_credentials(
        fx.id.clone(),
        bound,
        SourceControlProviderKind("gitcafe".into()),
        ForgeCredentialEdit::Fields(vec![("token".into(), secret(FIXTURE_SECRET))]),
    );
    let (done, outcome) = futures::channel::oneshot::channel();
    fx.pool
        .spawner()
        .spawn_local(async move {
            done.send(edit.await).unwrap();
        })
        .unwrap();
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(UPDATE).len(), 1);
    fx.server.disconnect_sockets();
    let outcome = fx.pool.run_until(outcome).unwrap();
    assert!(matches!(outcome, Err(ForgeEditFailure::DeliveryUnknown)));
}

#[test]
fn a_sign_in_failure_carries_only_the_servers_sign_in_detail() {
    let mut fx = Fixture::new(WRITE);
    let input = sign_in_target(SourceControlProviderKind("github".into()), "github.com");
    fx.server.reply(
        "sourceControl.signInWait",
        Err(json!({
            "_tag": "SourceControlSignInError", "provider": "github", "host": "github.com",
            "reason": "expired", "detail": "The sign-in code expired. Start again.",
        })),
    );
    let wait = fx.runtime.settings().finish_forge_sign_in(
        fx.id.clone(),
        input.clone(),
        SignInAction::Wait,
    );
    assert_eq!(
        fx.pool.run_until(wait),
        Err(SignInFailure {
            detail: Some("The sign-in code expired. Start again.".into())
        })
    );
    // The method's other refusal decodes, but says nothing of its own.
    fx.server.reply(
        "sourceControl.signInStart",
        Err(json!({
            "_tag": "EnvironmentAuthorizationError", "message": FIXTURE_SECRET,
            "requiredScope": "settings:write",
        })),
    );
    let start = fx
        .runtime
        .settings()
        .start_forge_sign_in(fx.id.clone(), input.clone());
    assert_eq!(fx.pool.run_until(start), Err(SignInFailure::default()));
    // A detail too long to be a sentence for the reader falls back to the generic failure.
    fx.server.reply(
        "sourceControl.signInStart",
        Err(json!({
            "_tag": "SourceControlSignInError", "provider": "github", "host": "github.com",
            "reason": "expired", "detail": "x".repeat(SIGN_IN_DETAIL_MAX_CHARS + 1),
        })),
    );
    let start = fx
        .runtime
        .settings()
        .start_forge_sign_in(fx.id.clone(), input);
    assert_eq!(fx.pool.run_until(start), Err(SignInFailure::default()));
}

#[test]
fn the_app_access_notice_asks_only_a_server_signed_in_with_the_app() {
    let mut fx = Fixture::new(WRITE);
    let owner = |fx: &mut Fixture, provider: &str, host: Option<&str>| {
        let id = fx.id.clone();
        let runtime = fx.runtime.clone();
        let provider = provider.to_owned();
        let host = host.map(str::to_owned);
        fx.pool.run_until(async move {
            runtime
                .source_control_app_access_owner(
                    &id,
                    Some(&provider),
                    host.as_deref(),
                    "Team/project",
                )
                .await
        })
    };
    // Not signed in with the app: nothing is asked.
    assert_eq!(owner(&mut fx, "github", None), None);
    assert!(fx.server.calls("sourceControl.appAccess").is_empty());

    fx.server.edit_config(|config| {
        config["settings"]["sourceControlHosts"]["github"] =
            json!({"signIns": {"github.com": "••••••", "code.example.test": "••••••"}});
    });
    fx.pool.run_until(fx.runtime.reconnect(&fx.id)).unwrap();
    fx.pool.run_until_stalled();
    // Other providers and hosts the app cannot sign in to are never asked.
    assert_eq!(owner(&mut fx, "gitlab", None), None);
    assert_eq!(owner(&mut fx, "github", Some("code.example.test")), None);
    assert!(fx.server.calls("sourceControl.appAccess").is_empty());

    fx.server.reply(
        "sourceControl.appAccess",
        Ok(json!({"status": "not-covered"})),
    );
    assert_eq!(
        owner(&mut fx, "github", Some("GitHub.com")),
        Some("Team".into())
    );
    fx.server
        .reply("sourceControl.appAccess", Ok(json!({"status": "covered"})));
    assert_eq!(owner(&mut fx, "github", None), None);
    assert_eq!(
        fx.server.calls("sourceControl.appAccess"),
        [
            json!({"provider": "github", "host": "github.com", "repository": "Team/project"}),
            json!({"provider": "github", "host": "github.com", "repository": "Team/project"}),
        ]
    );
}

fn provider(instance: &str, driver: &str, text_generation: bool) -> ServerProvider {
    serde_json::from_value(json!({
        "instanceId": instance, "driver": driver, "displayName": instance,
        "supportsTextGeneration": text_generation, "enabled": true, "installed": true,
        "version": null, "status": "ready", "auth": {"status": "unknown"},
        "checkedAt": "1970-01-01T00:00:00.000Z",
        "models": [{"slug": "model-a", "name": "Model A", "isCustom": false, "capabilities": null}],
        "slashCommands": [], "skills": [],
    }))
    .unwrap()
}

fn selection(instance: &str) -> ModelSelection {
    serde_json::from_value(json!({"instanceId": instance, "model": "model-a"})).unwrap()
}

#[test]
fn review_guides_are_never_written_by_a_text_generator() {
    let mut settings = ServerSettings::default();
    settings.text_generators.insert(
        ProviderInstanceId("writer-api".into()),
        serde_json::from_value(json!({"kind": "anthropic", "baseUrl": "http://127.0.0.1:9"}))
            .unwrap(),
    );
    settings.text_generation_model_selection = selection("codex");
    settings.source_control_writer_model_selection = Some(selection("writer-api"));
    settings.review_guide_model_selection = Some(selection("writer-api"));
    let agents = [provider("codex", "codex", true)];
    // The writer may be the generator; the guide falls back past it.
    assert_eq!(
        writer_model_selection(&settings, &agents, None)
            .instance_id
            .0,
        "writer-api"
    );
    let guide = review_guide_model_selection(&settings, &agents, None);
    assert_eq!(
        guide.instance_id.0, "writer-api",
        "falls back to the writer"
    );
    let generator = generator_provider("writer-api");
    let models = writing_models(&settings, &agents, &[agents[0].clone(), generator], None);
    assert_eq!(models.guide.instance_id.0, "codex");
    assert!(
        models
            .guide_providers
            .iter()
            .all(|provider| provider.instance_id.0 != "writer-api")
    );
    // Turning the guide model on never seeds it from the generator.
    assert_eq!(models.guide_seed.instance_id.0, "codex");

    // A generator under an agent's instance id is still a generator.
    let mut settings = ServerSettings::default();
    settings.text_generators.insert(
        ProviderInstanceId("claudeAgent".into()),
        serde_json::from_value(json!({"kind": "anthropic", "baseUrl": "http://127.0.0.1:9"}))
            .unwrap(),
    );
    settings.text_generation_model_selection = selection("codex");
    settings.review_guide_model_selection = Some(selection("claudeAgent"));
    assert_eq!(
        review_guide_model_selection(&settings, &agents, None)
            .instance_id
            .0,
        "codex"
    );
}

fn generator_provider(instance: &str) -> ServerProvider {
    let mut snapshot = serde_json::to_value(provider(instance, "anthropic", true)).unwrap();
    snapshot["displayName"] = Value::String("Writer API".into());
    serde_json::from_value(snapshot).unwrap()
}

#[test]
fn a_disabled_writer_model_falls_back_to_text_generation() {
    let settings = ServerSettings {
        text_generation_model_selection: selection("codex"),
        source_control_writer_model_selection: Some(selection("claudeAgent")),
        ..Default::default()
    };
    let mut claude = provider("claudeAgent", "claudeAgent", true);
    claude.enabled = false;
    let providers = [provider("codex", "codex", true), claude];
    assert_eq!(
        writer_model_selection(&settings, &providers, None)
            .instance_id
            .0,
        "codex"
    );
    let models = writing_models(&settings, &providers, &providers, None);
    assert_eq!(models.active.instance_id.0, "codex");
    assert!(models.can_enable_writer);
}
