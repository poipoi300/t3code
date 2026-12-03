use std::{cell::RefCell, rc::Rc};

use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::{
    composition::ClientRuntime,
    mcp_apps::{
        AppEffect, AppFailure, AppOperation, GuestGeneration, McpAppHost, McpAppRequests,
        mcp_app_style_variables,
    },
    platform::Platform,
    services::asset_urls::AssetUrls,
    thread_views::embedded_content::{
        HTML_RENDER_COLUMN_WIDTH, MCP_APP_DEFAULT_HEIGHT, MCP_APP_MAX_HEIGHT, clamp_mcp_app_height,
        mcp_app_initial_url,
    },
};

use crate::{
    i18n::t,
    runtime::tasks::{TaskOwner, watch},
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};

use super::super::McpAppRow;
use super::{
    GuestChannelKind, GuestEvent, GuestGeneration as DocumentGeneration, GuestSession, activated,
    appearance, ask, guest_view, theme_variables, unavailable,
};

/// The `sandbox` host capability: what the app's metadata asked for, minus what the signed asset route
/// refuses. That route answers with `frame-src 'none'`, so `frameDomains` would promise nested frames
/// the document can never open.
fn host_sandbox(csp: Option<Value>, permissions: Option<Value>) -> Value {
    let mut csp = csp;
    if let Some(Value::Object(csp)) = csp.as_mut() {
        csp.remove("frameDomains");
    }
    Value::Object(
        [("csp", csp), ("permissions", permissions)]
            .into_iter()
            .filter_map(|(key, value)| {
                value
                    .filter(Value::is_object)
                    .map(|value| (key.into(), value))
            })
            .collect(),
    )
}

pub(crate) fn mcp_app<P: Platform + Clone + 'static>(
    request: ReadSignal<McpAppRow>,
    client: ClientRuntime<P>,
) -> AnyElement {
    let row = request.get_untracked();
    let revision = computed(move || request.with(|request| request.revision.clone()));
    let closed = signal(false);
    dynamic(move || {
        if closed.get() {
            let title = format!("The {} app was closed", row.app.server);
            return view()
                .app_class(tw("flex-row items-center justify-between gap-2 px-3 py-2"))
                .child(text(SharedString::from(title)))
                .child(button(
                    ButtonContent::Label(t("Show app")),
                    ButtonVariant::Ghost,
                    ButtonSize::Xs,
                    || false,
                    move || closed.set(false),
                ))
                .into_element();
        }
        untracked(|| mount_mcp(row.clone(), client.clone(), closed, revision))
    })
    .into_element()
}

fn mount_mcp<P: Platform + Clone + 'static>(
    row: McpAppRow,
    client: ClientRuntime<P>,
    closed: Signal<bool>,
    revision: Memo<String>,
) -> AnyElement {
    let loaded = signal(None::<Result<String, ()>>);
    let assets = client.asset_urls();
    let initial_appearance = appearance();
    watch({
        let (assets, env, resource) = (
            assets.clone(),
            row.source.environment.clone(),
            row.resource.clone(),
        );
        async move {
            let src = assets
                .first_document(env, resource)
                .await
                .ok()
                .and_then(|load| mcp_app_initial_url(&load.src, initial_appearance));
            loaded.set(Some(src.ok_or(())));
        }
    });
    dynamic(move || {
        let loaded = loaded.get()?;
        Some(untracked(|| match loaded {
            Ok(src) => mcp_document(&src, row.clone(), client.clone(), closed, revision),
            Err(()) => unavailable(format!("the {} app", row.app.server)).into_element(),
        }))
    })
    .into_element()
}

#[derive(Clone)]
struct AppFrame<P: Platform + Clone + 'static> {
    generation: GuestGeneration,
    host: Rc<RefCell<McpAppHost>>,
    client: ClientRuntime<P>,
    requests: McpAppRequests<P>,
    assets: AssetUrls<P>,
    session: GuestSession,
    owner: TaskOwner,
    server: String,
    height: Signal<f64>,
    closed: Signal<bool>,
    opening_link: Signal<bool>,
}

impl<P: Platform + Clone + 'static> AppFrame<P> {
    fn receive(&self, event: &GuestEvent) {
        if !self.session.event(event) {
            self.generation.close();
            return;
        }
        let GuestEvent::Message(message) = event else {
            return;
        };
        let generation = message.generation;
        if message.channel != GuestChannelKind::Port || !self.live(generation) {
            return;
        }
        let effects = self.host.borrow_mut().receive_json(
            &self.generation,
            self.assets.monotonic_ms(),
            &message.data,
        );
        self.apply(effects, generation, activated(message.activated));
    }

    fn live(&self, generation: DocumentGeneration) -> bool {
        self.generation.is_live() && self.session.live(generation)
    }

    fn apply_current(&self, effects: Vec<AppEffect>) {
        if let Some(generation) = self.session.document.get_untracked() {
            self.apply(effects, generation, false);
        }
    }

    fn apply(&self, effects: Vec<AppEffect>, generation: DocumentGeneration, active: bool) {
        for effect in effects {
            // The host closes its generation before it reports `Disposed`, so a liveness check first
            // would never let a cooperative teardown mark the frame closed.
            if matches!(effect, AppEffect::Disposed) {
                self.closed.set(true);
                return;
            }
            if !self.live(generation) {
                return;
            }
            match effect {
                AppEffect::Post(message) => self.session.post(generation, &message),
                AppEffect::SizeChanged {
                    height: Some(height),
                    ..
                } => {
                    self.height.set(clamp_mcp_app_height(height));
                }
                AppEffect::SizeChanged { .. } => {}
                AppEffect::Run { token, operation } => {
                    let frame = self.clone();
                    self.owner.spawn(async move {
                        let result = frame.run(operation, generation, active).await;
                        if frame.live(generation) {
                            let effects = frame.host.borrow_mut().complete(token, result);
                            frame.apply(effects, generation, false);
                        }
                    });
                }
                AppEffect::RequestTeardown => {
                    let effects = self.host.borrow_mut().teardown(self.assets.monotonic_ms());
                    let waiting = matches!(effects.as_slice(), [AppEffect::Post(_)]);
                    self.apply(effects, generation, false);
                    if waiting {
                        let frame = self.clone();
                        self.owner.spawn(async move {
                            frame.assets.delay_ms(2_000).await;
                            if frame.live(generation) {
                                let effects =
                                    frame.host.borrow_mut().tick(frame.assets.monotonic_ms());
                                frame.apply(effects, generation, false);
                            }
                        });
                    }
                }
                // Handled above, before the liveness check.
                AppEffect::Disposed => {}
            }
        }
    }

    async fn run(
        &self,
        operation: AppOperation,
        generation: DocumentGeneration,
        active: bool,
    ) -> Result<Value, AppFailure> {
        if !self.live(generation) {
            return Err(AppFailure::Refused("The app document is closed.".into()));
        }
        match operation {
            AppOperation::OpenLink(raw) => {
                let url = self
                    .client
                    .external_link(&raw)
                    .filter(|url| url.starts_with("https://") || url.starts_with("http://"));
                let Some(url) = url.filter(|_| active) else {
                    return Err(AppFailure::Refused(
                        "Links open only from a click in the app.".into(),
                    ));
                };
                if self.opening_link.get_untracked() {
                    return Err(AppFailure::Refused(
                        "A link is already awaiting confirmation.".into(),
                    ));
                }
                self.opening_link.set(true);
                let approved = ask(format!("Open {url}?")).await;
                let _ = self.opening_link.try_set(false);
                if !approved || !self.live(generation) {
                    return Err(AppFailure::Refused("Declined by the user.".into()));
                }
                self.client
                    .open_external_url(url)
                    .await
                    .map_err(|error| AppFailure::Failed(error.to_string()))?;
                Ok(json!({}))
            }
            AppOperation::DisplayMode(_) => Ok(json!("inline")),
            AppOperation::Download(_) => {
                Err(AppFailure::Refused("App downloads are unavailable.".into()))
            }
            operation => {
                self.requests
                    .run(operation, &self.server, |prompt| async move {
                        self.live(generation) && ask(prompt).await && self.live(generation)
                    })
                    .await
            }
        }
    }
}

fn mcp_document<P: Platform + Clone + 'static>(
    src: &str,
    row: McpAppRow,
    client: ClientRuntime<P>,
    closed: Signal<bool>,
    revision: Memo<String>,
) -> AnyElement {
    let generation = GuestGeneration::default();
    let Ok(requests) = McpAppRequests::new(
        client.clone(),
        row.source,
        row.conversation,
        row.item_id,
        generation.clone(),
    ) else {
        return unavailable(format!("the {} app", row.app.server)).into_element();
    };
    let width = signal(HTML_RENDER_COLUMN_WIDTH);
    let definition = signal(None::<Value>);
    let context = move || {
        let mut context = json!({"theme":appearance(),"displayMode":"inline","availableDisplayModes":["inline"],
            "styles":{"variables":mcp_app_style_variables(&theme_variables())},
            "containerDimensions":{"width":width.get(),"maxHeight":MCP_APP_MAX_HEIGHT},"platform":if cfg!(target_arch = "wasm32") { "web" } else { "desktop" }});
        if let Some(tool) = definition.get() {
            context["toolInfo"] = json!({"tool":tool});
        }
        context
    };
    let sandbox = host_sandbox(row.app.csp.clone(), row.app.permissions.clone());
    let open_links = use_context::<super::super::GuestAvailability>()
        .is_some_and(|availability| availability.0.get_untracked().activation);
    let host = McpAppHost::new(
        generation.clone(),
        env!("CARGO_PKG_VERSION").into(),
        sandbox,
        context(),
    )
    .with_guest_capabilities(open_links, false);
    let frame = AppFrame {
        generation,
        host: Rc::new(RefCell::new(host)),
        assets: client.asset_urls(),
        client,
        requests,
        session: GuestSession::new(),
        owner: TaskOwner::here(),
        server: row.app.server.clone(),
        height: signal(MCP_APP_DEFAULT_HEIGHT),
        closed,
        opening_link: signal(false),
    };
    cleanup({
        let generation = frame.generation.clone();
        move || generation.close()
    });
    effect({
        let frame = frame.clone();
        move || {
            let effects = frame.host.borrow_mut().update_host_context(context());
            frame.apply_current(effects);
        }
    });
    effect({
        let frame = frame.clone();
        move || {
            let revision = revision.get();
            let frame = frame.clone();
            watch(async move {
                if let Ok(Some((args, result))) = frame.requests.tool_call(revision).await {
                    let effects = frame.host.borrow_mut().set_tool_call(args, result);
                    frame.apply_current(effects);
                }
            });
        }
    });
    watch({
        let frame = frame.clone();
        let tool = row.app.tool.clone();
        async move {
            if let Ok(info) = frame.requests.tool_info(tool).await {
                definition.set(info.tool.flatten());
            }
        }
    });
    let height = frame.height;
    let title = format!("{} app", row.app.server);
    let stopped = frame.session.stopped;
    let permissions = row.app.allow_attribute();
    let border = if row.app.prefers_border {
        "w-full rounded-lg border border-border"
    } else {
        "w-full"
    };
    let src = src.to_owned();
    view()
        .app_class(tw(border))
        .child(dynamic(move || {
            if stopped.get() {
                return unavailable(title.clone()).into_element();
            }
            // As an agent's page: no guest before the platform has said how guests share credentials.
            if !super::super::guest_ready() {
                return view().into_element();
            }
            untracked(|| {
                let frame = frame.clone();
                guest_view(&frame.session, &src, &title, &permissions)
                    .h(move || px(height.get() as f32))
                    .on_layout(move |bounds: &Bounds<Points>| {
                        if bounds.size.width.0 > 0.0 {
                            width.set(f64::from(bounds.size.width.0));
                        }
                    })
                    .on_event(move |event: &GuestEvent| frame.receive(event))
                    .into_element()
            })
        }))
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use std::rc::Rc;
    use t3_client::{
        ClientStore,
        composition::Spawner,
        testing::environment,
        types::{EnvironmentId, ThreadId, ThreadKey},
    };
    use t3_contracts::{base_schemas::TurnItemId, orchestration_v2::OrchestrationV2CreationSource};

    fn frame() -> AppFrame<impl Platform + Clone + 'static> {
        let owner = TaskOwner::here();
        let spawner: Spawner = Rc::new(move |future| owner.spawn(future));
        let server = environment::FakeEnvironment::new("env", spawner.clone());
        let client = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawner,
        );
        let thread = ThreadKey {
            environment: EnvironmentId("env".into()),
            thread: ThreadId("thread".into()),
        };
        let generation = GuestGeneration::default();
        let requests = McpAppRequests::new(
            client.clone(),
            thread.clone(),
            thread,
            TurnItemId("item".into()),
            generation.clone(),
        )
        .expect("one environment");
        AppFrame {
            host: Rc::new(RefCell::new(
                McpAppHost::new(generation.clone(), "test".into(), json!({}), json!({}))
                    .with_guest_capabilities(false, false),
            )),
            generation,
            assets: client.asset_urls(),
            client,
            requests,
            session: GuestSession::new(),
            owner,
            server: "weather".into(),
            height: signal(MCP_APP_DEFAULT_HEIGHT),
            closed: signal(false),
            opening_link: signal(false),
        }
    }

    #[test]
    fn the_sandbox_capability_does_not_offer_frames_the_asset_route_refuses() {
        let csp = json!({"connectDomains":["https://api.example"],"frameDomains":["https://embed.example"],
            "baseUriDomains":["https://base.example"]});
        let permissions = json!({"camera":{}});
        assert_eq!(
            host_sandbox(Some(csp), Some(permissions.clone())),
            json!({"csp":{"connectDomains":["https://api.example"],"baseUriDomains":["https://base.example"]},
                "permissions":permissions})
        );
        assert_eq!(host_sandbox(Some(json!("nope")), None), json!({}));
        assert_eq!(host_sandbox(None, None), json!({}));
    }

    // The host closes its generation before it reports `Disposed`; the frame must still show that
    // it was closed, whether the teardown ended before or after the app initialised.
    #[component]
    fn Teardown() -> impl IntoElement {
        let first = DocumentGeneration::from_raw(1);

        let before_init = frame();
        assert!(before_init.session.bind(first));
        let effects = before_init.host.borrow_mut().teardown(0);
        assert_eq!(effects, vec![AppEffect::Disposed]);
        before_init.apply(effects, first, false);
        assert!(
            before_init.closed.get_untracked(),
            "closed before initialize"
        );

        let after_init = frame();
        assert!(after_init.session.bind(first));
        let receive = |data: Value| {
            let effects = after_init.host.borrow_mut().receive_json(
                &after_init.generation,
                0,
                &data.to_string(),
            );
            after_init.apply(effects, first, false);
        };
        receive(json!({"jsonrpc":"2.0","id":1,"method":"ui/initialize","params":{}}));
        receive(json!({"jsonrpc":"2.0","method":"ui/notifications/initialized"}));
        let effects = after_init.host.borrow_mut().teardown(0);
        let [AppEffect::Post(request)] = effects.as_slice() else {
            panic!("teardown asks the app to clean up first: {effects:?}");
        };
        let id = request["id"].clone();
        after_init.apply(effects, first, false);
        assert!(
            !after_init.closed.get_untracked(),
            "waiting for the app to answer"
        );
        receive(json!({"jsonrpc":"2.0","id":id,"result":{}}));
        assert!(
            after_init.closed.get_untracked(),
            "closed after the app answered teardown"
        );
        text(SharedString::from("Teardown finished"))
    }

    #[test]
    fn cooperative_teardown_marks_the_frame_closed() {
        let mut registry = Registry::new();
        registry.register::<Teardown>();
        let mut app = Headless::start(EngineConfig {
            ui_sets: vec![registry],
            ..EngineConfig::new(Root::of::<Teardown>())
        })
        .expect("teardown probe starts");
        app.wait_for("text:Teardown finished")
            .expect("assertions passed");
    }
}
