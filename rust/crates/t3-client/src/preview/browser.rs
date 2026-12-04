//! Browser panel commands and subscriptions for a scoped thread.

use crate::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    services::sessions::SessionBoundAction,
    types::{Generation, ThreadKey},
    view_logic::shell::preview_state::{
        bound_configured_urls, local_server_url, thread_discovered_ports,
    },
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    base_schemas::TrimmedNonEmptyString,
    browser_profile::DEFAULT_BROWSER_PROFILE_ID,
    preview::{
        DiscoveredLocalServer, DiscoveredLocalServerList, PreviewCloseInput, PreviewEvent,
        PreviewListInput, PreviewListResult, PreviewNavStatus, PreviewOpenInput, PreviewRuntime,
        PreviewSessionSnapshot, PreviewStopLocalServerInput, PreviewTabId,
    },
    rpc::{
        Empty, WsPreviewCloseRpc, WsPreviewListRpc, WsPreviewOpenRpc, WsPreviewStopLocalServerRpc,
        WsSubscribeDiscoveredLocalServersPayload, WsSubscribeDiscoveredLocalServersRpc,
        WsSubscribePreviewEventsRpc,
    },
    settings::BrowserLinkTarget,
};

use super::{
    open::{BrowserDefaults, EntryPoint, apply_defaults, resolve_address},
    settings::{BrowserCompatibility, default_profile, profile_catalog, report_profiles},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserAccess {
    Disconnected,
    Restricted,
    Connected { serial: u64, generation: Generation },
}

/// Controls and session identity for a snapshot of a thread's discovered servers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadServerAccess {
    binding: SessionBoundAction<ThreadKey>,
    pub can_open: bool,
    pub can_stop: bool,
}

#[derive(Clone)]
pub struct BrowserPreview<P: Platform + Clone + 'static> {
    pub(super) runtime: ClientRuntime<P>,
    pub(super) thread: ThreadKey,
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub fn browser_preview(&self, thread: ThreadKey) -> BrowserPreview<P> {
        BrowserPreview {
            runtime: self.clone(),
            thread,
        }
    }
}

impl<P: Platform + Clone + 'static> BrowserPreview<P> {
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        futures::stream::select(
            self.runtime
                .store()
                .subscribe_environment(&self.thread.environment)
                .map(|_| ()),
            self.runtime.changes(),
        )
        .boxed_local()
    }

    pub fn access(&self) -> BrowserAccess {
        let Some(connection) = self.runtime.client(&self.thread.environment) else {
            return BrowserAccess::Disconnected;
        };
        let Some(endpoint) = connection.session() else {
            return BrowserAccess::Disconnected;
        };
        match endpoint.grants_scope(AuthEnvironmentScope::PreviewOperate) {
            None => BrowserAccess::Disconnected,
            Some(false) => BrowserAccess::Restricted,
            Some(true) => BrowserAccess::Connected {
                serial: connection.serial(),
                generation: connection.state().generation,
            },
        }
    }

    pub(super) fn endpoint(&self) -> Result<SessionEndpoint, ClientError> {
        let endpoint = self
            .runtime
            .client(&self.thread.environment)
            .and_then(|connection| connection.session())
            .ok_or(ClientError::Disconnected)?;
        match endpoint.grants_scope(AuthEnvironmentScope::PreviewOperate) {
            Some(true) => Ok(endpoint),
            Some(false) => Err(ClientError::PermissionDenied {
                method: "browser preview".into(),
            }),
            None => Err(ClientError::Disconnected),
        }
    }

    pub fn configured_urls(&self) -> Vec<TrimmedNonEmptyString> {
        let Some(shell) = self.runtime.store().shared_shell(&self.thread.environment) else {
            return Vec::new();
        };
        let project = shell
            .threads
            .iter()
            .chain(shell.archived_threads.iter())
            .find(|thread| thread.id == self.thread.thread)
            .and_then(|thread| shell.projects.iter().find(|p| p.id == thread.project_id));
        let urls = project
            .into_iter()
            .flat_map(|project| &project.scripts)
            .filter_map(|script| script.preview_url.as_ref().and_then(Option::as_ref))
            .map(|url| url.0.clone())
            .collect::<Vec<_>>();
        bound_configured_urls(&urls)
            .into_iter()
            .map(TrimmedNonEmptyString)
            .collect()
    }

    pub fn address(&self, raw: &str) -> Option<String> {
        resolve_address(raw, &self.runtime.settings().client_settings())
    }

    pub async fn list(&self) -> Result<PreviewListResult, ClientError> {
        self.endpoint()?
            .call::<WsPreviewListRpc>(PreviewListInput {
                thread_id: self.thread.thread.clone(),
            })
            .await
    }

    pub fn events(&self) -> LocalBoxStream<'static, Result<PreviewEvent, ClientError>> {
        let endpoint = match self.endpoint() {
            Ok(endpoint) => endpoint,
            Err(error) => return futures::stream::once(async { Err(error) }).boxed_local(),
        };
        let thread = self.thread.thread.clone();
        endpoint
            .subscribe::<WsSubscribePreviewEventsRpc>(Empty {})
            .filter(move |result| {
                let belongs = match result {
                    Ok(
                        PreviewEvent::Opened { thread_id, .. }
                        | PreviewEvent::Navigated { thread_id, .. }
                        | PreviewEvent::Resized { thread_id, .. }
                        | PreviewEvent::Failed { thread_id, .. }
                        | PreviewEvent::Closed { thread_id, .. },
                    ) => thread_id.0 == thread.0,
                    Err(_) => true,
                };
                futures::future::ready(belongs)
            })
            .boxed_local()
    }

    pub fn discovery(
        &self,
        configured: Vec<TrimmedNonEmptyString>,
    ) -> LocalBoxStream<'static, Result<Vec<DiscoveredLocalServer>, ClientError>> {
        let endpoint = match self.endpoint() {
            Ok(endpoint) => endpoint,
            Err(error) => return futures::stream::once(async { Err(error) }).boxed_local(),
        };
        endpoint
            .subscribe::<WsSubscribeDiscoveredLocalServersRpc>(
                WsSubscribeDiscoveredLocalServersPayload {
                    configured_urls: (!configured.is_empty()).then(|| Some(configured.clone())),
                },
            )
            .map(move |result| result.map(|list| discovered_servers(list, &configured)))
            .boxed_local()
    }

    pub fn thread_server_access(&self) -> Option<ThreadServerAccess> {
        let binding = self
            .runtime
            .bind_action(&self.thread.environment, self.thread.clone())
            .ok()?;
        let endpoint = binding.endpoint(&self.runtime, Some(&self.thread)).ok()?;
        Some(ThreadServerAccess {
            binding,
            can_open: endpoint.grants_scope(AuthEnvironmentScope::PreviewOperate) == Some(true),
            can_stop: self.can_stop_local_server(&endpoint),
        })
    }

    fn can_stop_local_server(&self, endpoint: &SessionEndpoint) -> bool {
        let scope =
            t3_contracts::client_rpc_permissions::ClientGuardedRpcTag::PreviewStopLocalServer
                .scope();
        endpoint.grants_scope(scope) == Some(true)
            && crate::workspace::git_panel::details::environment_config(
                self.runtime.store(),
                &self.thread.environment,
            )
            .is_some_and(|config| config.environment.capabilities.local_server_stop == Some(true))
    }

    pub fn thread_servers(
        &self,
        access: &ThreadServerAccess,
    ) -> LocalBoxStream<'static, Result<Vec<DiscoveredLocalServer>, ClientError>> {
        let endpoint = match access.binding.endpoint(&self.runtime, Some(&self.thread)) {
            Ok(endpoint) => endpoint,
            Err(error) => return futures::stream::once(async { Err(error) }).boxed_local(),
        };
        let thread = self.thread.thread.clone();
        endpoint
            .subscribe::<WsSubscribeDiscoveredLocalServersRpc>(
                WsSubscribeDiscoveredLocalServersPayload {
                    configured_urls: None,
                },
            )
            .map(move |result| {
                result.map(|list| {
                    thread_discovered_ports(&list.servers, Some(&thread))
                        .into_iter()
                        .cloned()
                        .collect()
                })
            })
            .boxed_local()
    }

    /// Where a discovered server opens outside the app: its address on this machine, or on
    /// the host of a direct private route. `None` for anything but a local web server's
    /// address, and when this client has no direct route to the environment.
    pub fn discovered_external_url(&self, raw: &str) -> Option<String> {
        let url = local_server_url(raw)?;
        let route = self
            .runtime
            .client(&self.thread.environment)
            .and_then(|client| client.active_route_id())
            .and_then(|id| {
                self.runtime
                    .environments()
                    .into_iter()
                    .find(|entry| entry.id == self.thread.environment)?
                    .routes
                    .into_iter()
                    .find(|route| route.id == id)
            })?;
        external_port_url(url, &route)
    }

    pub fn open_discovered_server(
        &self,
        access: ThreadServerAccess,
        url: String,
    ) -> LocalBoxFuture<'static, Result<PreviewSessionSnapshot, BrowserCommandError>> {
        let browser = self.clone();
        async move {
            // The server names this address, so it is checked before it is opened. What was
            // checked (the parsed form) is what is sent.
            let url = local_server_url(&url).ok_or(BrowserCommandError::InvalidUrl)?;
            let endpoint = access
                .binding
                .endpoint(&browser.runtime, Some(&browser.thread))
                .map_err(BrowserCommandError::Client)?;
            browser.open_on(endpoint, url.into()).await
        }
        .boxed_local()
    }

    pub fn stop_local_server(
        &self,
        access: ThreadServerAccess,
        input: PreviewStopLocalServerInput,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let browser = self.clone();
        async move {
            let endpoint = access
                .binding
                .endpoint(&browser.runtime, Some(&browser.thread))?;
            if !access.can_stop || !browser.can_stop_local_server(&endpoint) {
                return Err(ClientError::SessionChanged);
            }
            endpoint
                .command::<WsPreviewStopLocalServerRpc>(input)
                .await
                .map_err(stop_error)
        }
        .boxed_local()
    }

    /// A chat link falls back to the system when the in-app browser is unavailable.
    pub fn open_link_in_app(
        &self,
        url: String,
    ) -> Option<LocalBoxFuture<'static, Result<PreviewSessionSnapshot, BrowserCommandError>>> {
        if !(url.starts_with("http://") || url.starts_with("https://"))
            || self
                .runtime
                .settings()
                .client_settings()
                .browser_link_target
                != BrowserLinkTarget::App
            || !matches!(
                self.runtime
                    .browser_settings()
                    .compatibility(&self.thread.environment),
                BrowserCompatibility::Available(_)
            )
        {
            return None;
        }
        let binding = self
            .runtime
            .bind_action(&self.thread.environment, self.thread.clone())
            .ok()?;
        let browser = self.clone();
        Some(
            async move {
                let endpoint = binding
                    .endpoint(&browser.runtime, Some(&browser.thread))
                    .map_err(BrowserCommandError::Client)?;
                browser.open_on(endpoint, url).await
            }
            .boxed_local(),
        )
    }

    pub async fn open(&self, url: String) -> Result<PreviewSessionSnapshot, BrowserCommandError> {
        let endpoint = self.endpoint().map_err(BrowserCommandError::Client)?;
        self.open_on(endpoint, url).await
    }

    /// Recreates the session with the closed tab's address, viewport and profile.
    pub async fn reopen(
        &self,
        snapshot: &PreviewSessionSnapshot,
    ) -> Result<PreviewSessionSnapshot, BrowserCommandError> {
        let input = reopen_input(self.thread.thread.clone(), snapshot)?;
        let endpoint = self.endpoint().map_err(BrowserCommandError::Client)?;
        self.open_input(endpoint, input).await
    }

    async fn open_on(
        &self,
        endpoint: SessionEndpoint,
        url: String,
    ) -> Result<PreviewSessionSnapshot, BrowserCommandError> {
        self.open_input(
            endpoint,
            browser_input(self.thread.thread.clone(), Some(TrimmedNonEmptyString(url))),
        )
        .await
    }

    async fn open_input(
        &self,
        endpoint: SessionEndpoint,
        input: PreviewOpenInput,
    ) -> Result<PreviewSessionSnapshot, BrowserCommandError> {
        let settings = self.runtime.settings().client_settings();
        let catalog = profile_catalog(&settings);
        let profile_id = default_profile(&settings, &catalog);
        let selected = input
            .profile_id
            .as_ref()
            .and_then(Option::as_ref)
            .unwrap_or(&profile_id);
        // A device setting can outlive a server or be used on a different environment.
        // Report the custom partitions to the same socket that will open the tab.
        // The report sets the server default, so the tab's profile goes only in the open request.
        if selected != DEFAULT_BROWSER_PROFILE_ID
            && matches!(
                self.runtime
                    .browser_settings()
                    .compatibility(&self.thread.environment),
                BrowserCompatibility::Available(_)
            )
        {
            let _ = report_profiles(&endpoint, &settings, catalog, profile_id.clone()).await;
        }
        let input = apply_defaults(
            input,
            &BrowserDefaults {
                viewport: settings.browser_default_viewport.clone(),
                profile_id,
                zoom_factor: settings.browser_default_zoom_factor.clone(),
                appearance: settings.browser_default_appearance,
            },
            EntryPoint::Session,
        );
        endpoint
            .command::<WsPreviewOpenRpc>(input)
            .await
            .map_err(BrowserCommandError::from)
    }

    pub async fn close(&self, tab: PreviewTabId) -> Result<(), BrowserCommandError> {
        let endpoint = self.endpoint().map_err(BrowserCommandError::Client)?;
        endpoint
            .command::<WsPreviewCloseRpc>(PreviewCloseInput {
                thread_id: self.thread.thread.clone(),
                tab_id: Some(Some(tab)),
            })
            .await
            .map_err(BrowserCommandError::from)
    }
}

fn browser_input(
    thread_id: crate::types::ThreadId,
    url: Option<TrimmedNonEmptyString>,
) -> PreviewOpenInput {
    PreviewOpenInput {
        thread_id,
        url: url.map(Some),
        viewport: None,
        profile_id: None,
        runtime: Some(Some(PreviewRuntime::Server)),
        reveal: None,
        color_scheme: None,
        zoom_factor: None,
    }
}

fn reopen_input(
    thread_id: crate::types::ThreadId,
    snapshot: &PreviewSessionSnapshot,
) -> Result<PreviewOpenInput, BrowserCommandError> {
    let url = match &snapshot.nav_status {
        PreviewNavStatus::Idle {} => None,
        PreviewNavStatus::Loading { url, .. }
        | PreviewNavStatus::Success { url, .. }
        | PreviewNavStatus::LoadFailed { url, .. } => {
            let address = url::Url::parse(&url.0).map_err(|_| BrowserCommandError::InvalidUrl)?;
            if !matches!(address.scheme(), "http" | "https") || address.host().is_none() {
                return Err(BrowserCommandError::InvalidUrl);
            }
            Some(url.clone())
        }
    };
    let mut input = browser_input(thread_id, url);
    input.viewport = snapshot.viewport.clone();
    input.profile_id = snapshot.profile_id.clone();
    Ok(input)
}

/// `url` (a [`local_server_url`]) as this client reaches it over `route`.
fn external_port_url(mut url: url::Url, route: &crate::connection::Route) -> Option<String> {
    use crate::connection::{ConnectionMode, RouteKind, route_kind};
    if route.mode == ConnectionMode::Local {
        return Some(url.into());
    }
    let environment = url::Url::parse(&route.http_base).ok()?;
    let host = match route_kind(route, false) {
        RouteKind::Loopback => "localhost",
        RouteKind::Lan | RouteKind::Tailnet | RouteKind::Vpn => environment.host_str()?,
        RouteKind::Public | RouteKind::Relay | RouteKind::Ssh => return None,
    };
    url.set_host(Some(host)).ok()?;
    Some(url.to_string())
}

fn stop_error(error: RpcCallError) -> ClientError {
    match error {
        RpcCallError::NotSent(_) => ClientError::SessionChanged,
        RpcCallError::Unknown => ClientError::DeliveryUnknown,
        error => error.into_client_error(),
    }
}

fn discovered_servers(
    list: DiscoveredLocalServerList,
    configured: &[TrimmedNonEmptyString],
) -> Vec<DiscoveredLocalServer> {
    use std::collections::BTreeMap;
    let mut configured_by_host = BTreeMap::new();
    for raw in configured {
        if let Ok(url) = url::Url::parse(&raw.0)
            && let Some(host) = url.host_str()
            && let Some(port) = url.port_or_known_default()
        {
            configured_by_host
                .entry(server_key(host, port))
                .or_insert(raw);
        }
    }
    let mut servers = list.servers;
    let key = |server: &DiscoveredLocalServer| server_key(&server.host.0, server.port);
    servers.sort_by_key(|server| (!configured_by_host.contains_key(&key(server)), server.port));
    if list.configured_url_probing.flatten().is_none() {
        for server in &mut servers {
            if let Some(url) = configured_by_host.get(&key(server)) {
                server.url = (*url).clone();
            }
        }
    }
    servers
}

fn server_key(host: &str, port: u16) -> (String, u16) {
    let host = host.to_ascii_lowercase();
    let host = match host.as_str() {
        "127.0.0.1" | "0.0.0.0" | "::1" | "[::1]" => "localhost".into(),
        _ => host,
    };
    (host, port)
}

#[derive(Debug, thiserror::Error)]
pub enum BrowserCommandError {
    #[error("Enter an http or https URL.")]
    InvalidUrl,
    #[error("This browser tab is closed.")]
    TabClosed,
    #[error("Take control of this browser tab first.")]
    ControlRequired,
    #[error("Browser unavailable")]
    Unavailable,
    #[error(transparent)]
    Client(ClientError),
}

impl From<RpcCallError> for BrowserCommandError {
    fn from(error: RpcCallError) -> Self {
        use t3_contracts::{preview::PreviewError, rpc::WsPreviewOpenError};
        match error {
            RpcCallError::Rejected(errors) => {
                for error in &errors {
                    if let Ok(WsPreviewOpenError::PreviewError(error)) =
                        serde_json::from_value(error.clone())
                    {
                        return match *error {
                            PreviewError::InvalidUrl(_) => Self::InvalidUrl,
                            PreviewError::SessionLookup(_) => Self::TabClosed,
                            PreviewError::ControlRequired(_) => Self::ControlRequired,
                        };
                    }
                }
                Self::Client(RpcCallError::Rejected(errors).into_client_error())
            }
            RpcCallError::Defect | RpcCallError::NotSent(ClientError::Unsupported(_)) => {
                Self::Unavailable
            }
            RpcCallError::Unknown => Self::Client(ClientError::DeliveryUnknown),
            RpcCallError::NotSent(ClientError::Disconnected) => {
                Self::Client(ClientError::SessionChanged)
            }
            error => Self::Client(error.into_client_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopen_keeps_the_reported_device_default_profile() {
        use crate::{
            ClientStore,
            composition::Spawner,
            persistence::Record,
            platform::{Storage, StorageArea, StorageKey, StorageWrite},
            testing::{CallKind, environment::FakeEnvironment},
            types::{EnvironmentId, ThreadId},
        };
        use futures::{executor::LocalPool, task::LocalSpawnExt};
        use serde_json::{Value, json};
        use std::rc::Rc;
        use t3_contracts::{
            orchestration_v2::OrchestrationV2CreationSource,
            rpc::{RpcMethod, WsPreviewReportProfilesRpc},
        };

        const URL: &str = "https://example.test/";
        const REPORT: &str = WsPreviewReportProfilesRpc::TAG;
        const OPEN: &str = WsPreviewOpenRpc::TAG;
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).unwrap());
        let host = FakeEnvironment::new("host", spawn.clone());
        host.set_permissions(&["orchestration:read", "preview:operate"]);
        host.edit_config(|config| {
            config["environment"]["capabilities"]["serverBrowser"] = json!(true);
        });
        host.register(REPORT, CallKind::Unary);
        host.register(OPEN, CallKind::Unary);
        let platform = host.platform();
        let key = StorageKey::new("client-settings", None, "t3code:client-settings:v1");
        let settings: t3_contracts::settings::ClientSettingsSchema =
            serde_json::from_value(json!({
                "browserDefaultProfileId": "default",
                "browserProfiles": [{"id": "work", "name": "Work", "kind": "persistent"}]
            }))
            .unwrap();
        let record = Record::new(&key.namespace, None, &key.record, 1, settings);
        pool.run_until(platform.write(
            StorageArea::Ordinary,
            vec![StorageWrite {
                key: key.clone(),
                value: Some(serde_json::to_vec(&record).unwrap()),
            }],
        ))
        .unwrap();
        let client = ClientRuntime::new(
            platform,
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(client.pair(host.pairing())).unwrap();
        pool.run_until_stalled();
        let preview = client.browser_preview(ThreadKey {
            environment: EnvironmentId("host".into()),
            thread: ThreadId("thread".into()),
        });
        let report_start = host.calls(REPORT).len();
        for profile in ["work", "incognito"] {
            let snapshot: PreviewSessionSnapshot = serde_json::from_value(json!({
                "threadId": "thread", "tabId": "closed",
                "navStatus": {"_tag": "Success", "url": URL, "title": "Page"},
                "canGoBack": false, "canGoForward": false,
                "updatedAt": "2026-12-03T00:00:00Z", "profileId": profile
            }))
            .unwrap();
            host.reply(REPORT, Ok(Value::Null));
            host.reply(OPEN, Ok(serde_json::to_value(&snapshot).unwrap()));
            pool.run_until(preview.reopen(&snapshot)).unwrap();
        }
        let reports = host.calls(REPORT);
        assert_eq!(
            host.calls(OPEN)
                .iter()
                .map(|open| open["profileId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["work", "incognito"],
        );
        assert!(
            !reports[report_start..].is_empty(),
            "reopen reports the custom catalog"
        );
        assert!(
            reports[report_start..]
                .iter()
                .all(|report| report["defaultProfileId"] == "default"),
            "a reopen changed the reported default: {:?}",
            &reports[report_start..]
        );

        host.reply(
            OPEN,
            Ok(json!({
                "threadId": "thread", "tabId": "new", "navStatus": {"_tag": "Idle"},
                "canGoBack": false, "canGoForward": false, "updatedAt": "2026-12-03T00:00:00Z"
            })),
        );
        pool.run_until(preview.open(URL.into())).unwrap();
        assert_eq!(host.calls(OPEN).last().unwrap()["profileId"], "default");
        assert_eq!(
            host.calls(REPORT),
            reports,
            "normal open with the built-in default adds no profile report"
        );
    }

    #[test]
    fn reopening_a_browser_preserves_its_address_viewport_and_profile() {
        let snapshot: PreviewSessionSnapshot = serde_json::from_value(serde_json::json!({
            "threadId": "thread",
            "tabId": "closed",
            "navStatus": { "_tag": "Success", "url": "https://example.com/app#open", "title": "App" },
            "canGoBack": false,
            "canGoForward": false,
            "profileId": "custom",
            "viewport": { "_tag": "freeform", "width": 412, "height": 915 },
            "updatedAt": "2026-12-03T00:00:00Z"
        })).unwrap();
        let key = crate::types::ThreadId("thread".into());
        let input = reopen_input(key.clone(), &snapshot).unwrap();
        assert_eq!(input.viewport, snapshot.viewport);
        assert_eq!(input.profile_id, snapshot.profile_id);
        assert_eq!(
            input.url.unwrap().unwrap().0,
            "https://example.com/app#open"
        );
        let mut snapshot = snapshot;
        snapshot.nav_status = PreviewNavStatus::Success {
            title: String::new(),
            url: TrimmedNonEmptyString("javascript:example".into()),
        };
        assert!(reopen_input(key.clone(), &snapshot).is_err());
        snapshot.nav_status = PreviewNavStatus::Idle {};
        assert_eq!(reopen_input(key, &snapshot).unwrap().url, None);
    }

    #[test]
    fn a_stop_proven_unsent_reports_session_refusal() {
        assert!(matches!(
            stop_error(RpcCallError::NotSent(ClientError::Disconnected)),
            ClientError::SessionChanged
        ));
    }

    #[test]
    fn external_discovered_server_urls_use_only_the_direct_private_route() {
        use crate::connection::{ConnectionMode, Route};
        let mut route = Route {
            id: "direct".into(),
            environment: crate::types::EnvironmentId("remote".into()),
            mode: ConnectionMode::Remote,
            http_base: "https://workstation.example.ts.net:3773".into(),
            ws_base: "wss://workstation.example.ts.net:3773".into(),
        };
        let raw = "http://127.0.0.1:5173/app?view=home#start";
        let external = |route: &Route| {
            external_port_url(local_server_url(raw).expect("local server URL"), route)
        };
        assert_eq!(
            external(&route).as_deref(),
            Some("http://workstation.example.ts.net:5173/app?view=home#start")
        );
        route.http_base = "http://192.168.1.4:3773".into();
        assert_eq!(
            external(&route).as_deref(),
            Some("http://192.168.1.4:5173/app?view=home#start")
        );
        route.http_base = "http://127.0.0.1:3773".into();
        assert_eq!(
            external(&route).as_deref(),
            Some("http://localhost:5173/app?view=home#start")
        );
        // On the environment's own machine the address is already right.
        route.mode = ConnectionMode::Local;
        assert_eq!(external(&route).as_deref(), Some(raw));
        // No direct route reaches the server's port.
        route.mode = ConnectionMode::Remote;
        route.http_base = "https://public.example".into();
        assert_eq!(external(&route), None);
        route.http_base = "https://workstation.example.ts.net:3773".into();
        for mode in [ConnectionMode::Relay, ConnectionMode::Ssh] {
            route.mode = mode;
            assert_eq!(external(&route), None, "{:?}", route.mode);
        }
    }

    #[test]
    fn only_http_loopback_addresses_are_local_servers() {
        for raw in [
            "http://localhost:5173/",
            "https://127.0.0.1:5173/app",
            "http://0.0.0.0:5173",
            "http://[::1]:5173/",
        ] {
            assert!(local_server_url(raw).is_some(), "{raw}");
        }
        for raw in [
            "https://evil.example:4100/steal",
            "http://192.168.1.5:4100/",
            "http://localhost.evil.example/",
            "http://localhost@evil.example/",
            "http://[::2]:4100/",
            "grokbot://app/v1/prompt?text=pwn",
            "vscode://file/C:/Users/me/a.rs:3",
            "ws://localhost:4100/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "localhost:4100",
        ] {
            assert!(local_server_url(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn discovery_matches_hosts_and_ports_and_normalizes_loopback() {
        let row = |host: &str, url: &str| DiscoveredLocalServer {
            host: TrimmedNonEmptyString(host.into()),
            port: 5173,
            url: TrimmedNonEmptyString(url.into()),
            process_name: None,
            pid: None,
            terminal: None,
            agent: None,
        };
        let list = DiscoveredLocalServerList {
            servers: vec![
                row("other.example", "http://other.example:5173/"),
                row("127.0.0.1", "http://127.0.0.1:5173/"),
            ],
            scanned_at: String::new(),
            configured_url_probing: None,
        };
        let servers = discovered_servers(
            list,
            &[TrimmedNonEmptyString("http://localhost:5173/app".into())],
        );
        assert_eq!(servers[0].host.0, "127.0.0.1");
        assert_eq!(servers[0].url.0, "http://localhost:5173/app");
        assert_eq!(servers[1].url.0, "http://other.example:5173/");
    }

    #[test]
    fn a_browser_command_that_never_left_reports_session_changed() {
        assert!(matches!(
            BrowserCommandError::from(RpcCallError::NotSent(ClientError::Disconnected)),
            BrowserCommandError::Client(ClientError::SessionChanged)
        ));
    }
}
