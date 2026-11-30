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
    armed: Cell<bool>,
    last: Cell<u64>,
    focused: Cell<bool>,
    foreground: Cell<bool>,
    wake: RefCell<mpsc::Sender<()>>,
}

impl Activity {
    fn note(&self) {
        if self.0.armed.get() {
            self.0.last.set((self.0.clock)());
        }
    }

    fn focus_changed(&self) {
        if self.0.armed.get() {
            self.note();
            let _ = self.0.wake.borrow_mut().try_send(());
        }
    }
}

// NSH sends wheel input to the nearest listener. Capture this once when mounting each handler.
pub(crate) fn user_activity() -> impl Fn() {
    let activity = use_context::<Activity>();
    move || {
        if let Some(activity) = &activity {
            activity.note();
        }
    }
}

pub(crate) fn mount<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) {
    let prompt = client.star_prompt();
    let clock = prompt.platform().clone();
    let (wake, changes) = mpsc::channel(0);
    let window = current_window();
    let activity = Activity(Rc::new(ActivityState {
        clock: Box::new(move || clock.monotonic_ms()),
        armed: Cell::new(false),
        last: Cell::new(0),
        focused: Cell::new(window.state().is_none_or(|state| state.focused)),
        foreground: Cell::new(true),
        wake: RefCell::new(wake),
    }));
    let focus = activity.clone();
    window.on_focus_change(move |focused| {
        focus.0.focused.set(focused);
        focus.focus_changed();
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

    let foreground = activity.clone();
    let lifecycle = prompt.platform().events().for_each(move |event| {
        match event {
            PlatformEvent::Suspended => foreground.0.foreground.set(false),
            PlatformEvent::Foreground => {
                foreground.0.foreground.set(true);
                foreground.focus_changed();
            }
            _ => {}
        }
        future::ready(())
    });
    let attempt = async move {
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
    };
    watch(async move {
        // Poll lifecycle events before the attempt so transitions during the forge check count.
        futures::pin_mut!(lifecycle, attempt);
        if let future::Either::Left(((), attempt)) = future::select(lifecycle, attempt).await {
            attempt.await;
        }
    });
}

pub(crate) fn monitor_input(content: impl IntoElement) -> AnyElement {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(activity) = use_context::<Activity>() {
        let mouse = activity.clone();
        let keys = activity.clone();
        return view()
            .flex_1()
            .w_full()
            .h_full()
            .on_mouse_up(move |_: &MouseEvent| mouse.note())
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
    activity.0.armed.set(true);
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
        if remaining == 0 && activity.0.foreground.get() && focused {
            activity.0.armed.set(false);
            return;
        }
        let timer = if remaining > 0 {
            platform.sleep(remaining)
        } else {
            future::pending().boxed_local()
        };
        let _ = future::select(changes.next(), timer).await;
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
        action: Some(Action {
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
        }),
        data: prompt_data(owner, prompt, shown.clone()),
        ..Default::default()
    });
    shown.set(Some(id));
}

fn prompt_data<P: Platform + Clone + 'static>(
    owner: TaskOwner,
    prompt: StarPrompt<P>,
    shown: Rc<Cell<Option<ToastId>>>,
) -> ThreadToastData {
    let dismiss_id = shown.clone();
    ThreadToastData {
        action_layout: ActionLayout::StackedEnd,
        keep_open_on_action: true,
        leading_icon: Some(Rc::new(|| {
            icon_with_class(Icon::Star, "size-4 text-warning-foreground").into_element()
        })),
        on_close: Some(Rc::new(move || {
            shown.set(None);
            let prompt = prompt.clone();
            owner.spawn(async move { prompt.dismiss().await });
        })),
        secondary_action: Some(Action {
            label: "Dismiss".into(),
            disabled: false,
            on_press: Rc::new(move || {
                if let Some(id) = dismiss_id.get() {
                    toast_manager().dismiss(id);
                }
            }),
        }),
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
            action: Some(Some(Action {
                label: "Starring…".into(),
                disabled: true,
                on_press: Rc::new(|| {}),
            })),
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
            manager.update(
                id,
                ToastUpdate {
                    action: Some(Some(Action {
                        label: "Open GitHub".into(),
                        disabled: false,
                        on_press: Rc::new(move || {
                            let prompt = prompt.clone();
                            toast_manager().dismiss(id);
                            owner.spawn(async move { prompt.open_repository().await });
                        }),
                    })),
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
