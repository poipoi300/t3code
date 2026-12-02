//! Browser activity uses passive window capture so embedded editors and wheel handlers keep
//! their normal input behavior.
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{AddEventListenerOptions, Event, Window, window};

use super::Activity;

const EVENTS: [&str; 4] = ["pointerdown", "keydown", "wheel", "focus"];

pub(super) struct Listeners {
    window: Window,
    input: Closure<dyn FnMut(Event)>,
    focus: Closure<dyn FnMut(Event)>,
}

impl Listeners {
    fn callback(&self, event: &str) -> &Closure<dyn FnMut(Event)> {
        if event == "focus" {
            &self.focus
        } else {
            &self.input
        }
    }
}

pub(super) fn listen(activity: Activity) -> Option<Listeners> {
    let window = window()?;
    let focus_activity = activity.clone();
    let input = Closure::new(move |_: Event| activity.browser_input());
    let focus = Closure::new(move |_: Event| focus_activity.focus_changed());
    let options = AddEventListenerOptions::new();
    options.set_capture(true);
    options.set_passive(true);
    let listeners = Listeners {
        window,
        input,
        focus,
    };
    for event in EVENTS {
        listeners
            .window
            .add_event_listener_with_callback_and_add_event_listener_options(
                event,
                listeners.callback(event).as_ref().unchecked_ref(),
                &options,
            )
            .ok()?;
    }
    Some(listeners)
}

impl Drop for Listeners {
    fn drop(&mut self) {
        for event in EVENTS {
            let _ = self.window.remove_event_listener_with_callback_and_bool(
                event,
                self.callback(event).as_ref().unchecked_ref(),
                true,
            );
        }
    }
}

pub(super) fn focused() -> bool {
    window()
        .and_then(|window| window.document())
        .is_some_and(|document| {
            document.has_focus().unwrap_or(false)
                && document.active_element().is_none_or(|element| {
                    !matches!(element.local_name().as_str(), "iframe" | "webview")
                })
        })
}

pub(super) fn can_open_tab() -> bool {
    window().is_some_and(|window| {
        let activation = window.navigator().user_activation();
        activation.is_undefined() || activation.is_active()
    })
}
