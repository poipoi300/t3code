//! An open device: the mirror, its rail and its tools. Port of `DeviceWorkspace.tsx`.

use super::{
    Panel,
    controls::{self, Controls},
    fold::fold_controls,
    mirror::{self, Mirror},
    rail::{Rail, rail},
    view::stream_view,
};
use crate::theme::tw;
use nsh_core::prelude::*;
use std::rc::Rc;
use t3_client::{platform::Platform, preview::device::DeviceAccess};
use t3_contracts::device::{DeviceHostKind, DevicePlatform, DeviceSummary};

pub(super) fn workspace<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    access: DeviceAccess,
    device: DeviceSummary,
    host_label: String,
    host_kind: Option<DeviceHostKind>,
    on_close: Rc<dyn Fn()>,
    on_power_off: Rc<dyn Fn()>,
) -> impl IntoElement {
    let simlock = host_kind == Some(DeviceHostKind::Simlock);
    let runs_host_commands = matches!(host_kind, Some(DeviceHostKind::Local | DeviceHostKind::Ssh));
    let visible = move || panel.selected();
    let mirror: Mirror = mirror::start(panel, access.clone(), device.clone(), simlock, visible);
    let controls: Controls = controls::start(panel, access.clone(), device.clone(), move || {
        visible() && runs_host_commands
    });
    let tools_open = signal(false);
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
    view()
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
                .child(stream_view(panel, mirror, device, description, can_operate))
                .child(rail_element),
        )
}
