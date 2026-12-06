use std::rc::Rc;

use futures::StreamExt;
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    thread_views::{
        composer::banners::{CHATGPT_USAGE_LIMIT_CODE, CHATGPT_WORKSPACE_USAGE_LIMIT_CODE},
        thread_ops::now::{BranchMismatch, RestoreBranchError, ThreadNowBinding},
        threads::execution::{derive_provider_extension_statuses, derive_thread_structure_runtime},
    },
    types::ThreadKey,
    view_logic::{
        chat_view::{branch_mismatch_key, should_show_branch_mismatch_banner},
        errors::thread_error_banner_message,
    },
    workspace::branch::local_checkout_branch_mismatch,
};
use t3_contracts::orchestration_v2::{
    OrchestrationV2ProviderFailureClass, OrchestrationV2RunStatus,
};

use crate::{
    i18n::{Text, Value, t, tr},
    runtime::{
        Shared, rt,
        tasks::{TaskOwner, watch},
    },
    screens::composer::banners::{
        CHATGPT_USAGE_URL, ComposerBannerGroup, ComposerBannerStackItem, NoticeContent,
    },
    theme::tw,
    ui::{
        alert::{self, composer_banner as banner},
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{
            FooterVariant, alert_dialog, alert_dialog_close, alert_dialog_description,
            alert_dialog_footer, alert_dialog_header, alert_dialog_popup, alert_dialog_title,
        },
        icon::Icon,
        toast::{self, ToastOptions},
        tooltip::{
            TooltipOptions, Variant, tooltip, tooltip_create_handle, tooltip_popup, tooltip_trigger,
        },
    },
};

use super::{
    composer::{copy_admin_request, focus_mounted},
    now::{action, failure, live_binding, selected},
};

#[derive(Clone, Debug, PartialEq)]
struct ThreadError {
    message: String,
    class: Option<OrchestrationV2ProviderFailureClass>,
    code: Option<String>,
    recovery: bool,
}

pub(super) fn chat_banner_lane<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    key: ThreadKey,
) -> AnyElement {
    let store = rt().store;
    let error = store.thread_state(key.clone(), |state| {
        state
            .and_then(|state| state.projection.as_deref())
            .and_then(|projection| {
                let runtime = derive_thread_structure_runtime(projection, &|at| {
                    t3_client::time::epoch_ms(&at.0).unwrap_or_default()
                })?;
                Some(ThreadError {
                    message: runtime.last_error?,
                    class: runtime.last_error_class.clone(),
                    code: runtime.last_error_code,
                    recovery: runtime.status == Some(OrchestrationV2RunStatus::Failed)
                        && runtime.last_error_class
                            == Some(OrchestrationV2ProviderFailureClass::UsageLimit),
                })
            })
    });
    let shell_error = {
        let id = key.thread.clone();
        store.shell_state(key.environment.clone(), move |state| {
            let shell = t3_client::state::selectors::thread_shell(state?, &id)?;
            let class = shell.last_error_class.clone().flatten();
            Some(ThreadError {
                message: shell.last_error.clone().flatten()?,
                code: shell.last_error_code.clone().flatten(),
                recovery: class == Some(OrchestrationV2ProviderFailureClass::UsageLimit)
                    && shell.status
                        == t3_contracts::orchestration_v2::OrchestrationV2ShellThreadStatus::Failed,
                class,
            })
        })
    };
    let service = client.thread_actions();
    let refresh = revision(service.changes(&key));
    let tasks = TaskOwner::here();
    dynamic(move || {
        refresh.get();
        let error = service
            .local_thread_error(&key)
            .map(|message| ThreadError {
                message,
                recovery: false,
                class: None,
                code: None,
            })
            .or_else(|| error.get())
            .or_else(|| shell_error.get())?;
        if error.recovery
            || error.message.is_empty()
            || service.thread_error_dismissed(&key, &error.message)
        {
            return None;
        }
        let dismiss = {
            let service = service.clone();
            let key = key.clone();
            let message = error.message.clone();
            move || service.dismiss_thread_error(key.clone(), message.clone())
        };
        let copy = {
            let client = client.clone();
            move || copy_admin_request(&client, tasks)
        };
        let open_usage = {
            let client = client.clone();
            move || crate::runtime::services::links::link_opener(&client).open(CHATGPT_USAGE_URL)
        };
        Some(thread_error_banner(error, dismiss, copy, open_usage))
    })
    .into_element()
}

fn thread_error_banner(
    error: ThreadError,
    dismiss: impl Fn() + 'static,
    copy: impl Fn() + 'static,
    open_usage: impl Fn() + 'static,
) -> AnyElement {
    let workspace = error.code.as_deref() == Some(CHATGPT_WORKSPACE_USAGE_LIMIT_CODE);
    let chatgpt = workspace || error.code.as_deref() == Some(CHATGPT_USAGE_LIMIT_CODE);
    let warning = chatgpt || error.class == Some(OrchestrationV2ProviderFailureClass::UsageLimit);
    view()
        .app_class(tw("mx-auto pt-3 w-fit max-w-full px-4 pointer-events-auto"))
        .child(alert::alert(alert::Props {
            variant: if warning { alert::Variant::Warning } else { alert::Variant::Error },
            surface: alert::Surface::Glass,
            control_alignment: alert::ControlAlignment::FirstLine,
            ..Default::default()
        }, move |context| {
            let content = if chatgpt {
                view().flex_col().gap(px(4.))
                    .child(text(t("ChatGPT usage limit reached")).app_class(tw("font-medium")))
                    .child(workspace.then(|| text(t("You've reached your workspace's limit for using your ChatGPT plan in other apps. Copy a request to ask your workspace admin for increased usage limits."))))
                    .into_element()
            } else {
                let collapsed = thread_error_banner_message(&error.message);
                let expanded = signal(false);
                let toggle = error.message != collapsed || error.message.encode_utf16().nth(180).is_some() || error.message.contains('\n');
                view().flex_col()
                    .child(text(move || {
                        if expanded.get() { error.message.clone() } else { collapsed.clone() }
                    }).number_of_lines(move || if expanded.get() { 0_u32 } else { 3_u32 }))
                    .child(toggle.then(|| dynamic(move || {
                        action(if expanded.get() { "Show less" } else { "Show full error" }, || false, move || expanded.update(|open| *open = !*open))
                    })))
                    .into_element()
            };
            let mut actions = Vec::new();
            if workspace {
                actions.push(button(ButtonContent::Label(t("Copy request for admin")), ButtonVariant::Default, ButtonSize::Sm, || false, copy).into_element());
            } else if chatgpt {
                actions.push(button(ButtonContent::Label(t("Manage usage")), ButtonVariant::Default, ButtonSize::Sm, || false, open_usage).into_element());
            }
            actions.push(button(ButtonContent::Icon { icon: Icon::X, label: t("Dismiss error") }, ButtonVariant::Ghost, ButtonSize::IconXs, || false, dismiss).into_element());
            alert::Slots {
                icons: vec![alert::alert_icon(context, Icon::CircleAlert).into_element()],
                content: vec![alert::alert_description(context, content).into_element()],
                actions,
            }
        })).into_element()
}

fn revision(mut changes: futures::stream::LocalBoxStream<'static, ()>) -> Signal<u64> {
    let revision = signal(0_u64);
    watch(async move {
        while changes.next().await.is_some() {
            revision.update(|n| *n += 1);
        }
    });
    revision
}

pub(super) fn extension_status(key: ThreadKey) -> Memo<Option<Shared<ComposerBannerStackItem>>> {
    let line = rt().store.thread_state(key, |state| {
        let statuses =
            derive_provider_extension_statuses(state.and_then(|state| state.projection.as_deref()));
        (!statuses.is_empty()).then(|| {
            statuses
                .iter()
                .map(|status| status.text.0.as_str())
                .collect::<Vec<_>>()
                .join(" · ")
        })
    });
    computed(move || {
        line.get().map(|line| {
            Shared(Rc::new(ComposerBannerStackItem {
                id: "pi-extension-status".into(),
                group: ComposerBannerGroup::Attention,
                variant: banner::Variant::Default,
                icon: Icon::ChevronRight,
                custom_icon: None,
                title: Text::content(format!("Pi · {line}")).into(),
                description: None,
                children: None,
                actions: None,
                dismiss_label: None,
                on_dismiss: None,
            }))
        })
    })
}

#[derive(Clone, PartialEq, Eq)]
struct PendingRestore {
    binding: ThreadNowBinding,
    mismatch: BranchMismatch,
}

pub(super) fn branch_mismatch<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    key: ThreadKey,
    has_draft: Memo<bool>,
) -> (Memo<Option<Shared<ComposerBannerStackItem>>>, AnyElement) {
    let git = client.git_panel();
    let lease = git.branch_selector(&key);
    let branch = signal(Shared(lease.snapshot()));
    let mut changes = lease.changes();
    watch(async move {
        while let Some(next) = changes.next().await {
            branch.set(Shared(next));
        }
        drop(lease);
    });
    let service = client.thread_actions();
    let binding = live_binding(service.clone(), key.clone());
    let refresh = revision(service.changes(&key));
    let current = selected(&key);
    let shown = stored(None::<String>);
    let restoring = signal(false);
    let tasks = TaskOwner::here();
    let confirm = signal(None::<PendingRestore>);
    let confirm_open = signal(false);
    let restore: Rc<dyn Fn(PendingRestore)> = {
        let service = service.clone();
        let current = current.clone();
        let key = key.clone();
        Rc::new(move |pending| {
            if restoring.get_untracked() {
                return;
            }
            let service = service.clone();
            let current = current.clone();
            let key = key.clone();
            restoring.set(true);
            tasks.spawn(async move {
                let result = service
                    .restore_branch_now(&pending.binding, &current, &pending.mismatch)
                    .await;
                let _ = restoring.try_set(false);
                match result {
                    Ok(()) if current().as_ref() == Some(&key) => focus_mounted(&key),
                    Ok(()) => {}
                    Err(error) => report_restore_error(error),
                }
            });
        })
    };
    let popup = branch_confirmation(confirm_open, confirm, restore.clone());
    let item = computed(move || {
        refresh.get();
        let branch = branch.get();
        let context = git.workspace_context(&key, None)?;
        let mismatch = local_checkout_branch_mismatch(
            context.env_mode,
            context.worktree_path.as_deref(),
            context.branch.as_deref(),
            branch
                .current_git_branch
                .as_deref()
                .filter(|_| branch.is_repo == Some(true)),
        );
        let Some((thread_branch, current_branch)) = mismatch else {
            shown.replace(None);
            return None;
        };
        let id = branch_mismatch_key(
            Some(&format!("{}:{}", key.environment.0, key.thread.0)),
            mismatch,
        )?;
        let already_shown = shown.with(|shown| shown.as_ref() == Some(&id));
        if !should_show_branch_mismatch_banner(
            true,
            service.branch_mismatch_dismissed(&id),
            has_draft.get(),
            already_shown,
        ) {
            if !already_shown {
                shown.replace(None);
            }
            return None;
        }
        shown.replace(Some(id.clone()));
        let mismatch = BranchMismatch {
            cwd: context.project.workspace_root.0.clone(),
            thread_branch: thread_branch.into(),
            current_branch: current_branch.into(),
            allow_dirty: false,
        };
        let active_binding = binding.get();
        let restore_label = if restoring.get() {
            "Restoring..."
        } else {
            "Restore branch"
        };
        let restore_disabled = !branch.can_write || restoring.get() || active_binding.is_none();
        let restore = {
            let restore = restore.clone();
            let active_binding = active_binding.clone();
            let dirty = branch.has_working_tree_changes;
            Rc::new(move || {
                let Some(binding) = active_binding.clone() else {
                    failure("Failed to switch checkout", &ClientError::SessionChanged);
                    return;
                };
                let mut pending = PendingRestore {
                    binding,
                    mismatch: mismatch.clone(),
                };
                if dirty {
                    pending.mismatch.allow_dirty = true;
                    confirm.set(Some(pending));
                    confirm_open.set(true);
                } else {
                    restore(pending);
                }
            })
        };
        let dismiss = {
            let service = service.clone();
            let id = id.clone();
            Rc::new(move || service.dismiss_branch_mismatch(id.clone()))
        };
        let description = tr(
            "This thread last ran on {threadBranch}. Sending will continue on {currentBranch}.",
            &[
                ("threadBranch", Value::from(thread_branch.to_owned())),
                ("currentBranch", Value::from(current_branch.to_owned())),
            ],
        );
        let text_label = tr(
            "Branch changed from {branch}",
            &[("branch", Value::from(thread_branch.to_owned()))],
        );
        let rich = {
            let branch = thread_branch.to_owned();
            Rc::new(move || {
                let branch = branch.clone();
                let description = description.clone();
                let handle = tooltip_create_handle();
                tooltip_trigger(
                    handle,
                    branch.clone(),
                    || false,
                    tooltip(
                        handle,
                        TooltipOptions::default(),
                        tooltip_popup(Variant::Default, text(description)),
                    ),
                    view()
                        .flex_row()
                        .gap(px(6.))
                        .child(text(t("Branch changed from")))
                        .child(text(branch).app_class(tw("font-mono"))),
                )
                .into_element()
            })
        };
        Some(Shared(Rc::new(ComposerBannerStackItem {
            id: format!("branch-mismatch:{id}"),
            group: ComposerBannerGroup::Attention,
            variant: banner::Variant::Info,
            icon: Icon::GitBranch,
            custom_icon: None,
            title: NoticeContent {
                text: Text::content(text_label),
                rich: Some(rich),
            },
            description: None,
            children: None,
            actions: Some(Rc::new(move || {
                let restore = restore.clone();
                button(
                    ButtonContent::Label(t(restore_label)),
                    ButtonVariant::Ghost,
                    ButtonSize::Xs,
                    move || restore_disabled,
                    move || restore(),
                )
                .into_element()
            })),
            dismiss_label: Some("Dismiss branch change notice".into()),
            on_dismiss: Some(dismiss),
        })))
    });
    (item, popup)
}

fn report_restore_error(error: RestoreBranchError) {
    match error {
        RestoreBranchError::SwitchCheckout(error) => {
            failure("Failed to switch checkout", &error);
        }
        RestoreBranchError::UpdateThread(ClientError::Cancelled) => {}
        RestoreBranchError::UpdateThread(error) => {
            let message = error.to_string();
            let description = match error {
                ClientError::SessionChanged | ClientError::DeliveryUnknown => {
                    Text::client_key(message)
                }
                _ => Text::content(message),
            };
            toast::toast_manager().add(toast::stacked_thread_toast(ToastOptions {
                variant: toast::Variant::Error,
                title: "Checkout switched, but the thread could not be updated".into(),
                description: Some(description),
                ..Default::default()
            }));
        }
    }
}

fn branch_confirmation(
    open: Signal<bool>,
    pending: Signal<Option<PendingRestore>>,
    restore: Rc<dyn Fn(PendingRestore)>,
) -> AnyElement {
    alert_dialog(open, move |state| {
        alert_dialog_popup(state, Default::default(), move || {
            let restore = restore.clone();
            view()
                .child(alert_dialog_header(state, view()
                    .child(alert_dialog_title(state, move || Text::content(tr("Switch to {branch}?", &[
                        ("branch", Value::from(pending.with(|pending| pending.as_ref()
                            .map(|action| action.mismatch.thread_branch.clone()).unwrap_or_default()))),
                    ]))))
                    .child(alert_dialog_description(state, || "You have uncommitted changes. They'll carry over to the other branch, or block the switch if they conflict.".into()))))
                .child(alert_dialog_footer(state, FooterVariant::Default, view().flex_row().gap(px(8.))
                    .child(alert_dialog_close(state, ButtonContent::Label(t("Cancel")), ButtonVariant::Outline, ButtonSize::Default, || false))
                    .child(button(ButtonContent::Label(t("Switch branch")), ButtonVariant::Default, ButtonSize::Default,
                        || false,
                        move || {
                            open.set(false);
                            if let Some(action) = pending.get_untracked() {
                                pending.set(None);
                                restore(action);
                            }
                        }))))
        })
    }).into_element()
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod restore_tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;

    #[component]
    fn RestoreNotifications() -> impl IntoElement {
        crate::theme::install(&Default::default());
        let cancelled = signal(false);
        on_key("f7", move |_| {
            report_restore_error(RestoreBranchError::UpdateThread(ClientError::Cancelled));
            cancelled.set(true);
        });
        on_key("f8", |_| {
            report_restore_error(RestoreBranchError::UpdateThread(
                ClientError::DeliveryUnknown,
            ));
        });
        toast::toast_provider(
            view().child(text(move || {
                if cancelled.get() {
                    "Cancellation reported"
                } else {
                    "Restore notifications ready"
                }
            })),
            toast::Position::TopRight,
        )
    }

    #[test]
    fn a_cancelled_thread_update_shows_no_toast() {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            ..EngineConfig::new(Root::of::<RestoreNotifications>())
        })
        .expect("mount restore notifications");
        app.wait_for("Restore notifications ready")
            .expect("fixture mounted");
        app.press_key("f7").expect("report cancellation");
        app.wait_for("Cancellation reported")
            .expect("cancellation handled");
        assert_eq!(app.screen().count("id:toast-title"), Ok(0));
        app.press_key("f8").expect("report lost reply");
        app.wait_for("Connection lost. The change may not have applied.")
            .expect("the same notification path reports a lost reply");
        assert_eq!(app.screen().count("id:toast-title"), Ok(1));
    }
}
