//! Pull request rows in the thread's Version Control section.

#[path = "checkout.rs"]
mod checkout;
pub(in crate::screens::panel) use checkout::checkout_dialog_for;

use std::rc::Rc;

use nsh_core::prelude::*;
use t3_client::{
    composition::ClientRuntime,
    platform::Platform,
    types::ThreadKey,
    workspace::{
        ProjectKey,
        pr_views::detail::{
            allowed_merge_methods, describe_checks, resolve_merge_method, terminology,
            thread_panel::{
                CheckoutRequest, PanelPullRequest, ThreadPrWriteError, apply_check_result,
                insert_handoff, row_handoff, should_open_pull_request_in_app, thread_rows,
            },
            thread_panel_action,
        },
    },
};
use t3_contracts::{
    git::GitPreparePullRequestThreadMode,
    pull_request::{
        PullRequestAction, PullRequestDetail, PullRequestMergeMethod, PullRequestMergeability,
        PullRequestState,
    },
};

use crate::{
    i18n::{Text, Value, t, tr},
    runtime::{
        rt,
        services::links::{in_app_link, link_opener_here, prefers_system_browser},
        tasks::{TaskOwner, watch},
    },
    screens::panel::{Action, Surface, SurfaceContent, workspace_panel_host},
    state::nav::{Route, navigator},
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
    pending: Signal<bool>,
    writable: bool,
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
        Some("merge") => ("Merge", "Merge", false, true),
        _ => ("", "", false, false),
    };
    let term = terminology(&detail.provider.0).0;
    let hint = if action == Some("ready") {
        tr(
            "Mark this {term} as ready for review",
            &[("term", Value::Text(t(term)))],
        )
    } else {
        t(hint)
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
                    t(if pending.get() {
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
                    move || pending.get() || (needs_write && !writable),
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
    let Some(client) = rt().backend().client() else {
        return view().into_element();
    };
    let expanded = signal(false);
    let thread = stored(thread);
    let client = stored(client);
    dynamic(move || {
        let targets = targets.get();
        let count = targets.len().saturating_sub(1);
        let more = expanded.get();
        untracked(|| {
            view()
                .app_class(tw("flex flex-col"))
                .child(
                    targets
                        .into_iter()
                        .take(if more { count + 1 } else { 1 })
                        .map(|target| {
                            row(client.get(), thread.get(), target, in_thread).into_element()
                        })
                        .collect::<Vec<_>>(),
                )
                .child((count > 0).then(|| {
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
                }))
                .into_element()
        })
    })
    .into_element()
}

fn row<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    thread: ThreadKey,
    target: PanelPullRequest,
    in_thread: bool,
) -> impl IntoElement {
    let host = workspace_panel_host();
    let nav = navigator();
    let owner = TaskOwner::here();
    let toasts = stored(toast_manager());
    let config = rt().store.environment_config(thread.environment.clone());
    let detail = signal(None::<Rc<PullRequestDetail>>);
    let remembered = signal(PullRequestMergeMethod::Merge);
    let refresh = signal(0_u64);
    let pending = signal(false);
    let confirming = signal(false);
    let target = stored(target);
    let thread = stored(thread);
    let client = stored(client);
    effect(move || {
        refresh.get();
        let Some((true, checks)) = config.with(|config| {
            config.as_ref().map(|config| {
                let capabilities = &config.environment.capabilities;
                (
                    capabilities.pull_requests == Some(true),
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
    let selected = move || {
        nav.stack.try_get().is_some_and(|stack| {
            stack
                .iter()
                .rev()
                .any(|route| matches!(route, Route::Thread(key) if *key == thread.get()))
        })
    };
    let write = move |action: PullRequestAction| {
        if pending.get_untracked() || !selected() {
            return;
        }
        let thread = thread.get();
        let reference = target.with(|target| target.reference.clone());
        let merge_method = (action == PullRequestAction::Merge)
            .then(|| method.get_untracked())
            .flatten();
        let write = client.with(|client| {
            client.thread_pr_action(&thread.environment, reference, action, merge_method)
        });
        pending.set(true);
        owner.spawn(async move {
            let result = write.await;
            pending.set(false);
            match result {
                Ok(summary) => {
                    if let Some(summary) = summary {
                        detail.update(|current| {
                            if let Some(current) = current {
                                let current = Rc::make_mut(current);
                                current.state = summary.state;
                                if let Some(is_draft) = summary.is_draft.flatten() {
                                    current.is_draft = is_draft;
                                }
                            }
                        });
                    }
                    refresh.update(|value| *value += 1);
                }
                Err(error) => {
                    write_toast(toasts.get(), "Could not update the pull request", &error)
                }
            }
        });
    };
    let handoff = move |conflicts: bool| {
        if pending.get_untracked() || !selected() {
            return;
        }
        let Some(detail) = detail.get_untracked() else {
            return;
        };
        let client = client.get();
        let thread = thread.get();
        let task = row_handoff(&detail, conflicts, in_thread);
        if in_thread {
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
            selected,
        );
        pending.set(true);
        let term = terminology(&detail.provider.0).0;
        owner.spawn(async move {
            let result = checkout.await;
            pending.set(false);
            match result {
                Ok(prepared) => {
                    if selected() {
                        nav.open(Route::Draft(prepared.draft_id));
                    }
                    if prepared.checkout.is_on_pull_request_head {
                        added_to_composer(toasts.get());
                    } else {
                        off_head_toast(toasts.get(), term);
                    }
                }
                Err(error) => write_toast(
                    toasts.get(),
                    "Could not prepare the pull request checkout",
                    &error,
                ),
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
            Some("merge") if !pending.get_untracked() => confirming.set(true),
            _ => {}
        }
    };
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
                                config.environment.capabilities.pull_requests == Some(true)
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
                &detail, in_thread, pending, can_write, activate,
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
                                    pending.get()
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

fn off_head_toast(toasts: ToastManager, term: &'static str) {
    toasts.add(ToastOptions {
        title: "Checked out, but not confirmed on the latest commit".into(),
        description: Some(Text::content(tr(
            "This checkout could not be confirmed at the {term}'s latest commit, so its code may differ. Local commits or uncommitted work keep a checkout where it is.",
            &[("term", Value::Text(t(term)))],
        ))),
        variant: Variant::Warning, ..Default::default()
    });
}

#[cfg(test)]
pub(super) mod thread_panel_parity {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use serde_json::json;

    pub(super) fn detail(case: usize) -> PullRequestDetail {
        let checks = match case {
            2 | 3 => json!([{"name":"Build","status":"failure","url":null,"description":null}]),
            4 => json!([{"name":"Build","status":"pending","url":null,"description":null}]),
            _ => json!([]),
        };
        serde_json::from_value(json!({
            "provider":"github", "projectId":"project", "projectTitle":"Widget",
            "workspaceRoot":"/workspace/widget", "repository":"org/widget", "number":17,
            "title":"Fix formatting", "body":"", "url":"https://github.com/org/widget/pull/17",
            "author":null, "state":"open", "isDraft":case == 0,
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
        row_controls(&detail, props.case == 2, pending, true, move || {
            pending.set(true);
        })
    }

    fn mount(case: usize) -> Headless {
        Headless::start(EngineConfig {
            viewport: size(px(650.0), px(400.0)),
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

    #[derive(Clone, PartialEq, Props)]
    struct LiveProps {
        current_thread: bool,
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
        let owner = TaskOwner::here();
        let spawn: Spawner = Rc::new(move |task| owner.spawn(task));
        let peer = FakeEnvironment::at_origin("local", "http://127.0.0.1:8776", spawn.clone());
        peer.set_permissions(&[
            "orchestration:read",
            "orchestration:operate",
            "source-control:write",
        ]);
        peer.set_shell(shell(&[("alpha", "Alpha")]));
        peer.edit_config(|config| {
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
        provide_context(Navigator::new(Route::Thread(key.clone())));
        let pr = detail(if props.current_thread { 2 } else { 0 });
        let mut ready = pr.clone();
        ready.is_draft = false;
        for method in [
            "pullRequests.detail",
            "pullRequests.checks",
            "pullRequests.runAction",
        ] {
            peer.register(method, CallKind::Unary);
        }
        peer.reply(
            "pullRequests.detail",
            Ok(serde_json::to_value(&pr).unwrap()),
        );
        if !props.current_thread {
            peer.reply(
                "pullRequests.detail",
                Ok(serde_json::to_value(&ready).unwrap()),
            );
            peer.reply("pullRequests.runAction", Ok(serde_json::Value::Null));
        }
        for _ in 0..2 {
            peer.reply("pullRequests.checks", Ok(serde_json::Value::Null));
        }
        let target = PanelPullRequest {
            reference: serde_json::from_value(json!({"projectId":"project","host":"github.com","repository":"org/widget","number":17})).unwrap(),
            url: pr.url.0.clone(),
            snapshot: None,
        };
        let connected = signal(false);
        let inspect = signal(false);
        let read_draft = client.composer_drafts();
        let verify_key = key.clone();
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
                assert!(recorded_calls.calls("pullRequests.runAction").is_empty());
            } else {
                let calls = recorded_calls.calls("pullRequests.runAction");
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["number"], 17);
                assert_eq!(calls[0]["action"], "ready");
            }
            inspect.set(true);
        });
        let target = stored(target);
        let key = stored(key);
        let client = stored(client);
        crate::ui::toast::toast_provider(
            view()
                .child(when(
                    move || connected.get(),
                    move || row(client.get(), key.get(), target.get(), props.current_thread),
                ))
                .child(when(
                    move || inspect.get(),
                    || text(t("PR action verified")),
                )),
            crate::ui::toast::Position::TopRight,
        )
    }

    #[test]
    fn real_row_ready_updates_and_fix_appends_to_the_existing_composer() {
        for current_thread in [false, true] {
            let mut app = Headless::start(EngineConfig {
                viewport: size(px(820.0), px(720.0)),
                environment: nsh_core::platform::Environment {
                    os: nsh_core::platform::Os::Linux,
                    idiom: nsh_core::platform::Idiom::Desktop,
                    ..Default::default()
                },
                ui_sets: crate::registries(),
                ..EngineConfig::new(Root::new::<LiveRow>(move || LiveProps { current_thread }))
            })
            .expect("mount live PR row");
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
                app.wait_for("role:button[Merge]")
                    .expect("refreshed after Ready");
            }
            app.press_key("F9").expect("verify fake requests");
            app.wait_for("text:PR action verified")
                .expect("verified action and draft");
        }
    }
}
