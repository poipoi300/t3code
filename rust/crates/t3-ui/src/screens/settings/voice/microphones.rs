//! Ports of MicrophoneOrderList.tsx and MicrophoneTest.tsx.

use std::{cell::RefCell, rc::Rc};

use futures::channel::oneshot;
use nsh_core::prelude::*;
use t3_client::voice::settings::{
    LOOPBACK_SECONDS, forget_microphone, microphone_entry_key, move_microphone,
    preferred_microphone, preferred_microphone_id,
};
use t3_contracts::settings::VoiceMicrophoneEntry;

use super::{Page, region, settings_row};
use crate::{
    i18n::{Text, t, tr},
    screens::settings::shell::SettingsRowProps,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
    },
};

fn name_value(name: &str) -> [(&'static str, t3_i18n::Value); 1] {
    [("name", t3_i18n::Value::Text(name.to_owned()))]
}

/// The Microphone row: the saved order, preferred first, with a refresh button.
pub(super) fn microphone_row(page: Page) -> impl IntoElement {
    settings_row(
        SettingsRowProps::searchable("voice-microphone")
            .first()
            .description(|| {
                Text::from("Voice input uses the first connected microphone in this list.")
            })
            .control(move || {
                button(
                    ButtonContent::Icon {
                        icon: Icon::RefreshCw,
                        label: t("Refresh microphones"),
                    },
                    ButtonVariant::Outline,
                    ButtonSize::IconSm,
                    || false,
                    move || {
                        if let Some(api) = page.api() {
                            let refresh = api.refresh_microphones();
                            page.context.spawn(refresh);
                        }
                    },
                )
            })
            .children(move || {
                view().app_class(tw("mt-3 pb-2")).child(region(
                    move || page.read(|api| (api.microphone_order(), api.microphones())),
                    move |(order, devices)| order_list(page, order, devices),
                ))
            }),
    )
}

/// `MicrophoneOrderList`. Keyboard and pointer users both reorder with the step buttons.
fn order_list(
    page: Page,
    order: Vec<VoiceMicrophoneEntry>,
    devices: Vec<t3_client::platform::HostMicrophone>,
) -> impl IntoElement {
    let in_use = microphone_entry_key(&preferred_microphone(&order, &devices));
    // Device ids stay hidden until microphone permission, so connection is unknown before it.
    let devices_known = devices.iter().any(|device| !device.device_id.is_empty());
    let count = order.len();
    let mut list = view()
        .role(AccessibilityRole::List)
        .label(t("Microphones, preferred first"))
        .app_class(tw("rounded-lg border border-border/60"));
    for (index, entry) in order.iter().enumerate() {
        let key = microphone_entry_key(entry);
        let (name, connected, device) = match entry {
            VoiceMicrophoneEntry::Default1(_) => (t("System default"), true, false),
            VoiceMicrophoneEntry::Device2(saved) => {
                let found = devices
                    .iter()
                    .find(|device| device.device_id == saved.device_id);
                let name = if !saved.label.is_empty() {
                    saved.label.clone()
                } else if let Some(found) = found.filter(|found| !found.label.is_empty()) {
                    found.label.clone()
                } else {
                    t("Saved microphone")
                };
                (name, found.is_some(), true)
            }
        };
        let move_by = move |key: String, steps: isize| {
            if let Some(api) = page.api() {
                let write = api.update_microphone_order(Box::new(move |order| {
                    move_microphone(order, &key, steps)
                }));
                page.context.spawn(async move {
                    let _ = write.await;
                });
            }
        };
        let (up, down, forget) = (key.clone(), key.clone(), key.clone());
        let status = if key == in_use {
            Some(text(t("In use")).app_class(tw(
                "rounded-sm bg-success/12 px-1 text-2xs text-success-foreground",
            )))
        } else if device && devices_known && !connected {
            Some(text(t("Not connected")).app_class(tw("text-2xs text-muted-foreground")))
        } else {
            None
        };
        list = list.child(
            view()
                .app_class(tw(
                    "flex flex-row items-center gap-x-2 py-1.5 ps-3 pe-1.5 border-b border-border/60",
                ))
                .child(
                    text(format!("{}", index + 1))
                        .app_class(tw("w-4 text-xs text-muted-foreground")),
                )
                .child(text(name.clone()).app_class(tw("min-w-0 text-sm leading-5")))
                .child(status)
                .child(view().flex_1())
                .child(button(
                    ButtonContent::Icon {
                        icon: Icon::ArrowUp,
                        label: tr("Move {name} up", &name_value(&name)),
                    },
                    ButtonVariant::GhostMuted,
                    ButtonSize::IconXs,
                    move || index == 0,
                    move || move_by(up.clone(), -1),
                ))
                .child(button(
                    ButtonContent::Icon {
                        icon: Icon::ArrowDown,
                        label: tr("Move {name} down", &name_value(&name)),
                    },
                    ButtonVariant::GhostMuted,
                    ButtonSize::IconXs,
                    move || index + 1 == count,
                    move || move_by(down.clone(), 1),
                ))
                .child(if device {
                    button(
                        ButtonContent::Icon {
                            icon: Icon::X,
                            label: tr("Forget {name}", &name_value(&name)),
                        },
                        ButtonVariant::GhostMuted,
                        ButtonSize::IconXs,
                        || false,
                        move || {
                            if let Some(api) = page.api() {
                                let key = forget.clone();
                                let write = api.update_microphone_order(Box::new(move |order| {
                                    forget_microphone(order, &key)
                                }));
                                page.context.spawn(async move {
                                    let _ = write.await;
                                });
                            }
                        },
                    )
                    .into_element()
                } else {
                    view().app_class(tw("size-6")).into_element()
                }),
        );
    }
    list
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Starting,
    Recording,
    Ready,
}

const fn format_time(seconds: u64) -> (u64, u64) {
    (seconds / 60, seconds % 60)
}

fn clock(seconds: f64) -> String {
    let (minutes, seconds) = format_time(seconds.max(0.0) as u64);
    format!("{minutes}:{seconds:02}")
}

/// `MicrophoneTest`: records up to ten seconds from the preferred microphone and plays it back
/// here. Nothing is sent to an environment or provider.
pub(super) fn microphone_test(page: Page) -> impl IntoElement {
    let phase = signal(Phase::Idle);
    let error = signal(None::<&'static str>);
    let level = signal(0.0_f32);
    let elapsed = signal(0_u64);
    let recording = signal(None::<(Rc<Vec<u8>>, f64)>);
    let playing = signal(false);
    let playback_failed = signal(false);
    // The stop handle of the capture in progress; dropping it with the test cancels it.
    let stop = stored(Rc::new(RefCell::new(None::<oneshot::Sender<()>>)));
    // Bumped by each start and cancel, so a stale capture's late answer is ignored.
    let attempt = stored(Rc::new(RefCell::new(0_u64)));

    let release = move || {
        stop.with(|stop| stop.borrow_mut().take());
        attempt.with(|attempt| *attempt.borrow_mut() += 1);
    };
    let discard = move || {
        if playing.get_untracked()
            && let Some(api) = page.api()
        {
            page.context.spawn(api.stop_playback());
        }
        playing.set(false);
        recording.set(None);
        phase.set(Phase::Idle);
    };
    let start = move || {
        let Some(api) = page.api() else { return };
        release();
        discard();
        error.set(None);
        playback_failed.set(false);
        level.set(0.0);
        elapsed.set(0);
        phase.set(Phase::Starting);
        let device = preferred_microphone_id(&api.microphone_order(), &api.microphones());
        let (send, receive) = oneshot::channel();
        stop.with(|stop| *stop.borrow_mut() = Some(send));
        let current = attempt.with(|attempt| *attempt.borrow());
        let is_current = move || attempt.with(|attempt| *attempt.borrow()) == current;
        let mut started = false;
        let on_level = Box::new(move |next: f32, seconds: f64| {
            if !is_current() {
                return;
            }
            if !started {
                started = true;
                let _ = phase.try_set(Phase::Recording);
            }
            let _ = level.try_set(next);
            let whole = (seconds as u64).min(u64::from(LOOPBACK_SECONDS));
            if elapsed.try_get() != Some(whole) {
                let _ = elapsed.try_set(whole);
            }
        });
        let capture = api.record_microphone_test(device, receive, on_level);
        page.context.spawn(async move {
            let result = capture.await;
            if !is_current() {
                return;
            }
            stop.with(|stop| stop.borrow_mut().take());
            let _ = level.try_set(0.0);
            match result {
                Ok(result) => {
                    let _ = error.try_set(result.error);
                    match result.recording {
                        Some(found) => {
                            let _ = recording.try_set(Some((Rc::new(found.wav), found.duration)));
                            let _ = phase.try_set(Phase::Ready);
                        }
                        None => {
                            let _ = phase.try_set(Phase::Idle);
                        }
                    }
                }
                Err(failure) => {
                    let _ = error.try_set(Some(failure.0));
                    let _ = phase.try_set(Phase::Idle);
                }
            }
        });
    };
    let cancel = move || {
        release();
        discard();
        error.set(None);
    };
    // The capture is released when the row unmounts.
    cleanup(move || {
        let _ = stop.try_with(|stop| stop.borrow_mut().take());
    });

    let control = move || {
        region(
            move || phase.get(),
            move |current| match current {
                Phase::Recording | Phase::Starting => button(
                    ButtonContent::IconLabel {
                        icon: Icon::Square,
                        label: t("Stop"),
                    },
                    ButtonVariant::Outline,
                    ButtonSize::Sm,
                    move || phase.get() != Phase::Recording,
                    move || {
                        if let Some(send) = stop.with(|stop| stop.borrow_mut().take()) {
                            let _ = send.send(());
                        }
                    },
                )
                .into_element(),
                Phase::Ready => button(
                    ButtonContent::IconLabel {
                        icon: Icon::RotateCcw,
                        label: t("Record again"),
                    },
                    ButtonVariant::Outline,
                    ButtonSize::Sm,
                    || false,
                    start,
                )
                .into_element(),
                Phase::Idle => button(
                    ButtonContent::IconLabel {
                        icon: Icon::Mic,
                        label: t("Record"),
                    },
                    ButtonVariant::Outline,
                    ButtonSize::Sm,
                    || false,
                    start,
                )
                .into_element(),
            },
        )
    };

    let panel = move || {
        region(
            move || (phase.get(), error.get(), recording.with(Option::is_some)),
            move |(current, failure, has_recording)| {
                let body: AnyElement = if let Some(message) = failure {
                    text(t(message))
                        .role(AccessibilityRole::Alert)
                        .app_class(tw("min-w-0 flex-1 text-xs text-destructive"))
                        .into_element()
                } else {
                    match current {
                        Phase::Starting => text(t("Opening microphone…"))
                            .app_class(tw("min-w-0 flex-1 text-xs text-muted-foreground"))
                            .into_element(),
                        Phase::Recording => recording_panel(level, elapsed).into_element(),
                        Phase::Ready if has_recording => {
                            playback(page, recording, playing, playback_failed).into_element()
                        }
                        _ => return None,
                    }
                };
                Some(
                    view()
                        .app_class(tw(
                            "mt-3 mb-2 flex flex-row min-h-10 items-center gap-3 rounded-lg border border-border/60 bg-muted/30 py-1 pe-1 ps-3",
                        ))
                        .child(body)
                        .child(button(
                            ButtonContent::Icon {
                                icon: Icon::X,
                                label: if current == Phase::Ready {
                                    t("Discard recording")
                                } else {
                                    t("Cancel microphone test")
                                },
                            },
                            ButtonVariant::GhostMuted,
                            ButtonSize::IconSm,
                            || false,
                            cancel,
                        )),
                )
            },
        )
    };

    settings_row(
        SettingsRowProps::searchable("microphone-test")
            .description(|| {
                Text::from("Record ten seconds and play it back. The audio stays on this device.")
            })
            .control(control)
            .children(panel),
    )
}

fn recording_panel(level: Signal<f32>, elapsed: Signal<u64>) -> impl IntoElement {
    view()
        .app_class(tw("flex flex-row min-w-0 flex-1 items-center gap-3"))
        .child(view().app_class(tw("size-1.5 shrink-0 rounded-full bg-destructive")))
        .child(
            view()
                .role(AccessibilityRole::Progressbar)
                .label(t("Microphone input level"))
                .accessibility_value(move || {
                    Some(nsh_core::AccessibilityValue {
                        min: Some(0.0),
                        max: Some(1.0),
                        now: Some(level.get().clamp(0.0, 1.0)),
                        text: None,
                    })
                })
                .app_class(tw(
                    "flex h-1.5 w-24 flex-row overflow-hidden rounded-full bg-muted",
                ))
                .child(
                    view()
                        .app_class(tw("h-full bg-primary"))
                        .flex_grow(move || level.get().clamp(0.0, 1.0)),
                )
                .child(view().flex_grow(move || 1.0 - level.get().clamp(0.0, 1.0))),
        )
        .child(view().flex_1())
        .child(
            text(move || {
                format!(
                    "{} / {}",
                    clock(elapsed.get() as f64),
                    clock(f64::from(LOOPBACK_SECONDS))
                )
            })
            .label(move || {
                format!(
                    "{}: {} / {}",
                    t("Recording time"),
                    clock(elapsed.get() as f64),
                    clock(f64::from(LOOPBACK_SECONDS))
                )
            })
            .app_class(tw("shrink-0 text-xs text-muted-foreground")),
        )
}

/// `MicrophonePlayback`, without a scrubber: hosts play a clip from its start.
fn playback(
    page: Page,
    recording: Signal<Option<(Rc<Vec<u8>>, f64)>>,
    playing: Signal<bool>,
    failed: Signal<bool>,
) -> impl IntoElement {
    let duration = recording.with_untracked(|recording| recording.as_ref().map_or(0.0, |r| r.1));
    let toggle = move || {
        let Some(api) = page.api() else { return };
        if playing.get_untracked() {
            playing.set(false);
            page.context.spawn(api.stop_playback());
            return;
        }
        let Some((wav, _)) = recording.get_untracked() else {
            return;
        };
        failed.set(false);
        playing.set(true);
        let play = api.play_recording(wav.as_ref().clone());
        page.context.spawn(async move {
            let result = play.await;
            let _ = playing.try_set(false);
            if result.is_err() {
                let _ = failed.try_set(true);
            }
        });
    };
    view()
        .app_class(tw("flex flex-row min-w-0 flex-1 items-center gap-3"))
        .child(region(
            move || playing.get(),
            move |now| {
                button(
                    ButtonContent::Icon {
                        icon: if now { Icon::Pause } else { Icon::Play },
                        label: if now {
                            t("Pause recording")
                        } else {
                            t("Play recording")
                        },
                    },
                    ButtonVariant::Outline,
                    ButtonSize::IconSm,
                    || false,
                    toggle,
                )
            },
        ))
        .child(when(
            move || failed.get(),
            || {
                text(t("Could not play this recording. Try recording again."))
                    .role(AccessibilityRole::Alert)
                    .app_class(tw("min-w-0 flex-1 text-xs text-destructive"))
            },
        ))
        .child(view().flex_1())
        .child(
            text(format!("{} / {}", clock(0.0), clock(duration)))
                .app_class(tw("shrink-0 text-xs text-muted-foreground")),
        )
}
