use std::{cell::RefCell, rc::Rc};

use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::{
    composition::ClientRuntime,
    mcp_apps::{
        AppDownload, AppEffect, AppFailure, AppOperation, GuestGeneration, McpAppHost,
        McpAppRequests, download_chunks, mcp_app_style_variables, mcp_resource_bytes,
    },
    platform::Platform,
    services::asset_urls::AssetUrls,
    thread_views::embedded_content::{
        HTML_RENDER_COLUMN_WIDTH, MAX_DOWNLOAD_BYTES, MCP_APP_DEFAULT_HEIGHT, MCP_APP_MAX_HEIGHT,
        clamp_mcp_app_height, mcp_app_initial_url,
    },
};

use crate::{
    i18n::t,
    runtime::tasks::{TaskOwner, watch},
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};

use super::super::McpAppRow;
use super::{appearance, ask, guest_message, guest_view, send, theme_variables, unavailable};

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
    handle: ElementRef,
    owner: TaskOwner,
    server: String,
    height: Signal<f64>,
    closed: Signal<bool>,
}

impl<P: Platform + Clone + 'static> AppFrame<P> {
    fn receive(&self, data: &str) {
        if let Some((active, message)) = guest_message(data) {
            let effects = self.host.borrow_mut().receive_json(
                &self.generation,
                self.assets.monotonic_ms(),
                message,
            );
            self.apply(effects, active);
        }
    }

    fn apply(&self, effects: Vec<AppEffect>, active: bool) {
        for effect in effects {
            match effect {
                AppEffect::Post(message) if self.generation.is_live() => {
                    send(self.handle, &message)
                }
                AppEffect::Post(_) => {}
                AppEffect::SizeChanged {
                    height: Some(height),
                    ..
                } => self.height.set(clamp_mcp_app_height(height)),
                AppEffect::SizeChanged { .. } => {}
                AppEffect::Run { token, operation } => {
                    let frame = self.clone();
                    self.owner.spawn(async move {
                        let result = frame.run(operation, active).await;
                        let effects = frame.host.borrow_mut().complete(token, result);
                        frame.apply(effects, false);
                    });
                }
                AppEffect::RequestTeardown => {
                    let effects = self.host.borrow_mut().teardown(self.assets.monotonic_ms());
                    let waiting = matches!(effects.as_slice(), [AppEffect::Post(_)]);
                    self.apply(effects, false);
                    if waiting {
                        let frame = self.clone();
                        self.owner.spawn(async move {
                            frame.assets.delay_ms(2_000).await;
                            let effects = frame.host.borrow_mut().tick(frame.assets.monotonic_ms());
                            frame.apply(effects, false);
                        });
                    }
                }
                AppEffect::Disposed => self.closed.set(true),
            }
        }
    }

    async fn run(&self, operation: AppOperation, active: bool) -> Result<Value, AppFailure> {
        if !self.generation.is_live() {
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
                if !ask(format!("Open {url}?")).await || !self.generation.is_live() {
                    return Err(AppFailure::Refused("Declined by the user.".into()));
                }
                self.client
                    .open_external_url(url)
                    .await
                    .map_err(|error| AppFailure::Failed(error.to_string()))?;
                Ok(json!({}))
            }
            AppOperation::DisplayMode(_) => Ok(json!("inline")),
            AppOperation::Download(files) => self.download(files).await,
            operation => self.requests.run(operation, &self.server, ask).await,
        }
    }

    async fn download(&self, files: Vec<AppDownload>) -> Result<Value, AppFailure> {
        let names = files
            .iter()
            .map(AppDownload::name)
            .collect::<Vec<_>>()
            .join(", ");
        if !ask(format!("Save {names} from {}?", self.server)).await || !self.generation.is_live() {
            return Err(AppFailure::Refused("Declined by the user.".into()));
        }
        for file in files {
            let (name, mime, bytes) = match file {
                AppDownload::Embedded {
                    name,
                    mime_type,
                    bytes,
                } => (name, mime_type, bytes),
                AppDownload::Link {
                    name,
                    uri,
                    mime_type,
                } => {
                    let read = self.requests.read_resource(uri).await?;
                    let content = read
                        .contents
                        .first()
                        .ok_or_else(|| AppFailure::Refused(format!("{name} has no contents.")))?;
                    let mime = content["mimeType"]
                        .as_str()
                        .map(str::to_owned)
                        .or(mime_type)
                        .unwrap_or_else(|| "application/octet-stream".into());
                    let bytes = mcp_resource_bytes(content)
                        .ok_or_else(|| AppFailure::Refused(format!("{name} has no contents.")))?;
                    (name, mime, bytes)
                }
            };
            if bytes.len() > MAX_DOWNLOAD_BYTES {
                return Err(AppFailure::Refused(format!("{name} is too large to save.")));
            }
            let mime = if mime.len() <= 200 && mime.is_ascii() {
                mime.as_str()
            } else {
                "application/octet-stream"
            };
            let file = json!({"name":name,"mime":mime,"size":bytes.len()});
            self.handle.post_message(format!("D{file}"));
            for chunk in download_chunks(&bytes) {
                self.handle.post_message(format!("C{chunk}"));
            }
            self.handle.post_message("F");
        }
        Ok(json!({}))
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
            "containerDimensions":{"width":width.get(),"maxHeight":MCP_APP_MAX_HEIGHT},"platform":"web"});
        if let Some(tool) = definition.get() {
            context["toolInfo"] = json!({"tool":tool});
        }
        context
    };
    let sandbox = [
        ("csp", row.app.csp.clone()),
        ("permissions", row.app.permissions.clone()),
    ]
    .into_iter()
    .filter_map(|(key, value)| {
        value
            .filter(Value::is_object)
            .map(|value| (key.into(), value))
    })
    .collect::<serde_json::Map<_, _>>();
    let host = McpAppHost::new(
        generation.clone(),
        env!("CARGO_PKG_VERSION").into(),
        Value::Object(sandbox),
        context(),
    );
    let frame = AppFrame {
        generation,
        host: Rc::new(RefCell::new(host)),
        assets: client.asset_urls(),
        client,
        requests,
        handle: element_ref(),
        owner: TaskOwner::here(),
        server: row.app.server.clone(),
        height: signal(MCP_APP_DEFAULT_HEIGHT),
        closed,
    };
    cleanup({
        let generation = frame.generation.clone();
        move || generation.close()
    });
    effect({
        let frame = frame.clone();
        move || {
            let effects = frame.host.borrow_mut().update_host_context(context());
            frame.apply(effects, false);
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
                    frame.apply(effects, false);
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
    let stopped = signal(false);
    let failed = signal(false);
    let permissions = row.app.allow_attribute();
    let handle = frame.handle;
    let guest = guest_view(handle, src, &title, &permissions, true)
        .h(move || {
            if stopped.get() || failed.get() {
                px(0.0)
            } else {
                px(height.get() as f32)
            }
        })
        .on_layout(move |bounds: &Bounds<Points>| {
            if bounds.size.width.0 > 0.0 {
                width.set(f64::from(bounds.size.width.0));
            }
        })
        .on_load(move |_: &WebNavigation| handle.post_message("T"))
        .on_error({
            let generation = frame.generation.clone();
            move |_: &str| {
                generation.close();
                failed.set(true);
            }
        })
        .on_message(move |message: &str| {
            if message == "X" {
                frame.generation.close();
                stopped.set(true);
            } else {
                frame.receive(message);
            }
        });
    let border = if row.app.prefers_border {
        "w-full rounded-lg border border-border"
    } else {
        "w-full"
    };
    let stopped_title = row.app.server;
    view()
        .app_class(tw(border))
        .child(guest)
        .child(when(
            move || stopped.get(),
            move || {
                text(SharedString::from(format!(
                    "The {stopped_title} app left its page and was stopped"
                )))
                .app_class(tw("text-xs text-muted-foreground"))
            },
        ))
        .child(when(
            move || failed.get(),
            move || unavailable(title.clone()),
        ))
        .into_element()
}
