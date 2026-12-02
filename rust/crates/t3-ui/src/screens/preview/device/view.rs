//! The flat mirror of a device with touch and key input. Port of `DeviceStreamView.tsx`.
//!
//! The 3D phone is not part of this port: its renderer has no NSH counterpart, so the view is
//! always the flat one and the rail's 3D control says so.

use super::{
    Panel,
    layout::{fit_frame, screen_aspect, screen_rotation},
    loading_at,
    mirror::Mirror,
};
use crate::{
    i18n::{Value, t, tr},
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};
use nsh_core::{KeyEvent, element::ImageSrc, prelude::*};
use t3_client::{
    device_stream::{DeviceInput, TouchPhase},
    platform::Platform,
    workspace::project_files::assets::preview_data_url,
};
use t3_contracts::device::{DevicePlatform, DeviceSummary};

/// The controls rail's width (`CONTROLS_RAIL_WIDTH`).
pub(super) const RAIL_WIDTH: f64 = 56.;

pub(super) fn stream_view<P: Platform + Clone + 'static>(
    _panel: Panel<P>,
    mirror: Mirror,
    device: DeviceSummary,
    description: String,
    can_operate: bool,
) -> impl IntoElement {
    let platform = device.platform.clone();
    let host = signal((0.0_f32, 0.0_f32));
    let size = signal((0.0_f32, 0.0_f32));
    let active = signal(None::<(f64, f64)>);
    let focus = element_ref();
    let source = computed(move || {
        mirror.state.with(|state| {
            state
                .as_ref()
                .and_then(|state| state.frame.as_ref())
                .map(|frame| ImageSrc::from(preview_data_url(frame.mime, &frame.bytes)))
        })
    });
    let frame_size = {
        let platform = platform.clone();
        computed(move || {
            let screen = mirror
                .state
                .with(|state| state.as_ref().and_then(|state| state.screen.clone()));
            let aspect = screen_aspect(&platform, screen.as_ref());
            let (width, height) = host.get();
            fit_frame(aspect, f64::from(width), f64::from(height), RAIL_WIDTH)
        })
    };
    let rotation = {
        let platform = platform.clone();
        computed(move || {
            let screen = mirror
                .state
                .with(|state| state.as_ref().and_then(|state| state.screen.clone()));
            screen_rotation(&platform, screen.as_ref())
        })
    };
    // A drag ends when the device input does: its end could not be sent.
    effect(move || {
        if !mirror.input_connected() {
            active.set(None);
        }
    });
    let point = move |at: Point<Points>| {
        let (width, height) = size.get_untracked();
        (width > 0. && height > 0.).then(|| {
            (
                (f64::from(at.x.0) / f64::from(width)).clamp(0., 1.),
                (f64::from(at.y.0) / f64::from(height)).clamp(0., 1.),
            )
        })
    };
    let touch = move |phase: TouchPhase, (x, y): (f64, f64)| {
        mirror.send(DeviceInput::Touch { phase, x, y });
    };
    let key = move |event: &KeyEvent, down: bool| {
        // The browser lets Cmd shortcuts through except Reload.
        if event.modifiers.cmd && !matches!(event.key.as_str(), "r" | "R") {
            return;
        }
        mirror.send(DeviceInput::Key {
            key: event.key.to_string(),
            code: event.code.to_string(),
            down,
            ctrl: event.modifiers.ctrl,
            meta: event.modifiers.cmd,
        });
    };
    let label = t(if platform == DevicePlatform::Ios {
        "iOS Simulator screen"
    } else {
        "Android Emulator screen"
    });
    let name = device.name.0.clone();
    let platform_for_loading = platform.clone();
    view()
        .app_class(tw("relative flex min-h-0 min-w-0 flex-1 bg-background"))
        .child(
            view()
                .element_ref(&focus)
                .focusable(true)
                .capture_keys(KeyCapture::All)
                .label(label)
                .test_id("device-screen")
                .on_layout(move |bounds: &Bounds<Points>| {
                    host.set((bounds.size.width.0, bounds.size.height.0))
                })
                .on_key_down(move |event: &KeyEvent| key(event, true))
                .on_key_up(move |event: &KeyEvent| key(event, false))
                .app_class(tw(
                    "relative flex min-h-0 min-w-0 flex-1 items-center justify-center overflow-hidden pr-14",
                ))
                .child(
                    view()
                        .app_class(tw("absolute inset-0 flex items-center justify-center pr-14"))
                        .child(
                    view()
                        .test_id("device-frame")
                        .app_class(tw("relative flex select-none items-center justify-center overflow-hidden"))
                        .w(move || px(frame_size.get().0 as f32))
                        .h(move || px(frame_size.get().1 as f32))
                        .on_layout(move |bounds: &Bounds<Points>| {
                            size.set((bounds.size.width.0, bounds.size.height.0))
                        })
                        .on_press_down(move |event: &PressEvent| {
                            if !can_operate || !mirror.input_connected() || active.get_untracked().is_some() {
                                return;
                            }
                            if let Some(at) = point(event.position) {
                                focus.focus();
                                active.set(Some(at));
                                touch(TouchPhase::Begin, at);
                            }
                        })
                        .on_mouse_move(move |event: &MouseEvent| {
                            if active.get_untracked().is_none() {
                                return;
                            }
                            if let Some(at) = point(event.position) {
                                active.set(Some(at));
                                touch(TouchPhase::Move, at);
                            }
                        })
                        .on_press_up(move |event: &PressEvent| {
                            let Some(last) = active.get_untracked() else {
                                return;
                            };
                            active.set(None);
                            touch(TouchPhase::End, point(event.position).unwrap_or(last));
                        })
                        .child(when(
                            move || source.with(Option::is_some),
                            move || {
                                image(move || source.get().unwrap_or_else(|| ImageSrc::from(SharedString::default())))
                                    .object_fit(ResizeMode::Contain)
                                    .pointer_events(PointerEvents::None)
                                    .test_id("device-image")
                                    .w(move || {
                                        let (width, height) = frame_size.get();
                                        px(if rotation.get() % 180 != 0 { height } else { width } as f32)
                                    })
                                    .h(move || {
                                        let (width, height) = frame_size.get();
                                        px(if rotation.get() % 180 != 0 { width } else { height } as f32)
                                    })
                                    .rotate(move || deg(rotation.get() as f32))
                            },
                        )),
                ))
                .child(
                    when(
                        move || {
                            can_operate
                                && mirror.streaming()
                                && !mirror.input_connected()
                        },
                        move || {
                            let detail = mirror
                                .state
                                .with(|state| state.as_ref().and_then(|state| state.input.detail.clone()));
                            text(match detail {
                                Some(detail) => tr(
                                    "Input disconnected ({detail}), reconnecting…",
                                    &[("detail", Value::Text(detail))],
                                ),
                                None => t("Input disconnected, reconnecting…"),
                            })
                            .role(AccessibilityRole::Summary)
                            .app_class(tw(
                                "pointer-events-none absolute bottom-2 rounded-md bg-background/85 px-2 py-1 text-xs text-muted-foreground",
                            ))
                        },
                    ),
                ),
        )
        .child(dynamic(move || {
            if mirror.streaming() {
                return view().into_element();
            }
            let unavailable = mirror.unavailable.get();
            let failed = mirror.state.with(|state| {
                state.as_ref().and_then(|state| match &state.status {
                    t3_client::device::StreamStatus::Failed(message) => Some(message.clone()),
                    _ => None,
                })
            });
            let error = unavailable.clone().or(failed.clone());
            let message = match &error {
                Some(message) => message.clone(),
                None => t("Connecting video…"),
            };
            view()
                .app_class(tw("absolute inset-0 flex"))
                .child(loading_at(
                    name.clone(),
                    Some(description.clone()),
                    message,
                    error.is_some(),
                    error.is_some().then(|| {
                        button(
                            ButtonContent::Label(t("Reconnect")),
                            ButtonVariant::Outline,
                            ButtonSize::Sm,
                            || false,
                            move || mirror.reconnect(),
                        )
                        .into_element()
                    }),
                    true,
                ))
                .into_element()
        }))
        .test_id(match platform_for_loading {
            DevicePlatform::Ios => "device-stream-ios",
            DevicePlatform::Android => "device-stream-android",
        })
}
