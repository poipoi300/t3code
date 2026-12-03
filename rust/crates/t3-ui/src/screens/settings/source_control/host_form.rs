//! Port of SourceControlHostSettings.tsx with ProviderSettingsForm's `settings` variant: the
//! settings form of a host without app sign-in or CLI accounts (Bitbucket, GitCafe).
//!
//! Secret fields use the shared `SecretSourceInput`: a value typed here or a reference to a
//! configured secret provider, sent as a reference. A stored value is never shown. Each save
//! sends only the fields that changed, as the web does, so untouched secrets stay as stored.
use std::rc::Rc;

use nsh_core::prelude::*;
use t3_client::{
    services::settings::{
        secret_sources::secret_sources,
        service::source_control::{
            ForgeCredentialEdit, HostFieldEdit, HostFieldValue, HostSettingsField, host_settings,
            host_settings_fields,
        },
        sessions::SettingsSessions,
    },
    types::EnvironmentId,
};
use t3_contracts::{
    settings_secret_value::SettingsSecretValue, source_control::SourceControlProviderDiscoveryItem,
};

use super::{Page, credentials::Writer, region};
use crate::screens::settings::{
    secrets::{
        input::{SecretSourceDraft, SecretSourceInputProps, secret_source_input},
        source,
    },
    shell::{SettingsRowProps, settings_row},
};
use crate::{
    i18n::{Text, t, tr},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
    },
};

#[derive(Clone, Copy)]
struct Form {
    page: Page,
    writer: Writer,
    saved: Memo<std::collections::BTreeMap<&'static str, HostFieldValue>>,
}

impl Form {
    fn saved(self, key: &'static str) -> HostFieldValue {
        self.saved
            .with(|saved| saved.get(key).cloned().unwrap_or(HostFieldValue::Empty))
    }

    /// `save(fields)`: one write of the changed fields; `complete` runs once it applied.
    fn save(self, fields: Vec<(String, HostFieldEdit)>, complete: impl FnOnce() + 'static) {
        if fields.is_empty() {
            return;
        }
        self.writer
            .commit(ForgeCredentialEdit::Fields(fields), complete);
    }
}

pub(super) fn host_settings_form(
    page: Page,
    id: EnvironmentId,
    item: SourceControlProviderDiscoveryItem,
) -> AnyElement {
    let fields = host_settings_fields(&item.kind.0);
    if fields.is_empty() {
        return view().into_element();
    }
    let provider = stored(item.kind.0.clone());
    let saved = computed(move || {
        page.context.view().map_or_else(Default::default, |view| {
            provider.with(|provider| host_settings(&view, provider))
        })
    });
    let form = Form {
        page,
        writer: Writer::new(page, id, item.kind.clone()),
        saved,
    };
    let mut rows = view().app_class(tw("flex flex-col"));
    for field in fields {
        rows = rows.child(if field.secret {
            secret_field(form, field).into_element()
        } else {
            text_field(form, field).into_element()
        });
    }
    let has_saved = move || saved.with(|saved| saved.values().any(HostFieldValue::is_set));
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(rows)
        .child(when(has_saved, move || {
            view()
                .app_class(tw("flex flex-row justify-end pt-2"))
                .child(button(
                    ButtonContent::Label(t("Remove")),
                    ButtonVariant::Outline,
                    ButtonSize::Xs,
                    move || form.writer.disabled(),
                    move || {
                        let cleared = form.saved.with_untracked(|saved| {
                            fields
                                .iter()
                                // Only what is saved; an unset field has nothing to clear.
                                .filter(|field| {
                                    saved.get(field.key).is_some_and(HostFieldValue::is_set)
                                })
                                .map(|field| (field.key.to_owned(), cleared(field)))
                                .collect::<Vec<_>>()
                        });
                        form.save(cleared, || {});
                    },
                ))
        }))
        .child(when(
            move || form.writer.failure.get(),
            || {
                text(t("Could not save source control settings."))
                    .app_class(tw("text-xs text-destructive"))
            },
        ))
        .into_element()
}

fn cleared(field: &HostSettingsField) -> HostFieldEdit {
    if field.secret {
        HostFieldEdit::Secret(SettingsSecretValue::Literal(String::new()))
    } else {
        HostFieldEdit::Text(String::new())
    }
}

fn field_row(
    field: &'static HostSettingsField,
    control: impl Fn() -> AnyElement + 'static,
) -> AnyElement {
    settings_row(
        SettingsRowProps::titled("", Text::from(field.title))
            .description(move || Text::from(field.description))
            .control(control),
    )
    .into_element()
}

/// `SecretSettingsControl`: the shared secret input, a check of a committed reference, and
/// "Clear" once anything is stored.
fn secret_field(form: Form, field: &'static HostSettingsField) -> AnyElement {
    let draft = SecretSourceDraft::new();
    let sessions = stored(use_context::<SettingsSessions>());
    let current = computed(move || form.saved(field.key));
    effect(move || {
        draft.show_saved(match current.get() {
            HostFieldValue::Reference(saved) => Some(saved),
            _ => None,
        });
    });
    let committed_reference = move || match (current.get(), draft.value()) {
        (HostFieldValue::Reference(saved), Some(SettingsSecretValue::Reference(typed)))
            if saved == typed =>
        {
            Some(saved)
        }
        _ => None,
    };
    let disabled = move || form.writer.disabled();
    let submit = move || {
        if disabled() {
            return;
        }
        // A reference equal to the saved one is not a change; a typed value always is.
        if let (HostFieldValue::Reference(saved), Some(SettingsSecretValue::Reference(typed))) =
            (current.get_untracked(), draft.value())
            && saved == typed
        {
            return;
        }
        let Some(value) = draft.take() else {
            return;
        };
        form.save(
            vec![(field.key.to_owned(), HostFieldEdit::Secret(value))],
            move || {
                let _ = draft.literal.try_set(String::new());
            },
        );
    };
    let check = Rc::new(move || {
        region(
            move || {
                form.page.context.revision();
                let view = form.page.context.view()?;
                let config = view.selected.representative.as_ref()?.config.as_ref()?;
                (config.environment.capabilities.secret_source_check == Some(true)).then_some(())?;
                let (serial, generation, _) = sessions.get()?.session(&form.writer.id.get())?;
                committed_reference()?;
                Some((serial, generation))
            },
            move |identity| {
                let sessions = sessions.get()?;
                let (serial, generation, _) = sessions.session(&form.writer.id.get())?;
                let bound = sessions.bind(&form.writer.id.get()).ok()?;
                (identity == Some((serial, generation)))
                    .then(|| source::verification(bound, committed_reference))
            },
        )
    });
    let label = t(field.title);
    let make_input = {
        let label = label.clone();
        move || {
            secret_source_input(SecretSourceInputProps {
                label: label.clone(),
                sources: Rc::new(move || {
                    form.page.context.view().map_or_else(Vec::new, |view| {
                        secret_sources(
                            view.selected
                                .representative
                                .as_ref()
                                .and_then(|environment| environment.config.as_deref()),
                        )
                    })
                }),
                draft,
                configured: Rc::new(move || current.get() == HostFieldValue::Stored),
                placeholder: None,
                disabled: Rc::new(disabled),
                submit: Rc::new(submit),
                check: Some(check.clone()),
            })
        }
    };
    let clear_label = tr("Clear {label}", &[("label", t3_i18n::Value::Text(label))]);
    field_row(field, move || {
        view()
            .app_class(tw("flex w-full min-w-0 flex-row items-start gap-2 sm:w-80"))
            .child(make_input())
            .child(when(move || current.with(HostFieldValue::is_set), {
                let clear_label = clear_label.clone();
                move || {
                    button(
                        ButtonContent::Icon {
                            icon: Icon::X,
                            label: clear_label.clone(),
                        },
                        ButtonVariant::GhostDestructive,
                        ButtonSize::IconSm,
                        disabled,
                        move || form.save(vec![(field.key.to_owned(), cleared(field))], || {}),
                    )
                }
            }))
            .into_element()
    })
}

/// `ProviderSettingsTextInput` (a `DraftInput`): committed on Return or when focus leaves,
/// sent only when it differs from the saved value.
fn text_field(form: Form, field: &'static HostSettingsField) -> AnyElement {
    let saved_text = computed(move || match form.saved(field.key) {
        HostFieldValue::Text(text) => text,
        _ => String::new(),
    });
    let draft = signal(saved_text.get_untracked());
    effect(move || draft.set(saved_text.get()));
    // `Writer::commit` also refuses while a save is pending or the environment is read-only.
    let commit = move || {
        if form.writer.disabled() {
            return;
        }
        let next = draft.with_untracked(|draft| t3_contracts::wire::trim_js(draft).to_owned());
        if next == saved_text.get_untracked() {
            return;
        }
        form.save(
            vec![(field.key.to_owned(), HostFieldEdit::Text(next))],
            || {},
        );
    };
    field_row(field, move || {
        crate::ui::input::editable_input()
            .label(t(field.title))
            .placeholder(field.placeholder.map(t).unwrap_or_default())
            .disabled(move || form.writer.disabled())
            .value(move || draft.get())
            .on_change(move |value: &str| draft.set(value.to_owned()))
            .submit_behavior(SubmitBehavior::Submit)
            .on_submit(move |_: &str| commit())
            .on_blur(commit)
            .app_class(tw(
                "h-8 w-full rounded-lg border border-input bg-background px-[11px] text-sm sm:w-56",
            ))
            .into_element()
    })
}
