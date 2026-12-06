//! Port of apps/web/src/router.ts, threadRoutes.ts, navigationHistory.ts and sidebar/mainAppLocation.ts.

use std::{cell::RefCell, rc::Rc};

use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
    future::{AbortHandle, AbortRegistration, Abortable, LocalBoxFuture},
    stream::LocalBoxStream,
};
use nsh_core::prelude::*;

use super::nav::{Navigator, Route};
use crate::i18n::{Text, t, tr};
use crate::screens::{add_project, connect, new_thread, thread};
use crate::theme::tw;
use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};

pub use t3_client::navigation::{
    AppUrlRequest as UrlRequest, AppUrlSnapshot as UrlSnapshot, CloseModal, Location,
    MainAppLocation, RoutePolicy, app_path, is_app_modal_page, is_sidebar_utility_page, parse,
    path_for,
};
pub use t3_client::platform::{AppUrlChange as UrlChange, AppUrlChangeKind as UrlChangeKind};

pub(crate) enum AwaitedNavigationError {
    Failed(Text),
    Superseded,
    Cancelled,
}

type NavigationResult = Result<(), AwaitedNavigationError>;
type Reply = Rc<RefCell<Option<oneshot::Sender<NavigationResult>>>>;

struct QueuedRequest {
    request: UrlRequest,
    completion: Option<(Reply, AbortRegistration)>,
}

fn settle(reply: &Reply, result: NavigationResult) {
    if let Some(sender) = reply.borrow_mut().take() {
        let _ = sender.send(result);
    }
}

/// Adapter for the client/platform URL service requested in ui-sh-routes.md. Its current-first
/// stream merges address changes and claimed native links; dropping it releases the listener.
pub trait UrlClient {
    fn watch(&self) -> LocalBoxStream<'static, UrlSnapshot>;
    /// Location-only adapters can publish snapshots without claiming a fresh push.
    fn watch_changes(&self) -> LocalBoxStream<'static, UrlChange> {
        self.watch()
            .map(|snapshot| UrlChange {
                snapshot,
                kind: UrlChangeKind::Current,
            })
            .boxed_local()
    }
    fn navigate(&self, request: UrlRequest) -> LocalBoxFuture<'static, Result<(), Text>>;
    fn stream_error(&self) -> Option<Text> {
        None
    }
    fn boot_error(&self) -> Option<Text> {
        self.stream_error()
    }
}

/// The same current-first subscription supplies the boot route and every subsequent change.
pub(crate) struct UrlHistory {
    pub(crate) location: Location,
    client: Rc<dyn UrlClient>,
    changes: LocalBoxStream<'static, UrlChange>,
}

impl UrlHistory {
    pub(crate) async fn read(client: Rc<dyn UrlClient>) -> Result<Option<Self>, Text> {
        let mut changes = client.watch_changes();
        let Some(first) = changes.next().await else {
            return client.boot_error().map_or(Ok(None), Err);
        };
        let location = Location::resolve(&first.snapshot.path, first.snapshot.policy);
        let changes = futures::stream::iter([first]).chain(changes).boxed_local();
        Ok(Some(Self {
            location,
            client,
            changes,
        }))
    }

    pub(crate) fn install(self, navigator: Navigator) -> UrlState {
        UrlState::install_stream(self.location, navigator, self.client, self.changes)
    }
}

/// Root-owned navigation: tasks and the service lease end with App. Host history remains the
/// authority; accepting a warm link updates both location and the selected native route.
#[derive(Clone, Copy)]
pub struct UrlState {
    pub location: Signal<Location>,
    pub error: Signal<Option<Text>>,
    pub available: Signal<bool>,
    pub can_go_back: Signal<bool>,
    pub can_go_forward: Signal<bool>,
    history_index: Signal<u64>,
    history_entry: Signal<Option<String>>,
    tracker: Stored<MainAppLocation>,
    requests: Stored<mpsc::UnboundedSender<QueuedRequest>>,
    awaited: Stored<Option<(Reply, AbortHandle)>>,
    navigator: Navigator,
    pending_diff_marker: Stored<Option<(Route, bool)>>,
    pub(crate) fresh_diff: Signal<Option<t3_client::types::ThreadKey>>,
}

impl UrlState {
    pub fn install(location: Location, navigator: Navigator, client: Rc<dyn UrlClient>) -> Self {
        let changes = client.watch_changes();
        Self::install_stream(location, navigator, client, changes)
    }

    fn install_stream(
        location: Location,
        navigator: Navigator,
        client: Rc<dyn UrlClient>,
        mut changes: LocalBoxStream<'static, UrlChange>,
    ) -> Self {
        let (requests, mut receiver) = mpsc::unbounded::<QueuedRequest>();
        let state = Self {
            location: signal(location),
            error: signal(None),
            available: signal(true),
            can_go_back: signal(false),
            can_go_forward: signal(false),
            history_index: signal(0),
            history_entry: signal(None),
            tracker: stored(MainAppLocation::default()),
            requests: stored(requests),
            awaited: stored(None),
            navigator,
            pending_diff_marker: stored(None),
            fresh_diff: signal(None),
        };
        let observer = client.clone();
        crate::runtime::tasks::watch(async move {
            while let Some(queued) = receiver.next().await {
                let QueuedRequest {
                    request,
                    completion,
                } = queued;
                if let Some((reply, abort)) = completion {
                    if reply.borrow().is_none() {
                        continue;
                    }
                    let result = if state.available.get_untracked() {
                        match Abortable::new(client.navigate(request), abort).await {
                            Ok(result) => result.map_err(AwaitedNavigationError::Failed),
                            Err(_) => Err(AwaitedNavigationError::Superseded),
                        }
                    } else {
                        Err(AwaitedNavigationError::Cancelled)
                    };
                    settle(&reply, result);
                    continue;
                }
                if !state.available.get_untracked() {
                    continue;
                }
                state.error.set(None);
                let requested_route = match &request {
                    UrlRequest::Push(path) | UrlRequest::Replace(path) => Some(parse(path)),
                    _ => None,
                };
                if let Err(error) = client.navigate(request).await {
                    state.error.set(Some(error));
                    if requested_route.as_ref() == Some(&navigator.top()) {
                        let location = state.location.get_untracked();
                        state.accept(location, navigator);
                    }
                }
            }
        });
        crate::runtime::tasks::watch(async move {
            while let Some(UrlChange {
                snapshot: change,
                kind,
            }) = changes.next().await
            {
                let location = Location::resolve(&change.path, change.policy);
                if location.href() != change.path {
                    state.request(UrlRequest::Replace(location.href()));
                    continue;
                }
                state
                    .tracker
                    .with(|tracker| tracker.record(&location, change.history_index));
                let identity = change.entry_identity();
                let marked = match &location.route {
                    Route::Thread(key)
                        if kind == UrlChangeKind::Push && location.thread_diff_open() =>
                    {
                        Some(key.clone())
                    }
                    _ => None,
                };
                batch(|| {
                    if kind != UrlChangeKind::Current
                        || state
                            .history_entry
                            .with_untracked(|entry| entry.as_ref() != Some(&identity))
                        || !location.thread_diff_open()
                    {
                        state.fresh_diff.set(marked);
                    }
                    state.history_entry.set(Some(identity));
                    state.history_index.set(change.history_index);
                    state.can_go_back.set(change.can_go_back);
                    state.can_go_forward.set(change.can_go_forward);
                    state.accept(location, navigator);
                });
            }
            batch(|| {
                if state.history_entry.get_untracked().is_none() {
                    state
                        .history_entry
                        .set(Some(t3_client::navigation::history_entry_identity(
                            None,
                            state.history_index.get_untracked(),
                        )));
                }
                state.available.set(false);
                if let Some((reply, abort)) = state.awaited.replace(None) {
                    settle(&reply, Err(AwaitedNavigationError::Cancelled));
                    abort.abort();
                }
                state.can_go_back.set(false);
                state.can_go_forward.set(false);
                state
                    .error
                    .set(Some(observer.stream_error().unwrap_or_else(|| {
                        Text::client_key(t3_client::platform::PlatformError::Closed.to_string())
                    })));
            });
        });
        let panels = crate::screens::panel::workspace_panel_host();
        effect(move || {
            let route = navigator.top();
            let resolved = state.location.with(|location| location.route.clone());
            let available = state.available.get();
            if route != resolved
                && let Some(path) = path_for(&route)
            {
                if available {
                    let path = match &route {
                        Route::Thread(key)
                            if crate::screens::panel::diff::active_for_route(key, panels) =>
                        {
                            Location::parse(&path).thread_diff_href(true)
                        }
                        _ => path,
                    };
                    state.request(UrlRequest::Push(path));
                } else {
                    navigator.open(resolved);
                }
            }
        });
        provide_context(state);
        state
    }

    pub fn entry_identity(self) -> Option<String> {
        self.history_entry.get()
    }

    pub fn request(self, request: UrlRequest) {
        if !self.available.get_untracked() {
            return;
        }
        self.supersede_awaited();
        if self
            .requests
            .with(|sender| {
                sender.unbounded_send(QueuedRequest {
                    request,
                    completion: None,
                })
            })
            .is_err()
        {
            self.error.set(Some(Text::client_key(
                t3_client::platform::PlatformError::Closed.to_string(),
            )));
        }
    }

    fn supersede_awaited(self) {
        if let Some((reply, abort)) = self.awaited.replace(None) {
            settle(&reply, Err(AwaitedNavigationError::Superseded));
            abort.abort();
        }
    }

    /// A caller that provides its own error UI awaits only its request's result.
    pub(crate) fn request_awaitable(
        self,
        request: UrlRequest,
    ) -> LocalBoxFuture<'static, NavigationResult> {
        if !self.available.get_untracked() {
            return futures::future::ready(Err(AwaitedNavigationError::Failed(Text::client_key(
                t3_client::platform::PlatformError::Closed.to_string(),
            ))))
            .boxed_local();
        }
        self.supersede_awaited();
        let (sender, receiver) = oneshot::channel();
        let reply = Rc::new(RefCell::new(Some(sender)));
        let (abort, registration) = AbortHandle::new_pair();
        self.awaited.replace(Some((reply.clone(), abort)));
        if self
            .requests
            .with(|sender| {
                sender.unbounded_send(QueuedRequest {
                    request,
                    completion: Some((reply.clone(), registration)),
                })
            })
            .is_err()
        {
            settle(&reply, Err(AwaitedNavigationError::Cancelled));
        }
        async move {
            receiver
                .await
                .unwrap_or(Err(AwaitedNavigationError::Cancelled))
        }
        .boxed_local()
    }

    pub fn go(self, direction: t3_client::view_logic::shell::navigation::Direction) -> bool {
        use t3_client::view_logic::shell::navigation::{Direction, HistoryAvailability};
        let availability = HistoryAvailability {
            back: self.can_go_back.get_untracked(),
            forward: self.can_go_forward.get_untracked(),
        };
        if !availability.can_navigate(direction) {
            return false;
        }
        self.request(UrlRequest::Go(match direction {
            Direction::Back => -1,
            Direction::Forward => 1,
        }));
        true
    }

    pub fn close_modal(self) {
        let request = self
            .tracker
            .with(|tracker| tracker.close_modal(self.history_index.get_untracked()));
        self.request(UrlRequest::CloseModal(request));
    }

    pub fn navigate_to_main_app(self) {
        let href = self.tracker.with(|tracker| tracker.main_href().to_owned());
        self.request(UrlRequest::Push(href));
    }

    pub(crate) fn diff_panel_changed(self, key: &t3_client::types::ThreadKey, open: bool) {
        let route = self.navigator.top();
        if !matches!(&route, Route::Thread(thread) if thread == key) {
            return;
        }
        let location = self.location.get_untracked();
        if location.route == route {
            self.request(UrlRequest::Replace(location.thread_diff_href(open)));
        } else {
            // Wait for the thread navigation to land before editing its history entry.
            self.pending_diff_marker.replace(Some((route, open)));
        }
    }

    pub fn accept(self, location: Location, navigator: Navigator) {
        batch(|| {
            if let Some((route, open)) = self.pending_diff_marker.replace(None)
                && route == location.route
                && route == navigator.top()
            {
                self.request(UrlRequest::Replace(location.thread_diff_href(open)));
            }
            if navigator.top() != location.route {
                navigator.open(location.route.clone());
            }
            self.location.set(location);
        });
    }
}

/// The route registration seam for app.rs/router.rs. Unbuilt destinations use the web root's
/// not-found view, rather than fabricated feature placeholders. Add Project is an in-app flow.
pub fn screen(route: &Route) -> AnyElement {
    untracked(|| match route {
        Route::Home => new_thread::screen(None),
        Route::Draft(id) => new_thread::screen(Some(id)),
        Route::NewThread => {
            let urls = use_context::<UrlState>().expect("App provides the URL service");
            let search = computed(move || urls.location.with(|location| location.search.clone()));
            dynamic(move || {
                let search = search.get();
                untracked(|| new_thread::new_thread_link_route(&search))
            })
            .into_element()
        }
        Route::AddProject => add_project::screen(),
        Route::Thread(key) => thread::screen(key.clone()),
        Route::Pair => connect::screen(),
        _ => root_route_not_found_view().into_element(),
    })
}

/// Port of apps/web/src/routes/__root.tsx RootRouteNotFoundView.
pub fn root_route_not_found_view() -> impl IntoElement {
    let urls = use_context::<UrlState>().expect("App provides the URL service");
    // NSH has no Main landmark role; Header is its heading role.
    view()
        .app_class(tw("flex min-h-0 min-w-0 flex-1 items-center justify-center p-6"))
        .child(view().app_class(tw("flex max-w-sm flex-col items-center gap-4 text-center"))
            .child(text(move || t("Page not found")).role(AccessibilityRole::Header).app_class(tw("text-lg font-medium text-foreground")))
            .child(text(move || tr("This link doesn't point to a page in {appName}. Go home to choose a project or start a thread.", &[("appName", t3_i18n::Value::Text("T3 Code".into()))])).app_class(tw("text-sm text-muted-foreground")))
            // A closed URL service disables navigation; its client error is exposed on UrlState.
            .child(button(ButtonContent::Label(t("Go home")), ButtonVariant::Default, ButtonSize::Default, move || !urls.available.get(), move || urls.request(UrlRequest::Replace("/".into())))))
}

#[cfg(test)]
mod boot_tests {
    use super::{UrlClient, UrlHistory};
    use t3_client::{ClientStore, composition::ClientRuntime, testing::FakePlatform};
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    #[test]
    fn snapshot_only_adapters_report_current_for_every_location() {
        use futures::StreamExt;
        struct Snapshots;
        impl UrlClient for Snapshots {
            fn watch(&self) -> super::LocalBoxStream<'static, super::UrlSnapshot> {
                futures::stream::iter([0, 1].map(|index| super::UrlSnapshot {
                    path: "/env/thread?diff=true".into(),
                    history_index: index,
                    entry_key: None,
                    can_go_back: index > 0,
                    can_go_forward: false,
                    policy: None,
                }))
                .boxed_local()
            }
            fn navigate(
                &self,
                _: super::UrlRequest,
            ) -> super::LocalBoxFuture<'static, Result<(), super::Text>> {
                unreachable!()
            }
        }
        let kinds = futures::executor::block_on(
            Snapshots
                .watch_changes()
                .map(|change| change.kind)
                .collect::<Vec<_>>(),
        );
        assert_eq!(kinds, [super::UrlChangeKind::Current; 2]);
    }

    #[test]
    fn a_failed_first_snapshot_exposes_the_startup_error() {
        struct Failed;
        impl super::UrlClient for Failed {
            fn watch(&self) -> super::LocalBoxStream<'static, super::UrlSnapshot> {
                futures::stream::empty().boxed_local()
            }
            fn navigate(
                &self,
                _: super::UrlRequest,
            ) -> super::LocalBoxFuture<'static, Result<(), super::Text>> {
                panic!("a failed subscription cannot navigate")
            }
            fn stream_error(&self) -> Option<super::Text> {
                Some(super::Text::content("Could not replace history entry"))
            }
        }
        use futures::StreamExt;
        assert_eq!(
            futures::executor::block_on(UrlHistory::read(std::rc::Rc::new(Failed))).err(),
            Failed.stream_error()
        );
    }

    #[test]
    fn a_host_without_history_keeps_navigator_only_routing() {
        let client = ClientRuntime::new(
            FakePlatform::default(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            std::rc::Rc::new(|_| {}),
        );
        let urls = crate::runtime::services::navigation::url_client(&client);
        assert!(
            futures::executor::block_on(UrlHistory::read(urls))
                .expect("unsupported history")
                .is_none()
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod awaited_tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};

    struct PendingNavigation;

    impl UrlClient for PendingNavigation {
        fn watch(&self) -> LocalBoxStream<'static, UrlSnapshot> {
            futures::stream::pending().boxed_local()
        }

        fn navigate(&self, _: UrlRequest) -> LocalBoxFuture<'static, Result<(), Text>> {
            futures::future::pending().boxed_local()
        }
    }

    #[component]
    fn SupersededNavigation() -> impl IntoElement {
        let urls = UrlState::install(
            Location::parse("/"),
            Navigator::new(Route::Home),
            Rc::new(PendingNavigation),
        );
        let result = signal(false);
        let request = urls.request_awaitable(UrlRequest::Push("/pull-requests".into()));
        crate::runtime::tasks::watch(async move {
            result.set(matches!(
                request.await,
                Err(AwaitedNavigationError::Superseded)
            ));
        });
        view()
            .child(
                nsh_base::button()
                    .test_id("supersede")
                    .on_press(move || {
                        urls.request(UrlRequest::Push("/usage".into()));
                    })
                    .child(text(t("Usage"))),
            )
            .child(when(move || result.get(), || text(t("Superseded"))))
    }

    #[test]
    fn a_pending_request_settles_when_superseded_by_normal_navigation() {
        let mut ui_sets = crate::registries();
        let mut probes = Registry::new();
        probes.register::<SupersededNavigation>();
        ui_sets.push(probes);
        let mut app = nsh_testing::Headless::start(EngineConfig {
            ui_sets,
            ..EngineConfig::new(Root::of::<SupersededNavigation>())
        })
        .unwrap();
        app.first_render().unwrap();
        app.press("id:supersede").unwrap();
        app.wait_for("text:Superseded").unwrap();
    }
    struct EndingNavigation {
        end: RefCell<Option<oneshot::Receiver<()>>>,
        started: Signal<bool>,
    }

    impl UrlClient for EndingNavigation {
        fn watch(&self) -> LocalBoxStream<'static, UrlSnapshot> {
            futures::stream::once(self.end.borrow_mut().take().unwrap())
                .filter_map(|_| futures::future::ready(None))
                .boxed_local()
        }

        fn navigate(&self, _: UrlRequest) -> LocalBoxFuture<'static, Result<(), Text>> {
            self.started.set(true);
            futures::future::pending().boxed_local()
        }
    }

    #[component]
    fn EndingUrlStream() -> impl IntoElement {
        let (end, stream) = oneshot::channel();
        let end = stored(Some(end));
        let started = signal(false);
        let cancelled = signal(false);
        let urls = UrlState::install(
            Location::parse("/"),
            Navigator::new(Route::Home),
            Rc::new(EndingNavigation {
                end: RefCell::new(Some(stream)),
                started,
            }),
        );
        let request = urls.request_awaitable(UrlRequest::Push("/pull-requests".into()));
        crate::runtime::tasks::watch(async move {
            cancelled.set(matches!(
                request.await,
                Err(AwaitedNavigationError::Cancelled)
            ));
        });
        on_key("f5", move |_| {
            end.with(Option::take).unwrap().send(()).unwrap()
        });
        view()
            .child(when(
                move || started.get(),
                || text(t("Pending navigation")),
            ))
            .child(when(
                move || cancelled.get(),
                || text(t("Navigation cancelled")),
            ))
    }

    #[test]
    fn ending_the_url_stream_cancels_an_in_flight_awaited_request() {
        let mut ui_sets = crate::registries();
        let mut probes = Registry::new();
        probes.register::<EndingUrlStream>();
        ui_sets.push(probes);
        let mut app = nsh_testing::Headless::start(EngineConfig {
            ui_sets,
            ..EngineConfig::new(Root::of::<EndingUrlStream>())
        })
        .unwrap();
        app.wait_for("text:Pending navigation").unwrap();
        app.press_key("f5").unwrap();
        app.wait_for("text:Navigation cancelled").unwrap();
    }
}
