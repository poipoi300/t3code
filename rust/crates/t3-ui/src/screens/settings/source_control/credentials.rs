//! Port of SourceControlTokenSettings, SourceControlAccountSettings and SourceControlAppSignInSettings.
use std::rc::Rc;

use nsh_core::prelude::*;
use t3_client::{
    services::settings::{
        service::source_control::{
            APP_INSTALL_URL, APP_REVOKE_URL, ForgeCredentialEdit, ForgeEditFailure,
            HostCredentials, SavedToken, SignInAction, SignInFailure, credentials,
            group_host_accounts, normalize_forge_host, sign_in_target, token_management_url,
        },
        sessions::{BoundSettingsSession, SettingsSessions},
    },
    types::EnvironmentId,
};
use t3_contracts::{
    settings_secret_value::SettingsSecretValue,
    source_control::{
        SourceControlDiscoveryStatus, SourceControlProviderDiscoveryItem,
        SourceControlProviderKind, SourceControlSignInPrompt,
    },
};

use super::{Page, option_value, region};
use crate::screens::settings::secrets::{
    input::{SecretSourceDraft, SecretSourceInputProps, secret_source_input},
    source,
};
use crate::{
    i18n::{Text, t, tr},
    runtime::services::links::link_opener_here,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
        select::{SelectItem, SelectProps, Size as SelectSize, Value as SelectValue, select},
        switch::{ControlState, Size, switch},
        toast,
    },
};

#[derive(Clone, Copy)]
pub(super) struct Definition {
    public_host: &'static str,
    cli: &'static str,
    cli_label: &'static str,
    login: &'static str,
    variable: &'static str,
    access: &'static str,
    token_url: &'static str,
}

pub(super) fn definition(provider: &str) -> Option<Definition> {
    match provider {
        "github" => Some(Definition {
            public_host: "github.com",
            cli: "gh",
            cli_label: "GitHub CLI",
            login: "gh auth login",
            variable: "GH_TOKEN",
            access: "read and write access to pull requests and contents",
            token_url: "/settings/personal-access-tokens/new",
        }),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct HostPanel {
    page: Page,
    id: Stored<EnvironmentId>,
    provider: Stored<SourceControlProviderKind>,
    label: Stored<String>,
    definition: Definition,
    saved: Memo<HostCredentials>,
    saving: Signal<bool>,
    failure: Signal<bool>,
    bound: Stored<Option<BoundSettingsSession>>,
}

/// Sends one credential edit at a time to the session a panel was built on.
#[derive(Clone, Copy)]
pub(super) struct Writer {
    pub(super) page: Page,
    pub(super) id: Stored<EnvironmentId>,
    pub(super) provider: Stored<SourceControlProviderKind>,
    pub(super) saving: Signal<bool>,
    pub(super) failure: Signal<bool>,
    pub(super) bound: Stored<Option<BoundSettingsSession>>,
}

impl Writer {
    /// A writer for `id`, bound now: every write goes to the session this panel was built on.
    pub(super) fn new(page: Page, id: EnvironmentId, provider: SourceControlProviderKind) -> Self {
        Self {
            page,
            bound: stored(
                use_context::<SettingsSessions>().and_then(|sessions| sessions.bind(&id).ok()),
            ),
            id: stored(id),
            provider: stored(provider),
            saving: signal(false),
            failure: signal(false),
        }
    }

    pub(super) fn commit(self, edit: ForgeCredentialEdit, complete: impl FnOnce() + 'static) {
        // One write at a time: a second press while one is pending sends nothing.
        if self.saving.get_untracked() || !self.id.with(|id| self.page.environment_writable(id)) {
            return;
        }
        self.saving.set(true);
        self.failure.set(false);
        let Some(bound) = self.bound.get() else {
            self.saving.set(false);
            toast::show_session_refusal();
            return;
        };
        let pending = self
            .page
            .edit(self.id.get(), bound, self.provider.get(), edit);
        self.page.tasks.spawn(async move {
            let result = pending.await;
            let _ = self.saving.try_set(false);
            match result {
                Ok(()) => {
                    complete();
                    self.page.rescan();
                }
                Err(ForgeEditFailure::SessionChanged) => toast::show_session_refusal(),
                Err(ForgeEditFailure::DeliveryUnknown) => toast::show_unknown_delivery(),
                Err(ForgeEditFailure::Failed) => {
                    let _ = self.failure.try_set(true);
                }
            }
        });
    }
    pub(super) fn disabled(self) -> bool {
        self.saving.get() || !self.id.with(|id| self.page.environment_writable(id))
    }
}

impl HostPanel {
    fn writer(self) -> Writer {
        Writer {
            page: self.page,
            id: self.id,
            provider: self.provider,
            saving: self.saving,
            failure: self.failure,
            bound: self.bound,
        }
    }
    fn commit(self, edit: ForgeCredentialEdit, complete: impl FnOnce() + 'static) {
        self.writer().commit(edit, complete);
    }
    fn disabled(self) -> bool {
        self.writer().disabled()
    }
}

pub(super) fn host_settings(
    page: Page,
    id: EnvironmentId,
    item: SourceControlProviderDiscoveryItem,
) -> AnyElement {
    let Some(definition) = definition(&item.kind.0) else {
        return view().into_element();
    };
    let provider = stored(item.kind.clone());
    let saved = computed(move || {
        page.context
            .view()
            .map_or_else(HostCredentials::default, |view| {
                provider.with(|provider| credentials(&view, &provider.0, definition.public_host))
            })
    });
    let writer = Writer::new(page, id, item.kind.clone());
    let panel = HostPanel {
        page,
        id: writer.id,
        provider,
        label: stored(item.label.0.clone()),
        definition,
        saved,
        saving: writer.saving,
        failure: writer.failure,
        bound: writer.bound,
    };
    let app_sign_in = item.kind.0 == "github" && item.app_sign_in == Some(true);
    view()
        .app_class(tw("flex flex-col gap-4"))
        .child(app_sign_in.then(|| {
            app_sign_in_settings(
                panel,
                option_value(&item.auth.account).map(|name| name.0.clone()),
            )
        }))
        .child(app_sign_in.then(|| {
            text(t("Or use your own credentials")).app_class(tw("text-xs text-muted-foreground"))
        }))
        .child(token_settings(panel))
        .child(
            (item.status == SourceControlDiscoveryStatus::Available)
                .then(|| account_settings(panel, item.auth.accounts.unwrap_or_default())),
        )
        .child(when(
            move || panel.failure.get(),
            || {
                text(t("Could not save source control settings."))
                    .app_class(tw("text-xs text-destructive"))
            },
        ))
        .into_element()
}

fn credential_field(
    value: Signal<String>,
    label: String,
    placeholder: impl Fn() -> String + 'static,
    masked: bool,
    disabled: impl Fn() -> bool + 'static,
    change: impl Fn(String) + 'static,
    submit: impl Fn() + 'static,
) -> impl IntoElement {
    crate::ui::input::editable_input()
        .label(label)
        .placeholder(placeholder)
        .masked(masked)
        .disabled(disabled)
        .value(move || value.get())
        .on_change(move |value: &str| change(value.to_owned()))
        .submit_behavior(SubmitBehavior::Submit)
        .on_submit(move |_: &str| submit())
        .app_class(tw(
            "h-8 w-full rounded-lg border border-input bg-background px-[11px] text-sm",
        ))
}

fn token_settings(panel: HostPanel) -> impl IntoElement {
    let opener = link_opener_here();
    let host = signal(panel.definition.public_host.to_owned());
    let draft = SecretSourceDraft::new();
    let sessions = stored(use_context::<SettingsSessions>());
    let selected_host = computed(move || normalize_forge_host(&host.get()));
    let current = computed(move || {
        panel
            .saved
            .with(|saved| saved.tokens.get(&selected_host.get()).cloned())
    });
    // Each host shows its own saved reference; a stored token is never shown.
    effect(move || {
        let _ = selected_host.get();
        draft.show_saved(match current.get() {
            Some(SavedToken::Reference(saved)) => Some(saved),
            _ => None,
        });
    });
    let committed_reference = move || match (current.get(), draft.value()) {
        (Some(SavedToken::Reference(saved)), Some(SettingsSecretValue::Reference(typed)))
            if saved == typed =>
        {
            Some(saved)
        }
        _ => None,
    };
    let ready = move || {
        !panel.disabled() && !selected_host.with(String::is_empty) && draft.value().is_some()
    };
    let submit = move || {
        if !ready() {
            return;
        }
        let Some(value) = draft.take() else {
            return;
        };
        panel.commit(
            ForgeCredentialEdit::Token {
                host: selected_host.get_untracked(),
                value,
            },
            move || {
                let _ = draft.literal.try_set(String::new());
            },
        );
    };
    let token_label = tr(
        "{provider} token",
        &[("provider", t3_i18n::Value::Text(panel.label.get()))],
    );
    let check = Rc::new(move || {
        region(
            move || {
                panel.page.context.revision();
                let view = panel.page.context.view()?;
                let config = view.selected.representative.as_ref()?.config.as_ref()?;
                (config.environment.capabilities.secret_source_check == Some(true)).then_some(())?;
                let (serial, generation, _) = sessions.get()?.session(&panel.id.get())?;
                committed_reference()?;
                Some((serial, generation))
            },
            move |identity| {
                let sessions = sessions.get()?;
                let (serial, generation, _) = sessions.session(&panel.id.get())?;
                let bound = sessions.bind(&panel.id.get()).ok()?;
                (identity == Some((serial, generation)))
                    .then(|| source::verification(bound, committed_reference))
            },
        )
    });
    let token_field = secret_source_input(SecretSourceInputProps {
        label: token_label,
        sources: Rc::new(move || panel.saved.with(|saved| saved.sources.clone())),
        draft,
        configured: Rc::new(move || current.get() == Some(SavedToken::Stored)),
        placeholder: None,
        disabled: Rc::new(move || panel.disabled()),
        submit: Rc::new(submit),
        check: Some(check),
    });
    view().app_class(tw("flex flex-col gap-3"))
        .child(text(tr(
            "A token saved here is used before {variable} and the {cli} login, so {provider} works without the {cliLabel}. Give it {access}.",
            &[
                ("variable", t3_i18n::Value::Text(panel.definition.variable.into())),
                ("cli", t3_i18n::Value::Text(panel.definition.cli.into())),
                ("provider", t3_i18n::Value::Text(panel.label.get())),
                ("cliLabel", t3_i18n::Value::Text(panel.definition.cli_label.into())),
                ("access", t3_i18n::Value::Text(panel.definition.access.into())),
            ],
        )).app_class(tw("max-w-2xl text-xs text-muted-foreground")))
        .child(region(
            move || token_management_url(&selected_host.get(), panel.definition.token_url),
            move |url| url.map(|url| {
                let opener = opener.clone();
                button(ButtonContent::IconLabel {
                    icon: Icon::ExternalLink, label: t("Create a token"),
                }, ButtonVariant::Link, ButtonSize::Xs, move || panel.disabled(), move || opener.open(url.clone()))
            }),
        ))
        .child(view().app_class(tw("flex flex-col gap-3 sm:flex-row"))
            .child(view().app_class(tw("flex flex-col gap-1.5 sm:w-48"))
                .child(text(t("Host")).app_class(tw("text-sm font-medium")))
                .child(credential_field(host, t("Host"), move || panel.definition.public_host.to_owned(),
                    false, move || panel.disabled(), move |value| host.set(value), submit)))
            .child(view().app_class(tw("flex min-w-0 flex-1 flex-col gap-1.5"))
                .child(text(t("Token")).app_class(tw("text-sm font-medium")))
                .child(token_field)))
        .child(view().app_class(tw("flex flex-row flex-wrap items-center justify-between gap-3"))
            .child(text(move || {
                let saved = panel.saved.with(|saved| saved.tokens.keys().cloned().collect::<Vec<_>>());
                if saved.is_empty() {
                    tr("No token saved; the server uses {variable} or the {cli} login.", &[
                        ("variable", t3_i18n::Value::Text(panel.definition.variable.into())),
                        ("cli", t3_i18n::Value::Text(panel.definition.cli.into())),
                    ])
                } else {
                    tr("Saved for {hosts}.", &[("hosts", t3_i18n::Value::Text(saved.join(", ")))])
                }
            }).app_class(tw("text-xs text-muted-foreground")))
            .child(view().app_class(tw("flex shrink-0 flex-row gap-2"))
                .child(when(move || current.get().is_some(), move || button(
                    ButtonContent::Label(t("Remove")), ButtonVariant::Outline, ButtonSize::Xs,
                    move || panel.disabled(), move || panel.commit(ForgeCredentialEdit::Token {
                        host: selected_host.get_untracked(), value: SettingsSecretValue::Literal(String::new()),
                    }, move || { let _ = draft.literal.try_set(String::new()); }),
                )))
                .child(button(ButtonContent::Label(t("Save")), ButtonVariant::Default, ButtonSize::Xs,
                    move || !ready(), submit))))
}

fn account_settings(
    panel: HostPanel,
    entries: Vec<t3_contracts::source_control::SourceControlProviderAuthAccounts>,
) -> impl IntoElement {
    let groups = group_host_accounts(&entries);
    let revealed = signal(false);
    let mut rows = view().app_class(tw("flex flex-col gap-4"));
    if groups.is_empty() {
        return rows.child(
            text(tr(
                "Sign in with {command} on the server host, then rescan to choose accounts here.",
                &[(
                    "command",
                    t3_i18n::Value::Text(panel.definition.login.into()),
                )],
            ))
            .app_class(tw("text-xs text-muted-foreground")),
        );
    }
    rows = rows.child(
        view()
            .app_class(tw("flex flex-row items-center justify-between gap-3"))
            .child(
                text(tr(
                    "Choose which {cli} login each {provider} host uses, or turn a host off.",
                    &[
                        ("cli", t3_i18n::Value::Text(panel.definition.cli.into())),
                        ("provider", t3_i18n::Value::Text(panel.label.get())),
                    ],
                ))
                .app_class(tw("max-w-2xl text-xs text-muted-foreground")),
            )
            .child(region(
                move || revealed.get(),
                move |shown| {
                    button(
                        ButtonContent::Icon {
                            icon: if shown { Icon::EyeOff } else { Icon::Eye },
                            label: tr(
                                if shown {
                                    "Hide {provider} accounts"
                                } else {
                                    "Reveal {provider} accounts"
                                },
                                &[("provider", t3_i18n::Value::Text(panel.label.get()))],
                            ),
                        },
                        ButtonVariant::GhostMuted,
                        ButtonSize::IconXs,
                        || false,
                        move || revealed.update(|shown| *shown = !*shown),
                    )
                },
            )),
    );
    for group in groups {
        let group = stored(group);
        let host = group.with(|group| group.host.clone());
        let read_host = host.clone();
        let chosen = computed(move || {
            panel
                .saved
                .with(|saved| saved.hosts.get(&read_host).cloned())
        });
        let switch_host = host.clone();
        let enabled = move || chosen.get().is_none_or(|choice| choice.enabled);
        let switch_label = tr(
            "Use {provider} on {host}",
            &[
                ("provider", t3_i18n::Value::Text(panel.label.get())),
                ("host", t3_i18n::Value::Text(host.clone())),
            ],
        );
        let mut row = view().app_class(tw("flex flex-col gap-2")).child(
            view()
                .app_class(tw("flex flex-row items-center justify-between gap-3"))
                .child(text(host.clone()).app_class(tw("text-xs font-medium")))
                .child(switch(
                    switch_label,
                    ControlState {
                        checked: Prop::bind(enabled),
                        disabled: Prop::bind(move || panel.disabled()),
                        ..Default::default()
                    },
                    Size::Default,
                    move |enabled| {
                        panel.commit(
                            ForgeCredentialEdit::Account {
                                host: switch_host.clone(),
                                enabled: Some(enabled),
                                account: None,
                            },
                            || {},
                        )
                    },
                )),
        );
        if let Some(account) =
            group.with(|group| (group.selectable.len() == 1).then(|| group.selectable[0].clone()))
        {
            row = row.child(
                text(move || {
                    tr(
                        "Signed in as {account}",
                        &[(
                            "account",
                            t3_i18n::Value::Text(if revealed.get() {
                                account.clone()
                            } else {
                                t("Hidden account")
                            }),
                        )],
                    )
                })
                .app_class(tw("text-xs text-muted-foreground")),
            );
        }
        if group.with(|group| group.selectable.len() > 1) {
            let key = Text::content(tr(
                "{provider} account for {host}",
                &[
                    ("provider", t3_i18n::Value::Text(panel.label.get())),
                    ("host", t3_i18n::Value::Text(host.clone())),
                ],
            ));
            let mut props = SelectProps::new(key);
            props.items = Prop::bind(move || {
                group.with(|group| {
                    let active = tr(
                        "Active {cli} account",
                        &[("cli", t3_i18n::Value::Text(panel.definition.cli.into()))],
                    );
                    std::iter::once(SelectItem::new("", active))
                        .chain(group.selectable.iter().enumerate().map(|(index, name)| {
                            SelectItem::new(
                                index.to_string(),
                                if revealed.get() {
                                    name.clone()
                                } else {
                                    tr(
                                        "Account {number}",
                                        &[("number", t3_i18n::Value::Int(index as i64 + 1))],
                                    )
                                },
                            )
                        }))
                        .collect()
                })
            });
            props.value = Prop::bind(move || {
                let index = chosen
                    .get()
                    .and_then(|choice| choice.account)
                    .and_then(|account| {
                        group
                            .with(|group| group.selectable.iter().position(|name| name == &account))
                    });
                SelectValue::Controlled(Some(
                    index
                        .map(|index| index.to_string())
                        .unwrap_or_default()
                        .into(),
                ))
            });
            props.disabled = Prop::bind(move || panel.disabled() || !enabled());
            props.size = SelectSize::Sm;
            let select_host = host.clone();
            row = row.child(
                view()
                    .app_class(tw("flex flex-row items-center justify-between gap-3"))
                    .child(text(t("Account")).app_class(tw("text-xs text-muted-foreground")))
                    .child(select(props, move |next| {
                        let account =
                            next.and_then(|index| index.parse::<usize>().ok())
                                .and_then(|index| {
                                    group.with(|group| group.selectable.get(index).cloned())
                                });
                        panel.commit(
                            ForgeCredentialEdit::Account {
                                host: select_host.clone(),
                                enabled: None,
                                account: Some(account),
                            },
                            || {},
                        );
                    })),
            );
        }
        let stale = move || {
            chosen
                .get()
                .and_then(|choice| choice.account)
                .is_some_and(|account| group.with(|group| !group.selectable.contains(&account)))
        };
        row = row.child(when(stale, move || {
            let host = host.clone();
            view().app_class(tw("flex flex-row items-center justify-between gap-3"))
                .child(text(tr("The chosen login is no longer signed in, so the active {cli} login is used.",
                    &[("cli", t3_i18n::Value::Text(panel.definition.cli.into()))]))
                    .app_class(tw("text-xs text-warning")))
                .child(button(ButtonContent::Label(t("Use active login")), ButtonVariant::Outline,
                    ButtonSize::Xs, move || panel.disabled(), move || panel.commit(
                        ForgeCredentialEdit::Account { host:host.clone(), enabled:None, account:Some(None) }, || {}
                    )))
        }));
        rows = rows.child(row);
    }
    rows
}

#[derive(Clone, PartialEq)]
enum SignInState {
    Idle,
    Starting,
    Waiting(SourceControlSignInPrompt),
    /// The server's sign-in detail, or the client's when it sent none.
    Failed(String),
}

fn sign_in_failure(failure: SignInFailure) -> String {
    failure
        .detail
        .unwrap_or_else(|| t("The source control sign-in could not be completed."))
}

/// `expiryTime`: the code's expiry as a time of day, in the locale's clock.
fn expiry_time(prompt: &SourceControlSignInPrompt) -> String {
    let Some(epoch) = prompt.expires_at_ms() else {
        return String::new();
    };
    let settings = locale_settings();
    let zone = match settings.time_zone.as_str() {
        "UTC" | "Etc/UTC" | "GMT" => t3_i18n::TimeZone::Utc,
        name => t3_i18n::TimeZone::Iana(name.into()),
    };
    crate::i18n::formats().date(t3_i18n::DateFormat::TimeHm, epoch, &zone, None)
}

trait PromptExpiry {
    fn expires_at_ms(&self) -> Option<i64>;
}

impl PromptExpiry for SourceControlSignInPrompt {
    fn expires_at_ms(&self) -> Option<i64> {
        match &self.expires_at {
            t3_contracts::vcs::EncodedNumber::Finite(number) => number
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|value| value as i64),
            t3_contracts::vcs::EncodedNumber::NonFinite(_) => None,
        }
    }
}

/// `DeviceCode`: one cell per character, as GitHub prints it; read as the whole code.
fn device_code(code: String) -> impl IntoElement {
    let mut cells = view()
        .app_class(tw(
            "flex flex-row items-center gap-1 font-mono text-lg font-medium",
        ))
        .accessible(true)
        .label(code.clone());
    for char in code.chars() {
        cells = cells.child(if char == '-' {
            text(String::from('–'))
                .app_class(tw("px-0.5 text-muted-foreground"))
                .accessible(false)
                .into_element()
        } else {
            view()
                .app_class(tw("flex h-10 w-8 items-center justify-center rounded-md border border-border bg-background"))
                .accessible(false)
                .child(text(char.to_string()))
                .into_element()
        });
    }
    cells
}

fn external_link(label: String, url: &'static str) -> impl IntoElement {
    let opener = link_opener_here();
    button(
        ButtonContent::IconLabel {
            icon: Icon::ExternalLink,
            label,
        },
        ButtonVariant::Link,
        ButtonSize::Xs,
        || false,
        move || opener.open(url),
    )
}

fn app_sign_in_settings(panel: HostPanel, account: Option<String>) -> impl IntoElement {
    let opener = link_opener_here();
    let current = signal(SignInState::Idle);
    let attempt = signal(0u64);
    let copied = signal(false);
    let target = stored(sign_in_target(
        panel.provider.get(),
        panel.definition.public_host,
    ));
    let can_sign_in = move || {
        panel
            .page
            .services
            .get()
            .is_some_and(|services| services.0.can_sign_in(&panel.id.get(), &target.get()))
    };
    let sign_in = move || {
        let Some(services) = panel.page.services.get() else {
            return;
        };
        let next = attempt.get_untracked() + 1;
        attempt.set(next);
        current.set(SignInState::Starting);
        let id = panel.id.get();
        let input = target.get();
        panel.page.tasks.spawn(async move {
            let prompt = services.0.start(id.clone(), input.clone()).await;
            if attempt.try_get() != Some(next) {
                return;
            }
            match prompt {
                Ok(prompt) => {
                    let _ = current.try_set(SignInState::Waiting(prompt));
                    let result = services.0.finish(id, input, SignInAction::Wait).await;
                    // A newer attempt, a cancel, or a sign-out owns the state by now.
                    if attempt.try_get() != Some(next) {
                        return;
                    }
                    match result {
                        Ok(()) => {
                            let _ = current.try_set(SignInState::Idle);
                            panel.page.rescan();
                        }
                        Err(failure) => {
                            let _ = current.try_set(SignInState::Failed(sign_in_failure(failure)));
                        }
                    }
                }
                Err(failure) => {
                    let _ = current.try_set(SignInState::Failed(sign_in_failure(failure)));
                }
            }
        });
    };
    let cancel = move || {
        attempt.update(|value| *value += 1);
        current.set(SignInState::Idle);
        if let Some(services) = panel.page.services.get() {
            let request = services
                .0
                .finish(panel.id.get(), target.get(), SignInAction::Cancel);
            panel.page.tasks.spawn(async move {
                let _ = request.await;
            });
        }
    };
    // `useCopyToClipboard({ timeout: 1500 })`: the device code is printed on screen for the
    // user to type on GitHub; it is not a credential.
    let copy = move |code: String| {
        set_clipboard(code);
        copied.set(true);
        set_timeout(std::time::Duration::from_millis(1500), move || {
            let _ = copied.try_set(false);
        });
    };
    let revealed = signal(false);
    let signed_in = move || panel.saved.with(|saved| saved.signed_in);
    let failed = move || !signed_in() && matches!(current.get(), SignInState::Failed(_));
    view()
        .app_class(move || {
            tw(if failed() {
                "flex flex-col overflow-hidden rounded-xl border border-destructive/40 bg-card"
            } else {
                "flex flex-col overflow-hidden rounded-xl border border-border bg-card"
            })
        })
        .child(region(move || (current.get(), signed_in(), revealed.get()), move |(status, signed_in, revealed_value)| {
            let token_overrides = panel.saved.with(|saved| saved.tokens.contains_key(panel.definition.public_host));
            let waiting = !signed_in && matches!(status, SignInState::Waiting(_));
            let starting = matches!(status, SignInState::Starting);
            let subtitle: AnyElement = if signed_in {
                match &account {
                    Some(account) if !token_overrides => {
                        let shown = if revealed_value { account.clone() } else { t("Hidden account") };
                        view().app_class(tw("flex min-w-0 flex-row items-center gap-1"))
                            .child(text(t("Signed in as")).app_class(tw("text-xs text-muted-foreground")))
                            .child(nsh_base::button()
                                .accessibility_label(t("Signed-in GitHub account"))
                                .on_press(move || revealed.update(|shown| *shown = !*shown))
                                .child(text(shown).app_class(tw("text-xs text-muted-foreground"))))
                            .into_element()
                    }
                    _ => text(if token_overrides {
                        t("Signed in, but the token saved below is used while it can be read.")
                    } else {
                        t("Signed in")
                    }).app_class(tw("text-xs text-muted-foreground")).into_element(),
                }
            } else {
                text(if waiting {
                    t("Approve the app on GitHub to finish signing in.")
                } else {
                    t("A far higher GitHub API rate limit than a personal token or gh login.")
                }).app_class(tw("text-xs text-muted-foreground")).into_element()
            };
            let action = if signed_in {
                button(ButtonContent::Label(t("Sign out")), ButtonVariant::Outline, ButtonSize::Xs,
                    move || panel.disabled(),
                    move || {
                        attempt.update(|value| *value += 1);
                        current.set(SignInState::Idle);
                        panel.commit(ForgeCredentialEdit::SignOut { host: panel.definition.public_host.into() }, || {});
                    }).into_element()
            } else if waiting {
                button(ButtonContent::Label(t("Cancel")), ButtonVariant::Ghost, ButtonSize::Xs,
                    || false, cancel).into_element()
            } else {
                let failed = matches!(status, SignInState::Failed(_));
                button(ButtonContent::Label(if failed { t("Try again") } else { t("Sign in with GitHub") }),
                    ButtonVariant::Default, ButtonSize::Xs,
                    move || starting || panel.saving.get() || !can_sign_in(),
                    sign_in).into_element()
            };
            view().app_class(tw("flex flex-row items-center gap-3 p-3"))
                .child(view().app_class(tw("flex min-w-0 flex-1 flex-col gap-0.5"))
                    .child(text(t("T3 Code for GitHub")).app_class(tw("text-sm font-medium")))
                    .child(subtitle))
                .child(action)
        }))
        .child(region(move || (current.get(), signed_in()), move |(status, signed_in)| {
            match status {
                SignInState::Waiting(prompt) if !signed_in => {
                    let code = prompt.user_code.0.clone();
                    let uri = prompt.verification_uri.0.clone();
                    let expires = expiry_time(&prompt);
                    let opener = opener.clone();
                    let copy_code = code.clone();
                    let open_code = code.clone();
                    view().app_class(tw("flex flex-col gap-4 border-t border-border bg-muted/40 px-3 py-4 sm:flex-row sm:items-center"))
                        .child(view().app_class(tw("flex flex-row items-center gap-2"))
                            .child(device_code(code))
                            .child(region(move || copied.get(), move |copied| {
                                let copy_code = copy_code.clone();
                                button(ButtonContent::Icon {
                                    icon: if copied { Icon::Check } else { Icon::Copy },
                                    label: t("Copy code"),
                                }, ButtonVariant::Ghost, ButtonSize::IconXs, || false, move || copy(copy_code.clone()))
                            })))
                        .child(view().app_class(tw("flex flex-col gap-2 sm:items-end"))
                            .child(button(ButtonContent::IconLabel {
                                icon: Icon::ExternalLink, label: t("Copy code & open GitHub"),
                            }, ButtonVariant::Default, ButtonSize::Sm, || false, move || {
                                copy(open_code.clone());
                                opener.open(uri.clone());
                            }))
                            .child(text(tr("Waiting for approval · code expires at {time}",
                                &[("time", t3_i18n::Value::Text(expires))]))
                                .app_class(tw("text-xs text-muted-foreground"))))
                        .into_element()
                }
                SignInState::Failed(message) if !signed_in => view()
                    .role(AccessibilityRole::Alert)
                    .app_class(tw("border-t border-destructive/20 bg-destructive/5 px-3 py-2"))
                    .child(text(message).app_class(tw("text-xs text-destructive")))
                    .into_element(),
                _ if signed_in => view()
                    .app_class(tw("flex flex-row flex-wrap items-center gap-x-3 gap-y-1 border-t border-border bg-muted/40 px-3 py-2"))
                    .child(text(t("Reaches repositories in accounts and organizations that installed the app."))
                        .app_class(tw("min-w-0 flex-1 text-xs text-muted-foreground")))
                    .child(external_link(t("Install on an organization"), APP_INSTALL_URL))
                    .child(external_link(t("Manage on GitHub"), APP_REVOKE_URL))
                    .into_element(),
                _ => view().into_element(),
            }
        }))
}
