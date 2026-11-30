//! The star prompt's client-wide storage and the environment-scoped forge RPCs.
use super::ClientRuntime;
use crate::{
    persistence::decode_record,
    platform::{Platform, PlatformError, StorageArea, StorageKey, StorageWrite},
    rpc::{RpcEndpoint, SessionEndpoint},
    types::EnvironmentId,
};
use t3_contracts::{
    rpc::{WsSourceControlStarRpc, WsSourceControlStarredRpc},
    source_control::SourceControlStarredInput,
};

const REPOSITORY: &str = "pingdotgg/t3code";
const REPOSITORY_URL: &str = "https://github.com/pingdotgg/t3code";
const PROMPTS_BEFORE_ASKING: u64 = 5;
const STORAGE_NAMESPACE: &str = "t3code:github-star-prompt";

#[derive(Clone)]
pub struct StarPrompt<P: Platform + Clone + 'static>(ClientRuntime<P>);

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub fn star_prompt(&self) -> StarPrompt<P> {
        StarPrompt(self.clone())
    }
}

impl<P: Platform + Clone + 'static> StarPrompt<P> {
    pub fn platform(&self) -> &P {
        &self.0.inner.platform
    }

    /// The keys are independent so another app window counting a send cannot undo dismissal.
    pub async fn record_send(&self) -> Result<bool, PlatformError> {
        if self.dismissed().await? {
            return Ok(false);
        }
        let imported = self.read_imported::<u64>("sent").await?;
        let native = self.read_native::<u64>("sent").await?;
        let count = native.max(imported).saturating_add(1);
        self.write("sent", count.to_string().into_bytes()).await?;
        Ok(count > PROMPTS_BEFORE_ASKING)
    }

    pub async fn dismissed(&self) -> Result<bool, PlatformError> {
        if self.read_imported::<bool>("dismissed").await? {
            return Ok(true);
        }
        self.read_native("dismissed").await
    }

    async fn read_native<T: serde::de::DeserializeOwned + Default>(
        &self,
        record: &str,
    ) -> Result<T, PlatformError> {
        let Some(bytes) = self
            .platform()
            .get(StorageArea::Ordinary, storage_key(record))
            .await?
        else {
            return Ok(T::default());
        };
        serde_json::from_slice(&bytes)
            .map_err(|error| PlatformError::InvalidData(error.to_string()))
    }

    async fn read_imported<T: serde::de::DeserializeOwned + std::str::FromStr + Default>(
        &self,
        record: &str,
    ) -> Result<T, PlatformError> {
        let key = StorageKey::new(
            "preferences.web",
            None,
            format!("{STORAGE_NAMESPACE}:{record}"),
        );
        let Some(bytes) = self
            .platform()
            .get(StorageArea::Ordinary, key.clone())
            .await?
        else {
            return Ok(T::default());
        };
        let invalid = || PlatformError::InvalidData(key.record.clone());
        let entry = decode_record::<serde_json::Value>(&bytes, &key, 1).map_err(|_| invalid())?;
        match entry.payload {
            serde_json::Value::String(text) => text.parse().map_err(|_| invalid()),
            value => serde_json::from_value(value).map_err(|_| invalid()),
        }
    }

    pub async fn dismiss(&self) {
        let _ = self.write("dismissed", b"true".to_vec()).await;
    }

    async fn write(&self, record: &str, value: Vec<u8>) -> Result<(), PlatformError> {
        // Keep imported preferences intact, as settings does, and write the device record.
        self.platform()
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: storage_key(record),
                    value: Some(value),
                }],
            )
            .await
    }

    pub async fn open_repository(&self) {
        let _ = self.platform().open_url(REPOSITORY_URL.into()).await;
    }

    /// A successful read is the capability check. A peer without a forge adapter rejects it,
    /// and a failed or unavailable check suppresses the prompt for this app session.
    pub async fn check(&self, environment: &EnvironmentId) -> Option<(StarTarget, bool)> {
        let (_, session) = self.0.client(environment)?.live_store_endpoint()?;
        let starred = session
            .command::<WsSourceControlStarredRpc>(star_input())
            .await
            .ok()?;
        Some((StarTarget(session), starred))
    }
}

fn storage_key(record: &str) -> StorageKey {
    StorageKey::new(STORAGE_NAMESPACE, None, record)
}

#[derive(Clone)]
pub struct StarTarget(SessionEndpoint);

impl StarTarget {
    /// A check made on a disconnected session no longer establishes forge availability.
    pub fn is_live(&self) -> bool {
        self.0.is_active()
    }

    pub async fn star(&self) -> bool {
        self.0
            .command::<WsSourceControlStarRpc>(star_input())
            .await
            .unwrap_or(false)
    }
}

fn star_input() -> SourceControlStarredInput {
    SourceControlStarredInput {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPOSITORY.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ClientStore,
        persistence::{LegacyEntry, LegacyLocation, LegacyNamespace, import_namespace},
        platform::Storage,
        testing::FakePlatform,
    };
    use std::rc::Rc;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    async fn import(platform: &FakePlatform, values: &[(&str, &str)]) {
        let report = import_namespace(
            platform,
            &LegacyNamespace {
                source: "web".into(),
                source_version: 1,
                namespace: "localStorage".into(),
                entries: values
                    .iter()
                    .map(|(record, value)| LegacyEntry {
                        location: LegacyLocation::WebLocalStorage {
                            key: format!("{STORAGE_NAMESPACE}:{record}"),
                        },
                        bytes: value.as_bytes().to_vec(),
                    })
                    .collect(),
                resources: Default::default(),
            },
        )
        .await
        .expect("import TypeScript preferences");
        assert_eq!(report.imported, values.len());
    }

    fn prompt(platform: &FakePlatform) -> StarPrompt<FakePlatform> {
        ClientRuntime::new(
            platform.clone(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            Rc::new(drop),
        )
        .star_prompt()
    }

    #[test]
    fn a_web_dismissal_still_suppresses_the_prompt() {
        futures::executor::block_on(async {
            let platform = FakePlatform::default();
            import(&platform, &[("dismissed", "true"), ("sent", "5")]).await;
            platform
                .write(
                    StorageArea::Ordinary,
                    vec![StorageWrite {
                        key: storage_key("dismissed"),
                        value: Some(b"false".to_vec()),
                    }],
                )
                .await
                .expect("write older Rust record");
            let prompt = prompt(&platform);
            assert_eq!(prompt.dismissed().await, Ok(true));
            assert_eq!(prompt.record_send().await, Ok(false));
        });
    }

    #[test]
    fn a_rust_send_continues_the_imported_count() {
        futures::executor::block_on(async {
            let platform = FakePlatform::default();
            import(&platform, &[("dismissed", "false"), ("sent", "5")]).await;
            let prompt = prompt(&platform);
            assert_eq!(prompt.record_send().await, Ok(true));
            assert_eq!(prompt.record_send().await, Ok(true));
            assert_eq!(
                platform
                    .get(StorageArea::Ordinary, storage_key("sent"))
                    .await
                    .expect("read updated count"),
                Some(b"7".to_vec())
            );
            prompt.dismiss().await;
            assert_eq!(prompt.dismissed().await, Ok(true));
        });
    }

    #[test]
    fn unreadable_preferences_suppress_the_prompt_without_overwriting_the_record() {
        futures::executor::block_on(async {
            let platform = FakePlatform::default();
            let prompt = prompt(&platform);
            let invalid = Some(b"{".to_vec());
            platform
                .write(
                    StorageArea::Ordinary,
                    vec![StorageWrite {
                        key: storage_key("dismissed"),
                        value: invalid.clone(),
                    }],
                )
                .await
                .expect("write corrupt preference");

            assert!(prompt.record_send().await.is_err());
            assert_eq!(
                platform
                    .get(StorageArea::Ordinary, storage_key("dismissed"))
                    .await
                    .expect("read"),
                invalid
            );
            assert_eq!(
                platform
                    .get(StorageArea::Ordinary, storage_key("sent"))
                    .await
                    .expect("read"),
                None
            );
        });
    }
}
