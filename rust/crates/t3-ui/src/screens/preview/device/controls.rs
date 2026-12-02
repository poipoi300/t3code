//! A device's settings and the actions that change them. Port of `useDeviceControls.ts`.

use super::Panel;
use crate::runtime::tasks::watch;
use nsh_core::prelude::*;
use t3_client::{
    platform::Platform,
    preview::device::{DeviceAccess, actions::DeviceActionBody},
};
use t3_contracts::device::{DeviceDetail, DeviceSummary};

#[derive(Clone, Copy)]
pub(super) struct Controls {
    /// The settings the host last confirmed, by a read or by an action's answer.
    pub detail: Signal<Option<DeviceDetail>>,
    pub error: Signal<Option<String>>,
    pub pending: Signal<bool>,
    panel_active: Signal<bool>,
}

impl Controls {
    /// Actions wait for the first read and for the previous action to settle.
    pub fn disabled(self) -> bool {
        self.pending.get() || self.detail.with(Option::is_none) || !self.panel_active.get()
    }
}

/// Reads the device's settings while `active` holds and serves `act` for as long as the caller's
/// owner lives. Hiding the panel does not cancel a command in flight; actions stay serialized
/// until it settles.
pub(super) fn start<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    access: DeviceAccess,
    device: DeviceSummary,
    active: impl Fn() -> bool + Copy + 'static,
) -> Controls {
    let controls = Controls {
        detail: signal(None),
        error: signal(None),
        pending: signal(false),
        panel_active: signal(false),
    };
    effect(move || controls.panel_active.set(active()));
    let read = {
        let (access, device) = (access.clone(), device.clone());
        move || {
            let (access, device) = (access.clone(), device.clone());
            let task = watch(async move {
                let selected = untracked(|| panel.selected()).then(|| panel.thread.get());
                let service = panel.service.get();
                match service.detail(&access, selected.as_ref(), &device).await {
                    Ok(detail) => controls.detail.set(Some(detail)),
                    Err(error) => controls.error.set(Some(error.to_string())),
                }
            });
            cleanup(move || task.cancel());
        }
    };
    effect(move || {
        if active() {
            read();
        }
    });
    controls
}

/// Sends one action and shows what the host answers. `done` learns whether it succeeded.
pub(super) fn act<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    controls: Controls,
    access: DeviceAccess,
    device: DeviceSummary,
    body: DeviceActionBody,
    done: impl FnOnce(bool) + 'static,
) {
    if controls.pending.get_untracked()
        || controls.detail.with_untracked(Option::is_none)
        || !controls.panel_active.get_untracked()
        || !access.can_operate
    {
        done(false);
        return;
    }
    let Some(input) = body.into_input(&device.host_id, &device.id) else {
        done(false);
        return;
    };
    controls.pending.set(true);
    controls.error.set(None);
    panel.tasks.spawn(async move {
        let selected = untracked(|| panel.selected()).then(|| panel.thread.get());
        let service = panel.service.get();
        let result = service.action(&access, selected.as_ref(), input).await;
        let ok = result.is_ok();
        // A late answer after the panel went away changes nothing visible.
        let _ = controls.pending.try_set(false);
        match result {
            Ok(detail) => {
                let _ = controls.detail.try_set(Some(detail));
            }
            Err(error) => {
                let _ = controls.error.try_set(Some(error.to_string()));
            }
        }
        done(ok);
    });
}
