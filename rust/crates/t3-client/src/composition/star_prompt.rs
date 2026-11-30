//! The star prompt's client-wide storage and the environment-scoped forge RPCs.
use super::ClientRuntime;
use crate::{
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
        let count = self.read::<u64>("sent").await?.saturating_add(1);
        self.write("sent", count.to_string().into_bytes()).await?;
        Ok(count > PROMPTS_BEFORE_ASKING)
    }

    pub async fn dismissed(&self) -> Result<bool, PlatformError> {
        self.read("dismissed").await
    }

    async fn read<T: serde::de::DeserializeOwned + Default>(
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

    pub async fn dismiss(&self) {
        let _ = self.write("dismissed", b"true".to_vec()).await;
    }

    async fn write(&self, record: &str, value: Vec<u8>) -> Result<(), PlatformError> {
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
    use crate::{ClientStore, platform::Storage, testing::FakePlatform};
    use std::rc::Rc;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    #[test]
    fn unreadable_preferences_suppress_the_prompt_without_overwriting_the_record() {
        futures::executor::block_on(async {
            let platform = FakePlatform::default();
            let prompt = ClientRuntime::new(
                platform.clone(),
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                Rc::new(drop),
            )
            .star_prompt();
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
