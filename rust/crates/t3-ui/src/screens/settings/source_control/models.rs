//! The dedicated model rows of SourceControlWritingSettings.tsx: the review guide model and the
//! source control writer model, each a switch with the composer's `ProviderModelPicker` and its
//! effort column (the web's `ProviderModelPicker` beside a `TraitsPicker`).
use std::rc::Rc;

use nsh_core::prelude::*;
use serde_json::json;
use t3_client::services::settings::{
    models::{selection_traits, with_option},
    service::source_control::{WritingModels, writing_models},
};
use t3_contracts::{model_selection::ModelSelection, server::ServerProvider};

use super::super::shell::{SettingsContext, SettingsRowProps, region, settings_row, settings_text};
use crate::{
    i18n::{Text, t},
    screens::composer::model_picker::{
        ModelKey, PickerData, PickerProps, TraitsView, provider_model_picker,
    },
    theme::tw,
    ui::{
        switch::{ControlState, Size, switch},
        toast,
    },
};

fn server_providers(context: SettingsContext) -> Vec<ServerProvider> {
    context
        .view()
        .and_then(|view| {
            view.selected
                .representative
                .as_ref()
                .and_then(|environment| environment.config.as_ref())
                .map(|config| config.providers.0.clone())
        })
        .unwrap_or_default()
}

fn has_server_targets(context: SettingsContext) -> bool {
    context
        .view()
        .is_some_and(|view| !view.selected.connected.is_empty())
}

fn state(context: SettingsContext) -> Memo<Rc<WritingModels>> {
    computed(move || {
        let settings = context.server_settings();
        let targets = context.text_generation_targets();
        let project = context
            .view()
            .and_then(|view| view.target().and_then(|target| target.project_id.clone()));
        Rc::new(writing_models(
            &settings,
            &server_providers(context),
            &targets.providers,
            project.as_ref(),
        ))
    })
}

/// `toastManager.add({ type: "error", title, description: reason })`.
fn refused(title: &'static str, context: SettingsContext, selection: &ModelSelection) -> bool {
    match context.model_disabled_reason(&selection.instance_id, &selection.model, true) {
        Some(reason) => {
            toast::toast_manager().add(toast::ToastOptions {
                variant: toast::Variant::Error,
                title: Text::from(title),
                description: Some(Text::content(settings_text(&reason))),
                ..Default::default()
            });
            true
        }
        None => false,
    }
}

/// `createModelSelection(instanceId, model)`: a picked model starts without options.
fn picked(key: ModelKey) -> ModelSelection {
    ModelSelection {
        instance_id: key.instance_id,
        model: key.model,
        options: None,
    }
}

/// The picker for `selection` over `providers`; `traits` shows the effort column.
fn picker(
    context: SettingsContext,
    providers: impl Fn() -> Vec<ServerProvider> + Copy + 'static,
    selection: impl Fn() -> ModelSelection + Copy + 'static,
    mixed: impl Fn() -> bool + Copy + 'static,
    traits: impl Fn() -> bool + Copy + 'static,
    setup: bool,
    // `true` for a picked model, which is checked before it is saved; `false` for its options.
    save: impl Fn(ModelSelection, bool) + 'static,
) -> AnyElement {
    let data = computed(move || {
        let settings = context.server_settings();
        let project = context
            .view()
            .and_then(|view| view.target().and_then(|target| target.project_id.clone()));
        Rc::new(PickerData::from_text_generation_catalog(
            &providers(),
            &settings,
            project.as_ref(),
            &selection(),
        ))
    });
    let traits_view = computed(move || {
        if !traits() {
            return TraitsView::default();
        }
        let selection = selection();
        let view = selection_traits(&providers(), &selection);
        TraitsView {
            model: Some(ModelKey::from(&selection)),
            reasoning: view.reasoning,
            others: view.others,
            speed: view.speed,
            ultracode: view.ultracode,
            summary: Some(view.summary),
            disabled_reason: None,
            unavailable: view.unavailable,
        }
    });
    let save = Rc::new(save);
    let pick = save.clone();
    let mut props = PickerProps::new(Prop::bind(move || data.get()), move |key| {
        pick(picked(key), true)
    });
    props.traits = Prop::bind(move || traits_view.get());
    props.docked = false;
    props.trigger_label = Prop::bind(move || mixed().then(|| t("Mixed")));
    // The trigger reads its model, as everywhere the composer's picker is used; the web's
    // `triggerAriaLabel` names the row instead.
    if setup {
        props.on_open_provider_setup = Some(Rc::new(move |_instance| {
            let machine = context.view().and_then(|view| {
                view.selected
                    .representative
                    .as_ref()
                    .map(|environment| environment.environment_id.0.clone())
            });
            context.open_page(
                crate::state::nav::SettingsPage::Providers,
                t3_client::services::settings::scope::SettingsScopeSearch {
                    machine,
                    ..Default::default()
                },
            );
        }));
    }
    props.on_option_pick = Some(Rc::new(move |key: ModelKey, option| {
        let current = selection();
        if current.instance_id == key.instance_id && current.model == key.model {
            save(with_option(&current, option), false);
        }
    }));
    provider_model_picker(props).into_element()
}

fn not_connected(message: &'static str) -> AnyElement {
    text(t(message))
        .app_class(tw("text-sm text-muted-foreground"))
        .into_element()
}

/// The `review-guide-model` row.
pub(super) fn review_guide_model_row(context: SettingsContext) -> impl IntoElement {
    let state = state(context);
    let uses = move || {
        context
            .server_settings()
            .review_guide_model_selection
            .is_some()
    };
    let mixed = move || context.mixed(&["reviewGuideModelSelection"]);
    let can_enable = move || state.with(|state| state.can_enable_guide);
    let save = move |selection: Option<ModelSelection>| {
        context.update(json!({ "reviewGuideModelSelection": selection }));
    };
    settings_row(
        SettingsRowProps::searchable("review-guide-model")
            .server(&["reviewGuideModelSelection"])
            .description(|| Text::from("Must be a coding agent: it reads the pull request over many steps. Off uses the writer model, or Codex or Claude if that model is a text generator."))
            .control(move || {
                region(
                    move || (has_server_targets(context), uses(), mixed(), can_enable()),
                    move |(targets, uses, mixed_now, can_enable)| {
                        if !targets {
                            return not_connected(
                                "Connect an environment to choose its review guide model.",
                            );
                        }
                        let show_picker = (uses || mixed_now) && can_enable;
                        view()
                            .app_class(tw("flex flex-row flex-wrap items-center justify-end gap-2"))
                            .child(show_picker.then(|| {
                                untracked(|| {
                                    picker(
                                        context,
                                        move || state.with(|state| state.guide_providers.clone()),
                                        move || state.with(|state| state.guide.clone()),
                                        mixed,
                                        move || uses && !mixed_now,
                                        false,
                                        move |selection, picked| {
                                            if !picked
                                                || !refused("Review guide model not saved", context, &selection)
                                            {
                                                save(Some(selection));
                                            }
                                        },
                                    )
                                })
                            }))
                            .child(switch(
                                t("Use a separate review guide model"),
                                ControlState {
                                    checked: Prop::bind(move || !mixed() && uses),
                                    mixed: Prop::bind(mixed),
                                    disabled: Prop::bind(move || !uses && !can_enable),
                                    ..Default::default()
                                },
                                Size::Default,
                                move |checked| {
                                    if !checked {
                                        save(None);
                                        return;
                                    }
                                    let seed = state.with_untracked(|state| state.guide_seed.clone());
                                    if !refused("Review guide model not saved", context, &seed) {
                                        save(Some(seed));
                                    }
                                },
                            ))
                            .into_element()
                    },
                )
            }),
    )
}

/// The `source-control-writer-model` row.
pub(super) fn writer_model_row(context: SettingsContext) -> impl IntoElement {
    let state = state(context);
    let uses = move || {
        context
            .server_settings()
            .source_control_writer_model_selection
            .is_some()
    };
    let mixed = move || context.mixed(&["sourceControlWriterModelSelection"]);
    let can_enable = move || state.with(|state| state.can_enable_writer);
    let save = move |selection: Option<ModelSelection>| {
        context.update(json!({ "sourceControlWriterModelSelection": selection }));
    };
    settings_row(
        SettingsRowProps::searchable("source-control-writer-model")
            .server(&["sourceControlWriterModelSelection"])
            .description(|| Text::from("Model for commit messages, pull request text, and branch or bookmark names. When disabled, use the text generation model configured for this environment."))
            .control(move || {
                region(
                    move || (has_server_targets(context), uses(), mixed(), can_enable()),
                    move |(targets, uses, mixed_now, can_enable)| {
                        if !targets {
                            return not_connected(
                                "Connect an environment to choose its source control writer model.",
                            );
                        }
                        view()
                            .app_class(tw("flex flex-row flex-wrap items-center justify-end gap-2"))
                            .child((uses && !can_enable).then(|| {
                                text(t("No text generation providers available."))
                                    .app_class(tw("text-sm text-muted-foreground"))
                            }))
                            .child((uses && can_enable).then(|| {
                                untracked(|| {
                                    picker(
                                        context,
                                        move || state.with(|state| state.writer_providers.clone()),
                                        move || state.with(|state| state.active.clone()),
                                        mixed,
                                        move || !mixed_now,
                                        true,
                                        move |selection, picked| {
                                            if !picked
                                                || !refused(
                                                    "Source control writer model not saved",
                                                    context,
                                                    &selection,
                                                )
                                            {
                                                save(Some(selection));
                                            }
                                        },
                                    )
                                })
                            }))
                            .child(switch(
                                t("Use a separate source control writer model"),
                                ControlState {
                                    checked: Prop::bind(uses_now(context)),
                                    disabled: Prop::bind(move || !uses && !can_enable),
                                    ..Default::default()
                                },
                                Size::Default,
                                move |checked| {
                                    if !checked {
                                        save(None);
                                        return;
                                    }
                                    let seed = state.with_untracked(|state| state.default.clone());
                                    if !refused("Writer model not saved", context, &seed) {
                                        save(Some(seed));
                                    }
                                },
                            ))
                            .into_element()
                    },
                )
            }),
    )
}

fn uses_now(context: SettingsContext) -> impl Fn() -> bool + 'static {
    move || {
        context
            .server_settings()
            .source_control_writer_model_selection
            .is_some()
    }
}
