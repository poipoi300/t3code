//! Port of components/settings/SecretInput.tsx and SecretSourceInput.tsx: a secret typed here,
//! or a reference to one held by a configured secret provider. A reference is saved and sent as
//! it is; the server reads it, never this client.
//!
//! Undo safety, as the web's controlled password input gives it: the field only ever holds the
//! replacement being typed, never a saved value, and a draft that is used or abandoned is
//! cleared by giving the field a new value, which drops its undo history (NSH's `value`
//! contract: `TextEdit::set_text`, GTK's `set_text`). A switch of source rebuilds the field.

use std::rc::Rc;

use nsh_core::element::ImageSrc;
use nsh_core::prelude::*;
use t3_client::services::settings::secret_sources::{
    INVALID_REFERENCE, REFERENCE_PLACEHOLDER, SecretSource, secret_reference,
};
use t3_contracts::{
    secret_reference::{SecretProviderId, SecretReference},
    settings_secret_value::SettingsSecretValue,
};

use crate::{
    i18n::{Value, t, tr},
    screens::settings::shell::region,
    theme::{palette, tw},
    ui::{
        icon::{Icon, icon},
        input::masked_text_field,
        select::{SelectEntry, SelectItem, SelectProps, Size, Value as SelectValue, select},
    },
};

/// `SecretInput`'s placeholder once a value is stored.
pub const STORED_PLACEHOLDER: &str = "Stored secret, enter a new value to replace";
/// `SecretInput`'s placeholder otherwise.
pub const NOT_SET_PLACEHOLDER: &str = "Not set";
/// `SecretSourceSelect`'s item value for a secret typed here.
const STORED_VALUE: &str = "__stored__";

/// `SecretInput`'s placeholder: `configured` says a value is stored, which this field replaces.
pub fn secret_placeholder(configured: bool, placeholder: Option<String>) -> String {
    if configured {
        t(STORED_PLACEHOLDER)
    } else {
        placeholder.unwrap_or_else(|| t(NOT_SET_PLACEHOLDER))
    }
}

/// `<SecretInput>`: a masked field that holds only the replacement draft.
pub fn secret_input(
    draft: Signal<String>,
    label: String,
    placeholder: String,
    disabled: impl Fn() -> bool + 'static,
    submit: impl Fn() + 'static,
) -> impl IntoElement {
    masked_text_field(draft, placeholder, label, disabled, submit)
}

/// The draft behind a [`secret_source_input`]: Value (`provider` is `None`) and its typed
/// secret, or a provider and the reference typed for it.
#[derive(Clone, Copy)]
pub struct SecretSourceDraft {
    pub provider: Signal<Option<SecretProviderId>>,
    pub literal: Signal<String>,
    pub reference: Signal<String>,
}

impl Default for SecretSourceDraft {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretSourceDraft {
    pub fn new() -> Self {
        Self {
            provider: signal(None),
            literal: signal(String::new()),
            reference: signal(String::new()),
        }
    }

    /// Shows what is saved: a reference as its provider and path. A stored literal is never
    /// shown, so the typed draft starts empty.
    pub fn show_saved(self, saved: Option<SecretReference>) {
        self.literal.set(String::new());
        match saved {
            Some(saved) => {
                self.provider.set(Some(saved.provider));
                self.reference.set(saved.reference);
            }
            None => {
                self.provider.set(None);
                self.reference.set(String::new());
            }
        }
    }

    /// Picks Value (`None`) or a provider. The other source's draft is dropped.
    pub fn choose(self, provider: Option<SecretProviderId>) {
        self.literal.set(String::new());
        self.reference.set(String::new());
        self.provider.set(provider);
    }

    fn resolve(provider: Option<SecretProviderId>, literal: &str, reference: &str) -> Draft {
        match provider {
            Some(_) if t3_contracts::wire::trim_js(reference).is_empty() => Draft::Empty,
            Some(provider) => secret_reference(&provider, reference)
                .map_or(Draft::Rejected, |reference| {
                    Draft::Ready(SettingsSecretValue::Reference(reference))
                }),
            None => {
                let literal = t3_contracts::wire::trim_js(literal);
                if literal.is_empty() {
                    Draft::Empty
                } else {
                    Draft::Ready(SettingsSecretValue::Literal(literal.to_owned()))
                }
            }
        }
    }

    fn draft(self) -> Draft {
        let provider = self.provider.get();
        self.literal.with(|literal| {
            self.reference
                .with(|reference| Self::resolve(provider, literal, reference))
        })
    }

    fn draft_untracked(self) -> Draft {
        let provider = self.provider.get_untracked();
        self.literal.with_untracked(|literal| {
            self.reference
                .with_untracked(|reference| Self::resolve(provider, literal, reference))
        })
    }

    /// What would be saved: a trimmed secret, or a reference in its provider's syntax.
    pub fn value(self) -> Option<SettingsSecretValue> {
        match self.draft() {
            Draft::Ready(value) => Some(value),
            _ => None,
        }
    }

    /// `onValidityChange`: Value is always usable; a provider needs a valid reference.
    pub fn valid(self) -> bool {
        match self.draft() {
            Draft::Ready(_) => true,
            Draft::Empty => self.provider.with(Option::is_none),
            Draft::Rejected => false,
        }
    }

    /// A reference was typed that is not its provider's syntax.
    pub fn rejected(self) -> bool {
        matches!(self.draft(), Draft::Rejected)
    }

    /// The value to send, if any. A typed secret leaves the field as it is used.
    pub fn take(self) -> Option<SettingsSecretValue> {
        let Draft::Ready(value) = self.draft_untracked() else {
            return None;
        };
        if matches!(value, SettingsSecretValue::Literal(_)) {
            self.literal.set(String::new());
        }
        Some(value)
    }
}

enum Draft {
    Empty,
    Rejected,
    Ready(SettingsSecretValue),
}

/// The 1Password mark (`OnePasswordIcon` in components/Icons.tsx).
const ONE_PASSWORD_MARK: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none"><path d="M12 0c6.627 0 12 5.373 12 12 0 6.628-5.373 12-12 12S0 18.628 0 12C0 5.373 5.373 0 12 0m-.893 4.86c-.485 0-.727.001-.913.095a.87.87 0 0 0-.378.379c-.094.185-.095.428-.095.912v2.747c0 .12 0 .182.016.238q.02.075.065.138a1 1 0 0 0 .175.162l.695.564c.113.092.17.139.19.194a.22.22 0 0 1 0 .15c-.02.056-.077.102-.19.194l-.695.564a1 1 0 0 0-.175.162.4.4 0 0 0-.065.138 1 1 0 0 0-.016.238v6.019c0 .485 0 .728.095.913a.87.87 0 0 0 .378.378c.186.094.428.094.913.094h1.786c.485 0 .727 0 .913-.094a.87.87 0 0 0 .378-.378c.095-.185.095-.428.095-.913v-2.747c0-.12 0-.182-.016-.238a.4.4 0 0 0-.065-.138 1 1 0 0 0-.175-.162l-.695-.564c-.113-.092-.17-.138-.191-.193a.22.22 0 0 1 0-.152c.02-.055.078-.1.19-.193l.696-.564a1 1 0 0 0 .175-.162.4.4 0 0 0 .065-.138 1 1 0 0 0 .016-.238V6.246c0-.484 0-.727-.095-.912a.87.87 0 0 0-.378-.379c-.186-.094-.428-.094-.913-.094Z" fill="currentColor"/></svg>"#;

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Value,
    Provider,
    Unknown,
}

fn mark(which: Mark) -> AnyElement {
    match which {
        Mark::Value => icon(Icon::Type, 14.0, || palette().foreground).into_element(),
        Mark::Unknown => icon(Icon::KeyRound, 14.0, || palette().foreground).into_element(),
        Mark::Provider => svg(ImageSrc::svg_markup(ONE_PASSWORD_MARK))
            .w(px(14.0))
            .h(px(14.0))
            .flex_shrink_0()
            .text_color(|| palette().foreground)
            .accessible(false)
            .into_element(),
    }
}

/// `<SecretSourceSelect>`: Value or one of `sources`; a selected provider no longer among them
/// stays listed under its id. `label` is the field's, so the select reads "{label} source".
pub fn secret_source_select(
    label: String,
    sources: impl Fn() -> Vec<SecretSource> + Copy + 'static,
    selected: Signal<Option<SecretProviderId>>,
    disabled: impl Fn() -> bool + 'static,
    on_change: impl Fn(Option<SecretProviderId>) + 'static,
) -> AnyElement {
    let mut props = SelectProps::new(tr("{label} source", &[("label", Value::Text(label))]));
    props.items = Prop::bind(move || {
        let sources = sources();
        let mut items = vec![SelectItem::new(STORED_VALUE, t("Value"))];
        items.extend(
            sources
                .iter()
                .map(|source| SelectItem::new(source.id.0.clone(), source.label.clone())),
        );
        if let Some(id) = selected
            .get()
            .filter(|id| !sources.iter().any(|source| &source.id == id))
        {
            items.push(SelectItem::new(id.0.clone(), id.0));
        }
        items
    });
    props.size = Size::Sm;
    props.value = Prop::bind(move || {
        SelectValue::Controlled(Some(
            selected
                .get()
                .map_or_else(|| STORED_VALUE.into(), |id| id.0.into()),
        ))
    });
    let disabled: Prop<bool> = Prop::bind(disabled);
    props.disabled = disabled;
    let item_mark = move |value: &str| {
        if value == STORED_VALUE {
            Mark::Value
        } else if sources().iter().any(|source| source.id.0 == value) {
            Mark::Provider
        } else {
            Mark::Unknown
        }
    };
    props.render_item = Some(Rc::new(move |entry: &SelectEntry| {
        view()
            .app_class(tw("flex min-w-0 items-center gap-1.5"))
            .child(mark(item_mark(&entry.value)))
            .child(text(entry.title.clone()).app_class(tw("truncate")))
            .into_element()
    }));
    // The trigger shows the source's mark only, as SelectValue does on the web.
    props.trigger = Some(Rc::new(move || {
        crate::ui::select::select_trigger(
            region(
                move || selected.get().map_or(Mark::Value, |id| item_mark(&id.0)),
                |which| Some(mark(which)),
            ),
            crate::ui::select::Variant::Default,
            Size::Sm,
            disabled,
            false.into(),
            false.into(),
            None,
        )
        .into_element()
    }));
    select(props, move |next| {
        on_change(
            next.filter(|value| value.as_ref() != STORED_VALUE)
                .map(|value| SecretProviderId(value.to_string())),
        )
    })
    .into_element()
}

/// The reference field of a [`secret_source_input`], with its invalid-reference message.
pub fn secret_reference_input(
    label: String,
    draft: SecretSourceDraft,
    disabled: impl Fn() -> bool + 'static,
    submit: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .app_class(tw("flex min-w-0 flex-1 flex-col gap-1"))
        .child(
            crate::ui::input::editable_input()
                .label(tr("{label} reference", &[("label", Value::Text(label))]))
                .placeholder(t(REFERENCE_PLACEHOLDER))
                .value(move || draft.reference.get())
                .on_change(move |value: &str| draft.reference.set(value.to_owned()))
                .submit_behavior(SubmitBehavior::Submit)
                .on_submit(move |_: &str| submit())
                .disabled(disabled)
                .app_class(tw(
                    "h-8 w-full min-w-0 rounded-lg border border-input bg-background px-3 font-mono text-sm",
                )),
        )
        .child(when(
            move || draft.rejected(),
            || text(t(INVALID_REFERENCE)).app_class(tw("text-2xs text-destructive")),
        ))
}

/// What a [`secret_source_input`] shows and does.
pub struct SecretSourceInputProps {
    /// The value field's accessible name, already translated.
    pub label: String,
    pub sources: Rc<dyn Fn() -> Vec<SecretSource>>,
    pub draft: SecretSourceDraft,
    /// A value is stored, which a typed secret replaces.
    pub configured: Rc<dyn Fn() -> bool>,
    /// The typed secret's placeholder when nothing is stored.
    pub placeholder: Option<String>,
    pub disabled: Rc<dyn Fn() -> bool>,
    pub submit: Rc<dyn Fn()>,
    /// Shown beside a reference: the settings check of the saved reference.
    pub check: Option<Rc<dyn Fn() -> AnyElement>>,
}

/// `<SecretSourceInput>`: the source select, when there is anything to pick, then the field
/// for the selected source.
pub fn secret_source_input(props: SecretSourceInputProps) -> AnyElement {
    let SecretSourceInputProps {
        label,
        sources,
        draft,
        configured,
        placeholder,
        disabled,
        submit,
        check,
    } = props;
    let sources = computed(move || sources());
    let source = {
        let (label, disabled) = (label.clone(), disabled.clone());
        region(
            move || !sources.with(Vec::is_empty) || draft.provider.with(Option::is_some),
            move |shown| {
                let disabled = disabled.clone();
                shown.then(|| {
                    secret_source_select(
                        label.clone(),
                        move || sources.get(),
                        draft.provider,
                        move || disabled(),
                        move |next| draft.choose(next),
                    )
                })
            },
        )
    };
    let value = region(
        move || (draft.provider.with(Option::is_some), configured()),
        move |(reference, stored)| {
            let (disabled, submit) = (disabled.clone(), submit.clone());
            if reference {
                view()
                    .app_class(tw("flex min-w-0 flex-1 items-start gap-1.5"))
                    .child(secret_reference_input(
                        label.clone(),
                        draft,
                        move || disabled(),
                        move || submit(),
                    ))
                    .child(check.as_ref().map(|check| check()))
                    .into_element()
            } else {
                view()
                    .app_class(tw("min-w-0 flex-1"))
                    .child(secret_input(
                        draft.literal,
                        label.clone(),
                        secret_placeholder(stored, placeholder.clone()),
                        move || disabled(),
                        move || submit(),
                    ))
                    .into_element()
            }
        },
    );
    // The web's `flex-1` sits in a grid cell there; in a column here it would collapse.
    view()
        .app_class(tw("flex w-full min-w-0 flex-row items-start gap-1.5"))
        .child(source)
        .child(value)
        .into_element()
}
