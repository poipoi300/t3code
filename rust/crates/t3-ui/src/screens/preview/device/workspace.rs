//! An open device: the mirror, its rail and its tools. Port of `DeviceWorkspace.tsx`.

use super::{
    Panel,
    controls::{self, Controls},
    fold::fold_controls,
    mirror::{self, Mirror},
    rail::{Rail, rail},
    tools::{Tools, tools_panel},
    view::stream_view,
};
use crate::{runtime::tasks::watch, theme::tw};
use nsh_core::prelude::*;
use std::{rc::Rc, time::Duration};
use t3_client::{
    device_stream::hub_api::AxElement, platform::Platform, preview::device::DeviceAccess,
};
use t3_contracts::device::{DeviceHostKind, DevicePlatform, DeviceSummary};

/// The host an open device runs on, as the panel knows it.
pub(super) struct WorkspaceHost {
    pub label: String,
    pub kind: Option<DeviceHostKind>,
    /// What the host reported while ready, shown in the tools.
    pub diagnostics: Option<String>,
}

pub(super) fn workspace<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    access: DeviceAccess,
    device: DeviceSummary,
    host: WorkspaceHost,
    on_close: Rc<dyn Fn()>,
    on_power_off: Rc<dyn Fn()>,
) -> impl IntoElement {
    let WorkspaceHost {
        label: host_label,
        kind: host_kind,
        diagnostics: host_diagnostics,
    } = host;
    let simlock = host_kind == Some(DeviceHostKind::Simlock);
    let runs_host_commands = matches!(host_kind, Some(DeviceHostKind::Local | DeviceHostKind::Ssh));
    let visible = move || panel.selected();
    let mirror: Mirror = mirror::start(panel, access.clone(), device.clone(), simlock, visible);
    let controls: Controls = controls::start(panel, access.clone(), device.clone(), move || {
        visible() && runs_host_commands
    });
    let tools_open = signal(false);
    let ax_overlay = signal(false);
    let ax_elements =
        ax_overlay_elements(panel, access.clone(), device.clone(), mirror, move || {
            ax_overlay.get() && visible()
        });
    let screenshot_pending = signal(false);
    let screenshot_error = signal(None::<String>);
    let capture = {
        let (access, device) = (access.clone(), device.clone());
        Rc::new(move || {
            // A capture always finishes, even if the panel hides meanwhile; the user asked for it.
            let Some(hub) = mirror.hub.get_untracked() else {
                return;
            };
            if screenshot_pending.get_untracked() || !visible() {
                return;
            }
            screenshot_pending.set(true);
            screenshot_error.set(None);
            let (access, device) = (access.clone(), device.clone());
            panel.tasks.spawn(async move {
                let selected = untracked(|| panel.selected()).then(|| panel.thread.get());
                let service = panel.service.get();
                let result = service
                    .save_screenshot(&access, selected.as_ref(), hub, &device)
                    .await;
                let _ = screenshot_pending.try_set(false);
                if let Err(error) = result {
                    if error.unauthorized() {
                        let _ = mirror.revision.try_set(mirror.revision.get_untracked() + 1);
                    }
                    let _ = screenshot_error.try_set(Some(error.message));
                }
            });
        }) as Rc<dyn Fn()>
    };
    let description = format!("{host_label} · {}", device.version);
    let can_operate = access.can_operate;
    let rail_element = rail(Rail {
        panel,
        access: access.clone(),
        device: device.clone(),
        host_kind,
        mirror,
        controls,
        tools_open,
        screenshot_pending,
        on_screenshot: capture,
        on_close,
        on_power_off,
        folding: (device.platform == DevicePlatform::Android)
            .then(|| fold_controls(panel, mirror, access.clone(), device.clone(), visible)),
    });
    let column = view()
        .app_class(tw("relative flex min-h-0 min-w-0 flex-1 flex-col"))
        .child(dynamic(move || {
            screenshot_error
                .get()
                .or_else(|| (!tools_open.get()).then(|| controls.error.get()).flatten())
                .map(|message| {
                    text(message)
                        .role(AccessibilityRole::Alert)
                        .app_class(tw("px-3 py-2 text-xs text-destructive"))
                })
        }))
        .child(
            view()
                .app_class(tw("relative flex min-h-0 flex-1"))
                .child(stream_view(
                    panel,
                    mirror,
                    device.clone(),
                    description,
                    can_operate,
                    ax_elements,
                ))
                .child(rail_element),
        );
    // The tools sit beside the mirror, as the panel's `@[700px]:static` layout places them.
    view()
        .app_class(tw("relative flex min-h-0 min-w-0 flex-1"))
        .child(column)
        .child(when(
            move || tools_open.get() && runs_host_commands,
            move || {
                tools_panel(Tools {
                    panel,
                    access: access.clone(),
                    device: device.clone(),
                    controls,
                    host_diagnostics: host_diagnostics.clone(),
                    ax_overlay,
                    hub_ready: Rc::new(move || mirror.hub.with(Option::is_some)),
                    on_close: Rc::new(move || tools_open.set(false)),
                })
            },
        ))
}

/// `AX_POLL_INTERVAL_MS`: the overlay re-reads the tree this long after the last answer.
const AX_POLL: Duration = Duration::from_secs(2);

/// The accessibility frames over the mirror, read while `enabled` holds and the mirror has a hub
/// ticket. A failed read draws nothing, as the browser's `getOrElse` does.
fn ax_overlay_elements<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    access: DeviceAccess,
    device: t3_contracts::device::DeviceSummary,
    mirror: Mirror,
    enabled: impl Fn() -> bool + 'static,
) -> Signal<Vec<AxElement>> {
    let elements = signal(Vec::new());
    effect(move || {
        let hub = mirror.hub.get();
        elements.set(Vec::new());
        let (true, Some(hub)) = (enabled(), hub) else {
            return;
        };
        let (access, device) = (access.clone(), device.clone());
        let task = watch(async move {
            loop {
                let selected = untracked(|| panel.selected()).then(|| panel.thread.get());
                let service = panel.service.get();
                let tree = service
                    .ax_tree(&access, selected.as_ref(), hub.clone(), &device)
                    .await;
                elements.set(tree.map(|tree| tree.elements).unwrap_or_default());
                timer(AX_POLL).await;
            }
        });
        cleanup(move || task.cancel());
    });
    elements
}
