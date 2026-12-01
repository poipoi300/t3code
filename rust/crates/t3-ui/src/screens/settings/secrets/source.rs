use nsh_core::prelude::*;
use t3_client::{ClientError, services::settings::sessions::BoundSettingsSession};
use t3_contracts::{
    rpc::{WsServerCheckSecretSourcePayload, WsServerCheckSecretSourceRpc},
    secret_reference::{SecretProviderId, SecretReference},
    settings_secret_value::SecretSourceCheckResult,
};

use crate::{
    i18n::t,
    runtime::tasks::TaskOwner,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        select::{SelectItem, SelectProps, Size, Value, select},
        toast,
    },
};

pub(in crate::screens::settings) fn reference(
    provider: &str,
    draft: &str,
) -> Option<SecretReference> {
    let draft = t3_contracts::wire::trim_js(draft);
    let path = draft.strip_prefix("op://")?;
    let (path, query) = path
        .split_once('?')
        .map_or((path, None), |(path, query)| (path, Some(query)));
    let name_byte = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    let valid_name = |part: &str| {
        part.bytes().next().is_some_and(name_byte)
            && part.bytes().next_back().is_some_and(name_byte)
            && part.bytes().all(|b| name_byte(b) || b == b' ')
    };
    let valid_query = |query: &str| {
        query.split_once('=').is_some_and(|(key, value)| {
            !key.is_empty()
                && key.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
                && !value.is_empty()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        })
    };
    (!provider.is_empty()
        && draft.len() <= 1024
        && (3..=4).contains(&path.split('/').count())
        && path.split('/').all(valid_name)
        && query.is_none_or(valid_query))
    .then(|| SecretReference {
        provider: SecretProviderId(provider.into()),
        reference: draft.into(),
    })
}

pub(in crate::screens::settings) fn source_select(
    label: String,
    sources: Vec<(String, String)>,
    selected: Signal<Option<String>>,
    allow_literal: bool,
    disabled: impl Fn() -> bool + 'static,
    on_change: impl Fn(Option<String>) + 'static,
) -> AnyElement {
    let mut props = SelectProps::new(label);
    props.items = Prop::bind(move || {
        let mut items = Vec::new();
        if allow_literal {
            items.push(SelectItem::new("", t("Value")));
        }
        items.extend(
            sources
                .iter()
                .map(|(id, label)| SelectItem::new(id.clone(), label.clone())),
        );
        if let Some(id) = selected
            .get()
            .filter(|id| !sources.iter().any(|(key, _)| key == id))
        {
            items.push(SelectItem::new(id.clone(), id));
        }
        items
    });
    props.size = Size::Sm;
    props.value = Prop::bind(move || {
        Value::Controlled(
            selected
                .get()
                .map(Into::into)
                .or_else(|| allow_literal.then(|| "".into())),
        )
    });
    props.disabled = Prop::bind(disabled);
    select(props, move |next| {
        on_change(
            next.filter(|value| !value.is_empty())
                .map(|value| value.to_string()),
        )
    })
    .into_element()
}

pub(in crate::screens::settings) fn reference_input(
    label: String,
    draft: Signal<String>,
    selected: Signal<Option<String>>,
    disabled: impl Fn() -> bool + 'static,
    submit: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .app_class(tw("flex min-w-0 flex-1 flex-col gap-1"))
        .child(
            crate::ui::input::editable_input()
                .label(label)
                .placeholder(t("op://vault/item/field"))
                .value(move || draft.get())
                .on_change(move |value: &str| draft.set(value.to_owned()))
                .submit_behavior(SubmitBehavior::Submit)
                .on_submit(move |_: &str| submit())
                .disabled(disabled)
                .app_class(tw(
                    "h-8 w-full rounded-lg border border-input bg-background px-3 font-mono text-sm",
                )),
        )
        .child(when(
            move || selected.get().is_some_and(|provider| {
                draft.with(|draft| !draft.trim().is_empty() && reference(&provider, draft).is_none())
            }),
            || text(t("Use a 1Password reference like op://vault/item/field."))
                .app_class(tw("text-xs text-destructive")),
        ))
}

#[derive(Clone, Copy, PartialEq)]
enum Check {
    Idle,
    Checking,
    Resolved,
    Failed,
    Unavailable,
}

pub(in crate::screens::settings) fn verification(
    bound: BoundSettingsSession,
    source: impl Fn() -> Option<SecretReference> + Copy + 'static,
) -> impl IntoElement {
    let check = signal(Check::Idle);
    let checked = signal(None::<SecretReference>);
    let tasks = TaskOwner::here();
    let bound = stored(bound);
    let check_available = move || {
        source().is_some_and(|source| {
            bound.with(|bound| match bound.session() {
                Ok(session) => session.available::<WsServerCheckSecretSourceRpc>(
                    &WsServerCheckSecretSourcePayload { source },
                ),
                // Stays pressable: the press reports the replaced session.
                Err(_) => true,
            })
        })
    };
    let state = move || {
        if checked.get() == source() {
            check.get()
        } else {
            Check::Idle
        }
    };
    view()
        .app_class(tw("flex flex-wrap items-center gap-2"))
        .child(button(
            ButtonContent::Label(t("Check secret")),
            ButtonVariant::Outline,
            ButtonSize::Xs,
            move || !check_available() || check.get() == Check::Checking,
            move || {
                let Some(source) = source() else { return };
                if !check_available() || check.get_untracked() == Check::Checking {
                    return;
                }
                checked.set(Some(source.clone()));
                check.set(Check::Checking);
                let bound = bound.get();
                tasks.spawn(async move {
                    let outcome = bound
                        .send::<WsServerCheckSecretSourceRpc>(WsServerCheckSecretSourcePayload {
                            source,
                        })
                        .await;
                    let state = match outcome {
                        Ok(SecretSourceCheckResult::Resolved) => Check::Resolved,
                        Ok(SecretSourceCheckResult::Failed { .. }) => Check::Failed,
                        Err(ClientError::SessionChanged) => {
                            toast::show_session_refusal();
                            Check::Idle
                        }
                        Err(_) => Check::Unavailable,
                    };
                    let _ = check.try_set(state);
                });
            },
        ))
        .child(
            text(move || match state() {
                Check::Idle => String::new(),
                Check::Checking => t("Checking the secret…"),
                Check::Resolved => t("Secret resolved."),
                Check::Failed => t("Could not resolve the secret."),
                Check::Unavailable => t("Could not reach the server."),
            })
            .app_class(tw("text-xs text-muted-foreground")),
        )
}
