//! The secret providers a secret field can read from: port of `useSecretSources`
//! (apps/web/src/components/settings/SecretSourceInput.tsx), `configuredSecretSources` and
//! `secretRequestSources` (packages/client-runtime/src/secretRequest.ts), and the 1Password
//! definition's reference rules (packages/secret-provider-onepassword/src/shared/definition.ts).
//!
//! A reference is only ever checked for its syntax here and sent as it is: the server reads it.

use std::collections::BTreeMap;

use t3_contracts::{
    secret_reference::{SecretProviderId, SecretReference},
    server::ServerConfig,
    settings::SecretProviderConfig,
};

/// The built-in 1Password definition's `referencePlaceholder`.
pub const REFERENCE_PLACEHOLDER: &str = "op://vault/item/field";
/// The built-in 1Password definition's `invalidReferenceMessage`.
pub const INVALID_REFERENCE: &str = "Use a 1Password reference like op://vault/item/field.";

const ONE_PASSWORD: &str = "one_password";
const MAX_REFERENCE_LENGTH: usize = 1024;

/// A configured secret provider a field can point at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretSource {
    pub id: SecretProviderId,
    pub label: String,
}

/// The account of a 1Password provider whose config this build can read (`classifySecretProvider`).
pub fn one_password_account(config: &SecretProviderConfig) -> Option<&str> {
    let account = config.config.as_ref()?.get("account")?.as_str()?;
    (config.kind == ONE_PASSWORD && valid_account(account)).then_some(account)
}

/// `OnePasswordAccount`: passed to `op --account`, so it can never start with `-`.
pub fn valid_account(account: &str) -> bool {
    account.len() <= 253
        && account
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// `configuredSecretSources`: providers this build cannot read are left out.
pub fn configured_secret_sources(
    providers: &BTreeMap<SecretProviderId, SecretProviderConfig>,
) -> Vec<SecretSource> {
    providers
        .iter()
        .filter(|(_, config)| one_password_account(config).is_some())
        .map(|(id, config)| SecretSource {
            id: id.clone(),
            label: config.label.0.clone(),
        })
        .collect()
}

/// `useSecretSources`: empty unless the environment reads references in its settings.
pub fn secret_sources(config: Option<&ServerConfig>) -> Vec<SecretSource> {
    config
        .filter(|config| config.secret_references == Some(true))
        .map(|config| configured_secret_sources(&config.settings.secret_providers))
        .unwrap_or_default()
}

/// `secretRequestSources`: empty unless the server accepts reference answers to secret requests.
pub fn secret_request_sources(config: Option<&ServerConfig>) -> Vec<SecretSource> {
    config
        .filter(|config| config.secret_request_references == Some(true))
        .map(|config| configured_secret_sources(&config.settings.secret_providers))
        .unwrap_or_default()
}

/// `SecretProviderId`: a slug of at most 64 characters.
fn valid_provider(provider: &str) -> bool {
    provider.len() <= 64
        && provider
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && provider
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

/// The 1Password definition's `isReference`. Names outside its charset must be written as item
/// ids; it keeps `{{`, `}}` and line breaks out of the `op inject` template the server builds.
pub fn is_reference(reference: &str) -> bool {
    let Some(path) = reference.strip_prefix("op://") else {
        return false;
    };
    let (path, query) = path
        .split_once('?')
        .map_or((path, None), |(path, query)| (path, Some(query)));
    let name_byte = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    let valid_name = |part: &str| {
        part.bytes().next().is_some_and(name_byte)
            && part.bytes().next_back().is_some_and(name_byte)
            && part.bytes().all(|b| name_byte(b) || b == b' ')
    };
    let valid_query = |query: &str| {
        query.split_once('=').is_some_and(|(key, value)| {
            !key.is_empty()
                && key.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
                && !value.is_empty()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        })
    };
    reference.len() <= MAX_REFERENCE_LENGTH
        && (3..=4).contains(&path.split('/').count())
        && path.split('/').all(valid_name)
        && query.is_none_or(valid_query)
}

/// `secretRequestReference`: the reference `text` names on `provider`, or `None` when it is not
/// that provider's syntax. `SecretReferencePath` trims, so surrounding whitespace is dropped.
pub fn secret_reference(provider: &SecretProviderId, text: &str) -> Option<SecretReference> {
    let reference = t3_contracts::wire::trim_js(text);
    (valid_provider(&provider.0) && is_reference(reference)).then(|| SecretReference {
        provider: provider.clone(),
        reference: reference.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(extra: serde_json::Value) -> ServerConfig {
        let mut value: serde_json::Value = serde_json::from_str(
            include_str!("../../../../../fixtures/samples/ServerConfig.jsonl")
                .lines()
                .next()
                .expect("a ServerConfig sample"),
        )
        .expect("sample json");
        value["settings"]["secretProviders"] = json!({
            "vault": {"kind": "one_password", "label": "Personal vault", "config": {"account": "my.1password.com"}},
            "bad-account": {"kind": "one_password", "label": "Bad", "config": {"account": "-o"}},
            "other": {"kind": "keychain", "label": "Keychain", "config": {}}
        });
        for (key, flag) in extra.as_object().expect("flags") {
            value[key] = flag.clone();
        }
        serde_json::from_value(value).expect("server config")
    }

    fn ids(sources: Vec<SecretSource>) -> Vec<String> {
        sources.into_iter().map(|source| source.id.0).collect()
    }

    #[test]
    fn only_readable_one_password_providers_are_offered() {
        let both = config(json!({"secretReferences": true, "secretRequestReferences": true}));
        assert_eq!(ids(secret_sources(Some(&both))), ["vault"]);
        assert_eq!(ids(secret_request_sources(Some(&both))), ["vault"]);
        assert_eq!(
            secret_sources(Some(&both))[0].label,
            "Personal vault",
            "labelled as configured"
        );
    }

    #[test]
    fn each_list_needs_its_own_server_flag() {
        let settings_only = config(json!({"secretReferences": true}));
        assert_eq!(ids(secret_sources(Some(&settings_only))), ["vault"]);
        assert!(
            secret_request_sources(Some(&settings_only)).is_empty(),
            "a server without secretRequestReferences takes no reference answers"
        );
        let requests_only = config(json!({"secretRequestReferences": true}));
        assert!(secret_sources(Some(&requests_only)).is_empty());
        assert_eq!(ids(secret_request_sources(Some(&requests_only))), ["vault"]);
        assert!(secret_sources(None).is_empty());
        assert!(secret_request_sources(None).is_empty());
    }

    #[test]
    fn references_follow_the_one_password_definition() {
        for reference in [
            "op://Private/OpenAI/credential",
            "op://Private/OpenAI/Section 1/credential",
            "op://Private/OpenAI/credential?attribute=otp",
        ] {
            assert!(is_reference(reference), "{reference}");
        }
        for reference in [
            "--help",
            "Private/OpenAI/credential",
            "op://Private/OpenAI",
            "op://Private/OpenAI/credential }} {{ op://Private/B/c",
            "op://Private/OpenAI\n/credential",
            &format!("op://Private/OpenAI/{}", "x".repeat(1024)),
        ] {
            assert!(!is_reference(reference), "{reference}");
        }
    }

    #[test]
    fn a_reference_is_trimmed_and_needs_a_valid_provider() {
        let vault = SecretProviderId("vault".into());
        assert_eq!(
            secret_reference(&vault, "  op://Private/OpenAI/credential \n"),
            Some(SecretReference {
                provider: vault.clone(),
                reference: "op://Private/OpenAI/credential".into(),
            })
        );
        assert_eq!(secret_reference(&vault, "sk-literal"), None);
        assert_eq!(
            secret_reference(
                &SecretProviderId("-flag".into()),
                "op://Private/OpenAI/credential"
            ),
            None
        );
    }
}
