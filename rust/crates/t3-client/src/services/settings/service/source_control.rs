//! Discovery and credential settings for the selected source control environment.
use std::collections::BTreeMap;

use futures::{FutureExt, future::LocalBoxFuture};
use serde_json::{Map, Value, json};
use t3_contracts::{
    base_schemas::{ProjectId, TrimmedNonEmptyString},
    model_selection::ModelSelection,
    provider_instance::ProviderInstanceId,
    rpc::{Empty, WsSourceControlSignInStartRpc},
    secret_reference::SecretReference,
    server::ServerProvider,
    settings::ServerSettings,
    settings_secret_value::SettingsSecretValue,
    source_control::{
        SourceControlDiscoveryResult, SourceControlProviderAuthAccounts, SourceControlProviderKind,
        SourceControlSignInInput, SourceControlSignInPrompt,
    },
    wire::trim_js,
};

use super::{SettingsSaveError, SettingsScopeView, SettingsService};
use crate::{
    platform::Platform, services::settings::sessions::BoundSettingsSession, types::EnvironmentId,
    workspace::project_ops::source_control::SourceControl,
};

const REDACTED: &str = "••••••";
/// The longest credential literal a form sends; tokens are far shorter.
const SECRET_MAX_BYTES: usize = 16 * 1024;
/// RFC 5321's longest address.
const EMAIL_MAX_CHARS: usize = 254;
/// The longest sign-in detail shown; a longer one is not a sentence for the reader.
const SIGN_IN_DETAIL_MAX_CHARS: usize = 500;

#[derive(Clone, PartialEq)]
pub enum SavedToken {
    Stored,
    Reference(SecretReference),
}

#[derive(Clone, Default, PartialEq)]
pub struct HostCredentials {
    pub tokens: BTreeMap<String, SavedToken>,
    pub hosts: BTreeMap<String, HostChoice>,
    pub signed_in: bool,
    pub sources: Vec<crate::services::settings::secret_sources::SecretSource>,
}

#[derive(Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct HostChoice {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

#[derive(Clone, PartialEq)]
pub struct HostAccounts {
    pub host: String,
    pub active: Option<String>,
    pub selectable: Vec<String>,
    pub broken: Vec<SourceControlProviderAuthAccounts>,
    pub environment_variable: Option<String>,
}

pub fn group_host_accounts(accounts: &[SourceControlProviderAuthAccounts]) -> Vec<HostAccounts> {
    let mut hosts = Vec::new();
    for entry in accounts {
        if !hosts.contains(&entry.host.0) {
            hosts.push(entry.host.0.clone());
        }
    }
    hosts
        .into_iter()
        .map(|host| {
            let entries = accounts
                .iter()
                .filter(|entry| entry.host.0 == host)
                .collect::<Vec<_>>();
            let stored = entries
                .iter()
                .copied()
                .filter(|entry| entry.environment_variable.is_none())
                .collect::<Vec<_>>();
            let valid = stored
                .iter()
                .copied()
                .filter(|entry| entry.authenticated)
                .collect::<Vec<_>>();
            HostAccounts {
                host,
                active: valid
                    .iter()
                    .find(|entry| entry.active)
                    .or_else(|| valid.first())
                    .map(|entry| entry.account.0.clone()),
                selectable: valid.iter().map(|entry| entry.account.0.clone()).collect(),
                broken: stored
                    .into_iter()
                    .filter(|entry| !entry.authenticated)
                    .cloned()
                    .collect(),
                environment_variable: entries.into_iter().find_map(|entry| {
                    entry
                        .environment_variable
                        .as_ref()
                        .map(|value| value.0.clone())
                }),
            }
        })
        .collect()
}

pub fn normalize_forge_host(host: &str) -> String {
    trim_js(host).to_lowercase()
}

pub fn token_management_url(host: &str, path: &str) -> Option<String> {
    let authority = normalize_forge_host(host);
    let origin = url::Url::parse(&format!("https://{authority}/")).ok()?;
    if origin.host_str().is_none()
        || !origin.username().is_empty()
        || origin.password().is_some()
        || origin.path() != "/"
        || origin.query().is_some()
        || origin.fragment().is_some()
        || authority.contains(['@', '/', '\\', '?', '#'])
    {
        return None;
    }
    origin.join(path).ok().map(Into::into)
}

pub fn credentials(view: &SettingsScopeView, provider: &str, app_host: &str) -> HostCredentials {
    let Some(config) = view
        .selected
        .representative
        .as_ref()
        .and_then(|environment| environment.config.as_ref())
    else {
        return HostCredentials::default();
    };
    let saved = config.settings.source_control_hosts.get(provider);
    let field = |name| {
        saved
            .and_then(|saved| saved.get(name))
            .and_then(Value::as_object)
    };
    let tokens = field("tokens")
        .into_iter()
        .flatten()
        .filter_map(|(host, value)| match value {
            Value::String(value) if !value.is_empty() => Some((host.clone(), SavedToken::Stored)),
            Value::Object(_) => serde_json::from_value::<SecretReference>(value.clone())
                .ok()
                .map(|reference| (host.clone(), SavedToken::Reference(reference))),
            _ => None,
        })
        .collect();
    HostCredentials {
        tokens,
        hosts: field("hosts")
            .into_iter()
            .flatten()
            .filter_map(|(host, value)| {
                serde_json::from_value(value.clone())
                    .ok()
                    .map(|choice| (host.clone(), choice))
            })
            .collect(),
        signed_in: field("signIns")
            .and_then(|sign_ins| sign_ins.get(app_host))
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty()),
        sources: crate::services::settings::secret_sources::secret_sources(Some(config)),
    }
}

/// A field of a host's settings form (`ProviderSettingsForm` over the definition's
/// `settings` schema, `SourceControlHostSettings`). Only Bitbucket and GitCafe have one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostSettingsField {
    pub key: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub placeholder: Option<&'static str>,
    /// `SettingsSecretValue` (a password control that also takes a secret reference), else a
    /// `TrimmedString`.
    pub secret: bool,
}

const BITBUCKET_FIELDS: &[HostSettingsField] = &[
    HostSettingsField {
        key: "accessToken",
        title: "Access token",
        description: "Scoped to one repository, project, or workspace. Create it in that item's Bitbucket settings.",
        placeholder: None,
        secret: true,
    },
    HostSettingsField {
        key: "email",
        title: "Atlassian account email",
        description: "With an API token instead of an access token.",
        placeholder: Some("you@example.com"),
        secret: false,
    },
    HostSettingsField {
        key: "apiToken",
        title: "API token",
        description: "Reaches every repository your Atlassian account can. Give it read and write access to repositories and pull requests, and read:user:bitbucket.",
        placeholder: None,
        secret: true,
    },
];

const GITCAFE_FIELDS: &[HostSettingsField] = &[HostSettingsField {
    key: "token",
    title: "Token",
    description: "A git.cafe token, used before CAFE_TOKEN and the cafe login, so GitCafe works without the CLI signed in.",
    placeholder: None,
    secret: true,
}];

/// The settings form of `provider`, in the schema's `order`; empty when it has none.
pub fn host_settings_fields(provider: &str) -> &'static [HostSettingsField] {
    match provider {
        "bitbucket" => BITBUCKET_FIELDS,
        "gitcafe" => GITCAFE_FIELDS,
        _ => &[],
    }
}

/// What a host settings field holds. A stored secret is only ever its presence.
#[derive(Clone, PartialEq)]
pub enum HostFieldValue {
    Empty,
    Stored,
    Reference(SecretReference),
    Text(String),
}

impl HostFieldValue {
    /// `value !== ""`: anything saved, including a reference.
    pub fn is_set(&self) -> bool {
        !matches!(self, Self::Empty)
    }
}

/// The saved form of `provider` on the representative environment, field by field.
pub fn host_settings(
    view: &SettingsScopeView,
    provider: &str,
) -> BTreeMap<&'static str, HostFieldValue> {
    view.selected
        .representative
        .as_ref()
        .and_then(|environment| environment.config.as_ref())
        .map_or_else(
            || host_form_values(&ServerSettings::default(), provider),
            |config| host_form_values(&config.settings, provider),
        )
}

/// The saved form of `provider` in `settings`, field by field.
pub fn host_form_values(
    settings: &ServerSettings,
    provider: &str,
) -> BTreeMap<&'static str, HostFieldValue> {
    let saved = settings.source_control_hosts.get(provider);
    host_settings_fields(provider)
        .iter()
        .map(|field| {
            let value = saved.and_then(|saved| saved.get(field.key));
            (field.key, host_field_value(field, value))
        })
        .collect()
}

fn host_field_value(field: &HostSettingsField, value: Option<&Value>) -> HostFieldValue {
    match value {
        Some(Value::String(text)) if text.is_empty() => HostFieldValue::Empty,
        Some(Value::String(_)) if field.secret => HostFieldValue::Stored,
        Some(Value::String(text)) => HostFieldValue::Text(text.clone()),
        Some(value @ Value::Object(_)) if field.secret => {
            serde_json::from_value::<SecretReference>(value.clone())
                .map_or(HostFieldValue::Empty, HostFieldValue::Reference)
        }
        _ => HostFieldValue::Empty,
    }
}

/// One field of a host settings save: a secret (a value, a reference, or `""` to clear) or text.
#[derive(Clone)]
pub enum HostFieldEdit {
    Secret(SettingsSecretValue),
    Text(String),
}

#[derive(Clone)]
pub enum ForgeCredentialEdit {
    Token {
        host: String,
        value: SettingsSecretValue,
    },
    /// Fields of the host's settings form; every key must be one of its fields.
    Fields(Vec<(String, HostFieldEdit)>),
    Account {
        host: String,
        enabled: Option<bool>,
        account: Option<Option<String>>,
    },
    SignOut {
        host: String,
    },
}

#[derive(Clone, Copy)]
pub enum SignInAction {
    Wait,
    Cancel,
}

pub type ForgeResult<T> = Result<T, ()>;

/// Why a forge sign-in did not finish. `detail` is the server's `SourceControlSignInError`
/// detail (its fixed sign-in wording, what the web shows); any other failure has none.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SignInFailure {
    pub detail: Option<String>,
}

impl SignInFailure {
    fn from_call(error: crate::rpc::RpcCallError) -> Self {
        let detail = match error {
            crate::rpc::RpcCallError::Rejected(errors) => errors.into_iter().find_map(|error| {
                serde_json::from_value::<t3_contracts::source_control::SourceControlSignInError>(
                    error,
                )
                .ok()
                .map(|error| error.detail)
                .filter(|detail| {
                    !trim_js(detail).is_empty()
                        && detail.chars().count() <= SIGN_IN_DETAIL_MAX_CHARS
                })
            }),
            _ => None,
        };
        Self { detail }
    }
}

/// A credential the server's `SettingsSecretValue` stores as meant: a literal that is not the
/// masked marker (which reads as "keep the stored secret") and fits on one line, or a reference
/// in its provider's syntax to a provider this environment reads.
fn storable_secret(
    config: &t3_contracts::server::ServerConfig,
    value: &SettingsSecretValue,
) -> bool {
    match value {
        SettingsSecretValue::Literal(literal) => {
            let literal = trim_js(literal);
            literal != REDACTED
                && literal.len() <= SECRET_MAX_BYTES
                && !literal.chars().any(char::is_control)
        }
        SettingsSecretValue::Reference(reference) => {
            crate::services::settings::secret_sources::secret_sources(Some(config))
                .iter()
                .any(|source| source.id == reference.provider)
                && crate::services::settings::secret_sources::secret_reference(
                    &reference.provider,
                    &reference.reference,
                )
                .as_ref()
                    == Some(reference)
        }
    }
}

/// A text field's value on one line; an email, when set, is one address.
fn storable_text(field: &HostSettingsField, text: &str) -> bool {
    let text = trim_js(text);
    if text.chars().any(char::is_control) {
        return false;
    }
    if field.key != "email" || text.is_empty() {
        return true;
    }
    let mut parts = text.split('@');
    let shaped = matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(local), Some(domain), None) if !local.is_empty() && !domain.is_empty()
    );
    shaped && text.chars().count() <= EMAIL_MAX_CHARS && !text.chars().any(char::is_whitespace)
}

/// Why a credential edit did not complete. No server message crosses this boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeEditFailure {
    /// The session was replaced; nothing was sent.
    SessionChanged,
    /// The write may have reached the server.
    DeliveryUnknown,
    Failed,
}

impl<P: Platform + Clone + 'static> SettingsService<P> {
    pub fn forge_settings_writable(&self, environment: &EnvironmentId) -> bool {
        self.can_write_settings(environment)
    }

    pub fn set_forge_offered(
        &self,
        environment: EnvironmentId,
        provider: SourceControlProviderKind,
        offered: bool,
    ) -> LocalBoxFuture<'static, ForgeResult<()>> {
        let settings = self.clone();
        async move {
            if !settings.forge_settings_writable(&environment) {
                return Err(());
            }
            let patch = Map::from_iter([(
                "offeredSourceControlProviders".to_owned(),
                json!({provider.0: offered}),
            )]);
            let binding = settings
                .runtime
                .bind_action(&environment, ())
                .map_err(|_| ())?;
            settings
                .save(&environment, binding, patch)
                .await
                .map(|_| ())
                .map_err(|_| ())
        }
        .boxed_local()
    }

    pub fn discover_forges(
        &self,
        environment: EnvironmentId,
    ) -> LocalBoxFuture<'static, ForgeResult<SourceControlDiscoveryResult>> {
        let session = self.session(&environment);
        async move {
            SourceControl::default()
                .discovery(&environment, &session.ok_or(())?, Empty {})
                .await
                .map_err(|_| ())
        }
        .boxed_local()
    }

    pub fn can_sign_in_to_forge(
        &self,
        environment: &EnvironmentId,
        input: &SourceControlSignInInput,
    ) -> bool {
        self.session(environment)
            .is_some_and(|session| session.available::<WsSourceControlSignInStartRpc>(input))
    }

    pub fn start_forge_sign_in(
        &self,
        environment: EnvironmentId,
        input: SourceControlSignInInput,
    ) -> LocalBoxFuture<'static, Result<SourceControlSignInPrompt, SignInFailure>> {
        let session = self.session(&environment);
        async move {
            SourceControl::default()
                .start_sign_in(
                    &environment,
                    &session.ok_or_else(SignInFailure::default)?,
                    input,
                )
                .await
                .map_err(SignInFailure::from_call)
        }
        .boxed_local()
    }

    pub fn finish_forge_sign_in(
        &self,
        environment: EnvironmentId,
        input: SourceControlSignInInput,
        action: SignInAction,
    ) -> LocalBoxFuture<'static, Result<(), SignInFailure>> {
        let session = self.session(&environment);
        async move {
            let session = session.ok_or_else(SignInFailure::default)?;
            let source = SourceControl::default();
            match action {
                SignInAction::Wait => source
                    .wait_for_sign_in(&environment, &session, input)
                    .await
                    .map(|_| ()),
                SignInAction::Cancel => source.cancel_sign_in(&environment, &session, input).await,
            }
            .map_err(SignInFailure::from_call)
        }
        .boxed_local()
    }

    /// Build the map from the current configuration inside the client. Literal siblings are
    /// represented by preservation markers, and no raw reply or error crosses this boundary.
    /// `bound` is the session the edited panel was shown on.
    pub fn edit_forge_credentials(
        &self,
        environment: EnvironmentId,
        bound: BoundSettingsSession,
        provider: SourceControlProviderKind,
        edit: ForgeCredentialEdit,
    ) -> LocalBoxFuture<'static, Result<(), ForgeEditFailure>> {
        let settings = self.clone();
        async move {
            use ForgeEditFailure::{DeliveryUnknown, Failed, SessionChanged};
            if !settings.can_write_settings(&environment) {
                return Err(Failed);
            }
            let config = settings
                .environments()
                .into_iter()
                .find(|entry| entry.environment_id == environment)
                .and_then(|entry| entry.config)
                .ok_or(Failed)?;
            let current = config.settings.source_control_hosts.get(&provider.0);
            let field = |key| {
                current
                    .and_then(|saved| saved.get(key))
                    .and_then(Value::as_object)
            };
            let patch = match edit {
                ForgeCredentialEdit::Token { host, value } => {
                    if !storable_secret(&config, &value) {
                        return Err(Failed);
                    }
                    let mut tokens = preserve_secrets(field("tokens"));
                    tokens.insert(host, serde_json::to_value(value).map_err(|_| Failed)?);
                    json!({"tokens":tokens})
                }
                ForgeCredentialEdit::Fields(fields) => {
                    let form = host_settings_fields(&provider.0);
                    let mut patch = Map::new();
                    for (key, edit) in fields {
                        // Only the definition's own fields, each with its own kind of value.
                        let field = form.iter().find(|field| field.key == key).ok_or(Failed)?;
                        let value = match (field.secret, edit) {
                            (true, HostFieldEdit::Secret(value))
                                if storable_secret(&config, &value) =>
                            {
                                serde_json::to_value(value).map_err(|_| Failed)?
                            }
                            (false, HostFieldEdit::Text(text)) if storable_text(field, &text) => {
                                json!(trim_js(&text))
                            }
                            _ => return Err(Failed),
                        };
                        patch.insert(key, value);
                    }
                    if patch.is_empty() {
                        return Err(Failed);
                    }
                    Value::Object(patch)
                }
                ForgeCredentialEdit::SignOut { host } => {
                    let mut sign_ins = preserve_secrets(field("signIns"));
                    sign_ins.insert(host, json!(""));
                    json!({"signIns":sign_ins})
                }
                ForgeCredentialEdit::Account {
                    host,
                    enabled,
                    account,
                } => {
                    let mut hosts = field("hosts").cloned().unwrap_or_default();
                    let previous = hosts
                        .get(&host)
                        .and_then(|value| serde_json::from_value::<HostChoice>(value.clone()).ok())
                        .unwrap_or(HostChoice {
                            enabled: true,
                            account: None,
                        });
                    let choice = HostChoice {
                        enabled: enabled.unwrap_or(previous.enabled),
                        account: account.unwrap_or(previous.account),
                    };
                    if choice.enabled && choice.account.is_none() {
                        hosts.remove(&host);
                    } else {
                        hosts.insert(host, serde_json::to_value(choice).map_err(|_| Failed)?);
                    }
                    json!({"hosts":hosts})
                }
            };
            let patch =
                Map::from_iter([("sourceControlHosts".to_owned(), json!({provider.0:patch}))]);
            let _permit = settings.write_lane(&environment).await;
            let session = bound.session().map_err(|_| SessionChanged)?;
            Self::send_settings_patch(&session, &patch, false)
                .await
                .map(|_| ())
                .map_err(|error| match error {
                    SettingsSaveError::SessionChanged => SessionChanged,
                    SettingsSaveError::DeliveryUnknown => DeliveryUnknown,
                    SettingsSaveError::Failed(_) => Failed,
                })
        }
        .boxed_local()
    }
}

fn preserve_secrets(values: Option<&Map<String, Value>>) -> Map<String, Value> {
    values
        .into_iter()
        .flatten()
        .filter_map(|(host, value)| match value {
            Value::String(text) if !text.is_empty() => Some((host.clone(), json!(REDACTED))),
            Value::Object(_)
                if serde_json::from_value::<SecretReference>(value.clone()).is_ok() =>
            {
                Some((host.clone(), value.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The hosts the GitHub app signs in to (`APP_SIGN_IN.hosts`).
pub const APP_SIGN_IN_HOSTS: &[&str] = &["github.com"];
/// `APP_SIGN_IN.installUrl`.
pub const APP_INSTALL_URL: &str = "https://github.com/apps/t3-code-for-github/installations/new";
/// `APP_SIGN_IN.revokeUrl`.
pub const APP_REVOKE_URL: &str = "https://github.com/settings/apps/authorizations";

/// Whether the server holds an app sign-in for `host` (`signIns[host] !== ""`).
pub fn app_signed_in(settings: &ServerSettings, provider: &str, host: &str) -> bool {
    settings
        .source_control_hosts
        .get(provider)
        .and_then(|saved| saved.get("signIns"))
        .and_then(|sign_ins| sign_ins.get(host))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

pub fn sign_in_target(provider: SourceControlProviderKind, host: &str) -> SourceControlSignInInput {
    SourceControlSignInInput {
        provider,
        host: TrimmedNonEmptyString(host.to_owned()),
    }
}

/// What the source-control writer and review-guide model rows offer
/// (`SourceControlWritingSettingsSection`), for one scope's settings and providers.
#[derive(Debug, Clone, PartialEq)]
pub struct WritingModels {
    /// The writer picker's providers: the text generation targets, generators included.
    pub writer_providers: Vec<ServerProvider>,
    /// `defaultModelSelection`: what turning the writer model on starts from.
    pub default: ModelSelection,
    /// `activeSelection`: the writer model in effect.
    pub active: ModelSelection,
    /// `canEnableDedicatedModel`.
    pub can_enable_writer: bool,
    /// The review guide picker's providers: coding agents only, never text generators.
    pub guide_providers: Vec<ServerProvider>,
    /// `reviewGuideSelection`: the review guide model in effect.
    pub guide: ModelSelection,
    /// `canEnableReviewGuideModel`.
    pub can_enable_guide: bool,
    /// Turning the review guide model on seeds it from `guide` when the writer is a text
    /// generator (it cannot investigate a checkout), else from `active`.
    pub guide_seed: ModelSelection,
}

fn text_generation_target_usable(
    settings: &ServerSettings,
    providers: &[ServerProvider],
    instance: &ProviderInstanceId,
) -> bool {
    settings.text_generators.contains_key(instance)
        || providers.iter().any(|provider| {
            &provider.instance_id == instance
                && provider.enabled
                && crate::view_logic::provider_readiness::is_provider_available(provider)
                && provider.supports_text_generation != Some(Some(false))
        })
}

/// `resolveSourceControlWriterModelSelection`.
pub fn writer_model_selection(
    settings: &ServerSettings,
    providers: &[ServerProvider],
    project: Option<&ProjectId>,
) -> ModelSelection {
    let json = serde_json::to_value(settings).unwrap_or_default();
    match &settings.source_control_writer_model_selection {
        Some(selection)
            if t3_shared::project_settings::text_generation_selection_enabled(
                &json,
                project.map(|id| id.0.as_str()),
                &selection.instance_id.0,
            ) && text_generation_target_usable(settings, providers, &selection.instance_id) =>
        {
            selection.clone()
        }
        _ => settings.text_generation_model_selection.clone(),
    }
}

/// `resolveReviewGuideModelSelection`: text generators never write review guides.
pub fn review_guide_model_selection(
    settings: &ServerSettings,
    providers: &[ServerProvider],
    project: Option<&ProjectId>,
) -> ModelSelection {
    let json = serde_json::to_value(settings).unwrap_or_default();
    match &settings.review_guide_model_selection {
        Some(selection)
            if !settings
                .text_generators
                .contains_key(&selection.instance_id)
                && t3_shared::project_settings::project_provider_instance_enabled(
                    &json,
                    project.map(|id| id.0.as_str()),
                    &selection.instance_id.0,
                )
                && text_generation_target_usable(settings, providers, &selection.instance_id) =>
        {
            selection.clone()
        }
        _ => writer_model_selection(settings, providers, project),
    }
}

/// The instances of `providers` this project can run (`entry.enabled && entry.isAvailable`).
fn runnable(
    providers: &[ServerProvider],
    settings: &ServerSettings,
    project: Option<&ProjectId>,
) -> Vec<ServerProvider> {
    let entries = crate::view_logic::shell::models::entries_for(providers, settings, project);
    providers
        .iter()
        .filter(|provider| {
            entries.iter().any(|entry| {
                entry.snapshot.instance_id == provider.instance_id
                    && entry.enabled
                    && entry.is_available
            })
        })
        .cloned()
        .collect()
}

/// The writer and review-guide model rows for `settings` (already scope-resolved), the
/// environment's `server_providers`, and its text generation `targets`.
pub fn writing_models(
    settings: &ServerSettings,
    server_providers: &[ServerProvider],
    targets: &[ServerProvider],
    project: Option<&ProjectId>,
) -> WritingModels {
    use crate::services::settings::models::text_generation_selection;
    let with_text_generation = |selection: ModelSelection| {
        let mut next = settings.clone();
        next.text_generation_model_selection = selection;
        next
    };
    let effective = runnable(targets, settings, project);
    let default = text_generation_selection(settings, &effective);
    let active = text_generation_selection(
        &with_text_generation(writer_model_selection(settings, &effective, project)),
        &effective,
    );
    let can_enable_writer = effective
        .iter()
        .any(|provider| provider.instance_id == default.instance_id);
    let guide_providers: Vec<ServerProvider> = server_providers
        .iter()
        .filter(|provider| provider.supports_text_generation != Some(Some(false)))
        .cloned()
        .collect();
    let agents = runnable(&guide_providers, settings, project);
    let guide = text_generation_selection(
        &with_text_generation(review_guide_model_selection(settings, &agents, project)),
        &agents,
    );
    let can_enable_guide = agents
        .iter()
        .any(|provider| provider.instance_id == guide.instance_id);
    let guide_seed = if settings.text_generators.contains_key(&active.instance_id) {
        guide.clone()
    } else {
        active.clone()
    };
    WritingModels {
        writer_providers: targets.to_vec(),
        default,
        active,
        can_enable_writer,
        guide_providers,
        guide,
        can_enable_guide,
        guide_seed,
    }
}

#[derive(Clone, PartialEq)]
pub struct RoutingChoice {
    pub id: EnvironmentId,
    pub label: String,
    pub permission: crate::persistence::RoutingAccess,
    pub available: bool,
}

impl<P: Platform + Clone + 'static> SettingsService<P> {
    pub fn routing_choices(&self) -> LocalBoxFuture<'static, Vec<RoutingChoice>> {
        let entries = routing_entries(
            self.runtime.environments(),
            self.primary_environment().as_ref(),
        );
        let permissions =
            crate::connection::PullRequestRoutingPermissions::new(self.platform.clone());
        async move {
            let reads = entries
                .into_iter()
                .map(|entry| routing_choice(&permissions, entry));
            futures::future::join_all(reads).await
        }
        .boxed_local()
    }

    pub fn set_routing_choice(
        &self,
        environment: EnvironmentId,
        permission: crate::persistence::RoutingAccess,
    ) -> LocalBoxFuture<'static, ForgeResult<()>> {
        let entry = routing_entries(
            self.runtime.environments(),
            self.primary_environment().as_ref(),
        )
        .into_iter()
        .find(|entry| entry.id == environment && !entry.damaged);
        let permissions =
            crate::connection::PullRequestRoutingPermissions::new(self.platform.clone());
        async move {
            let entry = route_registration(entry.ok_or(())?);
            permissions.set(&entry, permission).await.map_err(|_| ())
        }
        .boxed_local()
    }
}

fn routing_entries(
    mut entries: Vec<crate::composition::EnvironmentEntry>,
    primary: Option<&EnvironmentId>,
) -> Vec<crate::composition::EnvironmentEntry> {
    entries.retain(|entry| {
        (entry.state.desired || Some(&entry.id) == primary)
            && entry
                .state
                .last_failure
                .as_ref()
                .is_none_or(|failure| failure.kind != crate::connection::FailureKind::Unsupported)
    });
    entries.sort_by_key(|entry| Some(&entry.id) != primary);
    entries
}

async fn routing_choice(
    permissions: &crate::connection::PullRequestRoutingPermissions,
    entry: crate::composition::EnvironmentEntry,
) -> RoutingChoice {
    let damaged = entry.damaged;
    let registration = route_registration(entry);
    let (permission, available) = permissions
        .get_with_availability(&registration)
        .await
        .unwrap_or_default();
    RoutingChoice {
        id: registration.id,
        label: registration.label,
        permission,
        available: available && !damaged,
    }
}

fn route_registration(
    entry: crate::composition::EnvironmentEntry,
) -> crate::environment::EnvironmentRegistration {
    crate::environment::EnvironmentRegistration {
        id: entry.id,
        label: entry.label,
        routes: entry.routes,
        enabled: entry.state.desired,
    }
}

#[cfg(test)]
mod forge_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        composition::EnvironmentEntry,
        connection::{ConnectionFailure, ConnectionMode, ConnectionState, FailureKind, Route},
        testing::FakePlatform,
    };

    fn entry(name: &str, enabled: bool) -> EnvironmentEntry {
        EnvironmentEntry {
            id: EnvironmentId(name.into()),
            label: name.into(),
            state: ConnectionState {
                desired: enabled,
                ..ConnectionState::default()
            },
            routes: Vec::new(),
            damaged: false,
        }
    }

    #[test]
    fn routes_primary_first_then_only_enabled_supported_saved_environments() {
        let primary = entry("primary", false);
        let mut unsupported = entry("unsupported", true);
        unsupported.state.last_failure = Some(ConnectionFailure::new(
            FailureKind::Unsupported,
            "unsupported fixture",
        ));
        let entries = routing_entries(
            vec![
                entry("saved", true),
                entry("disabled", false),
                unsupported,
                primary.clone(),
            ],
            Some(&primary.id),
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.label.as_str())
                .collect::<Vec<_>>(),
            ["primary", "saved"]
        );
    }

    #[test]
    fn routing_choice_is_disabled_until_the_route_has_a_connection_key() {
        let mut saved = entry("saved", true);
        saved.routes.push(Route {
            id: "bad-endpoint".into(),
            environment: saved.id.clone(),
            mode: ConnectionMode::Remote,
            http_base: "invalid".into(),
            ws_base: "invalid".into(),
        });
        let permissions = crate::connection::PullRequestRoutingPermissions::new(std::rc::Rc::new(
            FakePlatform::default(),
        ));
        let choice = futures::executor::block_on(routing_choice(&permissions, saved));
        assert!(!choice.available);
    }
}
