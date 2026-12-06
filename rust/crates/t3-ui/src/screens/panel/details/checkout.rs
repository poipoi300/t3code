//! Checkout a change request from the branch selector.

use std::{rc::Rc, time::Duration};

use futures::{FutureExt, future::LocalBoxFuture};
use nsh_core::prelude::*;
use t3_client::{
    composition::ClientRuntime,
    navigation::pull_request_links::{parse_pull_request_reference, pull_request_link_project},
    platform::Platform,
    types::ThreadKey,
    workspace::{
        ProjectKey,
        pr_views::detail::{
            terminology,
            thread_panel::{
                CheckoutRequest, PreparedThread, ThreadPrWriteError, checkout_reference,
            },
        },
    },
};
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    git::GitPreparePullRequestThreadMode as Mode,
    pull_request::{PullRequestDetail, PullRequestState},
};

use crate::{
    i18n::{Text, Value, t, tr},
    runtime::{rt, tasks::TaskOwner},
    state::nav::{Route, navigator},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button_reactive},
        dialog::{self, DialogState, FooterVariant, MaxWidth, PopupOptions},
        input::{InputSize, text_field_with},
        toast::toast_manager,
    },
};

use super::{off_head_toast, write_error_text};

type Lookup = Rc<dyn Fn(String) -> LocalBoxFuture<'static, Result<PullRequestDetail, String>>>;
type Submit =
    Rc<dyn Fn(String, Mode) -> LocalBoxFuture<'static, Result<PreparedThread, ThreadPrWriteError>>>;

#[derive(Clone)]
struct DialogCheckout {
    lookup: Lookup,
    submit: Submit,
    can_write: Rc<dyn Fn(Mode) -> bool>,
    on_prepared: Rc<dyn Fn(PreparedThread)>,
    term: &'static str,
    short: &'static str,
    provider: String,
}

pub(super) fn checkout_dialog_for<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    key: ThreadKey,
    project: ProjectKey,
    cwd: String,
    reference: String,
    open: Signal<bool>,
) -> AnyElement {
    let nav = navigator();
    let toasts = stored(toast_manager());
    let config = rt().store.environment_config(project.environment.clone());
    let shell = rt().store.shell(project.environment.clone());
    let identity = shell.with_untracked(|shell| {
        shell.as_ref().and_then(|shell| {
            shell
                .projects
                .iter()
                .find(|candidate| candidate.id == project.project)
                .and_then(|project| project.repository_identity.clone().flatten())
        })
    });
    let repository = pull_request_link_project(identity.as_ref());
    let kind = repository
        .as_ref()
        .map_or("github", |repository| &repository.provider_kind);
    let (term, short) = terminology(kind);
    let provider = match kind {
        "github" => "GitHub",
        "gitlab" => "GitLab",
        "forgejo" => "Forgejo",
        "bitbucket" => "Bitbucket",
        "azureRepos" | "azure-repos" => "Azure Repos",
        _ => "Git",
    }
    .to_owned();
    let selection = move || {
        nav.stack.try_get().is_some_and(|stack| {
            stack
                .iter()
                .rev()
                .any(|route| matches!(route, Route::Thread(current) if current == &key))
        })
    };
    let lookup_client = client.clone();
    let lookup_project = project.clone();
    let lookup = Rc::new(move |raw: String| {
        let client = lookup_client.clone();
        let environment = lookup_project.environment.clone();
        let reference = checkout_reference(&lookup_project, repository.as_ref(), &raw);
        async move {
            let reference = reference.ok_or_else(|| t("Could not resolve the pull request."))?;
            client
                .pull_request_detail(&environment, reference)
                .await
                .map_err(|error| error.into_client_error().to_string())
        }
        .boxed_local()
    });
    let can_submit = client.clone();
    let selected_at_finish = selection.clone();
    let env = project.environment.clone();
    checkout_dialog(
        open,
        reference,
        DialogCheckout {
            lookup,
            submit: Rc::new(move |reference, mode| {
                client.checkout_pull_request_draft(
                    CheckoutRequest {
                        project: project.clone(),
                        cwd: TrimmedNonEmptyString(cwd.clone()),
                        reference,
                        mode,
                        task: None,
                    },
                    selection.clone(),
                )
            }),
            can_write: Rc::new(move |mode| {
                let _ = config.get();
                can_submit.thread_pr_can_write(&env, mode == Mode::Worktree)
            }),
            on_prepared: Rc::new(move |prepared| {
                if !prepared.checkout.is_on_pull_request_head {
                    off_head_toast(toasts.get(), term);
                }
                if selected_at_finish() {
                    nav.open(Route::Draft(prepared.draft_id));
                }
            }),
            term,
            short,
            provider,
        },
    )
    .into_element()
}

fn checkout_dialog(
    open: Signal<bool>,
    initial_reference: String,
    checkout: DialogCheckout,
) -> impl IntoElement {
    let raw = signal(initial_reference);
    let normalized = computed(move || raw.with(|raw| parse_pull_request_reference(raw)));
    let loaded = signal(None::<(String, Result<Rc<PullRequestDetail>, String>)>);
    let pending = signal(None::<Mode>);
    let dirtied = signal(false);
    let failure = signal(None::<Text>);
    let input_ref = element_ref();
    let checkout = stored(checkout);
    let tasks = TaskOwner::here();
    let lookup_revision = signal(0_u64);
    effect(move || {
        let reference = normalized.get();
        let is_open = open.get();
        let revision = lookup_revision.get_untracked() + 1;
        lookup_revision.set(revision);
        if !is_open {
            return;
        }
        loaded.set(None);
        if let Some(reference) = reference {
            set_timeout(Duration::from_millis(450), move || {
                if !open.try_get().unwrap_or(false) || lookup_revision.try_get() != Some(revision) {
                    return;
                }
                let result = checkout.with(|checkout| (checkout.lookup)(reference.clone()));
                tasks.spawn(async move {
                    let result = result.await.map(Rc::new);
                    if lookup_revision.try_get() == Some(revision) {
                        loaded.set(Some((reference, result)));
                    }
                });
            });
        }
    });
    let resolved = computed(move || {
        let reference = normalized.get()?;
        loaded.with(|loaded| {
            loaded
                .as_ref()
                .filter(|(key, _)| key == &reference)
                .and_then(|(_, detail)| detail.as_ref().ok().cloned())
        })
    });
    dialog::dialog(open, move |dialog_state| {
        dialog_state.on_open_change(move |next| {
            if pending.with_untracked(Option::is_none) {
                open.set(next);
            }
        });
        let disabled = move |mode| {
            pending.with(Option::is_some)
                || resolved.with(Option::is_none)
                || !checkout.with(|checkout| (checkout.can_write)(mode))
        };
        let submit = move |mode: Mode| {
            if !can_submit(dialog_state, pending) {
                return;
            }
            let Some(reference) = normalized.get_untracked() else {
                dirtied.set(true);
                return;
            };
            if disabled(mode.clone()) {
                return;
            }
            failure.set(None);
            pending.set(Some(mode.clone()));
            let result = checkout.with(|checkout| (checkout.submit)(reference, mode));
            tasks.spawn(async move {
                match result.await {
                    Ok(prepared) => {
                        // Mark the dialog closed before re-enabling Return on its retained input.
                        open.set(false);
                        pending.set(None);
                        checkout.with(|checkout| (checkout.on_prepared)(prepared));
                    }
                    Err(error) => {
                        pending.set(None);
                        failure.set(Some(write_error_text(&error)));
                    }
                }
            });
        };
        dialog::dialog_popup(
            dialog_state,
            PopupOptions {
                initial_focus: Some(input_ref),
                max_width: MaxWidth::Xl,
                show_close_button: false,
                ..Default::default()
            },
            move || {
                let terms = checkout.with(|checkout| [("term", Value::Text(t(checkout.term)))]);
                let details_terms = checkout.with(|checkout| {
                    [
                        ("provider", Value::Text(checkout.provider.clone())),
                        ("term", Value::Text(t(checkout.term))),
                    ]
                });
                let placeholder = checkout.with(|checkout| {
                    tr(
                        "{short} URL, checkout command, or #42",
                        &[("short", Value::Text(t(checkout.short)))],
                    )
                });
                view()
                .child(dialog::dialog_header(dialog_state, view()
                    .child(dialog::dialog_title(dialog_state, move || Text::content(tr("Checkout {term}", &terms))))
                    .child(dialog::dialog_description(dialog_state, move || Text::content(tr(
                        "Resolve a {provider} {term}, then create the draft thread in the main repo or in a dedicated worktree.",
                        &details_terms,
                    ))))))
                .child(dialog::dialog_panel(dialog_state, view()
                    .child(text_field_with(raw, placeholder, checkout.with(|checkout| t(checkout.term)), InputSize::Default,
                        move || pending.with(Option::is_some), move || submit(Mode::Worktree))
                        .element_ref(&input_ref)
                        .test_id("checkout-pull-request-reference"))
                    .child(dynamic(move || resolved.get().map(|detail| {
                        view().app_class(tw("mt-2 rounded-lg border p-3 text-sm"))
                            .child(text(detail.title.0.clone()))
                            .child(text(tr("#{number} · {head} to {base}", &[
                                ("number", Value::Int(detail.number as i64)),
                                ("head", Value::Text(detail.head_branch.0.clone())),
                                ("base", Value::Text(detail.base_branch.0.clone())),
                            ])))
                            .child(text(t(match detail.state {
                                PullRequestState::Open => "Open",
                                PullRequestState::Closed => "Closed",
                                PullRequestState::Merged => "Merged",
                            })))
                            .into_element()
                    })))
                    .child(dynamic(move || {
                        let reference = normalized.get();
                        let field = raw.get();
                        let term = checkout.with(|checkout| [("term", Value::Text(t(checkout.term)))]);
                        let msg = if reference.is_none() && (dirtied.get() || !field.is_empty()) {
                            Some(Text::content(tr(if field.trim().is_empty() {
                                "Paste a {term} URL, checkout command, or enter 123 / #123."
                            } else {
                                "Use a {term} URL, checkout command, 123, or #123."
                            }, &term)))
                        } else if let Some(error) = failure.get() {
                            Some(error)
                        } else if let Some((_, Err(error))) = loaded.get() {
                            Some(Text::content(error))
                        } else if reference.is_some() && loaded.with(Option::is_none) {
                            return Some(text(tr("Resolving {term}...", &term))
                                .app_class(tw("mt-2 text-xs text-muted-foreground")).into_element());
                        } else {
                            None
                        };
                        msg.map(|msg| text(msg.resolve()).app_class(tw("mt-2 text-xs text-destructive")).into_element())
                    }))))
                .child(dialog::dialog_footer(dialog_state, FooterVariant::Default, view()
                    .child(dialog::dialog_close(dialog_state, ButtonContent::Label(t("Cancel")), ButtonVariant::Outline,
                        ButtonSize::Sm, move || pending.with(Option::is_some)))
                    .child(checkout_button(dialog_state, pending, Mode::Local, disabled, submit))
                    .child(checkout_button(dialog_state, pending, Mode::Worktree, disabled, submit))))
            },
        )
    })
}

fn can_submit(dialog_state: DialogState, pending: Signal<Option<Mode>>) -> bool {
    dialog_state.open.get_untracked() && pending.with_untracked(Option::is_none)
}

fn checkout_button(
    dialog_state: DialogState,
    pending: Signal<Option<Mode>>,
    mode: Mode,
    disabled: impl Fn(Mode) -> bool + Copy + 'static,
    submit: impl Fn(Mode) + Copy + 'static,
) -> AnyElement {
    let local = mode == Mode::Local;
    let label_mode = mode.clone();
    let disabled_mode = mode.clone();
    button_reactive(
        move || {
            let active = pending.with(|pending| pending.as_ref() == Some(&label_mode));
            t(match (local, active) {
                (true, true) => "Preparing local...",
                (true, false) => "Local",
                (false, true) => "Preparing worktree...",
                (false, false) => "Worktree",
            })
        },
        if local {
            ButtonVariant::Outline
        } else {
            ButtonVariant::Default
        },
        ButtonSize::Sm,
        move || !dialog_state.open.get() || disabled(disabled_mode.clone()),
        move || submit(mode.clone()),
    )
    .into_element()
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod thread_panel_parity {
    use super::*;
    use futures::channel::oneshot;
    use nsh_core::platform::{Environment, Idiom, Os};
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    type Reply = Result<PreparedThread, ThreadPrWriteError>;

    #[derive(Clone, PartialEq, Props)]
    struct FixtureProps {
        success: bool,
        hold_lookup: bool,
        deny_worktree: bool,
    }

    #[component]
    fn Fixture(props: FixtureProps) -> impl IntoElement {
        crate::theme::install(&Default::default());
        let attempts = signal(0);
        let settle = stored(None::<oneshot::Sender<Reply>>);
        let latest_mode = signal(None::<Mode>);
        on_key("f8", move |_| {
            let reply = if props.success {
                Ok(PreparedThread {
                    draft_id: "draft".into(),
                    checkout: serde_json::from_value(serde_json::json!({
                        "pullRequest":{
                            "number":17,"title":"Fix formatting","url":"https://github.com/org/widget/pull/17",
                            "baseBranch":"main","headBranch":"feature","state":"open"
                        },
                        "branch":"feature","worktreePath":"/tmp/fake-checkout"
                    })).expect("checkout reply"),
                })
            } else {
                Err(ThreadPrWriteError::DeliveryUnknown)
            };
            settle.with(|pending| {
                assert!(
                    pending
                        .take()
                        .expect("pending checkout")
                        .send(reply)
                        .is_ok()
                );
            });
        });
        view()
            .child(checkout_dialog(
                signal(true),
                "#17".into(),
                DialogCheckout {
                    lookup: Rc::new(move |_| {
                        async move {
                            if props.hold_lookup {
                                std::future::pending::<()>().await;
                            }
                            Ok(super::super::thread_panel_parity::detail(2))
                        }
                        .boxed_local()
                    }),
                    submit: Rc::new(move |reference, mode| {
                        assert_eq!(reference, "17");
                        attempts.update(|attempts| *attempts += 1);
                        latest_mode.set(Some(mode));
                        let (send, wait) = oneshot::channel();
                        settle.with(|pending| *pending = Some(send));
                        async { wait.await.expect("settled request") }.boxed_local()
                    }),
                    can_write: Rc::new(move |mode| !props.deny_worktree || mode == Mode::Local),
                    on_prepared: Rc::new(|_| {}),
                    term: "pull request",
                    short: "PR",
                    provider: "GitHub".into(),
                },
            ))
            .child(text(move || {
                format!("Attempts: {} {:?}", attempts.get(), latest_mode.get())
            }))
    }

    fn mount(success: bool) -> Headless {
        let mut app = mount_with(success, false, false);
        app.wait_for("text:Fix formatting")
            .expect("reference resolved");
        app
    }

    fn mount_with(success: bool, hold_lookup: bool, deny_worktree: bool) -> Headless {
        Headless::start(EngineConfig {
            viewport: size(px(800.0), px(600.0)),
            environment: Environment {
                os: Os::Linux,
                idiom: Idiom::Desktop,
                ..Default::default()
            },
            ui_sets: crate::registries(),
            ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
                success,
                hold_lookup,
                deny_worktree,
            }))
        })
        .expect("mount checkout dialog")
    }

    #[component]
    fn GuardFixture() -> impl IntoElement {
        let open = signal(true);
        let pending = signal(None::<Mode>);
        let verified = signal(false);
        dialog::dialog(open, move |state| {
            nsh_base::button()
                .test_id("check-submit-guards")
                .child(text(t("Check checkout submissions")))
                .on_press(move || {
                    assert!(can_submit(state, pending));
                    pending.set(Some(Mode::Worktree));
                    assert!(!can_submit(state, pending));
                    open.set(false);
                    pending.set(None);
                    assert!(!can_submit(state, pending));
                    verified.set(true);
                })
                .child(when(
                    move || verified.get(),
                    || text(t("Checkout submissions verified")),
                ))
        })
    }

    #[test]
    fn input_handler_rejects_closed_or_busy_dialogs_even_with_resolved_data() {
        let mut app = Headless::start(EngineConfig {
            viewport: size(px(700.0), px(500.0)),
            ui_sets: crate::registries(),
            ..EngineConfig::new(Root::new::<GuardFixture>(|| ()))
        })
        .expect("mount checkout guards");
        app.wait_for("id:check-submit-guards")
            .expect("load guard fixture");
        app.press("id:check-submit-guards").expect("check guards");
        assert!(app.screen().shows("Checkout submissions verified"));
    }

    #[test]
    fn worktree_enter_is_single_flight_and_late_enter_cannot_resubmit() {
        let mut app = mount(true);
        app.type_text("id:checkout-pull-request-reference", "")
            .expect("focus reference");
        app.press_keys(&["Enter", "Enter"])
            .expect("submit worktree twice");
        app.wait_for("text:Preparing worktree...")
            .expect("loading caption");
        assert!(app.screen().shows("Attempts: 1 Some(Worktree)"));
        app.press_keys(&["F8", "Enter"])
            .expect("return during close");
        assert!(app.screen().shows("Attempts: 1 Some(Worktree)"));
        assert!(!app.screen().shows("Preparing worktree..."));
    }

    #[test]
    fn local_shows_pending_and_displays_an_unknown_reply_without_retry() {
        let mut app = mount(false);
        app.press("role:button[Local]").expect("submit local");
        app.wait_for("text:Preparing local...")
            .expect("loading caption");
        app.press_key("F8").expect("drop reply");
        app.wait_for("text:Connection lost. The change may not have applied.")
            .expect("unknown outcome");
        assert!(app.screen().shows("Attempts: 1 Some(Local)"));
    }

    #[test]
    fn unresolved_reference_keeps_local_disabled_and_refuses_return() {
        let mut app = mount_with(true, true, false);
        app.wait_for("text:Resolving pull request...")
            .expect("lookup is pending");
        assert!(!app.screen().enabled("role:button[Local]").unwrap());
        app.submit("id:checkout-pull-request-reference")
            .expect("press Return");
        assert!(app.screen().shows("Attempts: 0 None"));
    }

    #[test]
    fn write_permission_is_checked_for_return_and_worktree_button() {
        let mut app = mount_with(true, false, true);
        app.wait_for("text:Fix formatting")
            .expect("lookup resolved");
        assert!(app.screen().enabled("role:button[Local]").unwrap());
        assert!(!app.screen().enabled("role:button[Worktree]").unwrap());
        app.submit("id:checkout-pull-request-reference")
            .expect("press Return despite disabled button");
        assert!(app.screen().shows("Attempts: 0 None"));
    }

    #[test]
    fn dialog_rejects_backdrop_dismissal_while_checkout_is_pending() {
        let mut app = mount(false);
        let dialog = "role:dialog[Checkout pull request]";
        let backdrop = "id:dialog-backdrop";
        let outside = point(px(8.0), px(8.0));
        app.press("role:button[Local]")
            .expect("start local checkout");
        app.wait_for("text:Preparing local...").expect("in flight");
        app.press_at(backdrop, outside).expect("attempt to dismiss");
        app.press_key("f8").expect("settle checkout");
        app.wait_for("text:Connection lost. The change may not have applied.")
            .expect("delivery status stays visible");
        assert!(app.screen().enabled("role:button[Local]").unwrap());

        app.press_at(backdrop, outside)
            .expect("dismiss after checkout settles");
        app.wait_for_gone(dialog, nsh_testing::WAIT)
            .expect("the same dismissal works when the reply is no longer pending");
    }
}
