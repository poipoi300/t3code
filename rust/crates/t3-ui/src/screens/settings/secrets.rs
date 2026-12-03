//! Environment secret provider settings and reference verification.
pub mod input;
pub(super) mod source;

use std::{collections::BTreeMap, rc::Rc};

use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::{
    services::settings::sessions::{BoundSettingsSession, SettingsSessions},
    types::EnvironmentId,
};
use t3_contracts::{
    auth::AuthEnvironmentScope as Scope,
    secret_reference::SecretProviderId,
    settings::{SecretProviderConfig, ServerSettings},
};

use super::shell::{
    SettingsContext, SettingsRowProps, region, settings_page_container, settings_row,
    settings_section, use_settings,
};
use crate::{
    i18n::{Text, t},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        confirm::{ConfirmDialogOptions, ConfirmDialogVariant, request_confirm_dialog},
        dialog::{PopupOptions, dialog, dialog_popup, dialog_title},
        input::{InputSize, text_field},
        toast,
    },
};

type Providers = BTreeMap<SecretProviderId, SecretProviderConfig>;

#[derive(Clone, PartialEq)]
struct Environment {
    id: EnvironmentId,
    label: String,
    generation: (u64, u64),
    supported: bool,
    verify: bool,
    project: bool,
    manage: bool,
    write: bool,
}

fn account(config: &SecretProviderConfig) -> Option<&str> {
    let account = config.config.as_ref()?.get("account")?.as_str()?;
    (config.kind == "one_password" && valid_account(account)).then_some(account)
}

fn valid_account(account: &str) -> bool {
    account.len() <= 253
        && account
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn provider_id(label: &str) -> String {
    label
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .take(64)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

fn masked_account(account: &str) -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut state = account.encode_utf16().fold(0x811c9dc5_u32, |state, c| {
        (state ^ u32::from(c)).wrapping_mul(0x01000193)
    });
    account
        .chars()
        .map(|c| {
            if matches!(c, '@' | '.' | '-' | '_') {
                return c;
            }
            state = (state ^ (state >> 13)).wrapping_mul(0x85ebca6b);
            state = (state ^ (state >> 16)).wrapping_mul(0xc2b2ae35);
            char::from(ALPHABET[(state as i32).unsigned_abs() as usize % ALPHABET.len()])
        })
        .collect()
}

pub fn screen() -> AnyElement {
    let context = use_settings();
    let sessions = stored(use_context::<SettingsSessions>());
    settings_page_container(settings_section(
        "secret-providers",
        "Secret providers".into(),
        region(
            move || {
                context.revision();
                let scope = context.view()?;
                let selected = scope.selected.representative.as_ref()?;
                let config = selected.config.as_ref()?;
                let (serial, generation, session) = sessions.get()?.session(&selected.environment_id)?;
                Some(Environment {
                    id: selected.environment_id.clone(),
                    label: selected.label.clone(),
                    generation: (serial, generation),
                    supported: config.secret_provider_settings == Some(true),
                    verify: config.environment.capabilities.secret_source_check == Some(true),
                    project: scope.scope.is_project_scope(),
                    manage: session.grants_scope(Scope::ProvidersManage) == Some(true),
                    write: session.grants_scope(Scope::SettingsWrite) == Some(true),
                })
            },
            move |target| {
                let Some(target) = target else {
                    return note("Connect an environment to manage the secret providers its provider variables read from.").into_element();
                };
                if !target.supported {
                    return note(&format!("Update T3 Code on {} to manage its secret providers.", target.label)).into_element();
                }
                let Some((serial, generation, _)) = sessions.get().and_then(|s| s.session(&target.id)) else {
                    return view().into_element();
                };
                if (serial, generation) != target.generation {
                    return view().into_element();
                }
                // Every request from this page goes to the session it was built from.
                let Some(Ok(bound)) = sessions.get().map(|s| s.bind(&target.id)) else {
                    return view().into_element();
                };
                let providers = computed(move || context.server_settings().secret_providers.clone());
                let page = Page {
                    context,
                    bound: stored(bound),
                    providers,
                    saving: signal(false),
                    failed: signal(false),
                };
                let can_edit = target.manage && !target.project;
                view()
                    .child(target.project.then(|| note("Environment-wide setting. Select an environment to change it.")))
                    .child(region(
                        move || providers.get(),
                        move |providers| provider_rows(page, providers, can_edit, target.write,
                            move || context.server_settings()),
                    ))
                    .child(view().app_class(tw("flex flex-wrap gap-2 px-4 py-3"))
                        .child(can_edit.then(|| editor(page, None)))
                        .child((target.verify && target.write && !target.project).then(|| region(
                            move || providers.get().into_iter().filter(|(_, config)| account(config).is_some())
                                .map(|(id, config)| (id.0, config.label.0)).collect::<Vec<_>>(),
                            move |sources| verify_dialog(page, sources),
                        ))))
                    .child(when(move || page.failed.get(), || note("Could not update secret providers.")))
                    .into_element()
            },
        ),
    )).into_element()
}

#[derive(Clone, Copy)]
struct Page {
    context: SettingsContext,
    bound: Stored<BoundSettingsSession>,
    providers: Memo<Providers>,
    saving: Signal<bool>,
    failed: Signal<bool>,
}

impl Page {
    fn update(self, id: &str, config: Option<Value>) {
        if self.saving.get_untracked() {
            return;
        }
        self.saving.set(true);
        self.failed.set(false);
        let bound = self.bound.get();
        let patch = json!({"secretProviders": {id: config}});
        // Under the settings screen, so a lost reply is still reported after a reconnect
        // rebuilds this page.
        self.context.spawn(async move {
            let result = bound.update_settings(patch).await;
            let _ = self.saving.try_set(false);
            if let Err(error) = result
                && !toast::report_interrupted_write(&error)
            {
                let _ = self.failed.try_set(true);
            }
        });
    }
}

fn provider_rows(
    page: Page,
    providers: Providers,
    can_edit: bool,
    can_remove: bool,
    settings: impl Fn() -> Rc<ServerSettings> + Copy + 'static,
) -> AnyElement {
    let mut rows = view();
    if providers.is_empty() {
        rows = rows.child(settings_row(
            SettingsRowProps::titled("", "No secret providers configured.".into()).description(
                || {
                    "Add a 1Password account, then pick it as the source of a provider variable."
                        .into()
                },
            ),
        ));
    }
    for (id, config) in providers {
        let label = config.label.0.clone();
        let title = Text::content(label.clone());
        let supported = account(&config).is_some();
        let kind = config.kind.clone();
        let id = stored(id);
        let config = stored(config);
        let row = SettingsRowProps::titled("", title).description(move || {
            if supported { "1Password".into() }
            else { Text::content(format!("Unsupported provider ({kind})")) }
        }).control(move || {
            let label = label.clone();
            let account = config.with(|config| self::account(config).map(str::to_owned));
            let supported = account.is_some();
            view().app_class(tw("flex flex-wrap items-center gap-1.5"))
                .child(account.map(account_visibility))
                .child((can_edit && supported).then(|| editor(page, Some((id.get(), config.get())))))
                .child((can_edit && can_remove).then(|| {
                    action("Remove", ButtonVariant::Ghost, move || page.saving.get(), move || {
                        let uses = removal_uses(&settings(), &id.get());
                        let body = if uses.is_empty() {
                            format!("Nothing reads from {label}. The secrets themselves are untouched.")
                        } else {
                            format!("These read from {label} and will be unset. The secrets themselves are untouched.\n\n{}", uses.join("\n"))
                        };
                        if let Some(confirm) = request_confirm_dialog(
                            format!("Remove {label}?\n\n{body}"),
                            Some(ConfirmDialogOptions {
                                variant: ConfirmDialogVariant::Destructive,
                                ..Default::default()
                            }),
                        ) {
                            let provider = id.get();
                            page.context.spawn(async move {
                                if !confirm.await {
                                    return;
                                }
                                // A rebuilt page: the connection or what it shows changed
                                // while the confirmation was open, so send nothing.
                                if page.saving.try_get().is_none() {
                                    toast::show_session_refusal();
                                    return;
                                }
                                page.update(&provider.0, None);
                            });
                        }
                    })
                }))
                .into_element()
        });
        rows = rows.child(settings_row(row));
    }
    rows.into_element()
}

fn account_visibility(account: String) -> AnyElement {
    let visible = signal(false);
    let mask = masked_account(&account);
    nsh_base::button()
        .accessibility_label(SharedString::from("Toggle account visibility"))
        .app_class(tw("min-w-0 rounded-sm px-1 text-xs text-muted-foreground"))
        .child(text(move || {
            if visible.get() {
                account.clone()
            } else {
                mask.clone()
            }
        }))
        .on_press(move || visible.update(|visible| *visible = !*visible))
        .into_element()
}

fn removal_uses(settings: &ServerSettings, id: &SecretProviderId) -> Vec<String> {
    fn visit(value: &Value, key: &str, provider: &str, uses: &mut Vec<String>) {
        if value.get("provider").and_then(Value::as_str) == Some(provider)
            && value.get("reference").is_some_and(Value::is_string)
        {
            uses.push(key.into());
            return;
        }
        match value {
            Value::Object(fields) => {
                for (field, value) in fields {
                    visit(value, &format!("{key} · {field}"), provider, uses);
                }
            }
            Value::Array(items) => {
                for value in items {
                    let name = value.get("name").and_then(Value::as_str).unwrap_or("entry");
                    visit(value, &format!("{key} · {name}"), provider, uses);
                }
            }
            _ => {}
        }
    }
    let Ok(settings) = serde_json::to_value(settings) else {
        return Vec::new();
    };
    let mut uses = Vec::new();
    for (field, label) in [
        ("providerInstances", "Providers"),
        ("sourceControlHosts", "Source control"),
        ("usageLimitSources", "Usage providers"),
        ("textGenerators", "Text generators"),
        ("easDeviceHosts", "EAS device hosts"),
        ("simlockDeviceHosts", "Simlock device hosts"),
        ("cloudSpeechCredentials", "Voice"),
    ] {
        visit(&settings[field], label, &id.0, &mut uses);
    }
    uses
}

fn editor(page: Page, existing: Option<(SecretProviderId, SecretProviderConfig)>) -> AnyElement {
    dialog(signal(false), move |state| {
        let existing = existing.clone();
        let trigger = if existing.is_some() { "Edit" } else { "Add provider" };
        view()
            .child(action(trigger, ButtonVariant::Outline, move || page.saving.get(), move || state.show()))
            .child(dialog_popup(state, PopupOptions::default(), move || {
                let name = signal(existing.as_ref().map_or_else(String::new, |(_, c)| c.label.0.clone()));
                let account = signal(existing.as_ref().and_then(|(_, c)| self::account(c)).unwrap_or_default().to_owned());
                let edit_id = existing.as_ref().map(|(id, _)| id.clone());
                let title = existing.as_ref().map_or_else(|| t("Add a 1Password provider"), |(_, c)| format!("Edit {}", c.label.0));
                let submitted = signal(false);
                let validated = computed(move || {
                    let label = name.get();
                    let label = label.trim();
                    let id = edit_id.clone().unwrap_or_else(|| SecretProviderId(provider_id(label)));
                    let name_issue = if label.is_empty() {
                        Some("Enter a name.")
                    } else if label.encode_utf16().count() > 64 {
                        Some("Use 64 characters or fewer.")
                    } else if id.0.is_empty() {
                        Some("The name needs at least one letter or digit.")
                    } else if edit_id.is_none() && page.providers.with(|p| p.contains_key(&id)) {
                        Some("A secret provider with this name exists.")
                    } else { None };
                    let account = account.get();
                    let account = account.trim();
                    let account_issue = if account.is_empty() {
                        Some("Enter the 1Password account.")
                    } else if !valid_account(account) {
                        Some("Enter a 1Password shorthand, sign-in address, or ID with no spaces.")
                    } else { None };
                    (id, name_issue, account_issue)
                });
                let save = move || {
                    submitted.set(true);
                    let (id, name_issue, account_issue) = validated.get_untracked();
                    if name_issue.is_none() && account_issue.is_none() && !page.saving.get_untracked() {
                        page.update(&id.0, Some(json!({"kind":"one_password",
                            "label":name.get_untracked().trim(), "config":{"account":account.get_untracked().trim()}})));
                        state.close();
                    }
                };
                view().app_class(tw("flex flex-col gap-3 p-4"))
                    .child(dialog_title(state, move || Text::content(title.clone())))
                    .child(note("Values are read with the op CLI on this server when a provider starts."))
                    .child(text_field(name, t("Personal"), t("Name"), InputSize::Default, save))
                    .child(text_field(account, t("my.1password.com"), t("Account"), InputSize::Default, save))
                    .child(note("Use the account shorthand, sign-in address without https://, or ID shown by op account list."))
                    .child(text(move || {
                        let (_, name, account) = validated.get();
                        if submitted.get() {
                            name.into_iter().chain(account).map(t).collect::<Vec<_>>().join("\n")
                        } else { String::new() }
                    }).app_class(tw("text-xs text-destructive")))
                    .child(view().app_class(tw("flex justify-end gap-2"))
                        .child(action("Cancel", ButtonVariant::Outline, || false, move || state.close()))
                        .child(action(if existing.is_some() { "Save changes" } else { "Add provider" }, ButtonVariant::Default,
                            move || page.saving.get(), save)))
            }))
    }).into_element()
}

fn verify_dialog(page: Page, sources: Vec<(String, String)>) -> AnyElement {
    if sources.is_empty() {
        return view().into_element();
    }
    dialog(signal(false), move |state| {
        let sources = sources.clone();
        view()
            .child(action(
                "Verify reference",
                ButtonVariant::Outline,
                || false,
                move || state.show(),
            ))
            .child(dialog_popup(state, PopupOptions::default(), move || {
                let selected = signal(sources.first().map(|(id, _)| id.clone()));
                let draft = signal(String::new());
                let current = move || source::reference(&selected.get()?, &draft.get());
                view()
                    .app_class(tw("flex flex-col gap-3 p-4"))
                    .child(dialog_title(state, || "Verify reference".into()))
                    .child(source::source_select(
                        t("Secret source"),
                        sources.clone(),
                        selected,
                        false,
                        || false,
                        move |value| selected.set(value),
                    ))
                    .child(source::reference_input(
                        t("Secret reference"),
                        draft,
                        selected,
                        || false,
                        || {},
                    ))
                    .child(source::verification(page.bound.get(), current))
            }))
    })
    .into_element()
}

fn note(message: &str) -> impl IntoElement {
    text(t(message)).app_class(tw("px-4 py-2 text-sm text-muted-foreground"))
}

fn action(
    label: &str,
    variant: ButtonVariant,
    disabled: impl Fn() -> bool + 'static,
    run: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(t(label)),
        variant,
        ButtonSize::Xs,
        disabled,
        run,
    )
    .into_element()
}
