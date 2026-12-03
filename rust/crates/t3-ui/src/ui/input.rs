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
