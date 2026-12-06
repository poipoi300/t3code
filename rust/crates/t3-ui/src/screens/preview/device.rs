//! The Device tab, from discovering hosts to opening a thread's device session.
mod controls;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
#[path = "device/panel_tests.rs"]
mod device_panel;
mod fold;
mod layout;
mod mirror;
mod rail;
mod setup;
mod tools;
mod view;
mod workspace;

use crate::{
    i18n::{Text, Value, t, tr},
    runtime::tasks::{TaskOwner, watch},
    screens::panel::{
        Action, PanelHost, PanelRegistration, SurfaceContent, SurfaceContext, SurfaceKind,
    },
    state::nav::Navigator,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::{Icon, icon_with_class},
        popover::{PopoverOptions, popover, popover_create_handle, popover_trigger},
        scroll_area::scroll_area,
        skeleton::{SpinnerSize, Tone, spinner},
        wizard::discovery_list,
    },
};
use futures::StreamExt;
use nsh_core::prelude::*;
use std::rc::Rc;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    preview::device::{
        DeviceAccess, DevicePreview, android_discovery_uncertain, can_retry_host, hosts,
        hub_readiness, incomplete_listings,
    },
    types::ThreadKey,
    view_logic::shell::panels::{DeviceTarget, Surface},
};
use t3_contracts::device::{
    DeviceConfigureInput, DeviceHostId, DeviceHostKind, DeviceHostStatus, DevicePlatform,
    DeviceServiceState, DeviceSession, DeviceSummary,
};

pub fn registration<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    host: PanelHost,
) -> PanelRegistration {
    let client = client.clone();
    PanelRegistration::new(
        SurfaceKind::Device,
        Prop::new(None::<Text>),
        move |key| host.apply(&key, Action::Open("device".into())),
        move |context| panel(client.device_preview(context.thread.clone()), context).into_element(),
    )
}

#[derive(Clone, PartialEq, Eq)]
enum Connection {
    Waiting,
    Restricted,
    Ready(DeviceAccess),
}

impl Connection {
    fn read<P: Platform + Clone + 'static>(service: &DevicePreview<P>) -> Self {
        match service.access() {
            Ok(access) => Self::Ready(access),
            Err(ClientError::PermissionDenied { .. }) => Self::Restricted,
            Err(_) => Self::Waiting,
        }
    }
}

#[derive(Clone, PartialEq)]
struct Frame {
    access: DeviceAccess,
    state: Rc<DeviceServiceState>,
}

#[derive(Clone, PartialEq)]
enum Command {
    List,
    RetryHost(DeviceHostId),
    Configure(DeviceConfigureInput),
    Open(DeviceSummary),
    Close(DeviceSession),
    Shutdown(DeviceSummary),
}

impl Command {
    fn may_run(&self, state: &DeviceServiceState) -> bool {
        match self {
            Self::Open(device) | Self::Shutdown(device) => state.devices.contains(device),
            Self::Close(session) => state.sessions.contains(session),
            Self::List | Self::RetryHost(_) | Self::Configure(_) => true,
        }
    }
}

#[derive(Clone, PartialEq)]
struct Pending {
    access: DeviceAccess,
    command: Command,
}

struct Panel<P: Platform + Clone + 'static> {
    service: Stored<DevicePreview<P>>,
    thread: Stored<ThreadKey>,
    surface: Memo<Option<Surface>>,
    visible: Memo<bool>,
    navigator: Option<Navigator>,
    host: PanelHost,
    tasks: TaskOwner,
    connection: Signal<Connection>,
    frame: Signal<Option<Frame>>,
    retries: Signal<u32>,
    load_error: Signal<Option<String>>,
    pending: Signal<Option<Pending>>,
    error: Signal<Option<String>>,
    dismissed: Signal<Vec<Diagnostic>>,
}

impl<P: Platform + Clone + 'static> Copy for Panel<P> {}
impl<P: Platform + Clone + 'static> Clone for Panel<P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P: Platform + Clone + 'static> Panel<P> {
    fn new(service: DevicePreview<P>, context: SurfaceContext) -> Self {
        Self {
            connection: signal(Connection::read(&service)),
            service: stored(service),
            thread: stored(context.thread),
            surface: context.surface,
            visible: context.visible,
            navigator: use_context::<Navigator>(),
            host: context.host,
            tasks: TaskOwner::here(),
            frame: signal(None),
            retries: signal(0),
            load_error: signal(None),
            pending: signal(None),
            error: signal(None),
            dismissed: signal(Vec::new()),
        }
    }

    fn selected(self) -> bool {
        self.visible.get()
            && self.navigator.is_none_or(|nav| {
                nav.stack.with(|stack| {
                    stack.last().and_then(|route| route.thread()) == Some(&self.thread.get())
                })
            })
    }

    fn current_frame(self) -> Option<Frame> {
        if !self.selected() {
            return None;
        }
        self.frame.get().filter(|frame| {
            self.connection
                .with(|connection| connection == &Connection::Ready(frame.access.clone()))
                && self
                    .service
                    .with(|service| service.is_current(&frame.access))
        })
    }

    fn dismiss(self, keep_open: bool) {
        if let Some(surface) = self.surface.get_untracked() {
            let thread = self.thread.get();
            self.host.apply(&thread, Action::CloseSurface(surface.id));
            if keep_open {
                self.host.apply(&thread, Action::Show);
            }
        }
    }

    fn accepts_stream(self, access: &DeviceAccess) -> bool {
        untracked(|| self.selected()) && self.service.with(|service| service.is_current(access))
    }

    fn receive_state(
        self,
        access: &DeviceAccess,
        next: Result<DeviceServiceState, ClientError>,
    ) -> bool {
        if !self.accepts_stream(access) {
            return false;
        }
        match next {
            Ok(state) => {
                self.dismissed.update(|dismissed| {
                    dismissed.retain(|item| diagnostics(&state).any(|current| &current == item));
                });
                self.frame.set(Some(Frame {
                    access: access.clone(),
                    state: Rc::new(state),
                }));
                true
            }
            Err(error) => {
                self.load_error.set(Some(match error {
                    ClientError::Unsupported(_) => t("The environment request failed."),
                    error => error.to_string(),
                }));
                false
            }
        }
    }

    fn run(self, access: DeviceAccess, command: Command) {
        if self.pending.with_untracked(Option::is_some) {
            return;
        }
        self.error.set(None);
        self.pending.set(Some(Pending {
            access: access.clone(),
            command: command.clone(),
        }));
        self.tasks.spawn(async move {
            let frame = untracked(|| self.current_frame());
            let Some(frame) =
                frame.filter(|frame| frame.access == access && command.may_run(&frame.state))
            else {
                self.finish(Err(ClientError::SessionChanged));
                return;
            };
            let thread = self.thread.get();
            let selected = Some(&thread);
            let service = self.service.get();
            let result = match command {
                Command::List => service.list(&frame.access, selected).await,
                Command::RetryHost(host) => {
                    service
                        .retry_host(&access, selected, &frame.state, host)
                        .await
                }
                Command::Configure(input) => {
                    service.configure(&frame.access, selected, input).await
                }
                Command::Open(device) => {
                    let name = device.name.0.clone();
                    service
                        .open(&frame.access, selected, device)
                        .await
                        .map(|session| {
                            if untracked(|| self.selected()) && service.is_current(&frame.access) {
                                self.host.apply(
                                    &thread,
                                    Action::OpenDevice {
                                        target: DeviceTarget {
                                            host_id: session.host_id.0,
                                            device_id: session.device_id.0,
                                            platform: match session.platform {
                                                DevicePlatform::Ios => "ios",
                                                DevicePlatform::Android => "android",
                                            }
                                            .into(),
                                            name,
                                        },
                                        automatic: false,
                                    },
                                );
                            }
                        })
                }
                Command::Close(session) => service
                    .close(&frame.access, selected, session)
                    .await
                    .map(|()| {
                        if untracked(|| self.selected()) && service.is_current(&frame.access) {
                            self.dismiss(false);
                        }
                    }),
                Command::Shutdown(device) => {
                    service.shutdown(&frame.access, selected, device).await
                }
            };
            self.finish(result);
        });
    }

    fn finish(self, result: Result<(), ClientError>) {
        if self.pending.try_set(None) {
            self.error.set(result.err().map(|error| error.to_string()));
        }
    }
}

fn panel<P: Platform + Clone + 'static>(
    service: DevicePreview<P>,
    context: SurfaceContext,
) -> impl IntoElement {
    let mut changes = service.changes();
    let panel = Panel::new(service, context);
    watch(async move {
        while changes.next().await.is_some() {
            panel
                .connection
                .set(panel.service.with(|service| Connection::read(service)));
        }
    });
    effect(move || {
        let _ = panel.retries.get();
        panel.frame.set(None);
        panel.load_error.set(None);
        panel.dismissed.set(Vec::new());
        if !panel.selected() {
            return;
        }
        let Connection::Ready(access) = panel.connection.get() else {
            return;
        };
        let mut states = panel.service.with(|service| service.state(&access));
        watch(async move {
            while let Some(next) = states.next().await {
                if !panel.receive_state(&access, next) {
                    return;
                }
            }
            if panel.frame.with_untracked(Option::is_none) && panel.accepts_stream(&access) {
                panel
                    .load_error
                    .set(Some(t("The environment request failed.")));
            }
        });
    });

    let probe = computed(move || {
        panel
            .current_frame()
            .filter(|frame| frame.state.host_status != DeviceHostStatus::Disabled)
            .map(|frame| frame.access)
    });
    effect(move || {
        if let Some(access) = probe.get() {
            watch(async move {
                let selected = untracked(|| panel.selected()).then(|| panel.thread.get());
                // A mount probe is read-only and publishes through the state stream.
                let _ = panel.service.get().list(&access, selected.as_ref()).await;
            });
        }
    });

    let needs_setup = computed(move || {
        panel.current_frame().is_some_and(|frame| {
            !frame.state.onboarding_completed
                || frame.state.host_status == DeviceHostStatus::Disabled
        })
    });
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(when(
            move || needs_setup.get(),
            move || setup::wizard(panel),
        ))
        .child(when(
            move || !needs_setup.get(),
            move || {
                view()
                    .app_class(tw("flex min-h-0 flex-1 flex-col"))
                    .child(dynamic(move || {
                        panel
                            .error
                            .get()
                            .map(|error| notice(error, move || panel.error.set(None)))
                    }))
                    .child(dynamic(move || panel_body(panel)))
            },
        ))
}

fn panel_body<P: Platform + Clone + 'static>(panel: Panel<P>) -> AnyElement {
    let Some(frame) = panel.current_frame() else {
        let error = if panel.connection.get() == Connection::Restricted {
            Some(t("The environment request failed."))
        } else {
            panel.load_error.get()
        };
        return loading(
            t("Devices"),
            None,
            error.clone().unwrap_or_else(|| t("Finding devices…")),
            error.is_some(),
            (error.is_some() && panel.connection.get() != Connection::Restricted)
                .then(|| action("Retry", move || panel.retries.update(|n| *n += 1)).into_element()),
        )
        .into_element();
    };
    let state = &frame.state;
    let target = panel
        .surface
        .get()
        .and_then(|surface| match surface.content {
            SurfaceContent::Device { target, .. } => target,
            _ => None,
        });
    let active = target.and_then(|target| {
        let session = state.sessions.iter().find(|session| {
            session.host_id.0 == target.host_id && session.device_id.0 == target.device_id
        })?;
        let device = state
            .devices
            .iter()
            .find(|device| device.host_id == session.host_id && device.id == session.device_id)?;
        Some((session.clone(), device.clone()))
    });
    let booting = state
        .booting_devices
        .as_ref()
        .and_then(Option::as_ref)
        .filter(|items| !items.is_empty());
    let (ready, busy) = hub_readiness(state);
    let pending_device = panel
        .pending
        .get()
        .and_then(|pending| match pending.command {
            Command::Open(device) if pending.access == frame.access => Some(device),
            _ => None,
        });
    let content = if let Some((session, device)) = &active {
        active_device(panel, &frame, session.clone(), device).into_element()
    } else if busy || pending_device.is_some() {
        let name = pending_device
            .as_ref()
            .map_or_else(|| t("Devices"), |device| device.name.0.clone());
        let description = pending_device
            .as_ref()
            .map(|device| format!("{} · {}", host_label(state, device), device.version));
        let message = match pending_device {
            Some(device) if device.booted => t("Opening device…"),
            Some(_) => t("Starting device…"),
            None if state.host_status == DeviceHostStatus::Installing => state
                .host_status_detail
                .clone()
                .flatten()
                .unwrap_or_else(|| t("Installing device support…")),
            None => t("Finding devices…"),
        };
        loading(name, description, message, false, None).into_element()
    } else {
        device_list(panel, &frame, ready).into_element()
    };
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child((active.is_none()).then(|| {
            let dismissed = panel.dismissed.get();
            view().child(
                diagnostics(state)
                    .filter(|item| !dismissed.contains(item))
                    .map(|item| diagnostic(panel, frame.access.clone(), item).into_element())
                    .collect::<Vec<_>>(),
            )
        }))
        .child(host_progress(panel, state, &frame.access))
        .child(booting.map(|devices| {
            let names = devices
                .iter()
                .map(|device| device.name.as_ref())
                .collect::<Vec<_>>()
                .join(", ");
            text(tr(
                "Starting {devices}… This can take a minute.",
                &[("devices", Value::Text(names))],
            ))
            .role(AccessibilityRole::Summary)
            .app_class(tw("border-b px-3 py-2 text-xs text-muted-foreground"))
        }))
        .child(content)
        .into_element()
}

fn host_progress<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    state: &DeviceServiceState,
    access: &DeviceAccess,
) -> Vec<AnyElement> {
    if state.host_status == DeviceHostStatus::Disabled {
        return Vec::new();
    }
    hosts(state).filter_map(|host| {
        let status = state.host_statuses.get(&host.id)?;
        let fallback = match status.status {
            DeviceHostStatus::Installing => "Installing device tools…",
            DeviceHostStatus::Starting => "Starting device tools…",
            DeviceHostStatus::Failed => "Device support could not start.",
            _ => return None,
        };
        let detail = status.detail.clone().flatten().unwrap_or_else(|| t(fallback));
        let failed = status.status == DeviceHostStatus::Failed;
        Some(view().role(if failed { AccessibilityRole::Alert } else { AccessibilityRole::Summary })
            .app_class(tw("m-2 flex items-start gap-3 rounded-md border border-border/60 px-3 py-2 text-xs"))
            .child(view().app_class(tw("flex min-w-0 flex-1 flex-col"))
                .child(text(host.label.0.clone()).app_class(tw("font-medium")))
                .child(text(detail).app_class(tw("text-muted-foreground")))
                .child(failed.then(|| text(t("Check the host connection and network access, then retry. Your device settings are saved."))
                    .app_class(tw("mt-1 text-muted-foreground")))))
            .child(can_retry_host(state, &host.id).then(|| {
                let target = host.id.clone();
                let access = access.clone();
                let writable = access.can_operate;
                let retrying = panel.pending.with(|pending| pending.as_ref().is_some_and(|pending| {
                    matches!(&pending.command, Command::RetryHost(id) if id == &target)
                }));
                button(ButtonContent::Label(t(if retrying { "Retrying…" } else { "Retry" })),
                    ButtonVariant::Outline, ButtonSize::Compact,
                    move || !writable || panel.pending.with(Option::is_some),
                    move || panel.run(access.clone(), Command::RetryHost(target.clone())))
            }))
            .into_element())
    }).collect()
}

fn active_device<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    frame: &Frame,
    session: DeviceSession,
    device: &DeviceSummary,
) -> impl IntoElement {
    let access = frame.access.clone();
    let host = hosts(&frame.state).find(|host| host.id == device.host_id);
    let host_kind = host.map(|host| host.kind.clone());
    let host_label = host.map_or_else(|| t("Device host"), |host| host.label.0.clone());
    let power_off = {
        let access = access.clone();
        Rc::new(move || panel.run(access.clone(), Command::Close(session.clone())))
    };
    let host_diagnostics = diagnostics(&frame.state)
        .find(|item| item.id == device.host_id.0)
        .map(|item| item.detail);
    workspace::workspace(
        panel,
        access,
        device.clone(),
        workspace::WorkspaceHost {
            label: host_label,
            kind: host_kind,
            diagnostics: host_diagnostics,
        },
        Rc::new(move || panel.dismiss(false)),
        power_off,
    )
}

fn device_list<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    frame: &Frame,
    ready: bool,
) -> impl IntoElement {
    let state = &frame.state;
    let failed = state.host_status == DeviceHostStatus::Failed;
    let show_android_hint = ready
        && !android_discovery_uncertain(state)
        && !state
            .devices
            .iter()
            .any(|device| device.platform == DevicePlatform::Android)
        && !hosts(state).any(|host| {
            host.platforms
                .iter()
                .any(|platform| platform.platform == DevicePlatform::Android && !platform.available)
        });
    let groups = [DevicePlatform::Ios, DevicePlatform::Android]
        .into_iter()
        .filter_map(|platform| {
            let mut devices: Vec<_> = state
                .devices
                .iter()
                .filter(|device| device.platform == platform)
                .collect();
            devices.sort_by_cached_key(|device| (!device.booted, device.name.0.to_lowercase()));
            (ready && !devices.is_empty()).then(|| {
                let title = if platform == DevicePlatform::Ios {
                    "iOS Simulators"
                } else {
                    "Android Emulators"
                };
                view()
                    .app_class(tw("flex flex-col gap-3"))
                    .child(
                        view()
                            .app_class(tw("flex items-center gap-2 text-muted-foreground"))
                            .child(icon_with_class(Icon::Smartphone, "size-4"))
                            .child(
                                text(t(title))
                                    .role(AccessibilityRole::Header)
                                    .app_class(tw("text-sm font-medium")),
                            ),
                    )
                    .child(discovery_list(
                        devices
                            .into_iter()
                            .map(|device| device_row(panel, frame, device.clone()).into_element())
                            .collect(),
                    ))
                    .into_element()
            })
        })
        .collect::<Vec<_>>();
    let list = frame.access.clone();
    let refresh_disabled = move || panel.pending.with(Option::is_some);
    scroll_area(false, view()
        .app_class(tw(if state.devices.is_empty() {
            "mx-auto flex min-h-full w-full max-w-xl flex-col items-center justify-center gap-6 px-5 py-8"
        } else {
            "mx-auto flex w-full max-w-xl flex-col gap-6 px-5 py-8"
        }))
        .child(state.devices.is_empty().then(|| {
            view().app_class(tw("flex flex-col items-center gap-3 text-muted-foreground"))
                .child(icon_with_class(Icon::Smartphone, "size-6 opacity-60"))
                .child(text(if failed {
                    state.host_status_detail.clone().flatten().unwrap_or_else(|| t("The device hub failed to start."))
                } else {
                    t("No simulators or emulators were found on this environment.")
                }).focusable(failed).app_class(tw("max-w-sm text-center text-sm")))
        }))
        .child(groups)
        .child(show_android_hint.then(|| text(t("No Android virtual devices found. Create one in Android Studio's Device Manager, then refresh."))
            .app_class(tw("max-w-sm text-xs text-muted-foreground"))))
        .child(view().items_start().child(button(ButtonContent::Label(t("Refresh devices")), ButtonVariant::Outline, ButtonSize::Sm,
            refresh_disabled, move || panel.run(list.clone(), Command::List)))))
}

fn device_row<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    frame: &Frame,
    device: DeviceSummary,
) -> impl IntoElement {
    let open = device.booted;
    let name = device.name.0.clone();
    let description = format!(
        "{} · {} · {}",
        host_label(&frame.state, &device),
        device.version,
        t(if open { "Running" } else { "Stopped" })
    );
    let label = tr(
        if open {
            "Open {device}"
        } else {
            "Start {device}"
        },
        &[("device", Value::Text(name.clone()))],
    );
    let access = frame.access.clone();
    let can_operate = access.can_operate;
    let open_device = device.clone();
    let open_access = access.clone();
    let disabled = move || !can_operate || panel.pending.with(Option::is_some);
    view().app_class(tw("flex items-center gap-3 px-3 py-3"))
        .child(view().app_class(tw("flex size-8 shrink-0 items-center justify-center rounded-md border border-border/60"))
            .child(icon_with_class(Icon::Smartphone, "size-4")))
        .child(view().app_class(tw("flex min-w-0 flex-1 flex-col"))
            .child(text(name.clone()).app_class(tw("truncate text-sm font-medium")))
            .child(text(description).app_class(tw("truncate text-xs text-muted-foreground"))))
        .child(button(
            ButtonContent::Custom {
                label,
                child: view().app_class(tw("flex items-center gap-2"))
                    .child(icon_with_class(if open { Icon::ArrowUpRight } else { Icon::Play }, "size-4"))
                    .child(text(t(if open { "Open" } else { "Start" }))).into_element(),
            },
            ButtonVariant::Outline,
            ButtonSize::Sm,
            disabled,
            move || panel.run(open_access.clone(), Command::Open(open_device.clone())),
        ))
        .child(open.then(|| button(
            ButtonContent::Icon {
                icon: Icon::Power,
                label: tr("Power off {device}", &[("device", Value::Text(name))]),
            },
            ButtonVariant::Outline,
            ButtonSize::IconSm,
            disabled,
            move || panel.run(access.clone(), Command::Shutdown(device.clone())),
        )))
}

fn host_label<'a>(
    state: &'a DeviceServiceState,
    device: &DeviceSummary,
) -> std::borrow::Cow<'a, str> {
    hosts(state)
        .find(|host| host.id == device.host_id)
        .map_or_else(
            || t("Device host").into(),
            |host| host.label.as_ref().into(),
        )
}

fn loading(
    name: String,
    description: Option<String>,
    message: String,
    error: bool,
    actions: Option<AnyElement>,
) -> impl IntoElement {
    loading_at(name, description, message, error, actions, false)
}

/// `DeviceLoadingView`; `stream` is its second stage, connecting video to an open device.
fn loading_at(
    name: String,
    description: Option<String>,
    message: String,
    error: bool,
    actions: Option<AnyElement>,
    stream: bool,
) -> impl IntoElement {
    let opening = (actions.is_none() || stream) && !error;
    view().role(if error { AccessibilityRole::Alert } else { AccessibilityRole::Summary })
        .app_class(tw("flex min-h-0 flex-1 items-center justify-center bg-background px-6 py-10"))
        .child(view().app_class(tw("flex max-w-sm flex-col items-center gap-3"))
            .child(view().app_class(tw("flex size-12 items-center justify-center rounded-xl border bg-muted/30"))
                .child(icon_with_class(Icon::Smartphone, "size-6 text-muted-foreground")))
            .child(view().app_class(tw("flex flex-col items-center gap-1"))
                .child(text(name).app_class(tw("text-sm font-medium")))
                .child(description.map(|description| text(description).app_class(tw("text-xs text-muted-foreground")))))
            .child(view().app_class(tw("flex items-center gap-2 text-xs text-muted-foreground"))
                .child(opening.then(|| spinner(SpinnerSize::Xs, Tone::Muted)))
                .child(text(message)))
            .child(actions)
            .child(opening.then(|| view().label(t(if stream { "Step 2 of 2: connect video" } else { "Step 1 of 2: open device" })).app_class(tw("flex w-24 gap-1"))
                .child(view().app_class(tw("h-1 flex-1 rounded-full bg-foreground/60")))
                .child(view().app_class(tw(if stream { "h-1 flex-1 rounded-full bg-foreground/60" } else { "h-1 flex-1 rounded-full bg-muted" }))))))
}

fn action(label: &str, press: impl Fn() + 'static) -> impl IntoElement {
    button(
        ButtonContent::Label(t(label)),
        ButtonVariant::Outline,
        ButtonSize::Sm,
        || false,
        press,
    )
}

fn notice(error: String, dismiss: impl Fn() + 'static) -> impl IntoElement {
    view()
        .role(AccessibilityRole::Alert)
        .app_class(tw(
            "flex items-start gap-2 border-b bg-destructive/5 px-3 py-2 text-xs text-destructive",
        ))
        .child(icon_with_class(Icon::CircleAlert, "mt-1 size-3.5 shrink-0"))
        .child(
            view()
                .focusable(true)
                .select_text()
                .app_class(tw("min-w-0 flex-1"))
                .child(text(t(&error))),
        )
        .child(button(
            ButtonContent::Icon {
                icon: Icon::X,
                label: t("Dismiss device error"),
            },
            ButtonVariant::Ghost,
            ButtonSize::IconXs,
            || false,
            dismiss,
        ))
}

#[derive(Clone, PartialEq)]
struct Diagnostic {
    id: String,
    label: String,
    detail: String,
    incomplete: Vec<DevicePlatform>,
}

fn diagnostics(state: &DeviceServiceState) -> impl Iterator<Item = Diagnostic> {
    hosts(state).filter_map(|host| {
        let status = state.host_statuses.get(&host.id);
        let detail = status
            .and_then(|status| status.detail.as_ref()?.as_ref())
            .or_else(|| {
                (host.kind == DeviceHostKind::Local)
                    .then_some(state.host_status_detail.as_ref()?.as_ref())
                    .flatten()
            })?;
        (status.map_or(&state.host_status, |status| &status.status) == &DeviceHostStatus::Ready)
            .then(|| Diagnostic {
                id: host.id.0.clone(),
                label: host.label.0.clone(),
                detail: detail.clone(),
                incomplete: incomplete_listings(status).collect(),
            })
    })
}

fn diagnostic<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    access: DeviceAccess,
    item: Diagnostic,
) -> impl IntoElement {
    let has_retry = !item.incomplete.is_empty();
    let host = Value::Text(item.label.clone());
    let summary = match item.incomplete.as_slice() {
        [] => tr(
            "Device discovery on {host} reported a warning.",
            &[("host", host)],
        ),
        [platform] => tr(
            "{platform} list on {host} may be incomplete.",
            &[
                ("platform", Value::Text(t(platform_name(platform)))),
                ("host", host),
            ],
        ),
        _ => tr(
            "iOS and Android lists on {host} may be incomplete.",
            &[("host", host)],
        ),
    };
    let handle = popover_create_handle();
    let details = tr(
        "Details for {host}",
        &[("host", Value::Text(item.label.clone()))],
    );
    let dismiss = tr(
        "Dismiss device warning for {host}",
        &[("host", Value::Text(item.label.clone()))],
    );
    let detail = item.detail.clone();
    view()
        .role(AccessibilityRole::Summary)
        .app_class(tw(
            "flex flex-wrap items-center gap-2 border-b px-3 py-1 text-xs text-muted-foreground",
        ))
        .child(icon_with_class(
            Icon::CircleAlert,
            "size-3.5 shrink-0 text-warning-foreground",
        ))
        .child(text(summary).app_class(tw("min-w-0 flex-1")))
        .child(has_retry.then(|| {
            button(
                ButtonContent::Custom {
                    label: tr(
                        "Retry device discovery on {host}",
                        &[("host", Value::Text(item.label.clone()))],
                    ),
                    child: text(t("Retry")).into_element(),
                },
                ButtonVariant::Ghost,
                ButtonSize::Xs,
                move || panel.pending.with(Option::is_some),
                move || panel.run(access.clone(), Command::List),
            )
        }))
        .child(popover(
            handle,
            PopoverOptions::default(),
            popover_trigger(
                handle,
                Text::content(details),
                || false,
                text(t("Details")).app_class(tw("px-2 text-xs")),
            ),
            move || {
                text(detail.clone())
                    .app_class(tw("font-mono text-xs text-muted-foreground"))
                    .into_element()
            },
        ))
        .child(button(
            ButtonContent::Icon {
                icon: Icon::X,
                label: dismiss,
            },
            ButtonVariant::Ghost,
            ButtonSize::IconXs,
            || false,
            move || panel.dismissed.update(|items| items.push(item.clone())),
        ))
}

fn platform_name(platform: &DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => "iOS",
        DevicePlatform::Android => "Android",
    }
}
