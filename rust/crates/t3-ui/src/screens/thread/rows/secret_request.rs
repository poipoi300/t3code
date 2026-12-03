//! Port of apps/web/src/components/chat/SecretRequestCard.tsx SecretRequestCard and
//! PendingSecretRequestForm. Display, link, answer and failure rules are the client's
//! (`t3_client::thread_views::secret_request`); the answer goes through `secrets.answerRequest`
//! on the session the card was shown on.
//!
//! A configured secret provider can answer instead of a pasted value (`SecretSourceSelect`): the
//! card sends the reference and the server reads it.
//!
//! Not ported: the form's click-to-focus (NSH gives no event target).

use std::{cell::RefCell, rc::Rc};

use nsh_core::prelude::*;
use t3_client::services::settings::secret_sources::{
    INVALID_REFERENCE, REFERENCE_PLACEHOLDER, SecretSource, secret_reference,
};
use t3_client::thread_views::secret_request::{
    BoundSecretAnswers, SECRET_REQUEST_DEFAULT_PLACEHOLDER, SecretAnswerError,
    SecretRequestDisplay, SecretRequestOutcome, SecretRequestReply, secret_request_answer_input,
    secret_request_display, secret_request_link, secret_request_privacy_note,
};
use t3_client::types::EnvironmentId;
use t3_contracts::orchestration_v2::{ProjectedTurnItemVisibility, TurnItemSecretRequest};

use crate::i18n::{Text, Value, t, tr};
use crate::screens::settings::secrets::input::{SecretSourceDraft, secret_source_select};
use crate::theme::{palette, tw};
use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
use crate::ui::icon::{Icon, icon};
use crate::ui::input::masked_text_field;

use crate::runtime::tasks::watch;

/// `serverEnvironment.answerSecretRequest`.
pub trait SecretRequestClient {
    /// Answers on the environment's current session; once it is replaced they are refused.
    fn bind(&self, environment: &EnvironmentId) -> BoundSecretAnswers;
}

/// Overrides the host client's service (tests); screens bind from `Backend::client()`.
#[derive(Clone)]
pub struct SecretRequestService(pub Rc<dyn SecretRequestClient>);

/// `sources` are the environment's `secretRequestSources`.
pub fn secret_request_card(
    environment: EnvironmentId,
    item: Rc<TurnItemSecretRequest>,
    visibility: &ProjectedTurnItemVisibility,
    service: Option<SecretRequestService>,
    sources: impl Fn() -> Vec<SecretSource> + 'static,
) -> AnyElement {
    match secret_request_display(&item.secret_status, visibility) {
        SecretRequestDisplay::Pending => {
            pending_secret_request_form(environment, item, service, sources).into_element()
        }
        SecretRequestDisplay::PendingElsewhere { label } => answered_row(
            "data-v2-item-type-secret_request",
            Icon::Lock,
            format!("{} · {}", item.label.0, Text::client_key(label).resolve()),
        ),
        SecretRequestDisplay::Answered { outcome, label } => answered_row(
            "data-v2-item-type-secret_request",
            match outcome {
                SecretRequestOutcome::Saved => Icon::Check,
                _ => Icon::Minus,
            },
            format!("{} · {}", item.label.0, Text::client_key(label).resolve()),
        ),
    }
}

/// `<WorkLogRow icon label>` outside a work-log list, as WorkLog.tsx draws it.
pub(super) fn answered_row(id: &'static str, glyph: Icon, label: String) -> AnyElement {
    view()
        .test_id(id)
        .app_class(tw("group/timeline-row relative w-full min-w-0 rounded-md px-0.5 text-left transition-colors py-0.5"))
        .child(
            view()
                .app_class(tw("flex min-h-6 min-w-0 gap-1.5 text-sm leading-relaxed select-none items-center"))
                .child(
                    view()
                        .app_class(tw("flex min-w-0 flex-1 items-baseline gap-1.5"))
                        // NSH has no cap-relative baseline; the 24px icon slot as TL-ROWS-WORK-2 keeps it.
                        .child(view().app_class(tw("relative w-6 shrink-0 leading-0")).child(
                            view().app_class(tw("size-6 overflow-hidden")).child(
                                view()
                                    .app_class(tw("flex size-full items-center justify-center"))
                                    .child(icon(glyph, 14.0, || palette().muted_foreground)),
                            ),
                        ))
                        .child(
                            view()
                                .app_class(tw("min-w-0 flex-1 text-secondary-label truncate"))
                                .child(text(SharedString::from(label))),
                        ),
                ),
        )
        .into_element()
}

fn pending_secret_request_form(
    environment: EnvironmentId,
    item: Rc<TurnItemSecretRequest>,
    service: Option<SecretRequestService>,
    sources: impl Fn() -> Vec<SecretSource> + 'static,
) -> impl IntoElement {
    let sources = computed(sources);
    let draft = SecretSourceDraft::new();
    // `sources.find(id) ?? null`: a provider removed from the settings falls back to Value.
    effect(move || {
        if let Some(id) = draft.provider.get()
            && !sources.with(|sources| sources.iter().any(|source| source.id == id))
        {
            draft.choose(None);
        }
    });
    let submitting = signal(false);
    let error = signal(None::<String>);
    let owner = Owner::current();
    // Bound to the session the card was shown on. After a refusal the next answer binds anew,
    // so "Review and try again" can be followed.
    let bind = {
        let (service, environment) = (service.clone(), environment.clone());
        move || service.as_ref().map(|service| service.0.bind(&environment))
    };
    let binding = Rc::new(RefCell::new(bind()));
    let send = Rc::new({
        let item = item.clone();
        move |reply: SecretRequestReply| {
            // Enter and a click can both submit before a render.
            if submitting.get_untracked() {
                return;
            }
            let Some(input) = secret_request_answer_input(&item, reply) else {
                return;
            };
            submitting.set(true);
            error.set(None);
            let answer = binding
                .borrow()
                .as_ref()
                .map(|binding| binding.answer(input));
            let (binding, bind) = (binding.clone(), bind.clone());
            owner.run(|| {
                watch(async move {
                    let result = match answer {
                        Some(answer) => answer.await,
                        None => Err(SecretAnswerError::Failed(
                            t3_client::thread_views::secret_request::SECRET_REQUEST_FAILURE.into(),
                        )),
                    };
                    let _ = submitting.try_set(false);
                    match result {
                        Ok(()) => {
                            let _ = draft.literal.try_set(String::new());
                            let _ = draft.reference.try_set(String::new());
                        }
                        Err(failure) => {
                            if failure == SecretAnswerError::SessionChanged {
                                *binding.borrow_mut() = bind();
                            }
                            if let Some(message) = failure.message() {
                                let _ = error.try_set(Some(message));
                            }
                        }
                    }
                });
            });
        }
    });
    let save = {
        let send = send.clone();
        move || match draft.provider.get_untracked() {
            None => send(SecretRequestReply::Save {
                secret: draft.literal.get_untracked(),
            }),
            Some(source) => {
                let reference = draft.reference.get_untracked();
                if secret_reference(&source, &reference).is_none() {
                    error.set(Some(INVALID_REFERENCE.to_owned()));
                } else {
                    send(SecretRequestReply::Reference { source, reference });
                }
            }
        }
    };
    let opener = crate::runtime::services::links::link_opener_here();
    let link = secret_request_link(item.url.clone().flatten().as_deref(), &item.reason);
    let placeholder = item
        .placeholder
        .clone()
        .flatten()
        .unwrap_or_else(|| t(SECRET_REQUEST_DEFAULT_PLACEHOLDER));
    let privacy = Text::client_key(secret_request_privacy_note(&item)).resolve();
    let reason = item.reason.clone();
    let url = item.url.clone().flatten();
    let decline = send.clone();
    view()
        .test_id("data-v2-item-type-secret_request")
        .app_class(tw(
            "flex min-w-0 flex-col gap-3 rounded-xl border border-border/60 bg-card p-4",
        ))
        .child(
            view()
                .app_class(tw("flex min-w-0 flex-col gap-1"))
                .child(
                    text(SharedString::from(item.label.0.clone()))
                        .app_class(tw("text-sm font-medium text-foreground")),
                )
                .child((!t3_contracts::wire::trim_js(&reason).is_empty()).then(|| {
                    text(SharedString::from(reason.clone()))
                        .app_class(tw("text-sm text-muted-foreground"))
                })),
        )
        .child(link.map(|link| {
            let href = link.href.clone();
            view()
                .app_class(tw("flex min-w-0 flex-col items-start gap-1.5"))
                .child(button(
                    ButtonContent::Custom {
                        label: tr("Open {host}", &[("host", Value::Text(link.host.clone()))]),
                        child: view()
                            .app_class(tw("flex items-center gap-2"))
                            .child(text(SharedString::from(tr(
                                "Open {host}",
                                &[("host", Value::Text(link.host.clone()))],
                            ))))
                            .child(icon(Icon::ExternalLink, 16.0, || palette().foreground))
                            .into_element(),
                    },
                    ButtonVariant::Outline,
                    ButtonSize::Sm,
                    || false,
                    move || opener.open(href.clone()),
                ))
                // A link found in the reason is already shown there.
                .child(url.clone().map(|url| {
                    text(SharedString::from(url))
                        .app_class(tw("font-mono text-xs text-muted-foreground"))
                }))
        }))
        .child(
            view()
                .app_class(tw("flex min-w-0 items-center gap-2"))
                .child({
                    let label = item.label.0.clone();
                    crate::screens::settings::shell::region(
                        move || !sources.with(Vec::is_empty),
                        move |shown| {
                            shown.then(|| {
                                secret_source_select(
                                    label.clone(),
                                    move || sources.get(),
                                    draft.provider,
                                    move || submitting.get(),
                                    move |next| {
                                        draft.choose(next);
                                        error.set(None);
                                    },
                                )
                            })
                        },
                    )
                })
                .child({
                    let (label, save) = (item.label.0.clone(), save.clone());
                    crate::screens::settings::shell::region(
                        move || draft.provider.with(Option::is_some),
                        move |reference| {
                            let save = save.clone();
                            let field = if reference {
                                crate::ui::input::editable_input()
                                    .label(label.clone())
                                    .placeholder(t(REFERENCE_PLACEHOLDER))
                                    .value(move || draft.reference.get())
                                    .on_change(move |value: &str| {
                                        draft.reference.set(value.to_owned());
                                        error.set(None);
                                    })
                                    .submit_behavior(SubmitBehavior::Submit)
                                    .on_submit(move |_: &str| save())
                                    .disabled(move || submitting.get())
                                    .app_class(tw("h-9 w-full min-w-0 rounded-lg border border-input bg-background px-3 font-mono text-sm"))
                                    .into_element()
                            } else {
                                // A masked field keeps the value from screen readers too.
                                masked_text_field(
                                    draft.literal,
                                    placeholder.clone(),
                                    label.clone(),
                                    move || submitting.get(),
                                    save,
                                )
                                .into_element()
                            };
                            view().app_class(tw("min-w-0 flex-1")).child(field)
                        },
                    )
                })
                .child(button(
                    ButtonContent::Label(t("Save securely")),
                    ButtonVariant::Default,
                    ButtonSize::Default,
                    move || {
                        submitting.get()
                            || match draft.provider.get() {
                                None => draft.literal.with(|s| t3_contracts::wire::trim_js(s).is_empty()),
                                Some(_) => draft.reference.with(|s| t3_contracts::wire::trim_js(s).is_empty()),
                            }
                    },
                    save,
                )),
        )
        .child(dynamic(move || {
            error.get().map(|message| {
                // A client sentence, or the server's own message for a known error.
                text(Text::client_key(message).resolve()).app_class(tw("text-xs text-destructive"))
            })
        }))
        .child(
            view()
                .app_class(tw("flex min-w-0 items-center justify-between gap-2"))
                .child(
                    view()
                        .app_class(tw(
                            "flex min-w-0 items-center gap-1.5 text-xs text-muted-foreground",
                        ))
                        .child(icon(Icon::ShieldCheck, 14.0, || palette().muted_foreground))
                        .child(text(privacy).app_class(tw("text-xs text-muted-foreground"))),
                )
                .child(button(
                    ButtonContent::Label(t("Decline")),
                    ButtonVariant::GhostMuted,
                    ButtonSize::Xs,
                    move || submitting.get(),
                    move || decline(SecretRequestReply::Decline),
                )),
        )
}
