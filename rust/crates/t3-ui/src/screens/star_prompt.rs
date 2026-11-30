//! App-wide GitHub star prompt. The successful send's session supplies the forge account.
#[cfg(target_arch = "wasm32")]
mod browser;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use futures::{FutureExt, StreamExt, channel::mpsc, future};
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::{TouchEvent, TouchPhase};
use nsh_core::{element::desktop::current_window, prelude::*};
use t3_client::{
    composition::{
        ClientRuntime,
        star_prompt::{StarPrompt, StarTarget},
    },
    platform::{Platform, PlatformEvent},
};

use crate::{
    runtime::tasks::{TaskOwner, watch},
    ui::{
        button::ButtonVariant,
        icon::{Icon, icon_with_class},
        toast::{
            Action, ActionLayout, ThreadToastData, ToastId, ToastOptions, ToastUpdate, Variant,
            toast_manager,
        },
    },
};

const IDLE_MS: u64 = 30_000;

#[derive(Clone)]
struct Activity(Rc<ActivityState>);

struct ActivityState {
    clock: Box<dyn Fn() -> u64>,
    last: Cell<u64>,
    focused: Cell<bool>,
    wake: RefCell<mpsc::Sender<()>>,
}

impl Activity {
    fn note(&self) {
        self.0.last.set((self.0.clock)());
        let _ = self.0.wake.borrow_mut().try_send(());
    }
}

pub(crate) fn mount<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) {
    let prompt = client.star_prompt();
    let clock = prompt.platform().clone();
    let (wake, changes) = mpsc::channel(0);
    let window = current_window();
    let activity = Activity(Rc::new(ActivityState {
        clock: Box::new(move || clock.monotonic_ms()),
        last: Cell::new(0),
        focused: Cell::new(window.state().is_none_or(|state| state.focused)),
        wake: RefCell::new(wake),
    }));
    let focus = activity.clone();
    window.on_focus_change(move |focused| {
        focus.0.focused.set(focused);
        focus.note();
    });
    provide_context(activity.clone());

    let mut sends = client.prompt_sends();
    let owner = TaskOwner::here();
    let shown = Rc::new(Cell::new(None));
    let cleanup_id = shown.clone();
    cleanup(move || {
        if let Some(id) = cleanup_id.take() {
            toast_manager().close(id);
        }
    });

    watch(async move {
        while let Some(environment) = sends.next().await {
            if !matches!(prompt.record_send().await, Ok(true)) {
                continue;
            }
            // Spend the single session attempt before checking the forge, as in the web client.
            drop(sends);
            let Some((target, starred)) = prompt.check(&environment).await else {
                return;
            };
            if starred {
                prompt.dismiss().await;
                return;
            }
            wait_for_idle(prompt.platform(), activity, changes).await;
            if matches!(prompt.dismissed().await, Ok(false)) && target.is_live() {
                show(owner, prompt, target, shown);
            }
            return;
        }
    });
}

pub(crate) fn monitor_input(content: impl IntoElement) -> AnyElement {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(activity) = use_context::<Activity>() {
        let mouse = activity.clone();
        let wheel = activity.clone();
        let keys = activity.clone();
        return view()
            .flex_1()
            .w_full()
            .h_full()
            .on_mouse_up(move |_: &MouseEvent| mouse.note())
            .on_wheel(move |_: &WheelEvent| wheel.note())
            .on_key_down(move |_: &KeyEvent| keys.note())
            .on_touch(move |event: &TouchEvent| {
                if event.phase == TouchPhase::Start {
                    activity.note();
                }
            })
            .child(content)
            .into_element();
    }
    content.into_element()
}

async fn wait_for_idle(
    platform: &impl Platform,
    activity: Activity,
    mut changes: mpsc::Receiver<()>,
) {
    #[cfg(target_arch = "wasm32")]
    let _browser_activity = browser::listen(activity.clone());
    let mut lifecycle = platform.events().fuse();
    let mut foreground = true;
    activity.note();
    loop {
        let remaining = IDLE_MS.saturating_sub(
            platform
                .monotonic_ms()
                .saturating_sub(activity.0.last.get()),
        );
        let focused = activity.0.focused.get();
        #[cfg(target_arch = "wasm32")]
        let focused = focused && browser::focused();
        if remaining == 0 && foreground && focused {
            return;
        }
        let timer = if remaining > 0 {
            platform.sleep(remaining)
        } else {
            future::pending().boxed_local()
        };
        let timer = timer.fuse();
        let change = changes.next().fuse();
        futures::pin_mut!(timer, change);
        futures::select_biased! {
            event = lifecycle.next() => match event {
                Some(PlatformEvent::Suspended) => foreground = false,
                Some(PlatformEvent::Foreground) => {
                    foreground = true;
                    activity.note();
                }
                _ => {}
            },
            _ = change => {},
            _ = timer => {},
        }
    }
}

fn show<P: Platform + Clone + 'static>(
    owner: TaskOwner,
    prompt: StarPrompt<P>,
    target: StarTarget,
    shown: Rc<Cell<Option<ToastId>>>,
) {
    let star_prompt = prompt.clone();
    let star_id = shown.clone();
    let id = toast_manager().add(ToastOptions {
        title: "Enjoying T3 Code?".into(),
        description: Some("Give us a star on GitHub to let us know!".into()),
        timeout: None,
        data: prompt_actions(
            owner,
            prompt,
            shown.clone(),
            Action {
                label: "Star on GitHub".into(),
                disabled: false,
                on_press: Rc::new(move || {
                    if let Some(id) = star_id.get() {
                        star(
                            owner,
                            id,
                            star_prompt.clone(),
                            target.clone(),
                            star_id.clone(),
                        );
                    }
                }),
            },
        ),
        ..Default::default()
    });
    shown.set(Some(id));
}

// Actions in this group stay open until the callback closes or updates the toast.
fn prompt_actions<P: Platform + Clone + 'static>(
    owner: TaskOwner,
    prompt: StarPrompt<P>,
    shown: Rc<Cell<Option<ToastId>>>,
    star: Action,
) -> ThreadToastData {
    let dismiss_id = shown.clone();
    ThreadToastData {
        action_layout: ActionLayout::StackedEnd,
        leading_icon: Some(Rc::new(|| {
            icon_with_class(Icon::Star, "size-4 text-warning-foreground").into_element()
        })),
        on_close: Some(Rc::new(move || {
            shown.set(None);
            let prompt = prompt.clone();
            owner.spawn(async move { prompt.dismiss().await });
        })),
        additional_actions: vec![(
            "dismiss".into(),
            Action {
                label: "Dismiss".into(),
                disabled: false,
                on_press: Rc::new(move || {
                    if let Some(id) = dismiss_id.get() {
                        toast_manager().dismiss(id);
                    }
                }),
            },
        )],
        secondary_action: Some(star),
        secondary_action_variant: Some(ButtonVariant::Ghost),
        ..Default::default()
    }
}

fn star<P: Platform + Clone + 'static>(
    owner: TaskOwner,
    id: ToastId,
    prompt: StarPrompt<P>,
    target: StarTarget,
    shown: Rc<Cell<Option<ToastId>>>,
) {
    let manager = toast_manager();
    if !manager.update(
        id,
        ToastUpdate {
            data: Some(prompt_actions(
                owner,
                prompt.clone(),
                shown.clone(),
                Action {
                    label: "Starring…".into(),
                    disabled: true,
                    on_press: Rc::new(|| {}),
                },
            )),
            ..Default::default()
        },
    ) {
        return;
    }
    owner.spawn(async move {
        if target.star().await {
            prompt.dismiss().await;
            manager.update(
                id,
                ToastOptions {
                    variant: Variant::Success,
                    title: "Thanks for the star!".into(),
                    description: Some("It really helps T3 Code grow.".into()),
                    timeout: Some(Duration::from_secs(5)),
                    ..Default::default()
                },
            );
            return;
        }

        #[cfg(target_arch = "wasm32")]
        if !browser::can_open_tab() {
            let opening = prompt.clone();
            manager.update(
                id,
                ToastUpdate {
                    data: Some(prompt_actions(
                        owner,
                        prompt,
                        shown,
                        Action {
                            label: "Open GitHub".into(),
                            disabled: false,
                            on_press: Rc::new(move || {
                                let prompt = opening.clone();
                                toast_manager().dismiss(id);
                                owner.spawn(async move { prompt.open_repository().await });
                            }),
                        },
                    )),
                    ..Default::default()
                },
            );
            return;
        }

        if shown.get() == Some(id) {
            manager.dismiss(id);
            prompt.open_repository().await;
        }
    });
}
