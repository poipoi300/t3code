//! The scheduled tasks section shared by the inline and popup thread details cards.

use std::{cell::RefCell, rc::Rc};

use futures::{FutureExt, StreamExt, future::LocalBoxFuture};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ScheduledTaskAction,
    types::{QueryState, ThreadKey},
};
use t3_contracts::scheduled_task::{
    ScheduledTask, ScheduledTaskListResult, ScheduledTaskRunStatus, ScheduledTaskSchedule,
};

use super::details::thread_details_section;
use crate::{
    i18n::{Text, Value, t, tr},
    runtime::tasks::{TaskOwner, watch},
    screens::settings::{
        scheduled_tasks::{
            Services, ThreadTarget, action_error, schedule_status, task_query, thread_editor,
        },
        shell::{region, scheduled_tasks_navigation},
    },
    state::nav::{Route, navigator},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        confirm::{
            CancelConfirmation, ConfirmDialogInitialFocus, ConfirmDialogOptions,
            ConfirmDialogVariant, Confirmation, request_cancellable_confirm_dialog,
        },
        icon::{Icon, icon_with_class},
        switch::{ControlState, SwitchSize, switch},
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};

type Editor = (Rc<ThreadTarget>, Option<Rc<ScheduledTask>>);

#[derive(Clone, Copy)]
pub(super) struct Automations {
    service: Stored<Services>,
    key: Stored<ThreadKey>,
    query: Memo<QueryState<Rc<ScheduledTaskListResult>>>,
    target: Memo<Option<Rc<ThreadTarget>>>,
    editor: Signal<Option<Editor>>,
    busy: Signal<bool>,
    active: Memo<bool>,
    pending: Stored<Rc<RefCell<Option<CancelConfirmation>>>>,
    owner: TaskOwner,
}

impl Automations {
    pub(super) fn new(services: Services, key: ThreadKey) -> Self {
        let revision = signal(0u64);
        let mut changes = services.0.changes();
        watch(async move {
            while changes.next().await.is_some() {
                revision.update(|value| *value += 1);
            }
        });
        let service = stored(services);
        let query = task_query(service, &key.environment, move || {
            revision.get();
        });
        let key = stored(key);
        let target = computed(move || {
            revision.get();
            let key = key.get();
            service.with(|service| {
                if !service.0.can_manage_tasks(&key.environment) {
                    return None;
                }
                service.0.thread_target(&key).ok().map(Rc::new)
            })
        });
        let nav = navigator();
        let active = computed(
            move || matches!(nav.top(), Route::Thread(thread) if key.with(|key| *key == thread)),
        );
        let pending = Rc::new(RefCell::new(None::<CancelConfirmation>));
        let pending_on_navigation = pending.clone();
        effect(move || {
            if !active.get()
                && let Some(cancel) = pending_on_navigation.borrow_mut().take()
            {
                cancel.cancel();
            }
        });
        let pending_on_cleanup = pending.clone();
        cleanup(move || {
            if let Some(cancel) = pending_on_cleanup.borrow_mut().take() {
                cancel.cancel();
            }
        });
        Self {
            service,
            key,
            query,
            target,
            editor: signal(None),
            busy: signal(false),
            active,
            pending: stored(pending),
            owner: TaskOwner::here(),
        }
    }

    pub(super) fn dialog(self) -> AnyElement {
        region(
            move || self.editor.get(),
            move |target| {
                target.map(|(thread, task)| {
                    thread_editor(self.service, thread, task, move || self.editor.set(None))
                })
            },
        )
    }

    pub(super) fn section(self, separated: Prop<bool>) -> impl IntoElement {
        let heading = view()
            .app_class(tw("flex flex-row items-center justify-between gap-1"))
            .child(text(t("Automations")).app_class(tw("flex-1 text-xs font-medium")))
            .child(action_button(
                Icon::Plus,
                t("New task"),
                move || self.disabled(),
                move || self.open_editor(None),
            ))
            .child(action_button(
                Icon::Settings2,
                t("Manage scheduled tasks"),
                || false,
                scheduled_tasks_navigation(self.key.with(|key| key.environment.clone())),
            ));
        thread_details_section(
            Text::from("Automations"),
            separated,
            view()
                .test_id("thread-automations")
                .child(heading)
                .child(region(
                    move || self.query.get(),
                    move |query| self.list(query),
                )),
        )
    }

    fn list(self, query: QueryState<Rc<ScheduledTaskListResult>>) -> AnyElement {
        if let Some(error) = query.error {
            return view()
                .child(text(t("Could not load automations")))
                .child(text(error))
                .app_class(tw("text-xs text-destructive"))
                .into_element();
        }
        let Some(data) = query.value else {
            return text(t("Loading automations"))
                .app_class(tw("text-xs text-muted-foreground"))
                .into_element();
        };
        let zone = data
            .time_zone
            .as_ref()
            .and_then(Option::as_ref)
            .map(|zone| zone.0.as_str());
        let key = self.key.get();
        let mut rows = view();
        let mut empty = true;
        for task in data.tasks.iter().filter(|task| belongs(task, &key)) {
            empty = false;
            rows = rows.child(self.row(task, zone));
        }
        if empty {
            return text(t("No automations for this thread"))
                .app_class(tw("text-xs text-muted-foreground"))
                .into_element();
        }
        scroll().max_h(px(216.0)).child(rows).into_element()
    }

    fn row(self, task: &ScheduledTask, zone: Option<&str>) -> impl IntoElement {
        let row = stored(Rc::new(task.clone()));
        let status = schedule_status(task, zone);
        let enabled = task.enabled;
        let run_status = task.last_run_status.clone();
        let webhook = matches!(task.schedule, ScheduledTaskSchedule::Webhook(_));
        let label = |pattern| tr(pattern, &[("title", Value::Text(task.title.0.clone()))]);
        let switch_label = label(if enabled {
            "Pause {title}"
        } else {
            "Resume {title}"
        });
        let confirm = label("Delete \"{title}\"?");
        view()
            .app_class(tw("flex flex-row min-w-0 items-center gap-1 rounded-lg py-1.5"))
            .child(
                view().app_class(tw("relative shrink-0"))
                    .child(icon_with_class(Icon::CalendarClock, "size-4 text-muted-foreground"))
                    .child(view().app_class(tw(match run_status {
                        ScheduledTaskRunStatus::Never => "absolute -right-0.5 -top-0.5 size-1.5 rounded-full bg-muted-foreground/40",
                        ScheduledTaskRunStatus::Running => "absolute -right-0.5 -top-0.5 size-1.5 rounded-full bg-sky-500",
                        ScheduledTaskRunStatus::Succeeded => "absolute -right-0.5 -top-0.5 size-1.5 rounded-full bg-emerald-500",
                        ScheduledTaskRunStatus::Failed => "absolute -right-0.5 -top-0.5 size-1.5 rounded-full bg-destructive",
                    }))),
            )
            .child(
                view().app_class(tw("min-w-0 flex-1"))
                    .child(text(task.title.0.clone()).app_class(tw("truncate text-sm font-medium")))
                    .child(text(status.clone()).app_class(tw("truncate text-xs text-muted-foreground")))
                    .tooltip(tooltip(
                        tooltip_create_handle(),
                        TooltipOptions { side: Placement::Left, ..Default::default() },
                        view()
                            .child(text(task.title.0.clone()).app_class(tw("font-medium")))
                            .child(text(status).app_class(tw("text-muted-foreground"))),
                    )),
            )
            .child(action_button(
                Icon::Pencil, label("Edit {title}"), move || self.disabled(),
                move || self.open_editor(Some(row.get())),
            ))
            .child((!webhook).then(|| action_button(
                Icon::Play, label("Run {title} now"),
                move || self.disabled() || run_status == ScheduledTaskRunStatus::Running,
                move || self.act(row.get(), ScheduledTaskAction::RunNow(row.with(|row| row.id.clone())), None),
            )))
            .child(action_button(
                Icon::Trash2, label("Delete {title}"), move || self.disabled(),
                move || self.act(row.get(), ScheduledTaskAction::Delete(row.with(|row| row.id.clone())), Some(confirm.clone())),
            ))
            .child(switch(
                switch_label, ControlState {
                    checked: enabled.into(),
                    disabled: Prop::bind(move || self.disabled()),
                    ..Default::default()
                }, SwitchSize::Sm,
                move |enabled| self.act(row.get(), ScheduledTaskAction::SetEnabled {
                    id: row.with(|row| row.id.clone()), enabled,
                }, None),
            ))
    }

    fn disabled(self) -> bool {
        self.busy.get() || self.target.with(Option::is_none)
    }

    fn current(self, task: &ScheduledTask) -> bool {
        let Some(query) = untracked(|| self.query.try_get()) else {
            return false;
        };
        query.error.is_none()
            && query.value.is_some_and(|data| {
                let key = self.key.get();
                data.tasks.iter().any(|current| {
                    belongs(current, &key)
                        && current.id == task.id
                        && current.created_at == task.created_at
                        && current.project_id == task.project_id
                })
            })
    }

    fn open_editor(self, task: Option<Rc<ScheduledTask>>) {
        if self.busy.get_untracked() || task.as_ref().is_some_and(|task| !self.current(task)) {
            return;
        }
        let Some(target) = self
            .target
            .get_untracked()
            .filter(|target| self.service.with(|service| target.is_current(service)))
        else {
            action_error(
                "Could not open automation",
                Err(ClientError::SessionChanged),
            );
            return;
        };
        self.editor.set(Some((target, task)));
    }

    fn act(self, task: Rc<ScheduledTask>, action: ScheduledTaskAction, confirm: Option<String>) {
        if self.busy.get_untracked() || !self.active.get_untracked() {
            return;
        }
        let key = self.key.get();
        let service = self.service.get();
        let Some(target) = self
            .target
            .get_untracked()
            .filter(|target| target.is_current(&service) && self.current(&task))
        else {
            action_error(
                "Could not update automation",
                Err(ClientError::SessionChanged),
            );
            return;
        };
        let work = if let Some(message) = confirm {
            let Some((answer, cancel)) = request_cancellable_confirm_dialog(
                message,
                ConfirmDialogOptions {
                    variant: ConfirmDialogVariant::Destructive,
                    initial_focus: Some(ConfirmDialogInitialFocus::Cancel),
                },
            ) else {
                return;
            };
            self.pending
                .with(|pending| *pending.borrow_mut() = Some(cancel));
            let confirmation = self.confirmation(answer, service.clone(), target, task.clone());
            service
                .0
                .task_action_after(key.environment, &task, action, confirmation)
        } else {
            service.0.task_action(key.environment, action)
        };
        self.busy.set(true);
        self.owner.spawn(async move {
            let result = work.await;
            self.busy.try_set(false);
            action_error("Could not update automation", result);
        });
    }

    fn confirmation(
        self,
        answer: Confirmation,
        service: Services,
        target: Rc<ThreadTarget>,
        task: Rc<ScheduledTask>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let pending = self.pending.get();
        async move {
            let confirmed = answer.await;
            pending.borrow_mut().take();
            if !confirmed || self.active.try_get() != Some(true) {
                return Err(ClientError::Cancelled);
            }
            if !target.is_current(&service) || !self.current(&task) {
                return Err(ClientError::SessionChanged);
            }
            Ok(())
        }
        .boxed_local()
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod tests;

fn belongs(task: &ScheduledTask, key: &ThreadKey) -> bool {
    task.thread_id.as_ref() == Some(&key.thread)
}

fn action_button(
    icon: Icon,
    label: String,
    disabled: impl Fn() -> bool + 'static,
    press: impl Fn() + 'static,
) -> impl IntoElement {
    button(
        ButtonContent::Icon { icon, label },
        ButtonVariant::Ghost,
        ButtonSize::IconXs,
        disabled,
        press,
    )
}
