//! The thread's port discovery list and its session-bound controls.

use std::rc::Rc;

use futures::{StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::{EventKind, EventPayload, prelude::*};
use t3_client::{
    ClientError,
    preview::browser::{BrowserCommandError, ThreadServerAccess},
    types::ThreadKey,
    view_logic::shell::preview_state::local_server_url,
};
use t3_contracts::preview::{
    DiscoveredLocalServer, PreviewSessionSnapshot, PreviewStopLocalServerInput,
};

use super::thread_details_section;
use crate::{
    i18n::{Text, Value, t, tr},
    keys::bindings::Keybindings,
    runtime::{
        services::links::{LinkOpener, link_opener_here, prefers_system_browser},
        tasks::{TaskOwner, watch},
    },
    screens::panel::{PanelHost, workspace_panel_host},
    theme::tw,
    ui::{
        icon::{Icon, icon_with_class},
        toast::{
            ToastOptions, Variant, report_session_refusal, show_unknown_delivery, toast_manager,
        },
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};

pub(super) const PAGE_SIZE: usize = 4;
const ROW_HEIGHT: f32 = 40.0;

pub(super) fn overflow_height(visible: usize, found: usize) -> f64 {
    visible.min(found).saturating_sub(PAGE_SIZE) as f64 * f64::from(ROW_HEIGHT)
}

pub trait ThreadServersBackend {
    fn access(&self) -> LocalBoxStream<'static, Option<ThreadServerAccess>>;
    fn discover(
        &self,
        access: &ThreadServerAccess,
    ) -> LocalBoxStream<'static, Result<Vec<DiscoveredLocalServer>, ClientError>>;
    fn open(
        &self,
        access: ThreadServerAccess,
        url: String,
    ) -> LocalBoxFuture<'static, Result<PreviewSessionSnapshot, BrowserCommandError>>;
    /// `None` when the server cannot be opened outside the app from this client.
    fn external_url(&self, url: &str) -> Option<String>;
    fn stop(
        &self,
        access: ThreadServerAccess,
        input: PreviewStopLocalServerInput,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>>;
}

type Discovery = (ThreadServerAccess, Vec<DiscoveredLocalServer>);

pub(super) fn subscribe(
    service: Rc<dyn ThreadServersBackend>,
    enabled: Memo<bool>,
) -> Signal<Option<Discovery>> {
    let access = signal(None);
    let mut changes = service.access();
    watch(async move {
        while let Some(next) = changes.next().await {
            access.set(next);
        }
    });
    let servers = signal(None);
    effect(move || {
        servers.set(None);
        if !enabled.get() {
            return;
        }
        let Some(access) = access.get() else {
            return;
        };
        let mut updates = service.discover(&access);
        watch(async move {
            while let Some(Ok(list)) = updates.next().await {
                servers.set(Some((access.clone(), list)));
            }
            servers.set(None);
        });
    });
    servers
}

pub(super) fn servers_section(
    key: ThreadKey,
    service: Rc<dyn ThreadServersBackend>,
    discovery: Signal<Option<Discovery>>,
    separated: Prop<bool>,
    owner: TaskOwner,
    stopping: Signal<Option<(u64, u16)>>,
    count: Signal<usize>,
) -> impl IntoElement {
    cleanup(move || {
        let _ = count.try_set(PAGE_SIZE);
    });
    let controls = RowControls {
        key,
        service,
        opener: link_opener_here(),
        keys: use_context::<Keybindings>(),
        panel: workspace_panel_host(),
        owner,
        stopping,
    };
    thread_details_section(
        Text::from("Servers"),
        separated,
        view()
            .child(text(t("Servers")).app_class(tw("px-2.5 pb-1 text-xs font-medium text-muted-foreground")))
            .child(dynamic(move || {
                let (access, servers) = discovery.get()?;
                let visible = count.get();
                let more = servers.len().saturating_sub(visible).min(PAGE_SIZE);
                let page_control = (servers.len() > PAGE_SIZE).then(|| {
                    let (icon, label) = if more == 0 {
                        (Icon::ChevronUp, t("Show less"))
                    } else {
                        (Icon::ChevronDown, tr("Show {count} more", &[("count", Value::Int(more as i64))]))
                    };
                    nsh_base::button()
                        .accessibility_label(label.clone())
                        .app_class(tw("flex w-full items-center gap-2 rounded-lg px-2.5 py-1 text-xs text-muted-foreground hover:bg-accent"))
                        .on_press(move || count.set(if more == 0 { PAGE_SIZE } else { visible + PAGE_SIZE }))
                        .child(icon_with_class(icon, "size-4"))
                        .child(text(label))
                });
                let rows = servers.into_iter().take(visible)
                    .map(|server| controls.row(&access, server))
                    .collect::<Vec<_>>();
                Some(view().child(rows).child(page_control))
            })),
    )
}

struct RowControls {
    key: ThreadKey,
    service: Rc<dyn ThreadServersBackend>,
    opener: LinkOpener,
    keys: Option<Keybindings>,
    panel: PanelHost,
    owner: TaskOwner,
    stopping: Signal<Option<(u64, u16)>>,
}

impl RowControls {
    fn row(
        &self,
        access: &ThreadServerAccess,
        server: DiscoveredLocalServer,
    ) -> impl IntoElement + use<> {
        let address = format!("localhost:{}", server.port);
        let source = t(if server.terminal.is_some() {
            "Terminal"
        } else {
            "Agent"
        });
        let description = server
            .process_name
            .map_or(source.clone(), |name| format!("{source} · {}", name.0));
        let stop = server.pid.filter(|_| access.can_stop).map(|pid| {
            self.stop_control(
                access.clone(),
                &address,
                PreviewStopLocalServerInput {
                    pid,
                    port: server.port,
                },
            )
        });
        view()
            .h(px(ROW_HEIGHT))
            .app_class(tw("flex min-w-0 items-center"))
            .child(self.open_control(access.clone(), server.url.0, address, description))
            .child(stop)
    }

    fn open_control(
        &self,
        access: ThreadServerAccess,
        url: String,
        address: String,
        description: String,
    ) -> impl IntoElement + use<> {
        let open = self.service.clone();
        let thread = self.key.clone();
        let opener = self.opener.clone();
        let (panel, keys) = (self.panel, self.keys);
        // A row naming anything but a local web server is shown, and opens nothing.
        let can_open = access.can_open && local_server_url(&url).is_some();
        let control = nsh_base::button()
            .accessibility_label(tr("Open {url}", &[("url", Value::Text(address.clone()))]))
            .disabled(!can_open)
            .app_class(tw("flex w-full min-w-0 items-center gap-2 rounded-lg px-2.5 py-1 text-left hover:bg-accent"))
            .__listen(EventKind::Press, (move |event: &EventPayload| {
                if !can_open {
                    return;
                }
                let external = open.external_url(&url);
                if prefers_system_browser(event, keys) {
                    match external {
                        Some(external) => opener.open(external),
                        None => report_no_external_address(),
                    }
                    return;
                }
                let preview = open.open(access.clone(), url.clone());
                opener.open_preview_or_external(external, Some((thread.clone(), panel, preview)));
            }).into())
            .child(icon_with_class(Icon::Globe, "size-4 shrink-0 text-muted-foreground"))
            .child(view()
                .app_class(tw("flex min-w-0 flex-col"))
                .child(text(address).app_class(tw("truncate text-sm font-medium")))
                .child(text(description).app_class(tw("truncate text-2xs text-muted-foreground"))));
        view()
            .app_class(tw("min-w-0 flex-1"))
            .child(control)
            .tooltip(tooltip(
                tooltip_create_handle(),
                TooltipOptions {
                    side: Placement::Left,
                    delay: Some(200.0),
                    ..Default::default()
                },
                text(t(if os() == nsh_core::platform::Os::MacOs {
                    "Open in the browser panel. ⌘-click for your browser."
                } else {
                    "Open in the browser panel. Ctrl-click for your browser."
                })),
            ))
    }

    fn stop_control(
        &self,
        access: ThreadServerAccess,
        address: &str,
        input: PreviewStopLocalServerInput,
    ) -> impl IntoElement + use<> {
        let service = self.service.clone();
        let (stopping, owner) = (self.stopping, self.owner);
        let target = (input.pid, input.port);
        view().child(nsh_base::button()
            .accessibility_label(tr("Stop {url}", &[("url", Value::Text(address.to_owned()))]))
            .disabled(move || stopping.get().is_some())
            .app_class(tw("flex size-6 shrink-0 items-center justify-center rounded-md text-error-foreground hover:bg-accent"))
            .on_press(move || {
                if stopping.get_untracked().is_some() {
                    return;
                }
                stopping.set(Some(target));
                let request = service.stop(access.clone(), input.clone());
                owner.spawn(async move {
                    let result = request.await;
                    stopping.set(None);
                    report_stop_result(result);
                });
            })
            .child(dynamic(move || {
                icon_with_class(
                    if stopping.get() == Some(target) { Icon::LoaderCircle } else { Icon::Square },
                    "size-3",
                )
            })))
            .tooltip(tooltip(
                tooltip_create_handle(),
                TooltipOptions::default(),
                text(t("Stop server")),
            ))
    }
}

fn report_no_external_address() {
    toast_manager().add(ToastOptions {
        variant: Variant::Error,
        title: Text::from("Unable to open in browser"),
        description: Some(Text::from(
            "This server is not directly reachable from this device.",
        )),
        ..Default::default()
    });
}

pub(super) fn report_stop_result(result: Result<(), ClientError>) {
    let Err(error) = result else { return };
    if matches!(error, ClientError::DeliveryUnknown) {
        show_unknown_delivery();
    } else if !report_session_refusal(&error) {
        toast_manager().add(ToastOptions {
            variant: Variant::Error,
            title: Text::from("Could not stop server"),
            description: Some(Text::content(error.to_string())),
            ..Default::default()
        });
    }
}
