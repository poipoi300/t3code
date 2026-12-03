//! The Transcription section below "Transcribe with": SpeechLanguageSelect.tsx, the switches,
//! and VoiceSettingsPanel's SpeechModelBrowser, ModelCard, AdvancedSpeechSettings and
//! `useVoiceModels`, with SpeechModelComparison.tsx's ModelBenchmarks.

use std::{cell::Cell, rc::Rc, time::Duration};

use nsh_core::prelude::*;
use serde_json::json;
use t3_client::{
    types::EnvironmentId,
    voice::{
        service::{SpeechModelChange, VoiceBinding, VoiceEnvironment},
        settings::{
            BenchmarkSpeed, CLOUD_SPEECH_LANGUAGES, SpeechModelFilter, SpeechModelSort,
            benchmark_speed, filter_speech_models, order_speech_languages, speech_language_label,
            speech_language_trigger_label,
        },
    },
};
use t3_contracts::speech::{
    EnvironmentSpeechModel, EnvironmentSpeechModelState, EnvironmentSpeechStatus,
    SpeechBenchmarkTier, SupportedSpeechStatus,
};

use super::{Page, error_toast, report_write_error};
use crate::{
    i18n::{Text, t, tr},
    screens::settings::shell::{
        SettingsRowProps, advanced_settings, region, settings_row, settings_select,
    },
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
        menu::{
            CheckboxVariant, ItemOptions, MenuOptions, menu, menu_checkbox_item, menu_popup,
            menu_trigger,
        },
        select::{SelectItem, SelectProps, Size, Value as SelectValue, select},
        switch::{ControlState, Size as SwitchSize, switch},
    },
};

fn value(text: impl Into<String>) -> t3_i18n::Value {
    t3_i18n::Value::Text(text.into())
}

/// `useVoiceModels`: the prepared environment's status and model catalog.
#[derive(Clone, Copy)]
struct Catalog {
    page: Page,
    id: Stored<EnvironmentId>,
    binding: Stored<Option<VoiceBinding>>,
    can_manage: bool,
    can_read_files: bool,
    status: Signal<Option<EnvironmentSpeechStatus>>,
    models: Signal<Vec<EnvironmentSpeechModel>>,
    busy: Signal<bool>,
    requested_download: Signal<Option<String>>,
    revision: Stored<Rc<Cell<u64>>>,
}

impl Catalog {
    fn supported(self) -> Option<SupportedSpeechStatus> {
        match self.status.get() {
            Some(EnvironmentSpeechStatus::Supported(status)) => Some(*status),
            _ => None,
        }
    }
    fn downloading(self) -> bool {
        self.requested_download.get().is_some()
            || self.models.with(|models| {
                models.iter().any(|model| {
                    matches!(
                        model.state,
                        EnvironmentSpeechModelState::Downloading
                            | EnvironmentSpeechModelState::Verifying
                    )
                })
            })
    }
    fn controls_disabled(self) -> bool {
        self.busy.get() || self.downloading() || !self.can_manage
    }
    fn can_cancel(self) -> bool {
        self.can_manage && !self.busy.get()
    }
    /// `foreground` replaces the catalog with benchmarks; progress polls keep the benchmarks.
    async fn refresh(self, foreground: bool) {
        let Some(api) = self.page.api() else { return };
        let revision = self.revision.with(|revision| {
            revision.set(revision.get() + 1);
            revision.get()
        });
        let result = api.speech_catalog(&self.id.get(), foreground).await;
        if self.revision.try_with(|current| current.get()) != Some(revision) {
            return;
        }
        match result {
            Ok((status, next)) => {
                let _ = self.status.try_set(Some(status));
                let mut next = next.models;
                if !foreground {
                    let previous = self.models.try_get().unwrap_or_default();
                    for model in &mut next {
                        if let Some(benchmark) = previous
                            .iter()
                            .find(|m| m.id == model.id)
                            .and_then(|m| m.benchmark.clone())
                        {
                            model.benchmark = Some(benchmark);
                        }
                    }
                }
                let _ = self.models.try_set(next);
            }
            Err(error) if foreground => {
                error_toast(
                    "Could not load transcription models",
                    Some(error.to_string()),
                );
            }
            Err(_) => {}
        }
    }
    fn run(self, label: &'static str, change: SpeechModelChange, download: Option<String>) {
        self.run_then(label, change, download, || {});
    }
    /// `run`, with `saved` once the environment applied the change.
    fn run_then(
        self,
        label: &'static str,
        change: SpeechModelChange,
        download: Option<String>,
        saved: impl FnOnce() + 'static,
    ) {
        if !self.can_manage {
            return;
        }
        let Some(api) = self.page.api() else { return };
        let Some(binding) = self.binding.get() else {
            crate::ui::toast::show_session_refusal();
            return;
        };
        match &download {
            Some(id) => self.requested_download.set(Some(id.clone())),
            None => self.busy.set(true),
        }
        let work = api.change_model(&binding, change);
        self.page.context.spawn(async move {
            match work.await {
                Ok(()) => saved(),
                Err(error) => report_write_error(label, &error),
            }
            if download.is_some() {
                let _ = self.requested_download.try_set(None);
            } else {
                let _ = self.busy.try_set(false);
            }
            if self.status.try_get().is_some() {
                self.refresh(true).await;
            }
        });
    }
}

/// The rows after "Transcribe with", rebuilt when the destination changes.
pub(super) fn transcription_rows(page: Page) -> impl IntoElement {
    region(
        move || {
            let destination = page.destination();
            let prepared = (destination.cloud_provider.is_none() && destination.prepared)
                .then(|| destination.environment_id.clone())
                .flatten();
            let environment = prepared.and_then(|id| {
                page.environments()
                    .into_iter()
                    .find(|environment| environment.id == id)
            });
            (destination.cloud_provider.is_some(), environment)
        },
        move |(cloud, environment)| rows(page, cloud, environment),
    )
}

fn rows(page: Page, cloud: bool, environment: Option<VoiceEnvironment>) -> impl IntoElement {
    let catalog = environment.map(|environment| {
        let catalog = Catalog {
            page,
            binding: stored(page.api().and_then(|api| api.bind(&environment.id).ok())),
            id: stored(environment.id),
            can_manage: environment.can_manage,
            can_read_files: environment.can_read_files,
            status: signal(None),
            models: signal(Vec::new()),
            busy: signal(false),
            requested_download: signal(None),
            revision: stored(Rc::new(Cell::new(0))),
        };
        page.context.spawn(catalog.refresh(true));
        // Polls progress while a download runs, once a second. The memo changes only when a
        // download starts or ends: progress updates must not restart the wait.
        let downloading = computed(move || catalog.downloading());
        let polling = stored(Rc::new(Cell::new(0_u64)));
        effect(move || {
            let downloading = downloading.get();
            let generation = polling.with(|p| {
                p.set(p.get() + 1);
                p.get()
            });
            if !downloading {
                return;
            }
            page.context.spawn(async move {
                while polling.try_with(|p| p.get()) == Some(generation) {
                    catalog.refresh(false).await;
                    timer(Duration::from_secs(1)).await;
                }
            });
        });
        catalog
    });
    let model = move || catalog.and_then(|catalog| catalog.supported());
    // The page's `model`, for its search fallbacks.
    effect(move || {
        let supported = model().is_some();
        if page.speech_model.get_untracked() != supported {
            page.speech_model.set(supported);
        }
    });
    cleanup(move || {
        let _ = page.speech_model.try_set(false);
    });
    view()
        .child(region(
            move || (cloud, model()),
            move |(cloud, model)| {
                (cloud || model.is_some()).then(|| language_row(page, cloud, model))
            },
        ))
        .child(region(
            move || model().is_some_and(|model| model.supports_translation),
            move |translation| {
                translation.then(|| {
                    settings_row(
                        SettingsRowProps::titled(
                            "speech-translate-to-english",
                            Text::from("Translate to English"),
                        )
                        .description(|| Text::from("Speak any language and get English text."))
                        .control(move || {
                            client_switch(
                                page,
                                "Translate to English",
                                "speechTranslateToEnglish",
                                || false,
                            )
                        }),
                    )
                })
            },
        ))
        .child(settings_row(
            SettingsRowProps::searchable("speech-silence-filtering")
                .description(move || {
                    if openai(page) {
                        Text::from("OpenAI handles silence itself.")
                    } else {
                        Text::from("Skip silence and background noise before transcribing.")
                    }
                })
                .control(move || {
                    client_switch(
                        page,
                        "Silence filtering",
                        "speechSilenceFiltering",
                        move || openai(page),
                    )
                }),
        ))
        .child(settings_row(
            SettingsRowProps::searchable("remove-filler-words")
                .description(|| Text::from("Drop “um” and “uh” from transcripts."))
                .control(move || {
                    client_switch(
                        page,
                        "Remove filler words",
                        "speechRemoveFillerWords",
                        || false,
                    )
                }),
        ))
        .child(catalog.map(model_browser))
        .child(catalog.map(advanced))
}

fn openai(page: Page) -> bool {
    page.destination().cloud_provider == Some(t3_contracts::speech::CloudSpeechProvider::Openai)
}

fn client_switch(
    page: Page,
    label: &'static str,
    key: &'static str,
    disabled: impl Fn() -> bool + 'static,
) -> impl IntoElement {
    switch(
        t(label),
        ControlState {
            checked: Prop::bind(move || page.client_setting(key).as_bool().unwrap_or(false)),
            disabled: Prop::bind(disabled),
            ..Default::default()
        },
        SwitchSize::Default,
        move |checked| page.update_client(json!({ key: checked })),
    )
}

/// `SpeechLanguageSelect` in its row.
fn language_row(page: Page, cloud: bool, model: Option<SupportedSpeechStatus>) -> impl IntoElement {
    let (languages, detection, name) = if cloud {
        (
            CLOUD_SPEECH_LANGUAGES
                .iter()
                .map(|code| (*code).to_owned())
                .collect(),
            true,
            None,
        )
    } else {
        let model = model.clone().expect("a supported model");
        (
            model.languages.clone().unwrap_or_default(),
            model.supports_language_detection.unwrap_or(false),
            Some(model.model.clone()),
        )
    };
    let description = if cloud {
        t("The provider detects your language automatically.")
    } else if detection {
        tr(
            "{model} detects the language automatically.",
            &[("model", value(name.clone().unwrap_or_default()))],
        )
    } else {
        tr(
            "{model} uses one fixed language.",
            &[("model", value(name.unwrap_or_else(|| t("This model"))))],
        )
    };
    let languages = Rc::new(languages);
    let mut props = SettingsRowProps::searchable("speech-language")
        .description(move || Text::content(description.clone()))
        .control(move || language_select(page, languages.clone(), detection));
    props.title = Text::from("Language");
    settings_row(props)
}

fn language_select(page: Page, languages: Rc<Vec<String>>, detection: bool) -> impl IntoElement {
    region(
        move || {
            page.client_setting("speechLanguage")
                .as_str()
                .unwrap_or("auto")
                .to_owned()
        },
        move |preference| {
            let (trigger, unavailable) =
                speech_language_trigger_label(&languages, detection, &preference);
            let mut sorted = languages.as_ref().clone();
            sorted.sort_by_key(|code| speech_language_label(code));
            let mut items = vec![SelectItem::new(
                "auto",
                if preference == "auto" {
                    trigger.clone()
                } else {
                    t("Auto")
                },
            )];
            if let Some(unavailable) = unavailable {
                // The trigger shows the item chosen, so the saved choice carries the full label.
                let _ = unavailable;
                items.push(SelectItem::new(preference.clone(), trigger.clone()).disabled(true));
            }
            items.extend(sorted.iter().map(|code| {
                let label = speech_language_label(code);
                SelectItem::new(
                    code.clone(),
                    if *code == preference {
                        trigger.clone()
                    } else {
                        label
                    },
                )
            }));
            let mut props = SelectProps::new(t("Transcription language"));
            props.items = items.into();
            props.value = Prop::from(SelectValue::Controlled(Some(SharedString::from(
                preference,
            ))));
            props.size = Size::Sm;
            view()
                .app_class(tw("max-w-64"))
                .child(select(props, move |next| {
                    if let Some(next) = next {
                        page.update_client(json!({ "speechLanguage": next.to_string() }));
                    }
                }))
        },
    )
}

fn format_size(bytes: f64) -> String {
    format!("{} MB", (bytes / 1024.0 / 1024.0).round())
}

fn tier_name(tier: &SpeechBenchmarkTier) -> &'static str {
    match tier {
        SpeechBenchmarkTier::Cpu => "CPU",
        SpeechBenchmarkTier::Accelerated => "GPU",
    }
}

/// `SpeechModelBrowser`.
fn model_browser(catalog: Catalog) -> impl IntoElement {
    let search = signal(String::new());
    let sort = signal(SpeechModelSort::Recommended);
    let downloaded_only = signal(false);
    let selection = signal(None::<Vec<String>>);
    let existing_path = signal(String::new());
    let preferred = Rc::new(preferred_languages());
    let supported = move || -> Vec<String> {
        let mut seen = Vec::new();
        catalog.models.with(|models| {
            for language in models.iter().flat_map(|m| m.languages.iter()) {
                if !seen.contains(language) {
                    seen.push(language.clone());
                }
            }
        });
        seen
    };
    let selected = {
        let preferred = preferred.clone();
        move || -> Vec<String> {
            selection.get().unwrap_or_else(|| {
                let supported = supported();
                preferred
                    .iter()
                    .find(|code| supported.contains(code))
                    .map(|code| vec![code.clone()])
                    .unwrap_or_default()
            })
        }
    };
    let selected = Rc::new(selected);
    region(
        move || catalog.status.get(),
        move |status| -> Option<AnyElement> {
            let status = status?;
            let supported_status = match status {
                EnvironmentSpeechStatus::Unsupported(unsupported) => {
                    let mut props =
                        SettingsRowProps::searchable("speech-models").description(move || {
                            Text::content(tr(
                                "This environment can’t transcribe audio: {reason}.",
                                &[("reason", value(unsupported.reason.clone()))],
                            ))
                        });
                    props.title = Text::from("Models");
                    return Some(settings_row(props).into_element());
                }
                EnvironmentSpeechStatus::Supported(status) => *status,
            };
            let tier = supported_status.benchmark_tier.clone();
            let selected = selected.clone();
            let preferred = preferred.clone();
            let mut props = SettingsRowProps::searchable("speech-models")
                .description(move || {
                    Text::content(tr(
                        "Grades are error rates and speed is seconds per 30 s of audio, from Handy’s benchmark {tier}.",
                        &[("tier", value(tier_name(&tier)))],
                    ))
                })
                .children(move || {
                    let selected = selected.clone();
                    let filtered_selected = selected.clone();
                    let preferred = preferred.clone();
                    let tier = supported_status.benchmark_tier.clone();
                    let linking = supported_status.supports_model_linking == Some(true);
                    view()
                        .child(toolbar(search, sort, downloaded_only, selection, {
                            let selected = selected.clone();
                            move || selected()
                        }, move || order_speech_languages(&supported(), &preferred)))
                        .child(region(
                            move || {
                                let languages = filtered_selected();
                                let accuracy = languages.first().cloned().unwrap_or_else(|| "en".into());
                                let models = catalog.models.get();
                                let sorted = filter_speech_models(
                                    &models,
                                    &SpeechModelFilter {
                                        search: &search.get(),
                                        languages: &languages,
                                        downloaded_only: downloaded_only.get(),
                                        sort: sort.get(),
                                        accuracy_language: &accuracy,
                                        benchmark_tier: tier.clone(),
                                    },
                                );
                                (sorted, models, languages, catalog.requested_download.get())
                            },
                            move |(sorted, models, languages, requested)| {
                                model_list(catalog, sorted, models, languages, requested)
                            },
                        ))
                        .child((linking && catalog.can_read_files).then(|| link_form(catalog, existing_path)))
                });
            props.title = Text::from("Models");
            Some(settings_row(props).into_element())
        },
    )
}

/// `preferredSpeechLanguages`: the host's language, as a base language code.
fn preferred_languages() -> Vec<String> {
    [locale().to_string()]
        .into_iter()
        .map(|tag| {
            tag.to_lowercase()
                .split(['-', '_'])
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .filter(|code| !code.is_empty())
        .collect()
}

fn toolbar(
    search: Signal<String>,
    sort: Signal<SpeechModelSort>,
    downloaded_only: Signal<bool>,
    selection: Signal<Option<Vec<String>>>,
    selected: impl Fn() -> Vec<String> + Clone + 'static,
    languages: impl Fn() -> Vec<String> + 'static,
) -> impl IntoElement {
    let languages_label = {
        let selected = selected.clone();
        move || {
            let selected = selected();
            if selected.is_empty() {
                t("All languages")
            } else {
                selected
                    .iter()
                    .map(|code| speech_language_label(code))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
    };
    let sort_label = |sort: SpeechModelSort| match sort {
        SpeechModelSort::Recommended => "Recommended",
        SpeechModelSort::Size => "Smallest",
        SpeechModelSort::Accuracy => "Most accurate",
        SpeechModelSort::Speed => "Fastest",
    };
    let language_search = signal(String::new());
    let toggled = {
        let selected = selected.clone();
        move |code: String| {
            let mut current = selected();
            if let Some(index) = current.iter().position(|c| *c == code) {
                current.remove(index);
            } else {
                current.push(code);
            }
            selection.set(Some(current));
        }
    };
    let accuracy_language = {
        let selected = selected.clone();
        move || selected().first().cloned().unwrap_or_else(|| "en".into())
    };
    view()
        .app_class(tw("mt-3 flex flex-row min-w-0 gap-2"))
        .child(
            crate::ui::input::editable_input()
                .label(t("Search transcription models"))
                .placeholder(t("Search models"))
                .value(move || search.get())
                .on_change(move |value: &str| search.set(value.to_owned()))
                .app_class(tw(
                    "h-8 min-w-0 flex-1 rounded-lg border border-input bg-background px-[11px] text-sm",
                )),
        )
        .child(menu(
            menu_trigger(
                tr(
                    "Filter by language: {languages}",
                    &[("languages", value(languages_label()))],
                ),
                || false,
                view()
                    .app_class(tw("h-8 flex flex-row items-center gap-1.5 rounded-lg border border-input px-2.5"))
                    .child(svg(Icon::Languages.asset()).app_class(tw("size-4")).accessible(false)),
            ),
            MenuOptions {
                align: Align::End,
                ..MenuOptions::default()
            },
            menu_popup(
                view()
                    .child(crate::ui::menu::menu_search_input(
                        language_search,
                        t("Search languages"),
                        t("Search languages"),
                        || false,
                    ))
                    .child(region(
                        move || (languages(), language_search.get(), selected()),
                        move |(languages, needle, selected)| {
                            let needle = needle.trim().to_lowercase();
                            let visible: Vec<String> = languages
                                .into_iter()
                                .filter(|code| {
                                    needle.is_empty()
                                        || code.contains(&needle)
                                        || speech_language_label(code).to_lowercase().contains(&needle)
                                })
                                .collect();
                            let mut group = view()
                                .role(AccessibilityRole::Group)
                                .label(t("Browse models by language"));
                            if needle.is_empty() {
                                let all = selected.is_empty();
                                group = group.child(menu_checkbox_item(
                                    t("All languages"),
                                    move || all,
                                    CheckboxVariant::default(),
                                    ItemOptions::default(),
                                    text(t("All languages")),
                                    move |_| selection.set(Some(Vec::new())),
                                ));
                            }
                            for code in &visible {
                                let checked = selected.contains(code);
                                let code = code.clone();
                                let toggled = toggled.clone();
                                let label = speech_language_label(&code);
                                group = group.child(menu_checkbox_item(
                                    label.clone(),
                                    move || checked,
                                    CheckboxVariant::default(),
                                    ItemOptions::default(),
                                    text(label),
                                    move |_| toggled(code.clone()),
                                ));
                            }
                            if visible.is_empty() {
                                group = group.child(
                                    text(t("No languages match."))
                                        .app_class(tw("px-2 py-1.5 text-sm text-muted-foreground")),
                                );
                            }
                            group
                        },
                    )),
            ),
        ))
        .child(menu(
            menu_trigger(
                {
                    let label = t(sort_label(sort.get_untracked()));
                    tr("Sort and filter models: {sort}", &[("sort", value(label))])
                },
                || false,
                view()
                    .app_class(tw("h-8 flex flex-row items-center gap-1.5 rounded-lg border border-input px-2.5"))
                    .child(svg(Icon::ArrowDownUp.asset()).app_class(tw("size-4")).accessible(false)),
            ),
            MenuOptions {
                align: Align::End,
                ..MenuOptions::default()
            },
            menu_popup(
                view()
                    .child(crate::ui::menu::menu_group_label(t("Sort by"), false))
                    .children(
                        [
                            SpeechModelSort::Recommended,
                            SpeechModelSort::Size,
                            SpeechModelSort::Accuracy,
                            SpeechModelSort::Speed,
                        ]
                        .into_iter()
                        .map(move |choice| {
                            let accuracy_language = accuracy_language.clone();
                            let label = move || {
                                if choice == SpeechModelSort::Accuracy {
                                    tr(
                                        "Most accurate in {language}",
                                        &[("language", value(speech_language_label(&accuracy_language())))],
                                    )
                                } else {
                                    t(sort_label(choice))
                                }
                            };
                            menu_checkbox_item(
                                label(),
                                move || sort.get() == choice,
                                CheckboxVariant::default(),
                                ItemOptions::default(),
                                text(label),
                                move |_| sort.set(choice),
                            )
                            .into_element()
                        })
                        .collect::<Vec<_>>(),
                    )
                    .child(menu_checkbox_item(
                        t("Downloaded only"),
                        move || downloaded_only.get(),
                        CheckboxVariant::default(),
                        ItemOptions {
                            close_on_select: false,
                            ..ItemOptions::default()
                        },
                        text(t("Downloaded only")),
                        move |checked| downloaded_only.set(checked),
                    )),
            ),
        ))
}

fn model_list(
    catalog: Catalog,
    sorted: Vec<EnvironmentSpeechModel>,
    models: Vec<EnvironmentSpeechModel>,
    languages: Vec<String>,
    requested: Option<String>,
) -> impl IntoElement {
    let tier = catalog
        .supported()
        .map_or(SpeechBenchmarkTier::Accelerated, |status| {
            status.benchmark_tier
        });
    let active = models.iter().find(|model| model.active).cloned();
    let mut rendered = sorted.clone();
    if let Some(active) = active
        && !sorted.iter().any(|model| model.id == active.id)
    {
        rendered.insert(0, active);
    }
    let mut list = view()
        .role(AccessibilityRole::Group)
        .label(t("Transcription models"))
        .app_class(tw("mt-2 mb-2 rounded-lg border border-border/60"));
    if sorted.is_empty() {
        list = list.child(
            text(t("No models match.")).app_class(tw("px-3 py-3 text-sm text-muted-foreground")),
        );
    }
    for mut model in rendered {
        if requested.as_deref() == Some(model.id.as_str())
            && model.state == EnvironmentSpeechModelState::Downloadable
        {
            model.state = EnvironmentSpeechModelState::Downloading;
        }
        list = list.child(model_card(catalog, model, &languages, &tier));
    }
    list
}

/// `ModelCard` with its `ModelBenchmarks`.
fn model_card(
    catalog: Catalog,
    model: EnvironmentSpeechModel,
    languages: &[String],
    tier: &SpeechBenchmarkTier,
) -> impl IntoElement {
    let name = model.name.clone();
    let downloading = matches!(
        model.state,
        EnvironmentSpeechModelState::Downloading | EnvironmentSpeechModelState::Verifying
    );
    // A size the environment has not learned yet shows no progress rather than dividing by it.
    let progress = model
        .downloaded
        .as_ref()
        .filter(|_| model.size.value() > 0.0)
        .map_or(0.0, |downloaded| {
            (downloaded.value() / model.size.value() * 100.0).clamp(0.0, 100.0)
        });
    let badge = |label: &str| {
        text(t(label)).app_class(tw("rounded-md border border-border px-1.5 text-2xs"))
    };
    let named = |template: &str| tr(template, &[("name", value(name.clone()))]);
    let id = model.id.clone();
    let action: AnyElement = if downloading {
        let id = id.clone();
        button(
            ButtonContent::Icon {
                icon: Icon::X,
                label: named("Cancel {name} download"),
            },
            ButtonVariant::Outline,
            ButtonSize::IconSm,
            move || !catalog.can_cancel(),
            move || {
                catalog.run(
                    "Could not cancel the download",
                    SpeechModelChange::CancelDownload(id.clone()),
                    None,
                )
            },
        )
        .into_element()
    } else if model.state == EnvironmentSpeechModelState::Downloadable {
        let id = id.clone();
        button(
            ButtonContent::IconLabel {
                icon: Icon::Download,
                label: t("Download"),
            },
            ButtonVariant::Outline,
            ButtonSize::Sm,
            move || catalog.controls_disabled(),
            move || {
                catalog.run(
                    "Could not download the model",
                    SpeechModelChange::Download(id.clone()),
                    Some(id.clone()),
                )
            },
        )
        .into_element()
    } else if model.active {
        button(
            ButtonContent::IconLabel {
                icon: Icon::Check,
                label: t("Selected"),
            },
            ButtonVariant::Secondary,
            ButtonSize::Sm,
            || true,
            || {},
        )
        .into_element()
    } else {
        let id = id.clone();
        button(
            ButtonContent::Label(t("Use model")),
            ButtonVariant::Outline,
            ButtonSize::Sm,
            move || catalog.controls_disabled(),
            move || {
                catalog.run(
                    "Could not select the model",
                    SpeechModelChange::Select(id.clone()),
                    None,
                )
            },
        )
        .into_element()
    };
    let remove = (model.state == EnvironmentSpeechModelState::Installed).then(|| {
        let id = id.clone();
        let linked = model.linked_from.is_some();
        button(
            ButtonContent::Icon {
                icon: if linked { Icon::Unlink } else { Icon::Trash2 },
                label: if linked {
                    named("Stop using your {name} file; the file stays on disk")
                } else {
                    named("Delete {name}")
                },
            },
            ButtonVariant::Outline,
            ButtonSize::IconSm,
            move || catalog.controls_disabled(),
            move || {
                catalog.run(
                    "Could not delete the model",
                    SpeechModelChange::Remove(id.clone()),
                    None,
                )
            },
        )
    });
    let mut facts = Vec::new();
    if model.languages.len() > 1 {
        facts.push(tr(
            "{count} languages",
            &[("count", t3_i18n::Value::Int(model.languages.len() as i64))],
        ));
    } else if model.benchmark.is_none() {
        facts.push(speech_language_label(
            model.languages.first().map_or("", String::as_str),
        ));
    }
    facts.push(format_size(model.size.value()));
    view()
        .app_class(tw(
            "flex flex-col gap-2.5 px-3 py-3 border-b border-border/60",
        ))
        .child(
            view()
                .app_class(tw("flex flex-row flex-wrap items-center gap-1.5"))
                .child(text(name.clone()).app_class(tw("text-sm font-medium leading-5")))
                .child(model.recommended.then(|| badge("Recommended")))
                .child(model.supports_streaming.then(|| badge("Live preview")))
                .child(model.supports_translation.then(|| badge("Translate"))),
        )
        .child((!model.description.is_empty()).then(|| {
            text(model.description.clone()).app_class(tw("text-xs text-muted-foreground"))
        }))
        .child(model.linked_from.clone().map(|path| {
            text(tr("Using your file at {path}", &[("path", value(path))]))
                .app_class(tw("text-2xs text-muted-foreground"))
        }))
        .child(benchmarks(&model, languages, tier, facts))
        .child(downloading.then(|| {
            view()
                .child(
                    view()
                        .role(AccessibilityRole::Progressbar)
                        .label(named("{name} download progress"))
                        .accessibility_value(Some(nsh_core::AccessibilityValue {
                            min: Some(0.0),
                            max: Some(100.0),
                            now: Some(progress.round() as f32),
                            text: None,
                        }))
                        .app_class(tw(
                            "flex h-1 flex-row overflow-hidden rounded-full bg-muted",
                        ))
                        .child(
                            view()
                                .app_class(tw("h-full bg-primary"))
                                .flex_grow(progress as f32),
                        )
                        .child(view().flex_grow(100.0 - progress as f32)),
                )
                .child(
                    text(if model.state == EnvironmentSpeechModelState::Verifying {
                        t("Verifying download…")
                    } else {
                        tr(
                            "{percent}% downloaded",
                            &[("percent", t3_i18n::Value::Int(progress.round() as i64))],
                        )
                    })
                    .app_class(tw("mt-1 text-2xs text-muted-foreground")),
                )
        }))
        .child(
            view()
                .app_class(tw("flex flex-row flex-wrap items-center gap-1.5"))
                .child(action)
                .child(remove),
        )
}

/// `ModelBenchmarks`.
fn benchmarks(
    model: &EnvironmentSpeechModel,
    languages: &[String],
    tier: &SpeechBenchmarkTier,
    facts: Vec<String>,
) -> impl IntoElement {
    let visible: Vec<String> = match &model.benchmark {
        None => Vec::new(),
        Some(_) if !languages.is_empty() => languages.to_vec(),
        Some(benchmark) => model
            .languages
            .iter()
            .find(|code| benchmark.accuracy.contains_key(*code))
            .or_else(|| model.languages.first())
            .cloned()
            .into_iter()
            .collect(),
    };
    let mut row = view().app_class(tw("mt-1 flex flex-row flex-wrap gap-x-3 gap-y-1"));
    let small = |value: String| text(value).app_class(tw("text-xs text-muted-foreground"));
    for code in visible {
        let score = model
            .benchmark
            .as_ref()
            .and_then(|benchmark| benchmark.accuracy.get(&code));
        row = row.child(small(match score {
            Some(score) => format!(
                "{}: {} ({}% {})",
                speech_language_label(&code),
                score.grade,
                score.error_percent,
                t("error")
            ),
            None => format!("{}: {}", speech_language_label(&code), t("not benchmarked")),
        }));
    }
    row = row.child(small(match benchmark_speed(model, tier) {
        BenchmarkSpeed::UpdateServer => format!("{} {}", t("Speed:"), t("update server")),
        BenchmarkSpeed::NotBenchmarked => format!("{} {}", t("Speed:"), t("not benchmarked")),
        BenchmarkSpeed::Seconds(seconds) => format!("{} {seconds} s / 30 s", t("Speed:")),
    }));
    for fact in facts {
        row = row.child(small(fact));
    }
    row
}

fn link_form(catalog: Catalog, path: Signal<String>) -> impl IntoElement {
    let submit = move || {
        let value = path.get_untracked();
        if value.trim().is_empty() || untracked(|| catalog.controls_disabled()) {
            return;
        }
        // Cleared once linked, as the web does, so a failed path can be fixed and retried.
        catalog.run_then(
            "Could not use a model from that path",
            SpeechModelChange::Link(value),
            None,
            move || {
                let _ = path.try_set(String::new());
            },
        );
    };
    view()
        .app_class(tw("mb-2 flex flex-row flex-wrap items-center gap-2"))
        .child(
            crate::ui::input::editable_input()
                .label(t("Path to a model file or folder already on this environment"))
                .placeholder(t("Already downloaded elsewhere? Paste the model file or folder path"))
                .value(move || path.get())
                .on_change(move |value: &str| path.set(value.to_owned()))
                .submit_behavior(SubmitBehavior::Submit)
                .on_submit(move |_: &str| submit())
                .app_class(tw(
                    "h-8 min-w-0 flex-1 rounded-lg border border-input bg-background px-[11px] text-sm",
                )),
        )
        .child(button(
            ButtonContent::Label(t("Use existing")),
            ButtonVariant::Outline,
            ButtonSize::Sm,
            move || catalog.controls_disabled() || path.with(|path| path.trim().is_empty()),
            submit,
        ))
}

/// `AdvancedSpeechSettings`: hardware and when the model unloads.
fn advanced(catalog: Catalog) -> impl IntoElement {
    region(
        move || catalog.supported(),
        move |status| {
            status.map(|status| {
                let mut hardware = vec![("auto".to_owned(), t("Auto")), ("cpu".to_owned(), t("CPU"))];
                hardware.extend(
                    status
                        .gpu_devices
                        .iter()
                        .map(|device| (format!("gpu:{}", device.id), device.name.clone())),
                );
                let current = status.acceleration.clone();
                let unload = serde_json::to_value(&status.model_unload_timeout)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default();
                advanced_settings(
                    &["speech-hardware"],
                    view()
                        .child(settings_row({
                            let mut props = SettingsRowProps::searchable("speech-hardware")
                                .first()
                                .description(|| Text::from("Auto uses the environment’s GPU when it has one."))
                                .control(move || {
                                    let mut props = SelectProps::new(t("Transcription hardware"));
                                    let mut items: Vec<SelectItem> = hardware
                                        .iter()
                                        .map(|(value, title)| SelectItem::new(value.clone(), title.clone()))
                                        .collect();
                                    if !hardware.iter().any(|(value, _)| *value == current) {
                                        items.push(SelectItem::new(current.clone(), t("Selected GPU")));
                                    }
                                    props.items = items.into();
                                    props.value = Prop::from(SelectValue::Controlled(Some(
                                        SharedString::from(current.clone()),
                                    )));
                                    props.disabled = Prop::bind(move || catalog.controls_disabled());
                                    props.size = Size::Sm;
                                    view().app_class(tw("max-w-72")).child(select(props, move |next| {
                                        if let Some(next) = next {
                                            catalog.run(
                                                "Could not change transcription hardware",
                                                SpeechModelChange::Acceleration(next.to_string()),
                                                None,
                                            );
                                        }
                                    }))
                                });
                            props.title = Text::from("Hardware");
                            props
                        }))
                        .child(settings_row(
                            SettingsRowProps::titled("speech-unload-model", Text::from("Unload model"))
                                .description(|| {
                                    Text::from("Release the model’s memory on the environment after it sits idle.")
                                })
                                .control(move || {
                                    let unload = unload.clone();
                                    settings_select(
                                        "Unload model",
                                        "max-w-72",
                                        vec![
                                            ("never", Text::from("Never")),
                                            ("immediately", Text::from("Immediately")),
                                            ("min_2", Text::from("After 2 minutes")),
                                            ("min_5", Text::from("After 5 minutes")),
                                            ("min_10", Text::from("After 10 minutes")),
                                            ("min_15", Text::from("After 15 minutes")),
                                            ("hour_1", Text::from("After 1 hour")),
                                        ],
                                        move || unload.clone(),
                                        move || catalog.controls_disabled(),
                                        move |next| {
                                            if let Ok(timeout) = serde_json::from_value(json!(next)) {
                                                catalog.run(
                                                    "Could not change when the model unloads",
                                                    SpeechModelChange::UnloadTimeout(timeout),
                                                    None,
                                                );
                                            }
                                        },
                                    )
                                }),
                        )),
                )
            })
        },
    )
}
