//! Port of ServerBrowserSurface.tsx, using the managed browser's JPEG stream.

use std::{rc::Rc, time::Duration};

use futures::channel::mpsc;
use nsh_core::{
    KeyEvent, TouchEvent, TouchPhase,
    element::ImageSrc,
    keymap::{Keystroke, Modifiers},
    platform::{
        Lifecycle,
        clipboard::{image_mime, image_size},
    },
    prelude::*,
};
use t3_client::{
    platform::Platform,
    preview::{
        FrameNavigation, PreviewControl, PreviewEvent,
        browser::BrowserPreview,
        host_setup_message, preview_modifiers,
        socket::{BrowserInput, KeyAction, MouseAction, MouseButton, PagePoint, Viewport},
    },
    workspace::project_files::assets::preview_data_url,
};
use t3_contracts::preview::{
    PreviewNavStatus, PreviewSessionSnapshot, PreviewStreamHostSetup, PreviewTabId,
};

use crate::{
    i18n::t,
    runtime::tasks::{TaskOwner, watch},
    state::layout::{Pointer, pointer},
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};

use super::annotation::{self, Annotation, Capture, PageIdentity};

const RESIZE_DELAY: Duration = Duration::from_millis(150);
const SEND_DEADLINE: Duration = Duration::from_secs(5);
const MAX_QUEUED_INPUTS: usize = 2048;
const RELEASE_RESERVE: usize = 128;

#[derive(Clone, Copy)]
pub(super) struct StreamControls {
    sender: Stored<Option<mpsc::UnboundedSender<BrowserInput>>>,
    control: Signal<Option<PreviewControl>>,
}

impl StreamControls {
    pub(super) fn new() -> Self {
        Self {
            sender: stored(None),
            control: signal(None),
        }
    }

    pub(super) fn controls_page(self) -> bool {
        self.control.with(controlled)
    }

    pub(super) fn supports_find(self) -> bool {
        self.control.with(|control| {
            controlled(control)
                && control
                    .as_ref()
                    .is_some_and(|control| control.find_in_page && control.dialog.is_null())
        })
    }

    pub(super) fn send(self, input: BrowserInput) {
        self.try_send(input);
    }

    pub(super) fn try_send(self, input: BrowserInput) -> bool {
        self.sender
            .with(|sender| sender.as_ref().is_some_and(|tx| enqueue(tx, input)))
    }
}

fn enqueue(sender: &mpsc::UnboundedSender<BrowserInput>, input: BrowserInput) -> bool {
    // Keep room to release keys/buttons under backpressure. The writer owns the stall deadline.
    let limit = match input {
        BrowserInput::Key {
            action: KeyAction::Up,
            ..
        }
        | BrowserInput::Mouse {
            action: MouseAction::Up,
            ..
        }
        | BrowserInput::ReleaseControl => MAX_QUEUED_INPUTS,
        _ => MAX_QUEUED_INPUTS - RELEASE_RESERVE,
    };
    sender.len() < limit && sender.unbounded_send(input).is_ok()
}

#[derive(Default)]
struct PendingMotion {
    pointer: Option<BrowserInput>,
    wheel: Option<WheelMotion>,
    scheduled: bool,
}

struct WheelMotion {
    at: PagePoint,
    delta_x: f64,
    delta_y: f64,
    modifiers: u8,
}

#[derive(Clone, Copy)]
struct Motion {
    state: Stored<PendingMotion>,
    controls: StreamControls,
    tasks: TaskOwner,
}

impl Motion {
    fn pointer(self, input: BrowserInput) {
        self.state.with(|pending| pending.pointer = Some(input));
        self.schedule();
    }

    fn wheel(self, mut wheel: WheelMotion) {
        self.state.with(|pending| {
            if let Some(previous) = &pending.wheel {
                wheel.delta_x += previous.delta_x;
                wheel.delta_y += previous.delta_y;
            }
            pending.wheel = Some(wheel);
        });
        self.schedule();
    }

    fn schedule(self) {
        if self
            .state
            .with(|pending| std::mem::replace(&mut pending.scheduled, true))
        {
            return;
        }
        self.tasks.spawn(async move {
            next_frame().await;
            self.state.with(|pending| pending.scheduled = false);
            self.flush();
        });
    }

    fn flush(self) {
        let (pointer, wheel) = self
            .state
            .with(|pending| (pending.pointer.take(), pending.wheel.take()));
        if !untracked(|| self.controls.controls_page()) {
            return;
        }
        if let Some(input) = pointer {
            self.controls.send(input);
        }
        if let Some(wheel) = wheel {
            self.controls.send(BrowserInput::Wheel {
                x: wheel.at.x,
                y: wheel.at.y,
                delta_x: wheel.delta_x,
                delta_y: wheel.delta_y,
                modifiers: wheel.modifiers,
            });
        }
    }
}

#[derive(Clone, PartialEq)]
enum StreamFailure {
    Unavailable,
    Unauthorized,
    Gone,
    HostSetup(PreviewStreamHostSetup),
    NodeRequired,
}

fn controlled(control: &Option<PreviewControl>) -> bool {
    control
        .as_ref()
        .is_some_and(|control| control.can_operate && control.controller == "you")
}

pub(super) fn server_browser_surface<P: Platform + Clone + 'static>(
    service: BrowserPreview<P>,
    tab: PreviewTabId,
    controls: StreamControls,
    snapshot: Memo<Option<PreviewSessionSnapshot>>,
    find: super::find::FindBar,
) -> impl IntoElement {
    let service = stored(service);
    let tab = stored(tab);
    let size = signal((0.0_f32, 0.0_f32));
    let page = signal(None::<Viewport>);
    let frame = signal_with(None::<Capture>, SignalEquals::Never);
    let latest_navigation = signal(None::<u64>);
    let annotation = signal_with(None::<Rc<Annotation>>, SignalEquals::Never);
    let failed = signal(None::<StreamFailure>);
    let tasks = TaskOwner::here();
    let motion = Motion {
        state: stored(PendingMotion::default()),
        controls,
        tasks,
    };
    let clipboard = ClipboardShortcuts {
        controls,
        tasks,
        paste_keys: stored([false; 2]),
        pending_copy: stored(None),
        interaction: stored(0),
    };
    effect(move || {
        if lifecycle() != Lifecycle::Active {
            clipboard.reset();
        }
    });
    let entry_ref = element_ref();
    let entry_focused = signal(false);
    let pending_probe = signal(None::<(f64, f64)>);
    let revision = signal(0_u64);
    let measured = computed(move || {
        let (width, height) = size.get();
        Viewport::for_container(width, height)
    });
    let owns_page = computed(move || controls.controls_page());
    effect(move || {
        if let Some(size) = measured.get()
            && owns_page.get()
        {
            let task = watch(async move {
                timer(RESIZE_DELAY).await;
                controls.send(BrowserInput::Resize {
                    width: size.width,
                    height: size.height,
                });
            });
            cleanup(move || task.cancel());
        }
    });

    effect(move || {
        revision.get();
        let service = service.get();
        let tab = tab.get();
        let bounds = untracked(window);
        frame.set(None);
        latest_navigation.set(None);
        annotation.set(None);
        page.set(None);
        failed.set(None);
        controls.control.set(None);
        let (send, receive) = mpsc::unbounded();
        clipboard.reset();
        let _ = controls.sender.replace(Some(send));
        watch(async move {
            let result = service
                .connect_stream(tab, (bounds.width.0 as u32, bounds.height.0 as u32))
                .await;
            let mut failure = StreamFailure::Unavailable;
            match result {
                Ok(socket) => {
                    let _ = socket
                        .run(
                            receive,
                            || timer(SEND_DEADLINE),
                            |event| match event {
                                PreviewEvent::Control(current) => {
                                    if controls.control.with_untracked(|previous| {
                                        previous.as_ref().is_none_or(|previous| {
                                            previous.generation != current.generation
                                                || previous.controller != current.controller
                                        })
                                    }) {
                                        clipboard.reset();
                                    }
                                    controls.control.set(Some(current));
                                }
                                PreviewEvent::FindInPageResult { request_id, found } => {
                                    find.result(request_id, found);
                                }
                                PreviewEvent::Viewport { width, height } => {
                                    page.set(Viewport::from_page(width, height))
                                }
                                PreviewEvent::Probe { x, y, editable } => {
                                    if pending_probe.get_untracked() == Some((x, y)) {
                                        pending_probe.set(None);
                                        if editable && untracked(|| controls.controls_page()) {
                                            entry_ref.focus();
                                        }
                                    }
                                }
                                PreviewEvent::Navigation { id, .. } => {
                                    latest_navigation.set(Some(id));
                                }
                                // A frame from a page the worker has left never reaches here: the
                                // session acknowledges and drops it.
                                PreviewEvent::Frame { bytes, navigation } => {
                                    if let Some(mut capture) = jpeg_capture(bytes) {
                                        if let Some(navigation) = &navigation {
                                            latest_navigation.set(Some(navigation.id));
                                        }
                                        capture.page = page_identity(
                                            page.get_untracked(),
                                            snapshot.get_untracked(),
                                            navigation.as_ref(),
                                        );
                                        frame.set(Some(capture));
                                    }
                                }
                                PreviewEvent::Clipboard { request_id, text } => {
                                    clipboard.copy_out(&request_id, text);
                                }
                                PreviewEvent::NodeRequired => failure = StreamFailure::NodeRequired,
                                PreviewEvent::Unauthorized => failure = StreamFailure::Unauthorized,
                                PreviewEvent::Gone => failure = StreamFailure::Gone,
                                PreviewEvent::HostSetup(setup) => {
                                    failure = StreamFailure::HostSetup(setup)
                                }
                                _ => {}
                            },
                        )
                        .await;
                }
                Err(problem) if problem.is_unauthorized() => failure = StreamFailure::Unauthorized,
                Err(_) => {}
            }
            controls.control.set(None);
            let _ = controls.sender.replace(None);
            frame.set(None);
            page.set(None);
            failed.set(Some(failure));
        });
    });
    cleanup(move || {
        controls.control.try_set(None);
        let _ = controls.sender.try_with(|sender| *sender = None);
    });

    let focus = element_ref();
    let coarse = pointer() == Pointer::Coarse;
    let web_text_field = cfg!(target_arch = "wasm32");
    let web_hardware_keyboard = web_text_field && !coarse;
    let touch = signal(None::<TouchPan>);
    let down = signal_with(None::<(PagePoint, u32)>, SignalEquals::Never);
    effect(move || {
        if !controls.controls_page() {
            down.set(None);
            touch.set(None);
            pending_probe.set(None);
            motion.flush();
            clipboard.reset();
            if entry_focused.get_untracked() {
                entry_ref.blur();
            }
        }
    });
    let position = move |at: Point<Points>| {
        if !frame.with_untracked(Option::is_some) {
            return None;
        }
        page.get_untracked()?
            .project(size.get_untracked(), (at.x.0, at.y.0))
    };
    let mouse =
        move |at: PagePoint, action, button: MouseButton, buttons, click_count, modifiers| {
            let input = BrowserInput::Mouse {
                action,
                x: at.x,
                y: at.y,
                button,
                buttons,
                click_count,
                modifiers,
            };
            if matches!(action, MouseAction::Move) {
                motion.pointer(input);
            } else {
                if matches!(action, MouseAction::Down) {
                    clipboard.invalidate();
                }
                motion.flush();
                controls.send(input);
            }
        };

    let surface = move || {
        when(
            move || failed.with(Option::is_some),
            move || {
                dynamic(move || match failed.get() {
                    Some(failure) => stream_failure(failure, revision).into_element(),
                    None => view().into_element(),
                })
            },
        )
        .otherwise(move || {
            let note_activity = crate::screens::star_prompt::user_activity();
            view()
                .element_ref(&focus)
                .focusable(move || controls.controls_page())
                .capture_keys(move || {
                    if controls.controls_page() && !entry_focused.get() {
                        KeyCapture::All
                    } else {
                        KeyCapture::None
                    }
                })
                .test_id("preview-page")
                .on_blur(move || clipboard.reset())
                .label(t("Streamed browser page"))
                .on_layout(move |bounds: &Bounds<Points>| {
                    size.set((bounds.size.width.0, bounds.size.height.0))
                })
                .on_press(move |event: &PressEvent| {
                    if coarse
                        && controlled(&controls.control.get_untracked())
                        && let Some(at) = position(event.position)
                    {
                        focus.focus();
                        mouse(at, MouseAction::Down, MouseButton::Left, 1, 1, 0);
                        mouse(at, MouseAction::Up, MouseButton::Left, 0, 1, 0);
                        pending_probe.set(Some((at.x, at.y)));
                        controls.send(BrowserInput::Probe { x: at.x, y: at.y });
                    }
                })
                .on_touch(move |event: &TouchEvent| {
                    if coarse && controlled(&controls.control.get_untracked()) {
                        scroll_touch(touch, position, motion, event);
                    }
                })
                .on_press_down(move |event: &PressEvent| {
                    if coarse || !controlled(&controls.control.get_untracked()) {
                        return;
                    }
                    if let Some(at) = position(event.position) {
                        if web_hardware_keyboard {
                            entry_ref.focus();
                        } else {
                            focus.focus();
                        }
                        let clicks = event.clicks.max(1);
                        down.set(Some((at, clicks)));
                        mouse(
                            at,
                            MouseAction::Down,
                            MouseButton::Left,
                            MouseButton::Left.mask(),
                            clicks,
                            mods(event.modifiers),
                        );
                    }
                })
                .on_press_up(move |event: &PressEvent| {
                    if let Some((start, clicks)) = down.get_untracked() {
                        down.set(None);
                        let at = position(event.position).unwrap_or(start);
                        mouse(
                            at,
                            MouseAction::Up,
                            MouseButton::Left,
                            0,
                            clicks,
                            mods(event.modifiers),
                        );
                    }
                })
                .on_mouse_move(move |event: &MouseEvent| {
                    if controlled(&controls.control.get_untracked())
                        && let Some(at) = position(event.position)
                    {
                        let button = if down.get_untracked().is_some() {
                            MouseButton::Left
                        } else {
                            MouseButton::None
                        };
                        mouse(
                            at,
                            MouseAction::Move,
                            button,
                            button.mask(),
                            0,
                            mods(event.modifiers),
                        );
                    }
                })
                .on_wheel(move |event: &WheelEvent| {
                    note_activity();
                    if controlled(&controls.control.get_untracked())
                        && let Some(at) = position(event.position)
                    {
                        let delta = event.delta.points(px(16.0));
                        motion.wheel(WheelMotion {
                            at,
                            delta_x: f64::from(delta.x.0) / at.scale,
                            delta_y: f64::from(delta.y.0) / at.scale,
                            modifiers: mods(event.modifiers),
                        });
                    }
                })
                .on_key_down(move |event: &KeyEvent| {
                    if event.key.as_str() == "Escape" && event.modifiers.shift {
                        focus.blur();
                    } else if !entry_focused.get_untracked() {
                        clipboard.forward(KeyAction::Down, event);
                    }
                })
                .on_key_up(move |event: &KeyEvent| {
                    if !entry_focused.get_untracked() {
                        clipboard.forward(KeyAction::Up, event);
                    }
                })
                .app_class(tw(
                    "relative flex min-h-0 flex-1 items-center justify-center overflow-hidden",
                ))
                .child((coarse || web_text_field).then(|| {
                    browser_entry(clipboard, entry_ref, entry_focused, web_hardware_keyboard)
                }))
                .child(
                    when(
                        move || frame.with(Option::is_some),
                        move || {
                            image(move || {
                                ImageSrc::from(frame.with(|capture| {
                                    capture
                                        .as_ref()
                                        .map(|capture| capture.source.clone())
                                        .unwrap_or_default()
                                }))
                            })
                            .object_fit(ResizeMode::Contain)
                            .pointer_events(PointerEvents::None)
                            .w_full()
                            .h_full()
                            .test_id("preview-jpeg")
                        },
                    )
                    .otherwise(|| {
                        text(t("Connecting to browser…"))
                            .app_class(tw("text-sm text-muted-foreground"))
                    }),
                )
        })
    };
    let annotate = move || {
        let Some(capture) = frame.get_untracked() else {
            return;
        };
        let current = snapshot.get_untracked();
        // The frame has to belong to the page the snapshot names now.
        let Some(page) = capture.page.clone().filter(|page| {
            frame_matches(page, current.as_ref(), latest_navigation.get_untracked())
        }) else {
            return;
        };
        if !service.get().can_annotate() {
            return;
        }
        focus.blur();
        annotation.set(Some(Rc::new(Annotation { capture, page })));
    };
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(when(
            move || controls.control.get().is_some() && annotation.with(Option::is_none),
            move || control_bar(controls),
        ))
        .child(when(
            move || {
                frame.with(Option::is_some)
                    && annotation.with(Option::is_none)
                    && service.get().can_annotate()
            },
            move || {
                button(
                    ButtonContent::Label(t("Annotate preview")),
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    move || {
                        !frame.with(|capture| {
                            capture
                                .as_ref()
                                .and_then(|capture| capture.page.as_ref())
                                .is_some_and(|page| {
                                    snapshot.with(|current| {
                                        frame_matches(
                                            page,
                                            current.as_ref(),
                                            latest_navigation.get(),
                                        )
                                    })
                                })
                        })
                    },
                    annotate,
                )
            },
        ))
        .child(
            when(
                move || annotation.with(Option::is_some),
                move || {
                    let Some(current) = annotation.get_untracked() else {
                        return view().into_element();
                    };
                    annotation::editor(service.get(), current, tasks, move || annotation.set(None))
                        .into_element()
                },
            )
            .otherwise(surface),
        )
}

fn stream_failure(failure: StreamFailure, revision: Signal<u64>) -> impl IntoElement {
    let message = match &failure {
        StreamFailure::Unavailable => t("Browser unavailable"),
        StreamFailure::Unauthorized => {
            t("Pair this client again with preview access to control browser previews.")
        }
        StreamFailure::Gone => t("This browser tab is closed."),
        StreamFailure::HostSetup(setup) => t(host_setup_message(setup)),
        StreamFailure::NodeRequired => {
            t("Server browser automation requires Node.js and playwright-core.")
        }
    };
    let retry = matches!(
        failure,
        StreamFailure::Unavailable | StreamFailure::HostSetup(_) | StreamFailure::NodeRequired
    );
    let command = match failure {
        StreamFailure::HostSetup(setup) => Some(setup.command),
        _ => None,
    };
    view()
        .app_class(tw(
            "flex min-h-0 flex-1 flex-col items-center justify-center gap-3 p-8 text-center",
        ))
        .child(text(message).app_class(tw("text-sm text-muted-foreground")))
        .child(command.map(|command| text(command).app_class(tw("select-text font-mono text-sm"))))
        .child(retry.then(|| {
            button(
                ButtonContent::Label(t("Try again")),
                ButtonVariant::Outline,
                ButtonSize::Sm,
                || false,
                move || revision.update(|value| *value += 1),
            )
        }))
}

const SENTINELS: [char; 2] = ['\u{200b}', '\u{200c}'];

fn mobile_text(value: &str, sentinel: char) -> &str {
    value
        .strip_prefix(sentinel)
        .or_else(|| value.strip_suffix(sentinel))
        .unwrap_or(value)
}

fn browser_entry(
    clipboard: ClipboardShortcuts,
    entry: ElementRef,
    focused: Signal<bool>,
    hardware_keyboard: bool,
) -> impl IntoElement {
    let controls = clipboard.controls;
    // A sentinel keeps native Backspace observable when the remote field owns the text.
    let alternate = signal(false);
    let shortcuts = KeyCapture::keys(
        ["ctrl+c", "cmd+c", "ctrl+x", "cmd+x", "shift+escape"]
            .into_iter()
            .chain(
                (!cfg!(target_arch = "wasm32"))
                    .then_some(["ctrl+v", "cmd+v", "shift+insert"])
                    .into_iter()
                    .flatten(),
            )
            .filter_map(|key| Keystroke::parse(key, os()).ok()),
    );
    crate::ui::input::editable_input()
        .element_ref(&entry)
        .test_id("preview-mobile-input")
        .label(t("Browser page input"))
        .value(move || SENTINELS[usize::from(alternate.get())].to_string())
        .auto_capitalize(AutoCapitalize::None)
        .auto_correct(false)
        .paste_behavior(PasteBehavior::Report)
        .on_paste(move |event: &nsh_core::PasteEvent| {
            if clipboard.owns_active_page() && !event.text.is_empty() {
                controls.send(BrowserInput::Text {
                    text: event.text.clone(),
                });
            }
        })
        .capture_keys(shortcuts)
        .on_key_down(move |event: &KeyEvent| {
            if event.key.as_str() == "Escape" && event.modifiers.shift {
                entry.blur();
            } else if hardware_keyboard || event.default_prevented {
                clipboard.forward(KeyAction::Down, event);
            }
        })
        .on_key_up(move |event: &KeyEvent| {
            if hardware_keyboard || event.default_prevented {
                clipboard.forward(KeyAction::Up, event);
            }
        })
        .on_focus(move || {
            focused.set(true);
            entry.set_selection(1, 1);
        })
        .on_blur(move || {
            clipboard.reset();
            focused.set(false);
        })
        .on_change(move |value: &str| {
            if !focused.get_untracked() || !untracked(|| controls.controls_page()) {
                return;
            }
            if !hardware_keyboard {
                clipboard.invalidate();
                let text = mobile_text(value, SENTINELS[usize::from(alternate.get_untracked())]);
                if value.is_empty() {
                    entry_key(controls, "Backspace", None);
                } else if !text.is_empty() {
                    controls.send(BrowserInput::Text {
                        text: text.to_owned(),
                    });
                }
            }
            alternate.update(|state| *state = !*state);
            after_answer(move || entry.set_selection(1, 1));
        })
        .submit_behavior(SubmitBehavior::Submit)
        .on_submit(move |_: &str| {
            if !hardware_keyboard && untracked(|| controls.controls_page()) {
                entry_key(controls, "Enter", Some("\r"));
            }
        })
        .pointer_events(PointerEvents::None)
        .app_class(tw("absolute bottom-0 left-0"))
        .w(px(1.0))
        .h(px(1.0))
        .opacity(0.01)
}

fn entry_key(controls: StreamControls, key: &str, text: Option<&str>) {
    for action in [KeyAction::Down, KeyAction::Up] {
        controls.send(BrowserInput::Key {
            action,
            key: key.to_owned(),
            code: key.to_owned(),
            text: if matches!(action, KeyAction::Down) {
                text.map(str::to_owned)
            } else {
                None
            },
            modifiers: 0,
            request_id: None,
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
struct TouchPan {
    id: u32,
    previous: Point<Points>,
    panning: bool,
}

fn scroll_touch(
    pan: Signal<Option<TouchPan>>,
    position: impl Fn(Point<Points>) -> Option<PagePoint>,
    motion: Motion,
    event: &TouchEvent,
) {
    if event.phase == TouchPhase::Cancel {
        pan.set(None);
        return;
    }
    let previous = pan.get_untracked();
    let Some(point) = event.points.iter().find(|point| {
        point.changed
            && point.pointer_type == PointerType::Touch
            && previous.is_none_or(|pan| pan.id == point.id)
    }) else {
        return;
    };
    match event.phase {
        TouchPhase::Start => {
            if previous.is_none() && position(point.location).is_some() {
                pan.set(Some(TouchPan {
                    id: point.id,
                    previous: point.location,
                    panning: false,
                }));
            }
        }
        TouchPhase::Move => {
            let Some(mut current) = previous else { return };
            let delta = current.previous - point.location;
            if !current.panning && delta.x.0.hypot(delta.y.0) < 6.0 {
                return;
            }
            if let Some(at) = position(point.location) {
                motion.wheel(WheelMotion {
                    at,
                    delta_x: f64::from(delta.x.0) / at.scale,
                    delta_y: f64::from(delta.y.0) / at.scale,
                    modifiers: 0,
                });
            }
            current.previous = point.location;
            current.panning = true;
            pan.set(Some(current));
        }
        TouchPhase::End | TouchPhase::Cancel => pan.set(None),
    }
}

/// The page a frame arriving now belongs to: the committed page of the snapshot, with the
/// viewport the worker last reported.
/// A frame the worker tagged must also have been painted for the URL the snapshot reports: the
/// snapshot can name the new page while a frame of the old one is still on its way.
fn page_identity(
    viewport: Option<Viewport>,
    snapshot: Option<PreviewSessionSnapshot>,
    navigation: Option<&FrameNavigation>,
) -> Option<PageIdentity> {
    let snapshot = snapshot?;
    let PreviewNavStatus::Success { url, title } = &snapshot.nav_status else {
        return None;
    };
    if let Some(navigation) = navigation
        && navigation.url.as_deref() != Some(url.0.as_str())
    {
        return None;
    }
    Some(PageIdentity {
        thread_id: snapshot.thread_id.0.clone(),
        url: url.0.clone(),
        title: (!title.is_empty()).then(|| title.clone()),
        viewport: viewport?,
        navigation: navigation.map(|navigation| navigation.id),
    })
}

/// Whether a frame tagged `page` still shows the page the snapshot reports. A tagged frame must
/// also belong to the latest commit the stream reported, which tells a reload or a return to the
/// same URL apart from the page the frame was painted for.
fn frame_matches(
    page: &PageIdentity,
    snapshot: Option<&PreviewSessionSnapshot>,
    latest_navigation: Option<u64>,
) -> bool {
    page.navigation
        .is_none_or(|navigation| latest_navigation == Some(navigation))
        && snapshot.is_some_and(|snapshot| {
            snapshot.thread_id.0 == page.thread_id
                && matches!(&snapshot.nav_status, PreviewNavStatus::Success { url, .. } if url.0 == page.url)
        })
}

fn jpeg_capture(bytes: Vec<u8>) -> Option<Capture> {
    if image_mime(&bytes) != Some("image/jpeg") {
        return None;
    }
    let (width, height) = image_size(&bytes)?;
    Some(Capture {
        pixels: Viewport::from_page(f64::from(width), f64::from(height))?,
        source: preview_data_url("image/jpeg", &bytes).into(),
        jpeg: Rc::new(bytes),
        page: None,
    })
}

fn mods(modifiers: Modifiers) -> u8 {
    preview_modifiers(
        modifiers.alt,
        modifiers.ctrl,
        modifiers.cmd,
        modifiers.shift,
    )
}

#[derive(Clone, Copy)]
struct ClipboardShortcuts {
    controls: StreamControls,
    tasks: TaskOwner,
    paste_keys: Stored<[bool; 2]>,
    pending_copy: Stored<Option<String>>,
    interaction: Stored<u64>,
}

impl ClipboardShortcuts {
    fn invalidate(self) {
        self.interaction
            .with(|epoch| *epoch = epoch.wrapping_add(1));
        self.pending_copy.replace(None);
    }

    fn reset(self) {
        self.invalidate();
        self.paste_keys.replace([false; 2]);
    }

    fn forward(self, action: KeyAction, event: &KeyEvent) {
        if !self.owns_active_page() || matches!(event.key.as_str(), "Process" | "Unidentified") {
            return;
        }
        let key = event.key.as_str();
        let shortcut = event.modifiers.ctrl || event.modifiers.cmd;
        let down = matches!(action, KeyAction::Down);
        if down && !event.repeat {
            self.invalidate();
        }
        let paste = if key.eq_ignore_ascii_case("v") {
            Some((0, shortcut))
        } else if key == "Insert" {
            Some((1, event.modifiers.shift))
        } else {
            None
        };
        if let Some((index, gesture)) = paste {
            let claimed = self.paste_keys.with(|keys| {
                let pressed = keys[index];
                keys[index] = down && (gesture || pressed);
                pressed || gesture
            });
            if claimed {
                if down && !event.repeat && !cfg!(target_arch = "wasm32") {
                    self.paste();
                }
                return;
            }
        }
        let copying = down
            && matches!(mods(event.modifiers) & 0b0111, 2 | 4)
            && (key.eq_ignore_ascii_case("c") || key.eq_ignore_ascii_case("x"));
        if copying && event.repeat {
            return;
        }
        let request_id = copying.then(|| self.interaction.get().to_string());
        if forward_key(self.controls, action, event, request_id.clone()) && copying {
            self.pending_copy.replace(request_id);
        }
    }

    fn paste(self) {
        let Some(sender) = self.controls.sender.get() else {
            return;
        };
        let Some(control) = self.controls.control.get_untracked() else {
            return;
        };
        let clipboard = clipboard_string();
        let interaction = self.interaction.get();
        self.tasks.spawn(async move {
            let text = clipboard.await;
            if !text.is_empty()
                && untracked(lifecycle) == Lifecycle::Active
                && self.interaction.get() == interaction
                && self.controls.control.with_untracked(|current| {
                    controlled(current)
                        && current
                            .as_ref()
                            .is_some_and(|current| current.generation == control.generation)
                })
            {
                enqueue(&sender, BrowserInput::Text { text });
            }
        });
    }

    fn owns_active_page(self) -> bool {
        untracked(|| lifecycle() == Lifecycle::Active && self.controls.controls_page())
    }

    fn copy_out(self, request_id: &str, text: String) {
        if !self.owns_active_page() {
            return;
        }
        let matched = self.pending_copy.with(|pending| {
            if pending.as_deref() != Some(request_id) {
                return false;
            }
            *pending = None;
            true
        });
        if matched && !text.is_empty() {
            set_clipboard(text);
        }
    }
}

fn forward_key(
    controls: StreamControls,
    action: KeyAction,
    event: &KeyEvent,
    request_id: Option<String>,
) -> bool {
    let key = event.key.to_string();
    let text = if matches!(action, KeyAction::Down) && !event.modifiers.ctrl && !event.modifiers.cmd
    {
        match key.as_str() {
            "Enter" => Some(String::from("\r")),
            key if key.chars().count() == 1 => Some(key.to_owned()),
            _ => None,
        }
    } else {
        None
    };
    controls.try_send(BrowserInput::Key {
        action,
        key,
        code: event.code.to_string(),
        text,
        modifiers: mods(event.modifiers),
        request_id,
    })
}

fn control_bar(controls: StreamControls) -> impl IntoElement {
    view()
        .app_class(tw(
            "flex shrink-0 items-center justify-between border-b border-border/60 px-2",
        ))
        .child(
            text(move || {
                controls.control.with(|control| {
                    control.as_ref().map_or_else(String::new, |control| {
                        crate::i18n::Text::client_key(control.label())
                            .resolve()
                            .to_string()
                    })
                })
            })
            .app_class(tw("text-xs text-muted-foreground")),
        )
        .child(when(
            move || {
                controls
                    .control
                    .with(|control| control.as_ref().is_some_and(|state| state.can_operate))
            },
            move || {
                dynamic(move || {
                    let own = controls.controls_page();
                    button(
                        ButtonContent::Label(if own {
                            t("Release control")
                        } else {
                            t("Take control")
                        }),
                        ButtonVariant::Ghost,
                        ButtonSize::Xs,
                        || false,
                        move || {
                            controls.send(if own {
                                BrowserInput::ReleaseControl
                            } else {
                                BrowserInput::TakeControl
                            });
                        },
                    )
                })
            },
        ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn snapshot(thread: &str, nav: serde_json::Value) -> PreviewSessionSnapshot {
        serde_json::from_value(json!({
            "threadId": thread, "tabId": "tab", "runtime": "server",
            "updatedAt": "2026-01-01T00:00:00.000Z",
            "canGoBack": false, "canGoForward": false, "navStatus": nav,
        }))
        .expect("snapshot")
    }

    fn success(url: &str, title: &str) -> serde_json::Value {
        json!({"_tag": "Success", "url": url, "title": title})
    }

    const VIEWPORT: Viewport = Viewport {
        width: 800,
        height: 600,
    };

    #[test]
    fn a_frame_carries_the_page_it_arrived_on() {
        let page = page_identity(
            Some(VIEWPORT),
            Some(snapshot("thread", success("https://a.test/", "A"))),
            None,
        )
        .expect("identity");
        assert_eq!(page.url, "https://a.test/");
        assert_eq!(page.title.as_deref(), Some("A"));
        assert_eq!(page.viewport, VIEWPORT);
        let untitled = page_identity(
            Some(VIEWPORT),
            Some(snapshot("thread", success("https://a.test/", ""))),
            None,
        )
        .expect("identity");
        assert_eq!(untitled.title, None);
    }

    #[test]
    fn a_frame_without_a_committed_page_or_viewport_has_no_identity() {
        let loading = json!({"_tag": "Loading", "url": "https://a.test/", "title": ""});
        assert_eq!(
            page_identity(Some(VIEWPORT), Some(snapshot("thread", loading)), None),
            None
        );
        assert_eq!(
            page_identity(
                None,
                Some(snapshot("thread", success("https://a.test/", "A"))),
                None
            ),
            None
        );
        assert_eq!(page_identity(Some(VIEWPORT), None, None), None);
    }

    #[test]
    fn a_frame_from_the_previous_page_cannot_be_annotated_after_navigation() {
        let page = page_identity(
            Some(VIEWPORT),
            Some(snapshot("thread", success("https://a.test/", "A"))),
            None,
        )
        .expect("identity");
        let same = snapshot("thread", success("https://a.test/", "A (renamed)"));
        assert!(frame_matches(&page, Some(&same), None));
        let moved = snapshot("thread", success("https://b.test/", "B"));
        assert!(!frame_matches(&page, Some(&moved), None));
        let loading = json!({"_tag": "Loading", "url": "https://a.test/", "title": ""});
        assert!(!frame_matches(
            &page,
            Some(&snapshot("thread", loading)),
            None
        ));
        let other_thread = snapshot("other", success("https://a.test/", "A"));
        assert!(!frame_matches(&page, Some(&other_thread), None));
        assert!(!frame_matches(&page, None, None));
    }

    fn tagged(id: u64, url: Option<&str>) -> FrameNavigation {
        FrameNavigation {
            id,
            url: url.map(str::to_owned),
        }
    }

    #[test]
    fn a_tagged_frame_takes_its_url_from_the_worker_not_the_snapshot() {
        let a = Some(snapshot("thread", success("https://a.test/", "A")));
        let page = page_identity(
            Some(VIEWPORT),
            a.clone(),
            Some(&tagged(2, Some("https://a.test/"))),
        )
        .expect("identity");
        assert_eq!(page.navigation, Some(2));
        // The snapshot already names page a, but the frame was painted for page b's predecessor.
        assert_eq!(
            page_identity(
                Some(VIEWPORT),
                a.clone(),
                Some(&tagged(1, Some("https://old.test/")))
            ),
            None
        );
        // A commit whose URL was never heard has no identity to annotate.
        assert_eq!(
            page_identity(Some(VIEWPORT), a, Some(&tagged(3, None))),
            None
        );
    }

    #[test]
    fn a_frame_from_an_earlier_navigation_of_the_same_url_cannot_be_annotated() {
        let current = snapshot("thread", success("https://a.test/", "A"));
        let page = page_identity(
            Some(VIEWPORT),
            Some(current.clone()),
            Some(&tagged(1, Some("https://a.test/"))),
        )
        .expect("identity");
        assert!(frame_matches(&page, Some(&current), Some(1)));
        // The page reloaded (or went a -> b -> a): same URL, newer commit.
        assert!(!frame_matches(&page, Some(&current), Some(2)));
        assert!(!frame_matches(&page, Some(&current), None));
    }

    #[test]
    fn a_saturated_queue_reserves_room_for_releases_and_stays_open() {
        let (sender, mut receiver) = mpsc::unbounded();
        for _ in 0..(MAX_QUEUED_INPUTS - RELEASE_RESERVE) {
            assert!(enqueue(&sender, BrowserInput::Reload));
        }
        assert!(!enqueue(&sender, BrowserInput::Reload));
        assert!(enqueue(&sender, BrowserInput::ReleaseControl));
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_ok());
        assert!(enqueue(&sender, BrowserInput::Reload));
    }

    #[test]
    fn mobile_caret_artifact_is_removed_from_either_end() {
        for sentinel in SENTINELS {
            assert_eq!(mobile_text(&format!("{sentinel}a"), sentinel), "a");
            assert_eq!(mobile_text(&format!("b{sentinel}"), sentinel), "b");
            assert_eq!(mobile_text(&sentinel.to_string(), sentinel), "");
        }
        assert_eq!(mobile_text("a\u{200c}b", SENTINELS[1]), "a\u{200c}b");
    }

    #[test]
    fn jpeg_rejects_untrusted_formats_and_excessive_dimensions() {
        assert!(jpeg_capture(b"<svg></svg>".to_vec()).is_none());
        assert!(jpeg_capture(vec![0xff, 0xd8, 0xff]).is_none());
        let mut jpeg = include_bytes!("../../../tests/ui/prv_2.jpg").to_vec();
        assert!(jpeg_capture(jpeg.clone()).is_some());
        let sof = jpeg
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xc0])
            .expect("SOF");
        jpeg[sof + 5..sof + 7].copy_from_slice(&3840_u16.to_be_bytes());
        jpeg[sof + 7..sof + 9].copy_from_slice(&3840_u16.to_be_bytes());
        assert!(
            jpeg_capture(jpeg.clone()).is_none(),
            "JPEG exceeds the viewport area"
        );
        jpeg[sof + 5..sof + 7].copy_from_slice(&1_u16.to_be_bytes());
        jpeg[sof + 7..sof + 9].copy_from_slice(&4096_u16.to_be_bytes());
        assert!(
            jpeg_capture(jpeg.clone()).is_none(),
            "JPEG exceeds the side limit"
        );
    }
}
