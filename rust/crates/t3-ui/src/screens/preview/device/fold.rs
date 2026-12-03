//! Fold and unfold for a foldable Android emulator. Port of `DeviceAndroidFoldControls.tsx`.

use super::{Panel, mirror::Mirror};
use crate::{
    i18n::t,
    runtime::tasks::watch,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
    },
};
use nsh_core::prelude::*;
use std::time::Duration;
use t3_client::{
    device_stream::hub_api::{AndroidFold, FoldPosture, FoldReport},
    platform::Platform,
    preview::device::DeviceAccess,
};
use t3_contracts::device::DeviceSummary;

/// A hub that cannot answer the fold read is asked again this often while the device is shown.
const READ_RETRY: Duration = Duration::from_secs(3);

pub(super) fn fold_controls<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    mirror: Mirror,
    access: DeviceAccess,
    device: DeviceSummary,
    visible: impl Fn() -> bool + Copy + 'static,
) -> AnyElement {
    let fold = signal(None::<AndroidFold>);
    let pending = signal(false);
    let error = signal(None::<String>);
    let can_operate = access.can_operate;
    // Keyed by visibility, pending, streaming and screen dimensions (like `androidFoldReadAtom`)
    // so identical video frames never cancel the read task or defeat `READ_RETRY`.
    let read_key = computed(move || {
        if !visible() || pending.get() || !mirror.streaming() {
            return None;
        }
        mirror.state.with(|state| {
            state
                .as_ref()
                .and_then(|state| state.screen.as_ref())
                .filter(|screen| screen.width > 0. && screen.height > 0.)
                .map(|screen| (screen.width.to_bits(), screen.height.to_bits()))
        })
    });
    // A change in flight owns the posture; reading meanwhile could show the old one.
    effect({
        let (access, device) = (access.clone(), device.clone());
        move || {
            let ready = read_key.get().is_some();
            let Some(hub) = mirror.hub.get().filter(|_| ready) else {
                return;
            };
            let (access, device) = (access.clone(), device.clone());
            let task = watch(async move {
                loop {
                    let selected = untracked(|| panel.selected()).then(|| panel.thread.get());
                    let service = panel.service.get();
                    match service
                        .android_fold(&access, selected.as_ref(), &hub, &device)
                        .await
                    {
                        Ok(next) => {
                            let _ = fold.try_set(Some(next));
                            return;
                        }
                        // The stream renews the ticket, which restarts this read.
                        Err(failure) if failure.unauthorized() => {
                            let _ = mirror.revision.try_set(mirror.revision.get_untracked() + 1);
                            return;
                        }
                        Err(_) => timer(READ_RETRY).await,
                    }
                }
            });
            cleanup(move || task.cancel());
        }
    });
    let change = {
        let (access, device) = (access.clone(), device.clone());
        move |posture: FoldPosture| {
            if pending.get_untracked() || !can_operate || !mirror.streaming() {
                return;
            }
            let Some(hub) = mirror.hub.get_untracked() else {
                return;
            };
            pending.set(true);
            error.set(None);
            let (access, device) = (access.clone(), device.clone());
            panel.tasks.spawn(async move {
                let selected = untracked(|| panel.selected()).then(|| panel.thread.get());
                let service = panel.service.get();
                let mut result = service
                    .set_android_fold(&access, selected.as_ref(), &hub, &device, posture)
                    .await;
                // Hub tickets expire after a few minutes, while the panel stays open much longer.
                if result.as_ref().is_err_and(|failure| failure.unauthorized())
                    && let Ok(renewed) = service
                        .hub_access(&access, selected.as_ref(), &device.host_id)
                        .await
                {
                    let _ = mirror.hub.try_set(Some(renewed.clone()));
                    result = service
                        .set_android_fold(&access, selected.as_ref(), &renewed, &device, posture)
                        .await;
                }
                match result {
                    Ok(next) => {
                        let _ = fold.try_set(Some(next));
                    }
                    Err(failure) => {
                        let _ = error.try_set(Some(failure.message));
                    }
                }
                let _ = pending.try_set(false);
            });
        }
    };
    dynamic(move || {
        let current = fold.get().filter(|fold| fold.supported)?;
        if !visible() {
            return None;
        }
        let change = change.clone();
        let closed = current.posture == Some(FoldReport::Closed);
        let opened = current.posture == Some(FoldReport::Opened);
        let disabled = move || pending.get() || !can_operate || !mirror.streaming();
        let toggle = |label: String, icon: Icon, pressed: bool, posture: FoldPosture| {
            let change = change.clone();
            button(
                ButtonContent::Icon { icon, label },
                if pressed {
                    ButtonVariant::Secondary
                } else {
                    ButtonVariant::Ghost
                },
                ButtonSize::IconSm,
                disabled,
                move || change(posture),
            )
        };
        Some(
            view()
                .label(t("Android fold controls"))
                .app_class(tw("flex flex-col items-center gap-2"))
                .child(
                    view()
                        .app_class(tw(
                            "pointer-events-auto flex shrink-0 flex-col items-center gap-1 rounded-full border border-border/50 bg-background/80 p-1 shadow-sm",
                        ))
                        .child(toggle(t("Fold device"), Icon::FoldHorizontal, closed, FoldPosture::Closed))
                        .child(toggle(t("Unfold device"), Icon::UnfoldHorizontal, opened, FoldPosture::Opened)),
                )
                .child(dynamic(move || {
                    error.get().map(|message| {
                        text(t("!"))
                            .role(AccessibilityRole::Alert)
                            .label(message)
                            .focusable(true)
                            .app_class(tw("pointer-events-auto text-xs text-destructive"))
                    })
                })),
        )
    })
    .into_element()
}
