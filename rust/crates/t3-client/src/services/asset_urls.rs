//! Port of apps/web/src/assets/assetUrls.ts `useAssetUrlState`: a signed URL for one asset of
//! one environment, minted through `assets.createUrl` and shared by every reader of the same
//! resource (`ClientRuntime::query`, with the web's asset policy).
//!
//! A file-backed resource on a connection that cannot read host files never mints: it answers
//! the client's `blocked_asset_url` state, as the web does before creating its atom.
use super::assets::{ASSET_URL_POLICY, AssetUrlState, asset_url_state, blocked_asset_url};
use crate::{
    ClientError,
    composition::{ClientRuntime, QueryLease},
    platform::Platform,
    rpc::RpcEndpoint,
    thread_views::embedded_content::{LoadedHtmlRender, MIN_URL_LIFE_MS},
    types::EnvironmentId,
};
use futures::{StreamExt, stream::LocalBoxStream};
use t3_contracts::{
    assets::{AssetCreateUrlInput, AssetCreateUrlResult, AssetResource, GUEST_ASSET_QUERY},
    auth::AuthEnvironmentScope,
    rpc::WsAssetsCreateUrlRpc,
    speech::SpeechNumber,
};

#[derive(Clone)]
pub struct AssetUrls<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    platform: P,
}

impl<P: Platform + Clone + 'static> AssetUrls<P> {
    pub fn new(runtime: ClientRuntime<P>, platform: P) -> Self {
        Self { runtime, platform }
    }

    /// Adopt a signed document URL once. Re-mint a near-expiry cached grant at most once.
    pub async fn first_document(
        &self,
        environment: EnvironmentId,
        resource: AssetResource,
    ) -> Result<LoadedHtmlRender, ClientError> {
        let mut states = self.watch(environment.clone(), resource.clone());
        while let Some(state) = states.next().await {
            match state {
                AssetUrlState::Loading => {}
                AssetUrlState::Failure { .. } => return Err(document_unavailable()),
                AssetUrlState::Success { url, asset } => {
                    let base = self.base(&environment).ok_or(ClientError::Disconnected)?;
                    let loaded = live_document_url(&base, &url, &asset)?;
                    if loaded.expires_at - self.platform.now_epoch_ms() as f64 > MIN_URL_LIFE_MS {
                        return Ok(loaded);
                    }
                    return self.refresh_document(&environment, resource).await;
                }
            }
        }
        Err(ClientError::Disconnected)
    }

    /// An expanded document needs a fresh grant even when an inline frame still uses its old one.
    pub async fn refresh_document(
        &self,
        environment: &EnvironmentId,
        resource: AssetResource,
    ) -> Result<LoadedHtmlRender, ClientError> {
        let access = self.runtime.project_files().read_access(environment);
        if blocked_asset_url(Some(&resource), &access).is_some() {
            return Err(document_unavailable());
        }
        let client = self
            .runtime
            .client(environment)
            .ok_or(ClientError::Disconnected)?;
        let base = client.http_base_url().ok_or(ClientError::Disconnected)?;
        let endpoint = client.session().ok_or(ClientError::Disconnected)?;
        if endpoint.grants_scope(AuthEnvironmentScope::OrchestrationRead) != Some(true) {
            return Err(ClientError::PermissionDenied {
                method: "assets.createUrl".into(),
            });
        }
        let asset = endpoint
            .call::<WsAssetsCreateUrlRpc>(AssetCreateUrlInput { resource })
            .await?;
        let loaded = live_document_url(&base, &asset.relative_url.0, &asset)?;
        if loaded.expires_at <= self.platform.now_epoch_ms() as f64 {
            return Err(document_unavailable());
        }
        Ok(loaded)
    }

    fn base(&self, environment: &EnvironmentId) -> Option<String> {
        self.runtime.client(environment)?.http_base_url()
    }

    pub fn now_epoch_ms(&self) -> u64 {
        self.platform.now_epoch_ms()
    }

    pub fn monotonic_ms(&self) -> u64 {
        self.platform.monotonic_ms()
    }

    pub async fn delay_ms(&self, duration: u64) {
        self.platform.sleep(duration).await;
    }

    /// The asset's URL state now, then on every change of the minted URL, the connection or
    /// its grants. The mint runs while the stream is held.
    pub fn watch(
        &self,
        environment: EnvironmentId,
        resource: AssetResource,
    ) -> LocalBoxStream<'static, AssetUrlState> {
        struct Watch<P: Platform + Clone + 'static> {
            service: AssetUrls<P>,
            environment: EnvironmentId,
            resource: AssetResource,
            lease: Option<QueryLease<AssetCreateUrlResult>>,
            changes: LocalBoxStream<'static, ()>,
            last: Option<AssetUrlState>,
        }
        let changes = self.runtime.project_files().changes(&environment);
        let watch = Watch {
            service: self.clone(),
            environment,
            resource,
            lease: None,
            changes,
            last: None,
        };
        futures::stream::unfold(watch, |mut watch| async move {
            loop {
                let state = watch.service.read(
                    &watch.environment,
                    &watch.resource,
                    &mut watch.lease,
                    &mut watch.changes,
                );
                if watch.last.as_ref() != Some(&state) {
                    watch.last = Some(state.clone());
                    return Some((state, watch));
                }
                watch.changes.next().await?;
            }
        })
        .boxed_local()
    }

    /// Reads the current state, starting the mint (and merging its changes into `changes`) the
    /// first time the resource is readable.
    fn read(
        &self,
        environment: &EnvironmentId,
        resource: &AssetResource,
        lease: &mut Option<QueryLease<AssetCreateUrlResult>>,
        changes: &mut LocalBoxStream<'static, ()>,
    ) -> AssetUrlState {
        let access = self.runtime.project_files().read_access(environment);
        if let Some(blocked) = blocked_asset_url(Some(resource), &access) {
            return blocked;
        }
        if self
            .runtime
            .client(environment)
            .and_then(|client| client.session())
            .and_then(|endpoint| endpoint.grants_scope(AuthEnvironmentScope::OrchestrationRead))
            == Some(false)
        {
            return AssetUrlState::Failure {
                missing_file_access: false,
            };
        }
        let lease = lease.get_or_insert_with(|| {
            let lease = self.runtime.query::<WsAssetsCreateUrlRpc>(
                environment,
                AssetCreateUrlInput {
                    resource: resource.clone(),
                },
                ASSET_URL_POLICY,
            );
            let minted = lease
                .resource()
                .observe(self.platform.monotonic_ms())
                .map(|_| ());
            let previous = std::mem::replace(changes, futures::stream::pending().boxed_local());
            *changes = futures::stream::select(previous, minted).boxed_local();
            lease
        });
        let base = self.base(environment);
        let state = lease.resource().snapshot();
        asset_url_state(&state, base.as_deref())
    }
}

fn document_unavailable() -> ClientError {
    ClientError::InvalidPayload("The signed document is unavailable.".into())
}

fn live_document_url(
    base: &str,
    target: &str,
    asset: &AssetCreateUrlResult,
) -> Result<LoadedHtmlRender, ClientError> {
    let base = url::Url::parse(base).map_err(|_| document_unavailable())?;
    let url = base.join(target).map_err(|_| document_unavailable())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.origin() != base.origin()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query() != Some(GUEST_ASSET_QUERY)
        || !url
            .path()
            .strip_prefix("/api/assets/")
            .and_then(|suffix| suffix.split_once('/'))
            .is_some_and(|(token, name)| {
                !token.is_empty() && !name.is_empty() && !name.contains('/')
            })
    {
        return Err(document_unavailable());
    }
    let SpeechNumber::Finite(expires_at) = &asset.expires_at else {
        return Err(document_unavailable());
    };
    Ok(LoadedHtmlRender {
        src: url.into(),
        expires_at: expires_at.as_f64().ok_or_else(document_unavailable)?,
    })
}
