//! Port of CloudVoiceConfiguration.tsx: consent to a cloud provider and its API key.
//! A typed key lives only in this dialog's draft: it is masked, never shown, logged or copied,
//! and goes to the environment once, through the session the dialog was opened on.

use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    types::EnvironmentId,
    voice::{
        service::{VoiceBinding, VoiceEnvironment},
        settings::{
            cloud_speech_company, cloud_speech_disclosure, cloud_speech_label,
            fixed_cloud_destination, openrouter_destination, valid_cloud_speech_api_key,
            valid_cloud_speech_model_id,
        },
    },
};
use t3_contracts::{
    secret_reference::SecretReference,
    settings::{VoiceTranscriptionDestination, VoiceTranscriptionDestinationMember2Provider},
    settings_secret_value::SettingsSecretValue,
    speech::{CloudSpeechModel, CloudSpeechProvider},
};

use super::Page;
use crate::{
    i18n::{Text, t, tr},
    screens::settings::{secrets::source, shell::region},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{PopupOptions, dialog_description, dialog_popup, dialog_title},
        select::{SelectItem, SelectProps, Size, Value as SelectValue, select},
    },
};

const SAVE_FAILED: &str = "Couldn’t save this change. Check your connection and try again.";

#[derive(Clone, Debug, PartialEq)]
enum Load<T> {
    Loading,
    Failed,
    Ready(T),
}

fn text_value(value: impl Into<String>) -> t3_i18n::Value {
    t3_i18n::Value::Text(value.into())
}

/// The dialog's fixed inputs and its state.
#[derive(Clone, Copy)]
struct Dialog {
    page: Page,
    provider: Stored<CloudSpeechProvider>,
    id: Stored<EnvironmentId>,
    binding: Stored<Option<VoiceBinding>>,
    /// Whether the provider has a key: `None` until known (and on servers that predate it).
    presence: Signal<Load<Option<bool>>>,
    models: Signal<Load<Vec<CloudSpeechModel>>>,
    remove: Signal<bool>,
    busy: Signal<bool>,
    error: Signal<Option<String>>,
    model: Signal<String>,
    source_id: Signal<Option<String>>,
    draft: Signal<String>,
}

impl Dialog {
    fn routed(self) -> bool {
        self.provider.get() == CloudSpeechProvider::Openrouter
    }
    fn environment(self) -> Option<VoiceEnvironment> {
        let id = self.id.get();
        self.page
            .environments()
            .into_iter()
            .find(|environment| environment.id == id)
    }
    fn label(self) -> String {
        self.environment().map(|e| e.label).unwrap_or_default()
    }
    fn can_manage(self) -> bool {
        self.environment().is_some_and(|e| e.can_manage)
    }
    fn connected(self) -> bool {
        self.environment()
            .is_some_and(|e| e.can_operate && e.connected)
    }
    fn active(self) -> bool {
        let destination = self.page.destination();
        destination.environment_id.as_ref() == Some(&self.id.get())
            && destination.cloud_provider.as_ref() == Some(&self.provider.get())
    }
    fn current_model(self) -> Option<String> {
        (self.active() && self.routed())
            .then(|| self.page.destination().cloud_model)
            .flatten()
    }
    fn saved(self) -> Option<bool> {
        match self.presence.get() {
            Load::Ready(saved) => saved,
            _ => None,
        }
    }
    fn sources(self) -> Vec<(String, String)> {
        self.environment()
            .map(|e| e.secret_sources)
            .unwrap_or_default()
    }
    fn saved_reference(self) -> Option<SecretReference> {
        let environment = self.environment()?;
        let provider = self.provider.get();
        let sources = environment.secret_sources;
        environment
            .saved_references
            .into_iter()
            .find(|(saved, _)| *saved == provider)
            .map(|(_, reference)| reference)
            .filter(|reference| sources.iter().any(|(id, _)| *id == reference.provider.0))
    }
    /// The key or reference typed, when it is valid.
    fn credential(self) -> Option<SettingsSecretValue> {
        let draft = self.draft.get();
        match self.source_id.get() {
            Some(source) => source::reference(&source, &draft).map(SettingsSecretValue::Reference),
            None => valid_cloud_speech_api_key(&draft).map(SettingsSecretValue::Literal),
        }
    }
    fn key_changed(self) -> bool {
        match self.credential() {
            None => false,
            Some(SettingsSecretValue::Reference(reference)) => {
                self.saved_reference().as_ref() != Some(&reference)
            }
            Some(SettingsSecretValue::Literal(_)) => true,
        }
    }
    /// Fixed providers edit the key only when nothing is saved or the device already uses them.
    fn editing_key(self) -> bool {
        self.can_manage()
            && self
                .saved()
                .is_some_and(|saved| self.routed() || self.active() || !saved)
    }
    fn listed_models(self) -> Option<Vec<CloudSpeechModel>> {
        match self.models.get() {
            Load::Ready(models) => Some(models),
            _ => None,
        }
    }
    fn model_chosen(self) -> bool {
        let model = self.model.get();
        valid_cloud_speech_model_id(&model)
            && self
                .listed_models()
                .is_some_and(|models| models.iter().any(|m| m.id == model))
    }
    fn key_ready(self) -> bool {
        if self.draft.with(|draft| draft.trim().is_empty()) {
            self.saved() == Some(true)
        } else {
            self.credential().is_some()
        }
    }
    fn model_changed(self) -> bool {
        self.model.get() != self.current_model().unwrap_or_default()
    }
    fn destination(self) -> VoiceTranscriptionDestination {
        let id = self.id.get();
        let model = self.model.get();
        match self.provider.get() {
            CloudSpeechProvider::Openrouter if valid_cloud_speech_model_id(&model) => {
                openrouter_destination(id, model)
            }
            CloudSpeechProvider::Xai => {
                fixed_cloud_destination(id, VoiceTranscriptionDestinationMember2Provider::Xai)
            }
            _ => fixed_cloud_destination(id, VoiceTranscriptionDestinationMember2Provider::Openai),
        }
    }
    fn can_submit(self) -> bool {
        if self.routed() {
            self.model_chosen()
                && self.key_ready()
                && (!self.active() || self.model_changed() || self.key_changed())
        } else {
            self.credential().is_some()
        }
    }
    fn close(self) {
        self.page.pending_cloud.set(None);
    }
    fn enable(self) {
        self.page.choose_audio_destination(Some(self.destination()));
    }
    fn refresh_presence(self) {
        self.presence.set(Load::Loading);
        let Some(api) = self.page.api() else { return };
        if !self.connected() {
            self.presence.set(Load::Ready(None));
            return;
        }
        let read = api.cloud_keys(&self.id.get());
        let provider = self.provider.get();
        self.page.context.spawn(async move {
            let next = match read.await {
                Ok(keys) => Load::Ready(match provider {
                    CloudSpeechProvider::Openai => Some(keys.openai),
                    CloudSpeechProvider::Xai => Some(keys.xai),
                    CloudSpeechProvider::Openrouter => keys.openrouter,
                }),
                Err(_) => Load::Failed,
            };
            let _ = self.presence.try_set(next);
        });
    }
    fn refresh_models(self) {
        self.models.set(Load::Loading);
        let Some(api) = self.page.api() else { return };
        if !self.routed() || !self.connected() {
            return;
        }
        let read = api.cloud_models(&self.id.get());
        self.page.context.spawn(async move {
            let next = match read.await {
                Ok(models) => Load::Ready(models.models),
                Err(_) => Load::Failed,
            };
            let _ = self.models.try_set(next);
        });
    }
    fn save_key(self, value: Option<SettingsSecretValue>, then_enable: bool) {
        if !self.connected() || !self.can_manage() || self.busy.get_untracked() {
            return;
        }
        let Some(api) = self.page.api() else { return };
        self.error.set(None);
        let Some(binding) = self.binding.get() else {
            self.error
                .set(Some(t(&ClientError::SessionChanged.to_string())));
            return;
        };
        self.busy.set(true);
        let save = api.set_cloud_key(
            &binding,
            self.provider.get(),
            value,
            then_enable.then(|| untracked(|| self.destination())),
        );
        self.page.context.spawn(async move {
            let result = save.await;
            let _ = self.busy.try_set(false);
            match result {
                Ok(()) => {
                    let _ = self.page.pending_cloud.try_set(None);
                }
                Err(error @ (ClientError::SessionChanged | ClientError::DeliveryUnknown)) => {
                    let _ = self.error.try_set(Some(t(&error.to_string())));
                }
                Err(_) => {
                    let _ = self.error.try_set(Some(t(SAVE_FAILED)));
                }
            }
        });
    }
    fn submit(self) {
        untracked(|| {
            if !self.can_submit() || self.busy.get() {
                return;
            }
            let grant_changes = !self.active() || self.model_changed();
            if let Some(credential) = self.credential()
                && (!self.routed() || self.key_changed())
            {
                self.save_key(Some(credential), grant_changes);
                return;
            }
            // Model-only changes never write to the environment.
            if grant_changes {
                self.enable();
            }
            self.close();
        });
    }
}

/// `CloudVoiceConfiguration`, open while the page's pending cloud choice is set.
pub(super) fn dialog(page: Page, provider: CloudSpeechProvider, id: EnvironmentId) -> AnyElement {
    let binding = page.api().and_then(|api| api.bind(&id).ok());
    let state = Dialog {
        page,
        provider: stored(provider),
        id: stored(id),
        binding: stored(binding),
        presence: signal(Load::Loading),
        models: signal(Load::Loading),
        remove: signal(false),
        busy: signal(false),
        error: signal(None),
        model: signal(String::new()),
        source_id: signal(None),
        draft: signal(String::new()),
    };
    untracked(|| {
        state.model.set(state.current_model().unwrap_or_default());
        if let Some(reference) = state.saved_reference() {
            state.source_id.set(Some(reference.provider.0.clone()));
            state.draft.set(reference.reference);
        }
        state.refresh_presence();
        state.refresh_models();
    });
    let open = signal(true);
    effect(move || {
        if !open.get() && !state.busy.get_untracked() {
            untracked(|| state.close());
        } else if !open.get() {
            open.set(true);
        }
    });
    crate::ui::dialog::dialog(open, move |dialog_state| {
        dialog_popup(
            dialog_state,
            PopupOptions {
                show_close_button: true,
                ..PopupOptions::default()
            },
            move || {
                view()
                    .app_class(tw("flex flex-col gap-4 p-6"))
                    .child(dialog_title(dialog_state, move || {
                        Text::content(title(state))
                    }))
                    .child(dialog_description(dialog_state, move || {
                        Text::content(description(state))
                    }))
                    .child(when(move || !state.remove.get(), move || body(state)))
                    .child(region(
                        move || state.error.get(),
                        |error| {
                            error.map(|error| {
                                text(error)
                                    .role(AccessibilityRole::Alert)
                                    .app_class(tw("text-sm text-destructive"))
                            })
                        },
                    ))
                    .child(footer(state))
            },
        )
    })
    .into_element()
}

fn title(state: Dialog) -> String {
    let provider = state.provider.get();
    let company = cloud_speech_company(&provider);
    if state.remove.get() {
        tr(
            "Remove the {company} key?",
            &[("company", text_value(company))],
        )
    } else if state.active() {
        if state.routed() {
            t("Manage OpenRouter dictation")
        } else {
            tr("Manage {company} key", &[("company", text_value(company))])
        }
    } else {
        tr(
            "Use {name} for dictation?",
            &[("name", text_value(cloud_speech_label(&provider)))],
        )
    }
}

fn description(state: Dialog) -> String {
    let provider = state.provider.get();
    let label = state.label();
    if state.remove.get() {
        tr(
            "Everyone using {name} for dictation on {environment} will lose access.",
            &[
                ("name", text_value(cloud_speech_label(&provider))),
                ("environment", text_value(label)),
            ],
        )
    } else if state.active() && !state.routed() {
        tr(
            "Anyone with dictation access to {environment} can use this API key.",
            &[("environment", text_value(label))],
        )
    } else {
        t(&cloud_speech_disclosure(&provider, &label))
    }
}

fn note(message: String) -> AnyElement {
    text(message).app_class(tw("text-sm")).into_element()
}

fn muted(message: String) -> AnyElement {
    text(message)
        .app_class(tw("text-sm text-muted-foreground"))
        .into_element()
}

fn body(state: Dialog) -> impl IntoElement {
    region(
        move || {
            (
                state.connected(),
                state.presence.get(),
                state.routed(),
                state.editing_key(),
                state.label(),
            )
        },
        move |(connected, presence, routed, editing, label)| -> AnyElement {
            let environment = [("environment", text_value(label.clone()))];
            if !connected {
                return note(tr(
                    "Connect to {environment} with dictation access to continue.",
                    &environment,
                ));
            }
            match presence {
                Load::Failed => {
                    return button(
                        ButtonContent::Label(t("Retry loading API key")),
                        ButtonVariant::Outline,
                        ButtonSize::Sm,
                        || false,
                        move || state.refresh_presence(),
                    )
                    .into_element();
                }
                Load::Ready(None) if routed => {
                    return note(tr(
                        "Update {environment} to use OpenRouter dictation.",
                        &environment,
                    ));
                }
                Load::Loading | Load::Ready(None) => {
                    return text(t("Checking for an API key…"))
                        .app_class(tw("text-sm"))
                        .into_element();
                }
                Load::Ready(Some(_)) => {}
            }
            let saved = presence == Load::Ready(Some(true));
            if routed {
                view()
                    .app_class(tw("flex flex-col gap-3"))
                    .child(
                        view()
                            .app_class(tw("flex flex-col gap-2"))
                            .child(text(t("Model")).app_class(tw("text-sm font-medium")))
                            .child(model_picker(state)),
                    )
                    .child(if editing {
                        key_field(state).into_element()
                    } else if !saved {
                        note(tr(
                            "Ask an administrator on {environment} to add an API key.",
                            &environment,
                        ))
                    } else {
                        muted(tr(
                            "Uses the API key saved on {environment}. This choice applies only to this device.",
                            &environment,
                        ))
                    })
                    .into_element()
            } else if editing {
                key_field(state).into_element()
            } else if !saved {
                note(tr(
                    "Ask an administrator on {environment} to add an API key.",
                    &environment,
                ))
            } else {
                muted(t(
                    "This choice applies only to this device. Choose Off to stop sharing.",
                ))
            }
        },
    )
}

fn model_picker(state: Dialog) -> impl IntoElement {
    region(
        move || state.models.get(),
        move |models| -> AnyElement {
            match models {
                Load::Ready(models) => {
                    let mut props = SelectProps::new(t("OpenRouter model"));
                    props.items = models
                        .iter()
                        .map(|model| SelectItem::new(model.id.clone(), model.name.clone()))
                        .collect::<Vec<_>>()
                        .into();
                    props.value = Prop::bind(move || {
                        let model = state.model.get();
                        SelectValue::Controlled(
                            (!model.is_empty()).then(|| SharedString::from(model)),
                        )
                    });
                    props.disabled = Prop::bind(move || state.busy.get());
                    props.size = Size::Sm;
                    view()
                        .app_class(tw("flex flex-col gap-1"))
                        .child(select(props, move |next| {
                            state.model.set(next.map(|id| id.to_string()).unwrap_or_default());
                        }))
                        .child(region(
                            move || {
                                let current = state.current_model();
                                let model = state.model.get();
                                let listed = state.listed_models().unwrap_or_default();
                                let delisted = current
                                    .clone()
                                    .filter(|current| !listed.iter().any(|m| m.id == *current));
                                let selected = listed.iter().any(|m| m.id == model).then_some(model);
                                (delisted, selected)
                            },
                            |(delisted, selected)| -> Option<AnyElement> {
                                if let Some(current) = delisted {
                                    Some(
                                        text(tr(
                                            "OpenRouter no longer lists {model}. Dictation stays off until you choose another model.",
                                            &[("model", text_value(current))],
                                        ))
                                        .role(AccessibilityRole::Alert)
                                        .app_class(tw("text-sm text-destructive"))
                                        .into_element(),
                                    )
                                } else {
                                    selected.map(|id| {
                                        text(id)
                                            .app_class(tw("text-xs text-muted-foreground"))
                                            .into_element()
                                    })
                                }
                            },
                        ))
                        .into_element()
                }
                Load::Failed => button(
                    ButtonContent::Label(t("Retry loading models")),
                    ButtonVariant::Outline,
                    ButtonSize::Sm,
                    || false,
                    move || state.refresh_models(),
                )
                .into_element(),
                Load::Loading => text(t("Loading transcription models…"))
                    .app_class(tw("text-sm text-muted-foreground"))
                    .into_element(),
            }
        },
    )
}

/// The API key field: a masked literal key, or a secret reference when the environment has
/// a secret source.
fn key_field(state: Dialog) -> impl IntoElement {
    let company = cloud_speech_company(&state.provider.get()).to_owned();
    let label = tr(
        "{company} API key",
        &[("company", text_value(company.clone()))],
    );
    let reference_label = tr(
        "{company} API key reference",
        &[("company", text_value(company))],
    );
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(
            text(move || {
                if state.routed() && state.saved() == Some(true) {
                    t("Replace API key")
                } else {
                    t("API key")
                }
            })
            .app_class(tw("text-sm font-medium")),
        )
        .child(
            view()
                .app_class(tw("flex flex-row min-w-0 items-start gap-2"))
                .child(region(
                    move || state.sources(),
                    {
                        let label = label.clone();
                        move |sources: Vec<(String, String)>| {
                            (!sources.is_empty()).then(|| {
                                source::source_select(
                                    label.clone(),
                                    sources,
                                    state.source_id,
                                    true,
                                    move || state.busy.get(),
                                    move |next| {
                                        state.source_id.set(next);
                                        state.draft.set(String::new());
                                        state.error.set(None);
                                    },
                                )
                            })
                        }
                    },
                ))
                .child(region(
                    move || state.source_id.get().is_some(),
                    move |reference| -> AnyElement {
                        if reference {
                            source::reference_input(
                                reference_label.clone(),
                                state.draft,
                                state.source_id,
                                move || state.busy.get(),
                                move || state.submit(),
                            )
                            .into_element()
                        } else {
                            crate::ui::input::editable_input()
                                .label(label.clone())
                                .masked(true)
                                .placeholder(move || {
                                    if state.saved() == Some(true) {
                                        t("Stored secret, enter a new value to replace")
                                    } else {
                                        t("Enter API key")
                                    }
                                })
                                .max_length(4096)
                                .disabled(move || state.busy.get())
                                .value(move || state.draft.get())
                                .on_change(move |value: &str| state.draft.set(value.to_owned()))
                                .submit_behavior(SubmitBehavior::Submit)
                                .on_submit(move |_: &str| state.submit())
                                .app_class(tw(
                                    "h-8 min-w-0 flex-1 rounded-lg border border-input bg-background px-[11px] text-sm",
                                ))
                                .into_element()
                        }
                    },
                )),
        )
        .child(
            text(move || {
                let label = state.label();
                let invalid = !state.draft.with(|d| d.trim().is_empty())
                    && state.credential().is_none();
                if invalid {
                    // The reference field explains an invalid reference itself.
                    if state.source_id.get().is_some() {
                        String::new()
                    } else {
                        t("Enter an API key, not a URL or secret reference.")
                    }
                } else if state.active() && !state.routed() {
                    t("Updating the key keeps dictation enabled.")
                } else if state.routed() && state.saved() == Some(true) {
                    t("Leave blank to keep the saved key.")
                } else {
                    tr(
                        "Anyone with dictation access to {environment} can bill this key.",
                        &[("environment", text_value(label))],
                    )
                }
            })
            .app_class(tw("text-sm text-muted-foreground")),
        )
}

fn footer(state: Dialog) -> impl IntoElement {
    let action = |label: String,
                  variant: ButtonVariant,
                  disabled: Box<dyn Fn() -> bool>,
                  run: Box<dyn Fn()>| {
        button(
            ButtonContent::Label(label),
            variant,
            ButtonSize::Sm,
            disabled,
            run,
        )
        .into_element()
    };
    view()
        .app_class(tw("flex flex-row flex-wrap items-center justify-end gap-2"))
        .child(region(
            move || {
                state.connected()
                    && state.can_manage()
                    && state.saved() == Some(true)
                    && (state.active() || state.routed())
                    && !state.remove.get()
            },
            move |show| {
                show.then(|| {
                    view().app_class(tw("mr-auto")).child(action(
                        t("Remove key…"),
                        ButtonVariant::Ghost,
                        Box::new(move || state.busy.get()),
                        Box::new(move || state.remove.set(true)),
                    ))
                })
            },
        ))
        .child(action(
            t("Cancel"),
            ButtonVariant::Outline,
            Box::new(move || state.busy.get()),
            Box::new(move || state.close()),
        ))
        .child(region(
            move || {
                (
                    state.connected(),
                    state.remove.get(),
                    state.routed(),
                    state.saved(),
                    state.can_manage(),
                    state.editing_key(),
                    state.active(),
                )
            },
            move |(connected, remove, routed, saved, can_manage, editing, active)| -> Option<AnyElement> {
                if !connected {
                    return None;
                }
                // Removing writes the environment's settings, as "Remove key…" does.
                if remove {
                    return can_manage.then(|| {
                        action(
                            t("Remove key"),
                            ButtonVariant::Destructive,
                            Box::new(move || state.busy.get()),
                            Box::new(move || state.save_key(None, false)),
                        )
                    });
                }
                let primary = |label: String, disabled: Box<dyn Fn() -> bool>| {
                    Some(action(
                        label,
                        ButtonVariant::Default,
                        disabled,
                        Box::new(move || state.submit()),
                    ))
                };
                if routed {
                    return (saved.is_some() && (saved == Some(true) || can_manage)).then(|| {
                        primary(
                            if active { t("Save") } else { t("Save and enable") },
                            Box::new(move || state.busy.get() || !state.can_submit()),
                        )
                    })?;
                }
                if editing {
                    return primary(
                        if active { t("Save key") } else { t("Save and enable") },
                        Box::new(move || state.busy.get() || state.credential().is_none()),
                    );
                }
                if saved == Some(true) && !active {
                    let provider = state.provider.get();
                    return Some(action(
                        tr(
                            "Use {name}",
                            &[("name", text_value(cloud_speech_label(&provider)))],
                        ),
                        ButtonVariant::Default,
                        Box::new(|| false),
                        Box::new(move || {
                            state.enable();
                            state.close();
                        }),
                    ));
                }
                None
            },
        ))
}
