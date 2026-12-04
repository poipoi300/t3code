//! `components/ui/input.tsx`: a single-line field bound to a signal.

use nsh_core::prelude::*;

use crate::{
    keys::bindings::Keybindings,
    theme::{metrics, palette},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputSize {
    #[default]
    Default,
    Lg,
}

/// A text field. `placeholder` and `label` are already translated; `label` is the accessible name.
pub fn text_field(
    value: Signal<String>,
    placeholder: String,
    label: String,
    size: InputSize,
    on_submit: impl Fn() + 'static,
) -> nsh_base::Input {
    field(value, placeholder, label, size, false, || false, on_submit)
}

/// `<Input disabled={..}>`: [`text_field`] that can be disabled.
pub fn text_field_with(
    value: Signal<String>,
    placeholder: String,
    label: String,
    size: InputSize,
    disabled: impl Fn() -> bool + 'static,
    on_submit: impl Fn() + 'static,
) -> nsh_base::Input {
    field(value, placeholder, label, size, false, disabled, on_submit)
}

/// `<Input type="password" disabled={..}>`: the same field with what is typed hidden.
pub fn masked_text_field(
    value: Signal<String>,
    placeholder: String,
    label: String,
    disabled: impl Fn() -> bool + 'static,
    on_submit: impl Fn() + 'static,
) -> impl IntoElement {
    field(
        value,
        placeholder,
        label,
        InputSize::Default,
        true,
        disabled,
        on_submit,
    )
}

fn field(
    value: Signal<String>,
    placeholder: String,
    label: String,
    size: InputSize,
    masked: bool,
    disabled: impl Fn() -> bool + 'static,
    on_submit: impl Fn() + 'static,
) -> nsh_base::Input {
    let height = move || {
        let m = metrics();
        px(match size {
            InputSize::Default => m.control,
            InputSize::Lg => m.control_lg,
        })
    };
    editable_input()
        .masked(masked)
        .disabled(disabled)
        .value(move || value.get())
        .on_change(move |text: &str| value.set(text.to_owned()))
        .on_submit(move |_: &str| on_submit())
        .submit_behavior(SubmitBehavior::Submit)
        .placeholder(placeholder)
        .placeholder_color(move || palette().placeholder.dark)
        .label(SharedString::from(label))
        .h(height)
        .w_full()
        .px(px(11.0))
        .rounded(move || px(metrics().radius))
        .border_1()
        .border_color(move || palette().input)
        .bg(move || AdaptiveColor {
            light: palette().background.light,
            dark: palette().input.opacity(0.32).dark,
        })
        .text_size(move || px(metrics().text))
        .text_color(move || palette().foreground)
        .focus_visible(|s| s.ring(px(2.0)).ring_inset().ring_color(palette().ring))
}

/// Native text entry for callers that supply their own styling and value handling.
pub(crate) fn editable_input() -> nsh_base::Input {
    let input = nsh_base::input();
    let Some(keys) = use_context::<Keybindings>() else {
        return input;
    };
    let report = keys.context.focus_claim("editableFocus");
    let blur = report.clone();
    input
        .on_focus(move || report(true))
        .on_blur(move || blur(false))
}

pub(crate) fn number_input() -> nsh_base::NumberInputElement {
    nsh_base::number_input().element_ref(&editable_input_boundary())
}

pub(crate) fn time_input() -> nsh_base::TimeFieldElement {
    nsh_base::time_field().element_ref(&editable_input_boundary())
}

// Composite fields own their native input. The component root contains its focus.
pub(crate) fn editable_input_boundary() -> ElementRef {
    let boundary = element_ref();
    if let Some(keys) = use_context::<Keybindings>() {
        keys.context.focus_within(boundary, "editableFocus");
    }
    boundary
}

pub(crate) fn escape_input(
    field: nsh_base::Input,
    on_escape: impl Fn(ElementRef) + Copy + 'static,
) -> nsh_base::Input {
    let input = element_ref();
    let focused = signal(false);
    // Native text inputs own their key events. Bind Escape only while this
    // input has focus so NSH consumes it before dismissing the dialog.
    effect(move || {
        if focused.get() {
            on_key_with(
                "escape",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    for_focus: true,
                    ..Default::default()
                },
                move |_| on_escape(input),
            );
        }
    });
    field
        .element_ref(&input)
        .on_focus(move || focused.set(true))
        .on_blur(move || focused.set(false))
}

pub(crate) fn clear_or_leave(query: Signal<String>, input: ElementRef) {
    if query.with_untracked(String::is_empty) {
        input.blur();
    } else {
        query.set(String::new());
    }
}

/// Integer number field with a draft and an acknowledged value.
pub(crate) struct IntegerFieldProps {
    pub label: &'static str,
    pub input_label: &'static str,
    pub min: i64,
    pub max: Option<i64>,
    pub step: i64,
}

pub(crate) fn integer_field(
    props: IntegerFieldProps,
    value: impl Fn() -> i64 + 'static,
    on_commit: impl Fn(i64, Box<dyn Fn()>) + 'static,
    on_escape: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    use crate::i18n::{Value, t, tr};

    let IntegerFieldProps {
        label,
        input_label,
        min,
        max: configured_max,
        step,
    } = props;
    let max = configured_max.unwrap_or(9_007_199_254_740_991);
    let initial = untracked(&value);
    let saved = computed(value);
    let committed = signal(initial);
    let draft = signal(initial.to_string());
    let revision = stored(0_u64);
    effect(move || {
        let value = saved.get();
        committed.set(value);
        draft.set(value.to_string());
    });
    let number = move || {
        draft.with(|text| {
            let value = text.trim().parse::<f64>().ok()?;
            value.is_finite().then_some(value)
        })
    };
    let bound = move |value: f64| {
        let floor = value.floor();
        let rounded = if value - floor >= 0.5 {
            floor + 1.0
        } else {
            floor
        };
        (rounded as i64).clamp(min, max)
    };
    let on_commit = stored(on_commit);
    let submit = move |value: Option<f64>| {
        let Some(value) = value else {
            draft.set(saved.get_untracked().to_string());
            return;
        };
        let value = bound(value);
        draft.set(value.to_string());
        if value == committed.get_untracked() {
            return;
        }
        committed.set(value);
        let attempt = revision.get().wrapping_add(1);
        revision.replace(attempt);
        on_commit.with(|on_commit| {
            on_commit(
                value,
                Box::new(move || {
                    if committed.try_get().is_none() || revision.get() != attempt {
                        return;
                    }
                    let saved = saved.get_untracked();
                    committed.set(saved);
                    if draft.with_untracked(|text| text == &value.to_string()) {
                        draft.set(saved.to_string());
                    }
                }),
            );
        });
    };
    let adjust = move |up: bool| {
        let change = if up { step as f64 } else { -(step as f64) };
        let value =
            untracked(number).map_or(0.0, |base| base.clamp(min as f64, max as f64) + change);
        submit(Some(value));
    };
    let input = element_ref();
    let focused = signal(false);
    input.on_focus_in(move || focused.set(true));
    input.on_focus_out(move || {
        focused.set(false);
        submit(untracked(number));
    });
    effect(move || {
        if !focused.get() {
            return;
        }
        let options = KeyOptions {
            when: nsh_core::keymap::When::Always,
            for_focus: true,
            repeat: true,
            ..Default::default()
        };
        // NSH gives Escape to the native editor before modal cancellation.
        on_key_with(
            "escape",
            KeyOptions {
                repeat: false,
                ..options
            },
            move |_| {
                // Restore the last committed value before blur can submit the draft.
                draft.set(committed.get_untracked().to_string());
                input.blur();
                on_escape();
            },
        );
        for (key, change) in [
            ("up", step as f64),
            ("down", -(step as f64)),
            ("shift+up", 10.0),
            ("shift+down", -10.0),
            ("alt+up", 0.1),
            ("alt+down", -0.1),
        ] {
            on_key_with(key, options, move |_| {
                let value = untracked(number).map_or(0.0, |base| base + change);
                submit(Some(value));
            });
        }
        on_key_with("home", options, move |_| submit(Some(min as f64)));
        if let Some(max) = configured_max {
            on_key_with("end", options, move |_| submit(Some(max as f64)));
        }
    });
    let stepper = move |up: bool| {
        let key = if up {
            "Increase {label}"
        } else {
            "Decrease {label}"
        };
        let icon = if up {
            super::slider::number_field_increment().into_element()
        } else {
            super::slider::number_field_decrement().into_element()
        };
        view()
            .role(AccessibilityRole::Button)
            .label(tr(key, &[("label", Value::Text(t(label)))]))
            .focusable(false)
            .disabled(move || {
                number().is_some_and(|value| {
                    if up {
                        value >= max as f64
                    } else {
                        value <= min as f64
                    }
                })
            })
            .on_press(move || adjust(up))
            .app_class(crate::theme::tw("flex shrink-0 cursor-pointer items-center justify-center rounded-md px-2 hover:bg-accent disabled:opacity-50"))
            .child(icon)
    };
    view()
        .app_class(crate::theme::tw("flex h-8 w-32 min-w-0 flex-row items-stretch rounded-lg border border-input bg-background text-foreground shadow-xs/5 focus-within:border-ring focus-within:ring-[3px] focus-within:ring-ring/24 dark:bg-input/32"))
        .child(stepper(false))
        .child(
            editable_input()
                .element_ref(&input)
                .label(t(input_label))
                .role(AccessibilityRole::Spinbutton)
                .accessibility_value(move || Some(nsh_core::AccessibilityValue {
                    min: Some(min as f32),
                    max: Some(max as f32),
                    now: number().map(|v| v as f32),
                    text: Some(draft.get().into()),
                }))
                .accessibility_actions(
                    ["increment", "decrement"]
                        .into_iter()
                        .map(|name| nsh_core::AccessibilityActionDef { name: name.into(), label: None })
                        .collect::<Vec<_>>(),
                )
                .on_accessibility_action(move |action: &str| match action {
                    "increment" => adjust(true),
                    "decrement" => adjust(false),
                    _ => {}
                })
                .keyboard_type(if min < 0 { KeyboardType::NumbersAndPunctuation } else { KeyboardType::Decimal })
                .value(move || draft.get())
                .on_change(move |text: &str| draft.set(text.to_owned()))
                .on_submit(move |_: &str| submit(untracked(number)))
                .submit_behavior(SubmitBehavior::Submit)
                .text_color(move || palette().foreground)
                .app_class(crate::theme::tw("min-w-0 flex-1 bg-transparent text-center text-sm tabular-nums outline-none")),
        )
        .child(stepper(true))
}
