//! Pull request rows in the thread's Version Control section.

#[path = "checkout.rs"]
mod checkout;

use std::{
    cell::RefCell,
    collections::{HashMap, hash_map::Entry},
    rc::Rc,
};

use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    types::{EnvironmentId, ThreadKey},
    workspace::{
        ProjectKey,
        pr_views::detail::{
            allowed_merge_methods, describe_checks, readable_failure, resolve_merge_method,
            terminology,
            thread_panel::{
                CheckoutRequest, PanelPullRequest, ThreadPrWriteError, apply_check_result,
                insert_handoff, row_handoff, should_open_pull_request_in_app,
                supports_pull_request_detail, thread_rows,
            },
            thread_panel_action,
        },
    },
};
use t3_contracts::{
    git::GitPreparePullRequestThreadMode,
    pull_request::{
        PullRequestAction, PullRequestDetail, PullRequestMergeMethod, PullRequestMergeability,
        PullRequestState, PullRequestSummary,
    },
};

use crate::{
    i18n::{Text, Value, t, tr},
    runtime::{
        rt,
        services::links::{in_app_link, link_opener_here, prefers_system_browser},
        tasks::watch,
    },
    screens::panel::{Action, Surface, SurfaceContent, workspace_panel_host},
    state::nav::{Navigator, Route, navigator},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{self, ActionVariant, AlertPopupOptions, FooterVariant},
        icon::{Icon, icon_with_class},
        toast::{ToastManager, ToastOptions, Variant, toast_manager},
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};

fn row_controls(
    detail: &PullRequestDetail,
    in_thread: bool,
    pending: impl Fn() -> bool + Copy + 'static,
    writable: bool,
    merge_method: PullRequestMergeMethod,
    activate: impl Fn() + 'static,
) -> AnyElement {
    let action = thread_panel_action(detail);
    let (label, hint, destructive, needs_write) = match action {
        Some("resolve") => (
            "Resolve",
            if in_thread {
                "Resolve the conflicts in this thread"
            } else {
                "Check the branch out and resolve the conflicts in a new thread"
            },
            true,
            !in_thread,
        ),
        Some("ready") => ("Ready", "Mark this {term} as ready for review", false, true),
        Some("fix") => (
            "Fix",
            if in_thread {
                "Fix the failing checks in this thread"
            } else {
                "Fix the failing checks in a new thread"
            },
            true,
            !in_thread,
        ),
        Some("merge") => ("Merge", "Merge this {term} ({method})", false, true),
        _ => ("", "", false, false),
    };
    let term = terminology(&detail.provider.0).0;
    let hint = match action {
        Some("ready") => tr(hint, &[("term", Value::Text(t(term)))]),
        Some("merge") => tr(
            hint,
            &[
                ("term", Value::Text(t(term))),
                (
                    "method",
                    Value::Text(merge_method_name(merge_method).into()),
                ),
            ],
        ),
        _ => t(hint),
    };
    let checks = !detail.checks.is_empty()
        && detail.mergeability != PullRequestMergeability::Conflicting
        && !detail.is_draft;
    if action.is_none() && !checks {
        return view().into_element();
    }
    view()
        .test_id("thread-details-pr-controls")
        .app_class(tw(
            "flex min-w-0 items-center gap-1 ps-8 text-xs text-muted-foreground",
        ))
        .child(text(format!("#{}", detail.number)))
        .child(
            checks.then(|| {
                text(t(&describe_checks(&detail.checks))).test_id("thread-details-pr-checks")
            }),
        )
        .child(view().flex_1())
        .child(action.map(|_| {
            let content = ButtonContent::Custom {
                label: if action == Some("fix") {
                    hint.clone()
                } else {
                    t(label)
                },
                child: text(move || {
                    t(if pending() {
                        match action {
                            Some("resolve") => "Preparing...",
                            Some("ready") => "Marking...",
                            Some("merge") => "Merging...",
                            _ => label,
                        }
                    } else {
                        label
                    })
                })
                .into_element(),
            };
            view()
                .tooltip(tooltip(
                    tooltip_create_handle(),
                    TooltipOptions::default(),
                    text(hint),
                ))
                .child(button(
                    content,
                    if destructive {
                        ButtonVariant::GhostDestructive
                    } else {
                        ButtonVariant::Ghost
                    },
                    ButtonSize::Xs,
                    move || pending() || (needs_write && !writable),
                    activate,
                ))
        }))
        .into_element()
}

pub(in crate::screens::panel) fn targets(thread: ThreadKey) -> Memo<Vec<PanelPullRequest>> {
    let shell = rt().store.shell(thread.environment);
    computed(move || {
        shell.with(|shell| {
            shell
                .as_ref()
                .and_then(|shell| {
                    shell
                        .threads
                        .iter()
                        .find(|candidate| candidate.id == thread.thread)
                })
                .map_or_else(Vec::new, |thread| thread_rows(thread))
        })
    })
}

pub(in crate::screens::panel) fn rows(
    thread: ThreadKey,
    targets: Memo<Vec<PanelPullRequest>>,
    in_thread: bool,
) -> impl IntoElement {
    PullRequestMount::here().map_or_else(
        || view().into_element(),
        |mount| (mount.rows)(thread, targets, in_thread),
    )
}

type MountRows = dyn Fn(ThreadKey, Memo<Vec<PanelPullRequest>>, bool) -> AnyElement;
type MountCheckout = dyn Fn(ThreadKey, ProjectKey, String, String, Signal<bool>) -> AnyElement;

#[derive(Clone)]
pub(in crate::screens::panel) struct PullRequestMount {
    rows: Rc<MountRows>,
    pub checkout: Rc<MountCheckout>,
}

impl PullRequestMount {
    fn new<P: Platform + Clone + 'static>(client: ClientRuntime<P>) -> Self {
        let rows_client = client.clone();
        Self {
            rows: Rc::new(move |thread, targets, in_thread| {
                render_rows(rows_client.clone(), thread, targets, in_thread, true)
            }),
            checkout: Rc::new(move |key, project, cwd, reference, open| {
                checkout::checkout_dialog_for(client.clone(), key, project, cwd, reference, open)
            }),
        }
    }

    pub fn here() -> Option<Self> {
        use_context::<Self>().or_else(|| {
            use_context::<crate::runtime::Rt>()
                .and_then(|rt| rt.backend().client())
                .map(Self::new)
        })
    }
}

pub(in crate::screens::panel) fn panel_rows<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    thread: ThreadKey,
) -> AnyElement {
    let targets = targets(thread.clone());
    scroll()
        .app_class(tw("min-h-0 flex-1 p-2"))
        .child(render_rows(client, thread, targets, false, false))
        .into_element()
}

fn render_rows<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    thread: ThreadKey,
    targets: Memo<Vec<PanelPullRequest>>,
    in_thread: bool,
    collapsible: bool,
) -> AnyElement {
    let expanded = signal(!collapsible);
    let thread = stored(thread);
    let client = stored(client);
    let count = computed(move || targets.with(|rows| rows.len().saturating_sub(1)));
    view()
        .app_class(tw("flex flex-col"))
        .child(each(
            move || {
                let more = expanded.get();
                targets.with(|rows| {
                    rows.iter()
                        .take(if more { rows.len() } else { 1 })
                        .cloned()
                        .collect::<Vec<_>>()
                })
            },
            pull_request_identity,
            move |target, _| row(client.get(), thread.get(), target, in_thread),
        ))
        .child(dynamic(move || {
            let count = count.get();
            let more = expanded.get();
            (collapsible && count > 0).then(|| {
                let label = if more {
                    t("Show less")
                } else {
                    tr("Show {count} more", &[("count", Value::Int(count as i64))])
                };
                button(
                    ButtonContent::Label(label),
                    ButtonVariant::Ghost,
                    ButtonSize::Xs,
                    || false,
                    move || expanded.update(|open| *open = !*open),
                )
                .into_element()
            })
        }))
        .into_element()
}

type PullRequestIdentity = (Option<String>, String, u64);
type WriteKey = (EnvironmentId, PullRequestIdentity);

fn pull_request_identity(target: &PanelPullRequest) -> PullRequestIdentity {
    let reference = &target.reference;
    (
        reference
            .host
            .as_ref()
            .and_then(Option::as_ref)
            .map(|host| host.0.clone()),
        reference.repository.0.clone(),
        reference.number,
    )
}

#[derive(Clone, Default)]
struct PendingWrites(HashMap<WriteKey, Rc<PendingWrite>>);

#[derive(Default, PartialEq)]
struct PendingWrite {
    // An action can succeed without returning a summary. A checkout does not refresh the row.
    action_reply: RefCell<Option<Option<PullRequestSummary>>>,
}

fn start_write(writes: Signal<PendingWrites>, key: &WriteKey) -> Option<Rc<PendingWrite>> {
    let mut started = None;
    writes.update(|writes| {
        if let Entry::Vacant(slot) = writes.0.entry(key.clone()) {
            let write = Rc::new(PendingWrite::default());
            slot.insert(write.clone());
            started = Some(write);
        }
    });
    started
}

fn thread_selected(nav: Navigator, thread: &ThreadKey) -> bool {
    nav.stack.try_get().is_some_and(|stack| {
        stack
            .iter()
            .any(|route| matches!(route, Route::Thread(key) if key == thread))
    })
}

fn row<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    thread: ThreadKey,
    target: ReadSignal<PanelPullRequest>,
    in_thread: bool,
) -> impl IntoElement {
    let host = workspace_panel_host();
    let nav = navigator();
    let toasts = stored(toast_manager());
    let config = rt().store.environment_config(thread.environment.clone());
    let detail = signal(None::<Rc<PullRequestDetail>>);
    let remembered = signal(PullRequestMergeMethod::Merge);
    let refresh = signal(0_u64);
    let confirming = signal(false);
    let writes = global::<PendingWrites>();
    let write_key = stored((
        thread.environment.clone(),
        target.with_untracked(pull_request_identity),
    ));
    let active_write =
        computed(move || write_key.with(|key| writes.with(|writes| writes.0.get(key).cloned())));
    let pending = move || active_write.with(Option::is_some);
    let thread = stored(thread);
    let client = stored(client);

    // A row mounted during a write observes the same receipt as the original row.
    let observed = RefCell::new(None::<Rc<PendingWrite>>);
    effect(move || {
        let Some(finished) = observed.replace(active_write.get()) else {
            return;
        };
        let acted = finished.action_reply.borrow();
        let Some(summary) = acted.as_ref() else {
            return;
        };
        if let Some(summary) = summary {
            detail.update(|current| {
                if let Some(current) = current {
                    let current = Rc::make_mut(current);
                    current.state = summary.state.clone();
                    if let Some(is_draft) = summary.is_draft.flatten() {
                        current.is_draft = is_draft;
                    }
                }
            });
        }
        refresh.update(|value| *value += 1);
    });
    effect(move || {
        refresh.get();
        let Some((true, checks)) = config.with(|config| {
            config.as_ref().map(|config| {
                let capabilities = &config.environment.capabilities;
                (
                    supports_pull_request_detail(capabilities),
                    capabilities.pull_request_checks == Some(true),
                )
            })
        }) else {
            return;
        };
        let client = client.get();
        let thread = thread.get();
        let reference = target.with(|target| target.reference.clone());
        watch(async move {
            let Ok(mut next) = client
                .pull_request_detail(&thread.environment, reference.clone())
                .await
            else {
                return;
            };
            detail.set(Some(Rc::new(next.clone())));
            if checks
                && let Ok(Some(checks)) = client
                    .thread_pr_checks(&thread.environment, reference)
                    .await
            {
                apply_check_result(&mut next, checks);
                detail.set(Some(Rc::new(next)));
            }
        });
    });
    watch(async move {
        let client = client.get();
        if let Ok(method) = client.pull_request_merge_method().await {
            remembered.set(method);
        }
    });

    let method = computed(move || {
        let detail = detail.get()?;
        let project_default = client.with(|client| {
            t3_client::workspace::pr_views::detail::resolve_legacy_merge_method_override(
                &client.settings().client_settings(),
                &client.new_threads().projects(),
                &thread.get().environment,
                &detail.project_id,
            )
        });
        let project_default = project_default.or_else(|| {
            config.with(|config| {
                config
                    .as_ref()
                    .and_then(|config| config.settings.pull_request_merge_method.clone())
            })
        });
        Some(resolve_merge_method(
            &allowed_merge_methods(&detail),
            None,
            project_default.as_ref(),
            &remembered.get(),
        ))
    });
    let selected = move || thread_selected(nav, &thread.get());
    let write = move |action: PullRequestAction| {
        if !selected() {
            return;
        }
        let key = write_key.get();
        let Some(progress) = start_write(writes, &key) else {
            return;
        };
        let thread = thread.get();
        let reference = target.with_untracked(|target| target.reference.clone());
        let is_merge = action == PullRequestAction::Merge;
        let merge_method = is_merge.then(|| method.get_untracked()).flatten();
        let term = detail.with_untracked(|detail| {
            detail
                .as_ref()
                .map_or("pull request", |detail| terminology(&detail.provider.0).0)
        });
        let client = client.get();
        let write = client.thread_pr_action(&thread.environment, reference, action, merge_method);
        let toasts = toasts.get();
        client.finish_thread_pr_write(write, move |result| {
            match result {
                Ok(summary) => {
                    *progress.action_reply.borrow_mut() = Some(summary);
                    toasts.add(ToastOptions {
                        title: if is_merge { "Merge requested" } else { "Marked ready for review" }.into(),
                        variant: Variant::Success,
                        ..Default::default()
                    });
                }
                Err(error) => {
                    let (title, hint) = if is_merge {
                        (
                            Text::content(tr("Could not merge this {term}", &[("term", Value::Text(t(term)))])),
                            "The host refused the merge. Check that you have write access, that the checks it requires have passed, and that the branch is not conflicting.",
                        )
                    } else {
                        (
                            "Could not mark this ready for review".into(),
                            "The host refused it. Check that you have write access to this repository.",
                        )
                    };
                    toasts.add(failure_toast(title, &error, hint));
                }
            }
            writes.update(|writes| { writes.0.remove(&key); });
        });
    };
    let handoff = move |conflicts: bool| {
        if !selected() {
            return;
        }
        let Some(detail) = detail.get_untracked() else {
            return;
        };
        let client = client.get();
        let thread = thread.get();
        let task = row_handoff(&detail, conflicts, in_thread);
        if in_thread {
            if untracked(pending) {
                return;
            }
            if let Err(error) = insert_handoff(&client.composer_drafts(), &thread, &task) {
                write_toast(
                    toasts.get(),
                    "Could not add the task to the composer",
                    &error.into(),
                );
            } else {
                added_to_composer(toasts.get());
            }
            return;
        }
        let key = write_key.get();
        if start_write(writes, &key).is_none() {
            return;
        }
        let checkout_thread = thread.clone();
        let selected = move || thread_selected(nav, &checkout_thread);
        let checkout = client.checkout_pull_request_draft(
            CheckoutRequest {
                project: ProjectKey {
                    environment: thread.environment,
                    project: detail.project_id.clone(),
                },
                cwd: detail.workspace_root.clone(),
                reference: detail.url.0.clone(),
                mode: GitPreparePullRequestThreadMode::Worktree,
                task: Some(task),
            },
            selected.clone(),
        );
        let term = terminology(&detail.provider.0).0;
        let toasts = toasts.get();
        let toast_id = toasts.add(ToastOptions {
            title: Text::content(tr(
                "Preparing the {term} checkout...",
                &[("term", Value::Text(t(term)))],
            )),
            variant: Variant::Loading,
            timeout: None,
            ..Default::default()
        });
        client.finish_thread_pr_write(checkout, move |result| {
            writes.update(|writes| { writes.0.remove(&key); });
            let (outcome, destination) = match result {
                Ok(prepared) => {
                    let outcome = if prepared.checkout.is_on_pull_request_head {
                        ToastOptions {
                            title: "Checkout ready".into(),
                            description: Some("The task is in the composer. Read it over, then send.".into()),
                            variant: Variant::Success,
                            ..Default::default()
                        }
                    } else {
                        off_head_options(term)
                    };
                    (outcome, Some(prepared.draft_id))
                }
                Err(error) => (
                    failure_toast(
                        Text::content(tr("Could not prepare the {term} checkout", &[("term", Value::Text(t(term)))])),
                        &error,
                        "Check that the branch still exists and is not checked out elsewhere, then try again.",
                    ),
                    None,
                ),
            };
            toasts.update(toast_id, outcome);
            if let Some(destination) = destination
                && selected()
            {
                nav.open(Route::Draft(destination));
            }
        });
    };
    let activate = move || {
        let Some(detail) = detail.get_untracked() else {
            return;
        };
        match thread_panel_action(&detail) {
            Some("fix") => handoff(false),
            Some("resolve") => handoff(true),
            Some("ready") => write(PullRequestAction::Ready),
            Some("merge") if !untracked(pending) => confirming.set(true),
            _ => {}
        }
    };
    #[cfg(all(test, not(target_arch = "wasm32")))]
    if let Some(probe) = use_context::<thread_panel_parity::QueuedPress>() {
        let press: Box<dyn Fn()> = if probe.merge {
            Box::new(move || write(PullRequestAction::Merge))
        } else {
            Box::new(activate)
        };
        assert!(probe.callback.set(press).is_ok());
    }
    let label = computed(move || {
        if let Some(detail) = detail.get() {
            if !detail.checks.is_empty() || thread_panel_action(&detail).is_some() {
                return detail.title.0.clone();
            }
            return format!("#{}: {}", detail.number, detail.title.0);
        }
        target.with(|target| {
            target.snapshot.as_ref().map_or_else(
                || format!("#{}", target.reference.number),
                |snapshot| format!("#{}: {}", target.reference.number, snapshot.title.0),
            )
        })
    });
    let row_icon = computed(move || {
        let state = detail
            .with(|detail| {
                detail
                    .as_ref()
                    .map(|detail| (detail.state.clone(), detail.is_draft))
            })
            .or_else(|| {
                target.with(|target| {
                    target
                        .snapshot
                        .as_ref()
                        .map(|snapshot| (snapshot.state.clone(), snapshot.is_draft))
                })
            });
        match state {
            Some((PullRequestState::Closed, _)) => Icon::GitPullRequestClosed,
            Some((PullRequestState::Open, true)) => Icon::GitPullRequestDraft,
            _ => Icon::GitPullRequest,
        }
    });
    let opener = stored(link_opener_here());
    let keys = use_context::<crate::keys::bindings::Keybindings>();
    view()
        .test_id("thread-details-pr-row")
        .app_class(tw("flex flex-col"))
        .child(dynamic(move || {
            let label = label.get();
            let glyph = row_icon.get();
            in_app_link(move || {
                target.with(|target| {
                    opener.with(|opener| opener.checked(&target.url).map(SharedString::from))
                })
            })
            .accessibility_label(SharedString::from(target.with(|target| target.url.clone())))
            .app_class(tw("flex min-w-0 items-center gap-2 p-1 text-xs"))
            .child(icon_with_class(glyph, "size-4 shrink-0"))
            .child(text(label).app_class(tw("min-w-0 truncate")))
            .__listen(
                EventKind::Press,
                (move |event: &EventPayload| {
                    let item = target.get();
                    let modified = prefers_system_browser(event, keys);
                    let open_in_app = should_open_pull_request_in_app(
                        client.with(|client| {
                            client
                                .settings()
                                .client_settings()
                                .pull_request_links_open_in_app
                        }),
                        modified,
                        config.with(|config| {
                            config.as_ref().is_some_and(|config| {
                                supports_pull_request_detail(&config.environment.capabilities)
                            })
                        }),
                    );
                    if !open_in_app {
                        opener.with(|opener| opener.open(item.url));
                        return;
                    }
                    let reference = &item.reference;
                    let mut surface = Surface::pull_request(
                        None,
                        &reference.project_id.0,
                        reference
                            .host
                            .as_ref()
                            .and_then(Option::as_ref)
                            .map(|host| host.0.as_str()),
                        &reference.repository.0,
                        reference.number,
                    );
                    if let SurfaceContent::PullRequest { url, .. } = &mut surface.content {
                        *url = Some(item.url);
                    }
                    host.apply(&thread.get(), Action::OpenSurface(surface));
                })
                .into(),
            )
        }))
        .child(dynamic(move || {
            let detail = detail.get()?;
            let can_write = client.with(|client| {
                let _ = config.get();
                client.thread_pr_can_write(
                    &thread.get().environment,
                    !in_thread && matches!(thread_panel_action(&detail), Some("fix" | "resolve")),
                )
            });
            Some(row_controls(
                &detail,
                in_thread,
                pending,
                can_write,
                method.get().unwrap_or(PullRequestMergeMethod::Merge),
                activate,
            ))
        }))
        .child(dialog::alert_dialog(confirming, move |dialog| {
            dialog::alert_dialog_popup(dialog, AlertPopupOptions::default(), move || {
                view()
                    .child(dialog::dialog_header(
                        dialog,
                        view()
                            .child(dialog::dialog_title(dialog, move || {
                                let term = detail.with(|detail| {
                                    detail.as_ref().map_or("pull request", |detail| {
                                        terminology(&detail.provider.0).0
                                    })
                                });
                                Text::content(tr(
                                    "Merge {term}?",
                                    &[("term", Value::Text(t(term)))],
                                ))
                            }))
                            .child(dialog::dialog_description(dialog, move || {
                                Text::content(tr(
                                    "This merges #{number} using {method}.",
                                    &[
                                        (
                                            "number",
                                            Value::Int(
                                                target
                                                    .with(|target| target.reference.number as i64),
                                            ),
                                        ),
                                        (
                                            "method",
                                            Value::Text(
                                                merge_method_name(
                                                    method
                                                        .get()
                                                        .unwrap_or(PullRequestMergeMethod::Merge),
                                                )
                                                .into(),
                                            ),
                                        ),
                                    ],
                                ))
                            })),
                    ))
                    .child(dialog::dialog_footer(
                        dialog,
                        FooterVariant::Default,
                        view()
                            .child(dialog::dialog_close(
                                dialog,
                                ButtonContent::Label(t("Cancel")),
                                ButtonVariant::Outline,
                                ButtonSize::Sm,
                                || false,
                            ))
                            .child(dialog::dialog_action(
                                dialog,
                                ButtonContent::Label(t("Merge")),
                                ActionVariant::Default,
                                ButtonSize::Sm,
                                move || {
                                    pending()
                                        || !detail.with(|detail| {
                                            detail.as_ref().is_some_and(|d| {
                                                thread_panel_action(d) == Some("merge")
                                            })
                                        })
                                },
                                move || {
                                    dialog.close();
                                    write(PullRequestAction::Merge);
                                },
                            )),
                    ))
            })
        }))
}

fn merge_method_name(method: PullRequestMergeMethod) -> &'static str {
    match method {
        PullRequestMergeMethod::Merge => "merge",
        PullRequestMergeMethod::Squash => "squash",
        PullRequestMergeMethod::Rebase => "rebase",
        PullRequestMergeMethod::FastForward => "fast-forward",
    }
}

pub(super) fn added_to_composer(toasts: ToastManager) {
    toasts.add(ToastOptions {
        title: "Added to the composer".into(),
        description: Some("The task is in the composer. Read it over, then send.".into()),
        variant: Variant::Success,
        ..Default::default()
    });
}

fn write_toast(toasts: ToastManager, title: &'static str, error: &ThreadPrWriteError) {
    toasts.add(ToastOptions {
        title: title.into(),
        description: Some(write_error_text(error)),
        variant: Variant::Error,
        ..Default::default()
    });
}

fn write_error_text(error: &ThreadPrWriteError) -> Text {
    match error {
        ThreadPrWriteError::SessionChanged => {
            "Connection or selection changed. Review and try again.".into()
        }
        ThreadPrWriteError::DeliveryUnknown => {
            "Connection lost. The change may not have applied.".into()
        }
        ThreadPrWriteError::CheckoutWithoutDraft => {
            "Checked out, but the thread stayed where it was".into()
        }
        ThreadPrWriteError::Failed(error) => Text::content(error.to_string()),
    }
}

fn failure_toast(title: Text, error: &ThreadPrWriteError, hint: &str) -> ToastOptions {
    let description = match error {
        ThreadPrWriteError::Failed(ClientError::Rejected { message, detail }) => Text::content(
            readable_failure(detail.as_deref().unwrap_or(message), &t(hint)),
        ),
        ThreadPrWriteError::Failed(error) => {
            Text::content(readable_failure(&error.to_string(), &t(hint)))
        }
        _ => write_error_text(error),
    };
    ToastOptions {
        title,
        description: Some(description),
        variant: Variant::Error,
        ..Default::default()
    }
}

fn off_head_toast(toasts: ToastManager, term: &'static str) {
    toasts.add(off_head_options(term));
}

fn off_head_options(term: &'static str) -> ToastOptions {
    ToastOptions {
        title: "Checked out, but not confirmed on the latest commit".into(),
        description: Some(Text::content(tr(
            "This checkout could not be confirmed at the {term}'s latest commit, so its code may differ. Local commits or uncommitted work keep a checkout where it is.",
            &[("term", Value::Text(t(term)))],
        ))),
        variant: Variant::Warning,
        ..Default::default()
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod thread_panel_parity {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use serde_json::json;

    pub(super) fn detail(case: usize) -> PullRequestDetail {
        let checks = match case {
            2 | 3 | 7 => json!([{"name":"Build","status":"failure","url":null,"description":null}]),
            4 => json!([{"name":"Build","status":"pending","url":null,"description":null}]),
            _ => json!([]),
        };
        serde_json::from_value(json!({
            "provider":"github", "projectId":"project", "projectTitle":"Widget",
            "workspaceRoot":"/workspace/widget", "repository":"org/widget", "number":17,
            "title":"Fix formatting", "body":"", "url":"https://github.com/org/widget/pull/17",
            "author":null, "state":"open", "isDraft":case == 0 || case == 7,
            "mergeability":if case == 1 {"conflicting"} else {"mergeable"},
            "additions":1, "deletions":0, "changedFiles":1, "headBranch":"feature",
            "baseBranch":"main", "createdAt":"2026-01-01T00:00:00Z",
            "updatedAt":"2026-01-02T00:00:00Z", "closedAt":null, "mergedAt":null,
            "reviewers":[], "labels":[], "checks":checks,
            "mergeCapabilities":{"merge":true,"squash":false,"rebase":false},
            "capabilities":{
                "actions":["ready","merge"],"mergeMethods":["merge"],"diff":true,
                "comment":false,"search":true,"deleteBranch":false,"stacks":false,
                "stackActions":false,"review":{"inlineComment":false,"reply":false,
                    "resolve":false,"verdicts":[]},
                "reviewers":{"request":false,"listCandidates":false}
            },
            "viewerPermissions":{"actions":["ready","merge"],"comment":false,
                "resolve":false,"verdicts":[],"requestReviewers":false,"stackRebase":false}
        }))
        .expect("PR detail")
    }

    #[derive(Clone, PartialEq, Props)]
    struct FixtureProps {
        case: usize,
    }

    #[component]
    fn Fixture(props: FixtureProps) -> impl IntoElement {
        crate::theme::install(&Default::default());
        let mut detail = detail(props.case);
        if props.case == 5 {
            detail.state = PullRequestState::Closed;
        }
        let pending = signal(false);
        row_controls(
            &detail,
            props.case == 2,
            move || pending.get(),
            true,
            PullRequestMergeMethod::Merge,
            move || {
                pending.set(true);
            },
        )
    }

    fn mount(case: usize) -> Headless {
        Headless::start(EngineConfig {
            viewport: size(px(650.0), px(400.0)),
            environment: nsh_core::platform::Environment {
                os: nsh_core::platform::Os::Linux,
                idiom: nsh_core::platform::Idiom::Desktop,
                ..Default::default()
            },
            ui_sets: crate::registries(),
            ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps { case }))
        })
        .expect("mount PR row")
    }

    #[test]
    fn draft_ready_and_conflict_actions_show_their_pending_labels() {
        for (case, label, pending) in [(0, "Ready", "Marking..."), (1, "Resolve", "Preparing...")] {
            let mut app = mount(case);
            app.wait_for(&format!("role:button[{label}]"))
                .expect("loaded action");
            app.press(&format!("role:button[{label}]"))
                .expect("activate row action");
            app.wait_for(&format!("text:{pending}"))
                .expect("pending label");
        }
    }

    #[test]
    fn failing_checks_expose_distinct_handoff_targets_and_pending_checks_hide_merge() {
        for (case, label) in [
            (2, "Fix the failing checks in this thread"),
            (3, "Fix the failing checks in a new thread"),
        ] {
            let mut app = mount(case);
            app.wait_for("text:1 of 1 failing").expect("check summary");
            assert!(
                app.screen()
                    .matches(&format!("role:button[{label}]"))
                    .unwrap()
            );
        }
        let mut app = mount(4);
        app.wait_for("text:1 of 1 running").expect("check summary");
        assert!(!app.screen().matches("role:button[Merge]").unwrap());
        assert!(!mount(5).screen().matches("role:button[Merge]").unwrap());
    }

    #[test]
    fn checks_are_hidden_for_a_draft_with_checks() {
        let mut app = mount(7);
        app.wait_for("role:button[Ready]")
            .expect("draft is mounted");
        assert!(!app.screen().matches("id:thread-details-pr-checks").unwrap());
    }

    #[derive(Clone)]
    pub(super) struct QueuedPress {
        pub(super) merge: bool,
        pub(super) callback: Rc<std::cell::OnceCell<Box<dyn Fn()>>>,
    }

    const ROW: usize = 0;
    const PICKER: usize = 1;
    const BRANCH_WITHOUT_CHECKOUT: usize = 2;
    const DETAILS: usize = 3;

    struct TestBranch(crate::screens::panel::branch::BranchSelectorState);

    impl crate::screens::panel::branch::BranchSelectorBackend for TestBranch {
        fn watch(
            &self,
        ) -> futures::stream::LocalBoxStream<
            'static,
            Rc<crate::screens::panel::branch::BranchSelectorState>,
        > {
            let state = Rc::new(self.0.clone());
            Box::pin(futures::stream::once(async { state }))
        }

        fn set_query(&self, _: String) {}

        fn refresh(
            &self,
        ) -> futures::future::LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
            Box::pin(async { Ok(()) })
        }

        fn load_next(
            &self,
        ) -> futures::future::LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
            panic!("unexpected pagination")
        }

        fn select_ref(
            &self,
            _: String,
        ) -> futures::future::LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
            panic!("unexpected ref selection")
        }

        fn create_ref(
            &self,
            _: String,
        ) -> futures::future::LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
            panic!("unexpected ref creation")
        }

        fn set_start_from_origin(
            &self,
            _: bool,
        ) -> futures::future::LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
            panic!("unexpected branch base change")
        }
    }

    #[derive(Clone, PartialEq, Props)]
    struct LiveProps {
        current_thread: bool,
        merge: bool,
        failure: bool,
        handoff: bool,
        duplicate: bool,
        switch_on_queued_press: bool,
        same_pr_on_beta: bool,
        placement: usize,
        refresh_on_f7: bool,
        probe_two_links: bool,
        probe_shell_sync: bool,
        squash: bool,
        checkout_rejection: bool,
        checkout_reason: bool,
        remount: bool,
        reduce_motion: bool,
    }

    fn mount_live(props: LiveProps) -> Headless {
        Headless::start(EngineConfig {
            viewport: size(px(820.0), px(720.0)),
            environment: nsh_core::platform::Environment {
                os: nsh_core::platform::Os::Linux,
                idiom: nsh_core::platform::Idiom::Desktop,
                reduce_motion: props.reduce_motion,
                ..Default::default()
            },
            ui_sets: crate::registries(),
            ..EngineConfig::new(Root::new::<LiveRow>(move || props.clone()))
        })
        .expect("mount live PR row")
    }

    #[component]
    fn LiveRow(props: LiveProps) -> impl IntoElement {
        use crate::runtime::{Rt, host::Choice};
        use crate::state::nav::Navigator;
        use futures::FutureExt;
        use t3_client::{
            ClientStore,
            composition::{ClientRuntime, Spawner},
            testing::{
                CallKind,
                environment::{FakeEnvironment, shell},
            },
            types::{EnvironmentId, ThreadId},
        };
        use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

        crate::theme::install(&Default::default());
        let owner = crate::runtime::tasks::TaskOwner::here();
        let spawn: Spawner = Rc::new(move |task| owner.spawn(task));
        let peer = FakeEnvironment::at_origin("local", "http://127.0.0.1:8776", spawn.clone());
        peer.set_permissions(&[
            "orchestration:read",
            "orchestration:operate",
            "source-control:write",
        ]);
        let mut snapshot = shell(&[("alpha", "Alpha"), ("beta", "Beta")]);
        snapshot["threads"][0]["pullRequests"] = json!([{
            "host":"github.com", "repository":"org/widget", "number":17,
            "url":"https://github.com/org/widget/pull/17", "source":"manual",
            "linkedAt":"2026-01-01T00:00:00Z", "snapshot":null, "stack":null
        }]);
        if props.probe_two_links {
            snapshot["threads"][0]["pullRequests"]
                .as_array_mut()
                .unwrap()
                .push(json!({
                    "host":"github.com", "repository":"org/widget", "number":18,
                    "url":"https://github.com/org/widget/pull/18", "source":"manual",
                    "linkedAt":"2025-12-01T00:00:00Z", "snapshot":null, "stack":null
                }));
        }
        if props.same_pr_on_beta {
            snapshot["threads"][1]["pullRequests"] = snapshot["threads"][0]["pullRequests"].clone();
        }
        peer.set_shell(snapshot);
        peer.edit_config(|config| {
            config["settings"]["defaultThreadEnvMode"] = json!("local");
            if props.squash {
                config["settings"]["pullRequestMergeMethod"] = json!("squash");
            }
            config["environment"]["capabilities"]["pullRequests"] = json!(true);
            config["environment"]["capabilities"]["pullRequestChecks"] = json!(true);
        });
        let key = ThreadKey {
            environment: EnvironmentId("local".into()),
            thread: ThreadId("alpha".into()),
        };
        let store = ClientStore::default();
        let client = ClientRuntime::new(
            peer.platform(),
            store.clone(),
            OrchestrationV2CreationSource::Web,
            spawn.clone(),
        );
        provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Demo));
        let nav = Navigator::new(Route::Thread(key.clone()));
        provide_context(nav);
        provide_context(PullRequestMount::new(client.clone()));
        let recorded_numbers = signal(String::new());
        let probe_peer = peer.clone();
        on_key("f12", move |_| {
            let numbers: Vec<_> = probe_peer
                .calls("pullRequests.runAction")
                .iter()
                .map(|call| call["number"].as_u64().unwrap())
                .collect();
            let details: Vec<_> = probe_peer
                .calls("pullRequests.detail")
                .iter()
                .map(|call| call["number"].as_u64().unwrap())
                .collect();
            let report = if props.handoff {
                format!(
                    "Checkout requests: {}, detail requests: {details:?}",
                    probe_peer.calls("git.preparePullRequestThread").len()
                )
            } else {
                format!("Ready requests: {numbers:?}, detail requests: {details:?}")
            };
            recorded_numbers.set(report);
        });
        if props.probe_shell_sync {
            let store = client.store().clone();
            let environment = key.environment.clone();
            on_key("f3", move |_| {
                let session = store.snapshot().environments[&environment].session;
                let action = store.update_shell(&environment, session, |shell| {
                    let current = shell.snapshot.as_ref().expect("shell");
                    let mut value = serde_json::to_value(&**current).unwrap();
                    value["threads"][0]["pullRequests"][0]["snapshot"] = json!({
                        "state":"open","title":"Fix formatting","headBranch":"feature",
                        "baseBranch":"main","isDraft":true,
                        "updatedAt":"2026-01-02T00:00:00.000Z","syncedAt":"2026-01-02T00:00:00.000Z"
                    });
                    shell.snapshot = Some(Rc::new(serde_json::from_value(value).unwrap()));
                    true
                });
                assert_eq!(action, t3_client::types::SyncAction::Applied);
            });
        }
        if props.refresh_on_f7 {
            let store = client.store().clone();
            let environment = key.environment.clone();
            on_key("f7", move |_| {
                let state = store.snapshot().environments[&environment].clone();
                let mut config = (**state.config.as_ref().expect("mounted config")).clone();
                config.environment.capabilities.pull_request_checks = Some(false);
                assert!(store.set_config(&environment, state.session, config));
            });
        }
        let queued_press_delivered = signal(false);
        let other_thread = ThreadKey {
            environment: key.environment.clone(),
            thread: ThreadId("beta".into()),
        };
        if props.duplicate || props.switch_on_queued_press {
            let callback = Rc::<std::cell::OnceCell<Box<dyn Fn()>>>::default();
            provide_context(QueuedPress {
                merge: props.merge,
                callback: callback.clone(),
            });
            let other_thread = other_thread.clone();
            on_key("f10", move |_| {
                let press = callback.get().expect("row callback is mounted");
                if props.switch_on_queued_press && !props.handoff {
                    nav.open(Route::Thread(other_thread.clone()));
                }
                press();
                if props.switch_on_queued_press && props.handoff {
                    nav.open(Route::Thread(other_thread.clone()));
                }
                queued_press_delivered.set(true);
            });
        }
        let mut pr = detail(if props.current_thread || props.handoff {
            2
        } else if props.merge {
            6
        } else {
            0
        });
        if props.squash {
            pr.merge_capabilities.squash = true;
            pr.capabilities
                .merge_methods
                .push(PullRequestMergeMethod::Squash);
        }
        if props.handoff && props.failure {
            pr.provider.0 = "gitlab".into();
        }
        let mut ready = pr.clone();
        ready.is_draft = false;
        for method in [
            "pullRequests.detail",
            "pullRequests.checks",
            "pullRequests.runAction",
            "git.preparePullRequestThread",
        ] {
            peer.register(method, CallKind::Unary);
        }
        peer.reply(
            "pullRequests.detail",
            Ok(serde_json::to_value(&pr).unwrap()),
        );
        let tag = if props.handoff {
            "git.preparePullRequestThread"
        } else {
            "pullRequests.runAction"
        };
        if props.remount || props.same_pr_on_beta {
            peer.reply(
                "pullRequests.detail",
                Ok(serde_json::to_value(&pr).unwrap()),
            );
        }
        if props.refresh_on_f7 {
            ready.state = PullRequestState::Closed;
            ready.title.0 = "Closed while waiting".into();
        }
        if !props.probe_two_links
            && !props.probe_shell_sync
            && (props.placement == PICKER
                || (!props.current_thread && !props.handoff && !props.failure))
        {
            peer.reply(
                "pullRequests.detail",
                Ok(serde_json::to_value(&ready).unwrap()),
            );
        }
        if props.probe_two_links {
            let mut extra = pr.clone();
            extra.number = 18;
            extra.title.0 = "Second change".into();
            peer.reply(
                "pullRequests.detail",
                Ok(serde_json::to_value(&extra).unwrap()),
            );
        }
        if props.probe_two_links || props.probe_shell_sync || props.merge && props.failure {
            for _ in 0..4 {
                peer.reply(
                    "pullRequests.detail",
                    Ok(serde_json::to_value(&pr).unwrap()),
                );
            }
        }
        let deferred = (!props.current_thread).then(|| peer.defer_reply(tag));
        if props.duplicate {
            peer.reply(tag, Ok(serde_json::Value::Null));
        }
        let verify = peer.clone();
        let settle = stored(deferred);
        let action_reply = if props.checkout_rejection {
            let mut error = json!({
                "_tag":"GitCommandError", "operation":"checkout", "command":"git checkout",
                "cwd":"/workspace/widget", "detail":"unknown error",
            });
            if props.checkout_reason {
                error["detail"] = json!("Branch is already checked out");
                error["reason"] = json!("branch_checked_out_in_worktree");
            }
            Err(error)
        } else if props.failure {
            Err(json!({
                "_tag":"PullRequestOperationError", "operation":"update", "detail":"unknown error"
            }))
        } else if props.handoff {
            Ok(json!({
                "pullRequest": {"number":17,"title":"Fix formatting","url":"https://github.com/org/widget/pull/17",
                    "baseBranch":"main","headBranch":"feature","state":"open"},
                "branch":"feature","worktreePath":"/workspace/fake-worktree"
            }))
        } else {
            Ok(serde_json::Value::Null)
        };
        on_key("f8", move |_| {
            assert_eq!(verify.calls(tag).len(), 1);
            settle.with(|deferred| {
                let request = deferred.take().expect("pending row write");
                if !props.handoff || !props.failure {
                    assert!(request.send(action_reply.clone()).is_ok());
                }
            });
        });
        for _ in 0..2 {
            peer.reply("pullRequests.checks", Ok(serde_json::Value::Null));
        }
        let target = PanelPullRequest {
            reference: serde_json::from_value(json!({"projectId":"project","host":"github.com","repository":"org/widget","number":17})).unwrap(),
            url: pr.url.0.clone(),
            snapshot: None,
        };
        let connected = signal(false);
        let show_row = signal(true);
        on_key("f6", move |_| show_row.set(false));
        on_key("f4", move |_| show_row.set(true));
        let selected_thread = signal(key.clone());
        on_key("f2", move |_| {
            nav.open(Route::Thread(other_thread.clone()));
            if props.same_pr_on_beta {
                selected_thread.set(other_thread.clone());
            } else {
                show_row.set(false);
            }
        });
        let inspect = signal(false);
        let read_draft = client.composer_drafts();
        let verify_key = key.clone();
        let sibling_key = ThreadKey {
            environment: key.environment.clone(),
            thread: ThreadId("beta".into()),
        };
        let seed_sibling = sibling_key.clone();
        let started = client.clone();
        let setup_key = key.clone();
        let recorded_calls = peer.clone();
        spawn(
            async move {
                started.pair(peer.pairing()).await.expect("pair");
                let drafts = started.composer_drafts();
                drafts.load().await.expect("load drafts");
                drafts
                    .set_prompt(&setup_key, "Keep my note".into(), 12)
                    .expect("seed draft");
                drafts
                    .set_prompt(&seed_sibling, "Keep sibling draft".into(), 18)
                    .expect("seed sibling draft");
                connected.set(true);
            }
            .boxed_local(),
        );
        on_key("f9", move |_| {
            if props.current_thread {
                let draft = read_draft.view(&verify_key);
                assert!(draft.prompt.starts_with("Keep my note"));
                assert!(draft.prompt.contains("Failing checks:"));
                assert!(draft.prompt.contains("Build"));
                assert_eq!(
                    read_draft.view(&sibling_key).prompt.as_ref(),
                    "Keep sibling draft"
                );
                assert!(recorded_calls.calls("pullRequests.runAction").is_empty());
                assert!(
                    recorded_calls
                        .calls("git.preparePullRequestThread")
                        .is_empty()
                );
            } else {
                let calls = recorded_calls.calls("pullRequests.runAction");
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["number"], 17);
                assert_eq!(
                    calls[0]["action"],
                    if props.merge { "merge" } else { "ready" }
                );
            }
            inspect.set(true);
        });
        let target = signal(target).read_only();
        let key = stored(key);
        let client = stored(client);
        crate::ui::toast::toast_provider(
            view()
                .child(when(
                    move || connected.get() && show_row.get(),
                    move || match props.placement {
                        ROW if props.same_pr_on_beta => dynamic(move || {
                            let key = selected_thread.get();
                            untracked(|| {
                                render_rows(client.get(), key.clone(), targets(key), false, false)
                            })
                        })
                        .into_element(),
                        ROW => row(client.get(), key.get(), target, props.current_thread)
                            .into_element(),
                        PICKER | BRANCH_WITHOUT_CHECKOUT => {
                            use crate::screens::panel::branch::{
                                BranchSelectorState, branch_toolbar_branch_selector,
                            };
                            let key = key.get();
                            let has_checkout = props.placement == PICKER;
                            branch_toolbar_branch_selector(Rc::new(TestBranch(
                                BranchSelectorState {
                                    project: Some(ProjectKey {
                                        environment: key.environment.clone(),
                                        project: serde_json::from_value(json!("project")).unwrap(),
                                    }),
                                    key: Some(key),
                                    branch: Some("main".into()),
                                    checkout_root: Some("/workspace/widget".into()),
                                    offers_git: has_checkout,
                                    is_repo: Some(has_checkout),
                                    can_change: true,
                                    ..Default::default()
                                },
                            )))
                            .into_element()
                        }
                        DETAILS => crate::screens::panel::details::thread_details_panel(
                            key.get(),
                            600.0.into(),
                            Default::default(),
                        )
                        .into_element(),
                        _ => unreachable!("fixture placement"),
                    },
                ))
                .child(text(move || recorded_numbers.get()))
                .child(text(move || match nav.top() {
                    Route::Thread(key) if key.thread.0 == "beta" => t("Viewing Beta"),
                    Route::Draft(_) => t("Viewing draft"),
                    _ => t("Viewing Alpha"),
                }))
                .child(when(
                    move || queued_press_delivered.get(),
                    || text(t("Queued press delivered")),
                ))
                .child(when(
                    move || inspect.get(),
                    || text(t("PR action verified")),
                )),
            crate::ui::toast::Position::TopRight,
        )
    }

    #[test]
    fn probe_merge_tooltip_matches_ts() {
        let mut app = mount(6);
        app.wait_for("role:button[Merge]").expect("merge action");
        app.hover("role:button[Merge]").expect("hover merge");
        app.wait_for("text:Merge this pull request (merge)")
            .expect("merge tooltip");
    }

    #[test]
    fn probe_ready_success_toast_matches_ts() {
        let mut app = mount_live(LiveProps::default());
        app.wait_for("role:button[Ready]").expect("load action");
        app.press("role:button[Ready]").expect("activate");
        app.press_key("f8").expect("settle Ready");
        app.wait_for("role:button[Merge]")
            .expect("refreshed after Ready");
        app.wait_for("text:Marked ready for review")
            .expect("ready feedback");
    }
    #[test]
    fn real_row_ready_updates_and_fix_appends_to_the_existing_composer() {
        for current_thread in [false, true] {
            let mut app = mount_live(LiveProps {
                current_thread,
                ..Default::default()
            });
            let label = if current_thread {
                "role:button[Fix the failing checks in this thread]"
            } else {
                "role:button[Ready]"
            };
            app.wait_for(label).expect("load action");
            app.press(label).expect("activate action");
            if current_thread {
                app.wait_for("text:Added to the composer")
                    .expect("composer updated");
            } else {
                app.press_key("f8").expect("settle Ready");
                app.wait_for("role:button[Merge]")
                    .expect("refreshed after Ready");
            }
            app.press_key("F9").expect("verify fake requests");
            app.wait_for("text:PR action verified")
                .expect("verified action and draft");
        }
    }

    fn confirm_merge(app: &mut Headless) {
        app.wait_for("role:button[Merge]").expect("row merge");
        app.press("role:button[Merge]").expect("open confirmation");
        app.wait_for("text:Merge pull request?")
            .expect("confirm merge dialog");
        app.press_key("Enter").expect("confirm merge");
        app.wait_for("text:Merging...").expect("pending merge");
    }

    #[test]
    fn merge_toast_and_inline_actions_match_ts() {
        let mut app = mount_live(LiveProps {
            merge: true,
            ..Default::default()
        });
        confirm_merge(&mut app);
        assert!(
            !app.screen()
                .enabled("id:thread-details-pr-controls >> role:button[Merge]")
                .unwrap()
        );
        app.press_key("f8").expect("finish merge");
        app.wait_for("text:Merge requested").expect("success toast");
    }

    #[test]
    fn ready_and_merge_rejections_show_the_ts_action_title_and_hint() {
        for (merge, title, hint) in [
            (
                false,
                "Could not mark this ready for review",
                "The host refused it. Check that you have write access to this repository.",
            ),
            (
                true,
                "Could not merge this pull request",
                "The host refused the merge. Check that you have write access, that the checks it requires have passed, and that the branch is not conflicting.",
            ),
        ] {
            let mut app = mount_live(LiveProps {
                failure: true,
                merge,
                ..Default::default()
            });
            if merge {
                confirm_merge(&mut app);
            } else {
                app.wait_for("role:button[Ready]").expect("row ready");
                app.press("role:button[Ready]").expect("mark ready");
                app.wait_for("text:Marking...").expect("pending ready");
                assert!(!app.screen().enabled("role:button[Ready]").unwrap());
            }
            app.press_key("f8").expect("settle refusal");
            app.wait_for(&format!("text:{title}"))
                .expect("action failure title");
            app.wait_for(&format!("text:{hint}")).expect("host hint");
        }
    }

    #[test]
    fn new_thread_handoff_replaces_preparing_toast_with_checkout_result() {
        for (failure, term, outcome) in [
            (false, "pull request", "Checkout ready"),
            (
                true,
                "merge request",
                "Could not prepare the merge request checkout",
            ),
        ] {
            let mut app = mount_live(LiveProps {
                handoff: true,
                failure,
                ..Default::default()
            });
            let fix = "role:button[Fix the failing checks in a new thread]";
            app.wait_for(fix).expect("new-thread fix");
            app.press(fix).expect("start handoff");
            app.wait_for(&format!("text:Preparing the {term} checkout..."))
                .expect("loading toast");
            app.press_key("f8").expect("settle checkout");
            app.wait_for(&format!("text:{outcome}"))
                .expect("checkout outcome");
            assert!(
                !app.screen()
                    .shows(&format!("Preparing the {term} checkout..."))
            );
            if failure {
                assert!(
                    app.screen()
                        .shows("Connection lost. The change may not have applied.")
                );
            }
        }
    }

    #[test]
    fn ready_and_merge_ignore_a_second_queued_press_after_dispatch() {
        for merge in [false, true] {
            let mut app = mount_live(LiveProps {
                merge,
                duplicate: true,
                ..Default::default()
            });
            if merge {
                confirm_merge(&mut app);
            } else {
                app.wait_for("role:button[Ready]").expect("row ready");
                app.press("role:button[Ready]").expect("first press");
                app.wait_for("text:Marking...").expect("pending ready");
            }
            app.press_key("f10")
                .expect("deliver queued press to handler");
            app.wait_for("text:Queued press delivered")
                .expect("row handler invoked");
            app.press_key("f8")
                .expect("assert exactly one recorded call and complete it");
            app.wait_for(if merge {
                "text:Merge requested"
            } else {
                "text:Marked ready for review"
            })
            .expect("one success");
            app.press_key("f9")
                .expect("verify call count after the reply");
            app.wait_for("text:PR action verified")
                .expect("one RPC total");
        }
    }

    #[test]
    fn branch_picker_offers_checkout_and_opens_the_dialog() {
        let mut app = mount_live(LiveProps {
            placement: PICKER,
            current_thread: true,
            ..Default::default()
        });
        app.wait_for("role:combobox[Branch: main]")
            .expect("branch picker");
        app.press("role:combobox[Branch: main]")
            .expect("open picker");
        app.wait_for("id:branch-search").expect("branch search");
        app.type_text("id:branch-search", "https://github.com/org/widget/pull/17")
            .expect("enter PR URL");
        app.wait_for("role:option[Checkout pull request]")
            .expect("checkout option");
        app.press("role:option[Checkout pull request]")
            .expect("choose checkout");
        app.wait_for("id:checkout-pull-request-reference")
            .expect("open checkout dialog");
        app.wait_for("text:#17 · feature to main")
            .expect("resolved pull request");
    }

    #[test]
    fn branch_picker_maps_checkout_availability_to_the_correct_handoff() {
        for (placement, scope) in [
            (PICKER, "a new thread"),
            (BRANCH_WITHOUT_CHECKOUT, "this thread"),
        ] {
            let mut app = mount_live(LiveProps {
                placement,
                current_thread: true,
                ..Default::default()
            });
            let selector = format!("role:button[Fix the failing checks in {scope}]");
            app.wait_for(&selector).expect("handoff at branch mount");
            if placement == BRANCH_WITHOUT_CHECKOUT {
                app.press(&selector).expect("append checks");
                app.wait_for("text:Added to the composer")
                    .expect("composer toast");
                app.press_key("f9")
                    .expect("verify current and sibling drafts");
                app.wait_for("text:PR action verified")
                    .expect("only current draft changed");
            }
        }
    }

    #[test]
    fn thread_details_mounts_linked_prs_without_a_branch_slot() {
        let mut app = mount_live(LiveProps {
            placement: DETAILS,
            current_thread: true,
            ..Default::default()
        });
        app.wait_for("id:thread-details-pr-row")
            .expect("linked PR row");
        app.wait_for("role:button[Fix the failing checks in this thread]")
            .expect("fallback row action");
    }

    #[test]
    fn merge_confirmation_disables_submit_after_the_row_closes() {
        let mut app = mount_live(LiveProps {
            merge: true,
            refresh_on_f7: true,
            ..Default::default()
        });
        app.wait_for("role:button[Merge]").expect("open row");
        app.press("role:button[Merge]").expect("open confirmation");
        app.wait_for("text:Merge pull request?")
            .expect("still awaiting confirmation");
        app.press_key("f7").expect("refresh row");
        app.wait_for("text:#17: Closed while waiting")
            .expect("closed row");
        assert!(
            !app.screen()
                .enabled("role:button[Merge]")
                .expect("confirmation button remains")
        );
    }

    fn probe_pending_ready(app: &mut Headless) {
        app.wait_for("role:button[Ready]").expect("ready");
        app.press("role:button[Ready]").expect("press ready");
        app.wait_for("text:Marking...").expect("pending");
    }

    fn probe_expand(app: &mut Headless) {
        app.wait_for("role:button[Show 1 more]").expect("expander");
        app.press("role:button[Show 1 more]").expect("expand");
        app.wait_for("role:button[Show less]").expect("expanded");
    }

    #[test]
    fn probe_r2_expanding_rows_keeps_a_pending_ready_single_flight() {
        let mut app = mount_live(LiveProps {
            placement: DETAILS,
            probe_two_links: true,
            ..Default::default()
        });
        probe_pending_ready(&mut app);
        probe_expand(&mut app);
        let first_ready = "role:button[Ready] >> nth=0";
        app.wait_for(first_ready).expect("first Ready");
        if app.screen().enabled(first_ready).unwrap() {
            app.press(first_ready).expect("press Ready again");
        }
        app.press_key("f12").expect("record calls");
        app.wait_for("text:Ready requests: [17], detail requests: [17, 18]")
            .expect("Ready stays single flight and expansion loads only the new row");
        assert!(app.screen().shows("Marking..."));
        let second_ready = "role:button[Ready] >> nth=1";
        app.wait_for(second_ready)
            .expect("the other PR has its own action");
        assert!(app.screen().enabled(second_ready).unwrap());
    }

    #[test]
    fn probe_r2_expanding_rows_keeps_the_pending_ready_outcome() {
        let mut app = mount_live(LiveProps {
            placement: DETAILS,
            probe_two_links: true,
            ..Default::default()
        });
        probe_pending_ready(&mut app);
        probe_expand(&mut app);
        app.press_key("f8")
            .expect("server replies to the Ready it received");
        let toast = app.wait_for("text:Marked ready for review");

        toast.expect("the outcome of the sent Ready is reported");
    }

    #[test]
    fn probe_r2_a_snapshot_sync_keeps_the_pending_ready_outcome() {
        let mut app = mount_live(LiveProps {
            placement: DETAILS,
            probe_shell_sync: true,
            ..Default::default()
        });
        probe_pending_ready(&mut app);
        app.press_key("f3").expect("server syncs the link snapshot");
        assert!(
            app.screen().shows("Marking..."),
            "snapshot sync keeps the pending label"
        );
        app.press_key("f8")
            .expect("server replies to the Ready it received");
        let toast = app.wait_for("text:Marked ready for review");

        toast.expect("the outcome of the sent Ready is reported");
    }

    #[test]
    fn probe_r2_leaving_the_row_keeps_the_checkout_outcome() {
        for failure in [true, false] {
            let mut app = mount_live(LiveProps {
                handoff: true,
                failure,
                ..Default::default()
            });
            let fix = "role:button[Fix the failing checks in a new thread]";
            app.wait_for(fix).expect("new-thread fix");
            app.press(fix).expect("start checkout");
            let term = if failure {
                "merge request"
            } else {
                "pull request"
            };
            app.wait_for(&format!("text:Preparing the {term} checkout..."))
                .expect("loading toast");
            app.press_key("f6").expect("leave the row");
            app.wait_for_gone("id:thread-details-pr-row", nsh_testing::WAIT)
                .expect("row unmounted");
            app.press_key("f8")
                .expect("server settles the checkout it received");
            let outcome = if failure {
                "text:Connection lost. The change may not have applied."
            } else {
                "text:Checkout ready"
            };
            let shown = app.wait_for(outcome);

            shown.expect("TS keeps reporting the checkout after the row unmounts");
        }
    }
    #[test]
    fn merge_tooltip_uses_the_configured_squash_method() {
        let mut app = mount_live(LiveProps {
            merge: true,
            squash: true,
            ..Default::default()
        });
        app.wait_for("role:button[Merge]").expect("merge action");
        app.hover("role:button[Merge]").expect("hover Merge");
        app.wait_for("text:Merge this pull request (squash)")
            .expect("configured method");
    }

    fn start_handoff(app: &mut Headless) {
        let fix = "role:button[Fix the failing checks in a new thread]";
        app.wait_for(fix).expect("new-thread fix");
        app.press(fix).expect("start checkout");
        app.wait_for("text:Preparing the pull request checkout...")
            .expect("loading toast");
    }

    #[test]
    fn checkout_ignores_a_second_queued_press_after_dispatch() {
        let mut app = mount_live(LiveProps {
            handoff: true,
            duplicate: true,
            ..Default::default()
        });
        start_handoff(&mut app);
        app.press_key("f10").expect("deliver queued press");
        app.wait_for("text:Queued press delivered")
            .expect("handler was invoked");
        app.press_key("f12").expect("record checkout calls");
        app.wait_for("text:Checkout requests: 1, detail requests: [17]")
            .expect("only the first press prepares a worktree");
    }

    #[test]
    fn checkout_releases_the_pr_after_a_failed_preparation() {
        let mut app = mount_live(LiveProps {
            handoff: true,
            checkout_rejection: true,
            ..Default::default()
        });
        start_handoff(&mut app);
        app.press_key("f8").expect("reject checkout");
        app.wait_for("text:Could not prepare the pull request checkout")
            .expect("failure feedback");
        assert!(
            app.screen()
                .enabled("role:button[Fix the failing checks in a new thread]")
                .unwrap()
        );
    }

    #[test]
    fn checkout_rechecks_selection_before_preparing_the_worktree() {
        let mut app = mount_live(LiveProps {
            handoff: true,
            switch_on_queued_press: true,
            ..Default::default()
        });
        app.wait_for("role:button[Fix the failing checks in a new thread]")
            .expect("new-thread fix");
        app.press_key("f10")
            .expect("start checkout and switch before its future runs");
        app.wait_for("text:Connection or selection changed. Review and try again.")
            .expect("the row actually passed a selection check");
        app.press_key("f12").expect("record checkout calls");
        app.wait_for("text:Checkout requests: 0, detail requests: [17]")
            .expect("no worktree request");
    }

    #[test]
    fn checkout_pending_state_is_shared_by_threads_linking_the_same_pr() {
        let mut app = mount_live(LiveProps {
            handoff: true,
            same_pr_on_beta: true,
            ..Default::default()
        });
        let fix = "role:button[Fix the failing checks in a new thread]";
        start_handoff(&mut app);
        app.press_key("f2")
            .expect("switch to Beta before checkout settles");
        app.wait_for("text:Viewing Beta").expect("Beta is selected");
        app.wait_for("id:thread-details-pr-row")
            .expect("Beta links the same PR");
        app.wait_for(fix).expect("Beta's Fix action");
        assert!(!app.screen().enabled(fix).unwrap());
        app.press_key("f12").expect("record Beta's detail request");
        app.wait_for("text:Checkout requests: 1, detail requests: [17, 17]")
            .expect("Beta mounted its own row and did not send a write");
        app.press_key("f8").expect("finish Alpha's checkout");
        app.wait_for("text:Checkout ready")
            .expect("the checkout still finishes");
        assert!(app.screen().enabled(fix).unwrap());
    }

    #[test]
    fn queued_ready_and_merge_refuse_a_thread_replaced_before_dispatch() {
        for merge in [false, true] {
            let mut app = mount_live(LiveProps {
                merge,
                switch_on_queued_press: true,
                ..Default::default()
            });
            let action = if merge { "Merge" } else { "Ready" };
            app.wait_for(&format!("role:button[{action}]"))
                .expect("PR action is mounted");
            // Deliver the button handler from the previous frame before NSH unmounts the row.
            app.press_key("f10")
                .expect("switch routes and deliver the queued action");
            app.wait_for("text:Queued press delivered")
                .expect("old row handler was invoked");
            app.press_key("f12").expect("record PR calls");
            app.wait_for("text:Ready requests: [], detail requests: [17]")
                .expect("the stale action did not dispatch");
        }
    }

    #[test]
    fn checkout_outcome_toast_survives_unmount_after_settlement() {
        let mut app = mount_live(LiveProps {
            handoff: true,
            reduce_motion: true,
            ..Default::default()
        });
        start_handoff(&mut app);
        app.press_key("f8").expect("finish checkout");
        app.wait_for("text:Checkout ready")
            .expect("completed checkout");
        app.press_key("f6").expect("unmount completed row");
        app.wait_for_gone("id:thread-details-pr-row", nsh_testing::WAIT)
            .expect("row unmounted");
        assert!(app.settle());
        assert!(app.screen().shows("Checkout ready"));
    }

    #[test]
    fn finishing_checkout_after_switching_threads_keeps_the_selected_thread() {
        let mut app = mount_live(LiveProps {
            handoff: true,
            ..Default::default()
        });
        start_handoff(&mut app);
        app.press_key("f2").expect("switch to Beta");
        app.wait_for_gone("id:thread-details-pr-row", nsh_testing::WAIT)
            .expect("row unmounted");
        app.press_key("f8").expect("finish checkout");
        app.wait_for("text:Checkout ready")
            .expect("checkout still reported");
        assert!(app.screen().shows("Viewing Beta"));
    }

    #[test]
    fn checkout_rejection_with_no_readable_detail_shows_the_ts_hint() {
        let mut app = mount_live(LiveProps {
            handoff: true,
            checkout_rejection: true,
            ..Default::default()
        });
        start_handoff(&mut app);
        app.press_key("f8").expect("host refuses the checkout");
        app.wait_for("text:Could not prepare the pull request checkout")
            .expect("checkout failed");
        app.wait_for("text:Check that the branch still exists and is not checked out elsewhere, then try again.").expect("TS hint");
    }

    #[test]
    fn ready_and_merge_stay_busy_when_the_panel_returns_before_the_reply() {
        for merge in [false, true] {
            let mut app = mount_live(LiveProps {
                merge,
                failure: merge,
                remount: true,
                ..Default::default()
            });
            let (button, pending, outcome) = if merge {
                confirm_merge(&mut app);
                (
                    "role:button[Merge]",
                    "text:Merging...",
                    "text:Could not merge this pull request",
                )
            } else {
                probe_pending_ready(&mut app);
                (
                    "role:button[Ready]",
                    "text:Marking...",
                    "text:Marked ready for review",
                )
            };
            app.press_key("f6").expect("leave the panel");
            app.wait_for_gone("id:thread-details-pr-row", nsh_testing::WAIT)
                .expect("row unmounted");
            app.press_key("f4").expect("return to the panel");
            app.wait_for(pending)
                .expect("the new row shares the pending write");
            assert!(!app.screen().enabled(button).unwrap());
            app.press_key("f8").expect("settle the original call");
            app.wait_for(outcome).expect("outcome still reported");
            let merge = "role:button[Merge]";
            app.wait_for(merge)
                .expect("actions are available after settlement");
            assert!(app.screen().enabled(merge).unwrap());
        }
    }

    #[test]
    fn checkout_rejection_keeps_the_git_reason_suffix() {
        let mut app = mount_live(LiveProps {
            handoff: true,
            checkout_rejection: true,
            checkout_reason: true,
            ..Default::default()
        });
        start_handoff(&mut app);
        app.press_key("f8").expect("host refuses the checkout");
        app.wait_for("text:Branch is already checked out (branch_checked_out_in_worktree)")
            .expect("the TS detail includes the typed git reason");
    }

    #[test]
    fn snapshot_sync_keeps_the_open_merge_confirmation() {
        let mut app = mount_live(LiveProps {
            placement: DETAILS,
            merge: true,
            probe_shell_sync: true,
            ..Default::default()
        });
        let merge = "role:button[Merge]";
        app.wait_for(merge).expect("merge action");
        app.press(merge).expect("open Merge confirmation");
        app.wait_for("text:Merge pull request?")
            .expect("confirmation");
        app.press_key("f3").expect("server syncs the link snapshot");
        assert!(app.screen().shows("Merge pull request?"));
        app.press_key("Enter").expect("confirm the same action");
        app.wait_for("text:Merging...").expect("pending merge");
        app.press_key("f8").expect("finish Merge");
        app.wait_for("text:Merge requested").expect("merge outcome");
    }
}
