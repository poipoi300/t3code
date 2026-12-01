//! Scheduled tasks by environment and project scope.

mod deliveries;
mod editor;

use std::{collections::BTreeSet, rc::Rc};

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use t3_client::{
    ClientError, ClientStore,
    composition::{
        ClientRuntime, QueryLease, ScheduledTaskAction, scheduled_task_link,
        without_scheduled_task_link,
    },
    platform::Platform,
    services::settings::{
        scope::{ScopeEnvironment, settings_scope_environment_label},
        service::SettingsScopeView,
    },
    services::{resources::Resource, sessions::SessionBoundAction},
    types::{EnvironmentId, Generation, ProjectId, QueryState, ThreadKey},
};
use t3_contracts::{
    base_schemas::ScheduledTaskId,
    orchestration_v2::{
        OrchestrationV2ArchivedShellSnapshot, OrchestrationV2CreationSource,
        OrchestrationV2SearchThreadsInput, OrchestrationV2SearchThreadsResult,
        OrchestrationV2ThreadTitles,
    },
    scheduled_task::{
        ScheduledTask, ScheduledTaskGetWebhookDeliveryResult, ScheduledTaskListResult,
        ScheduledTaskListWebhookDeliveriesResult, ScheduledTaskRunStatus, ScheduledTaskSchedule,
        ScheduledTaskWebhookDeliveryId,
    },
};

use super::shell::{
    SettingsContext, SettingsRowProps, SettingsRuntime, region, settings_page_container,
    settings_row, settings_section, use_settings,
};
use crate::{
    i18n::{Text, t, tr},
    state::{
        nav::{Route, navigator},
        url::{UrlRequest, UrlState},
    },
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        confirm::{
            ConfirmDialogInitialFocus, ConfirmDialogOptions, ConfirmDialogVariant,
            request_confirm_dialog,
        },
        icon::Icon,
        switch::{ControlState, SwitchSize, switch},
        toast::{ToastOptions, Variant as ToastVariant, toast_manager},
    },
};

type Call = LocalBoxFuture<'static, Result<(), ClientError>>;

pub(crate) trait Client {
    fn changes(&self) -> LocalBoxStream<'static, ()>;
    fn thread_target(&self, key: &ThreadKey) -> Result<ThreadTarget, ClientError>;
    fn store(&self) -> ClientStore;
    fn source(&self) -> OrchestrationV2CreationSource;
    fn tasks(&self, id: &EnvironmentId) -> QueryLease<ScheduledTaskListResult>;
    fn automation_session(&self, id: &EnvironmentId) -> Option<Generation>;
    fn can_manage_tasks(&self, id: &EnvironmentId) -> bool;
    fn webhook_address(
        &self,
        id: &EnvironmentId,
        task: &ScheduledTaskId,
    ) -> Option<(Option<String>, Option<&'static str>)>;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn copy_webhook_url(&self, url: String) -> Call;
    fn webhook_delivery_mode(&self, id: &EnvironmentId) -> LocalBoxFuture<'static, Option<bool>>;
    fn task_action(&self, id: EnvironmentId, action: ScheduledTaskAction) -> Call;
    fn task_action_after(
        &self,
        id: EnvironmentId,
        task: &ScheduledTask,
        action: ScheduledTaskAction,
        confirmation: Call,
    ) -> Call;
    fn deliveries(
        &self,
        environment: &EnvironmentId,
        id: ScheduledTaskId,
    ) -> QueryLease<ScheduledTaskListWebhookDeliveriesResult>;
    fn delivery(
        &self,
        environment: &EnvironmentId,
        id: ScheduledTaskId,
        delivery: ScheduledTaskWebhookDeliveryId,
    ) -> QueryLease<ScheduledTaskGetWebhookDeliveryResult>;
    fn search_threads(
        &self,
        environment: &EnvironmentId,
        input: OrchestrationV2SearchThreadsInput,
        shell_generation: u64,
    ) -> QueryLease<OrchestrationV2SearchThreadsResult>;
    fn thread_title(&self, key: &ThreadKey) -> QueryLease<OrchestrationV2ThreadTitles>;
    fn archived(&self, id: &EnvironmentId) -> QueryLease<OrchestrationV2ArchivedShellSnapshot>;
    fn can_manage_archive(&self, key: &ThreadKey) -> bool;
    fn archive_binding(&self, key: &ThreadKey) -> Option<SessionBoundAction<ThreadKey>>;
    fn archive_action(&self, key: ThreadKey, delete: bool) -> Call;
}

impl<P: Platform + Clone + 'static> Client for ClientRuntime<P> {
    fn changes(&self) -> LocalBoxStream<'static, ()> {
        self.settings().changes()
    }
    fn thread_target(&self, key: &ThreadKey) -> Result<ThreadTarget, ClientError> {
        let shell = self.store().shared_shell(&key.environment);
        let project = shell
            .as_ref()
            .and_then(|shell| shell.threads.iter().find(|thread| thread.id == key.thread))
            .map(|thread| thread.project_id.clone())
            .ok_or(ClientError::SessionChanged)?;
        let binding = self.bind_action(&key.environment, (key.clone(), project.clone()))?;
        Ok(ThreadTarget {
            key: key.clone(),
            project,
            binding,
        })
    }
    fn store(&self) -> ClientStore {
        self.store().clone()
    }
    fn source(&self) -> OrchestrationV2CreationSource {
        self.creation_source()
    }
    fn tasks(&self, id: &EnvironmentId) -> QueryLease<ScheduledTaskListResult> {
        self.scheduled_tasks(id)
    }
    fn automation_session(&self, id: &EnvironmentId) -> Option<Generation> {
        self.automation_session(id)
    }
    fn can_manage_tasks(&self, id: &EnvironmentId) -> bool {
        self.can_manage_scheduled_tasks(id)
    }
    fn webhook_address(
        &self,
        id: &EnvironmentId,
        task: &ScheduledTaskId,
    ) -> Option<(Option<String>, Option<&'static str>)> {
        self.scheduled_task_webhook_address(id, task)
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn copy_webhook_url(&self, url: String) -> Call {
        self.copy_scheduled_task_webhook_url(url)
    }
    fn webhook_delivery_mode(&self, id: &EnvironmentId) -> LocalBoxFuture<'static, Option<bool>> {
        self.webhook_delivery_mode(id)
    }
    fn task_action(&self, id: EnvironmentId, action: ScheduledTaskAction) -> Call {
        self.scheduled_task_action(id, action)
    }
    fn task_action_after(
        &self,
        id: EnvironmentId,
        task: &ScheduledTask,
        action: ScheduledTaskAction,
        confirmation: Call,
    ) -> Call {
        self.scheduled_task_action_after(id, task, action, confirmation)
    }
    fn deliveries(
        &self,
        environment: &EnvironmentId,
        id: ScheduledTaskId,
    ) -> QueryLease<ScheduledTaskListWebhookDeliveriesResult> {
        self.scheduled_task_deliveries(environment, id)
    }
    fn delivery(
        &self,
        environment: &EnvironmentId,
        id: ScheduledTaskId,
        delivery: ScheduledTaskWebhookDeliveryId,
    ) -> QueryLease<ScheduledTaskGetWebhookDeliveryResult> {
        self.scheduled_task_delivery(environment, id, delivery)
    }
    fn search_threads(
        &self,
        environment: &EnvironmentId,
        input: OrchestrationV2SearchThreadsInput,
        shell_generation: u64,
    ) -> QueryLease<OrchestrationV2SearchThreadsResult> {
        self.scheduled_task_thread_search(environment, input, shell_generation)
    }
    fn thread_title(&self, key: &ThreadKey) -> QueryLease<OrchestrationV2ThreadTitles> {
        self.scheduled_task_thread_title(key)
    }
    fn archived(&self, id: &EnvironmentId) -> QueryLease<OrchestrationV2ArchivedShellSnapshot> {
        self.archived_snapshot(id)
    }
    fn can_manage_archive(&self, key: &ThreadKey) -> bool {
        self.thread_actions().can_operate(key)
    }
    fn archive_binding(&self, key: &ThreadKey) -> Option<SessionBoundAction<ThreadKey>> {
        self.bind_action(&key.environment, key.clone()).ok()
    }
    fn archive_action(&self, key: ThreadKey, delete: bool) -> Call {
        self.thread_actions().manage_archived_thread(key, delete)
    }
}

#[derive(Clone)]
pub(crate) struct Services(pub Rc<dyn Client>, SettingsRuntime);
impl Services {
    pub(crate) fn new<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> Self {
        Self(
            Rc::new(client.clone()),
            crate::runtime::services::settings::settings(client),
        )
    }
}

pub(super) fn observe<T: PartialEq + 'static>(
    context: SettingsContext,
    service: Stored<Services>,
    id: &EnvironmentId,
    lease: QueryLease<T>,
    read: fn(&Resource<T>, Option<Generation>) -> QueryState<Rc<T>>,
) -> Memo<QueryState<Rc<T>>> {
    observe_resource(
        move || {
            context.revision();
        },
        service,
        id,
        lease,
        read,
    )
}

fn observe_resource<T: PartialEq + 'static>(
    track_session: impl Fn() + 'static,
    service: Stored<Services>,
    id: &EnvironmentId,
    lease: QueryLease<T>,
    read: fn(&Resource<T>, Option<Generation>) -> QueryState<Rc<T>>,
) -> Memo<QueryState<Rc<T>>> {
    let id = id.clone();
    let revision = signal(0);
    let resource = lease.resource().clone();
    crate::runtime::tasks::watch(async move {
        let mut changes = lease.resource().observe(0);
        while let Some(next) = changes.next().await {
            revision.set(next);
        }
    });
    computed(move || {
        revision.get();
        track_session();
        read(
            &resource,
            service.with(|service| service.0.automation_session(&id)),
        )
    })
}

pub(crate) fn task_query(
    service: Stored<Services>,
    id: &EnvironmentId,
    track_session: impl Fn() + 'static,
) -> Memo<QueryState<Rc<ScheduledTaskListResult>>> {
    let lease = service.with(|service| service.0.tasks(id));
    observe_resource(
        track_session,
        service,
        id,
        lease,
        Resource::snapshot_for_session,
    )
}

pub(crate) fn action_error(title: &'static str, outcome: Result<(), ClientError>) {
    if let Err(error) = outcome
        && !crate::ui::toast::report_session_refusal(&error)
    {
        if matches!(error, ClientError::DeliveryUnknown) {
            crate::ui::toast::show_unknown_delivery();
            return;
        }
        toast_manager().add(ToastOptions {
            variant: ToastVariant::Error,
            title: Text::from(title),
            description: Some(Text::content(error.to_string())),
            ..Default::default()
        });
    }
}

#[derive(Clone, PartialEq)]
struct EditorTarget {
    environment: EnvironmentId,
    task: Option<Rc<ScheduledTask>>,
    thread: Option<Rc<ThreadTarget>>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ThreadTarget {
    key: ThreadKey,
    project: ProjectId,
    binding: SessionBoundAction<(ThreadKey, ProjectId)>,
}

impl ThreadTarget {
    pub(crate) fn is_current(&self, service: &Services) -> bool {
        service.0.can_manage_tasks(&self.key.environment)
            && service
                .0
                .thread_target(&self.key)
                .is_ok_and(|target| &target == self)
    }
}

pub(crate) fn thread_editor(
    service: Stored<Services>,
    thread: Rc<ThreadTarget>,
    task: Option<Rc<ScheduledTask>>,
    close: impl Fn() + Copy + 'static,
) -> AnyElement {
    let environment = thread.key.environment.clone();
    let context = SettingsContext::for_task_environment(
        service.with(|service| service.1.clone()),
        &environment,
    );
    editor::screen(
        context,
        service,
        EditorTarget {
            environment,
            task,
            thread: Some(thread),
        },
        close,
    )
}

type TaskQueries = Vec<(EnvironmentId, Memo<QueryState<Rc<ScheduledTaskListResult>>>)>;
type Pending = Signal<BTreeSet<(EnvironmentId, ScheduledTaskId)>>;

#[derive(Clone, Copy)]
struct TaskDialogs {
    editor: Signal<Option<EditorTarget>>,
    deliveries: Signal<Option<deliveries::Target>>,
}

pub fn screen() -> AnyElement {
    let context = use_settings();
    let Some(services) = use_context::<Services>() else {
        return settings_page_container(settings_section(
            "scheduled-tasks",
            Text::from("Scheduled tasks"),
            message(
                "No environments available",
                "Connect an environment to manage scheduled tasks.",
                true,
            ),
        ))
        .into_element();
    };
    let service = stored(services);
    let editor = signal(None::<EditorTarget>);
    let dialogs = TaskDialogs {
        editor,
        deliveries: signal(None),
    };
    let pending = signal(BTreeSet::new());
    let urls = use_context::<UrlState>();
    let link = computed(move || {
        urls.and_then(|urls| urls.location.with(|loc| scheduled_task_link(&loc.search)))
    });
    let opened_link = signal(None);
    let close_editor = move || {
        editor.set(None);
        if let Some(urls) = urls
            && link.get_untracked().is_some()
        {
            let path = urls.location.with_untracked(|loc| {
                format!(
                    "{}{}{}",
                    loc.pathname,
                    without_scheduled_task_link(&loc.search),
                    loc.hash,
                )
            });
            urls.request(UrlRequest::Replace(path));
        }
    };
    let creation_environment = computed(move || {
        context.revision();
        let view = context.view()?;
        let mut environments =
            view.selected.connected.iter().filter(|env| {
                service.with(|service| service.0.can_manage_tasks(&env.environment_id))
            });
        view.selected
            .representative
            .as_ref()
            .filter(|env| service.with(|service| service.0.can_manage_tasks(&env.environment_id)))
            .or_else(|| environments.next())
            .map(|env| env.environment_id.clone())
    });
    let open_new = move || {
        if let Some(environment) = creation_environment.get_untracked() {
            editor.set(Some(EditorTarget {
                environment,
                task: None,
                thread: None,
            }));
        }
    };
    let list = region(
        move || {
            context
                .view()
                .map(|view| {
                    view.selected
                        .connected
                        .iter()
                        .map(|env| env.environment_id.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        },
        move |environments| {
            let queries = stored(
                environments
                    .into_iter()
                    .map(|id| {
                        let state = task_query(service, &id, move || {
                            context.revision();
                        });
                        (id, state)
                    })
                    .collect::<TaskQueries>(),
            );
            effect(move || {
                let Some((linked_environment, task_id)) = link.get() else {
                    opened_link.set(None);
                    return;
                };
                let Some(view) = context.view() else {
                    return;
                };
                let Some(environment) = linked_environment.or_else(|| default_environment(&view))
                else {
                    return;
                };
                let identity = (environment.clone(), task_id.clone());
                if opened_link.get_untracked().as_ref() == Some(&identity) {
                    return;
                }
                if let Some(task) = scoped_task(queries, &view, &environment, &task_id) {
                    opened_link.set(Some(identity));
                    if editor.get_untracked().is_none() {
                        editor.set(Some(EditorTarget {
                            environment,
                            task: Some(Rc::new(task)),
                            thread: None,
                        }));
                    }
                }
            });
            region(
                move || {
                    let view = context.view();
                    let queries = queries.with(|queries| {
                        queries
                            .iter()
                            .map(|(id, state)| (id.clone(), state.get()))
                            .collect::<Vec<_>>()
                    });
                    (view, queries, link.get())
                },
                move |(view, queries, link)| {
                    let Some(view) = view else {
                        return message(
                            "No environments available",
                            "Connect an environment to manage scheduled tasks.",
                            true,
                        )
                        .into_element();
                    };
                    if view.selected.environments.is_empty() {
                        return message(
                            "No environments available",
                            "Connect an environment to manage scheduled tasks.",
                            true,
                        )
                        .into_element();
                    }
                    let link = link.and_then(|(id, task)| {
                        Some((id.or_else(|| default_environment(&view))?, task))
                    });
                    let mut list = nsh_core::prelude::view().app_class(tw("flex flex-col gap-4"));
                    for environment in &view.selected.environments {
                        let id = &environment.environment_id;
                        let query = queries
                            .iter()
                            .find(|(key, _)| key == id)
                            .map(|(_, query)| query);
                        let linked = link
                            .as_ref()
                            .filter(|(key, _)| key == id)
                            .map(|(_, task)| task);
                        let rows = environment_rows(
                            context,
                            service,
                            pending,
                            dialogs,
                            &view,
                            environment,
                            query,
                            linked,
                        );
                        if view.selected.environments.len() > 1 {
                            list = list.child(settings_section(
                                "",
                                Text::content(settings_scope_environment_label(
                                    environment,
                                    &view.all_environments,
                                )),
                                rows,
                            ));
                        } else {
                            list = list.child(rows);
                        }
                    }
                    list.into_element()
                },
            )
        },
    );
    let body = view()
        .child(
            view()
                .app_class(tw("flex flex-row justify-end px-3"))
                .child(button(
                    ButtonContent::Label(t("New task")),
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    move || creation_environment.get().is_none(),
                    open_new,
                )),
        )
        .child(list)
        .child(region(
            move || editor.get(),
            move |target| {
                target.map(|target| editor::screen(context, service, target, close_editor))
            },
        ))
        .child(region(
            move || dialogs.deliveries.get(),
            move |target| {
                target.map(|target| {
                    deliveries::screen(context, service, target, move || {
                        dialogs.deliveries.set(None)
                    })
                })
            },
        ));
    settings_page_container(settings_section(
        "scheduled-tasks",
        Text::from("Scheduled tasks"),
        body,
    ))
    .into_element()
}

fn default_environment(view: &SettingsScopeView) -> Option<EnvironmentId> {
    view.selected
        .representative
        .as_ref()
        .or_else(|| view.selected.connected.first())
        .map(|entry| entry.environment_id.clone())
}

fn scoped_task(
    queries: Stored<TaskQueries>,
    view: &SettingsScopeView,
    environment: &EnvironmentId,
    id: &ScheduledTaskId,
) -> Option<ScheduledTask> {
    queries.with(|queries| {
        let data = queries
            .iter()
            .find(|(key, _)| key == environment)?
            .1
            .get()
            .value?;
        data.tasks
            .iter()
            .find(|task| {
                &task.id == id && view.scope.contains_project(environment, &task.project_id)
            })
            .cloned()
    })
}

fn message(title: &'static str, description: impl Into<Text>, first: bool) -> impl IntoElement {
    let description = description.into();
    let row =
        SettingsRowProps::titled("", Text::from(title)).description(move || description.clone());
    settings_row(if first { row.first() } else { row })
}

#[allow(clippy::too_many_arguments)]
fn environment_rows(
    context: SettingsContext,
    service: Stored<Services>,
    pending: Pending,
    dialogs: TaskDialogs,
    view: &SettingsScopeView,
    environment: &ScopeEnvironment,
    query: Option<&QueryState<Rc<ScheduledTaskListResult>>>,
    linked: Option<&ScheduledTaskId>,
) -> AnyElement {
    let Some(query) = query else {
        return message(
            "Environment disconnected",
            Text::content(tr(
                "Reconnect {name} to view its scheduled tasks.",
                &[("name", t3_i18n::Value::Text(environment.label.clone()))],
            )),
            true,
        )
        .into_element();
    };
    if let Some(error) = &query.error {
        return message(
            "Could not load scheduled tasks",
            Text::content(error.clone()),
            true,
        )
        .into_element();
    }
    let Some(data) = &query.value else {
        return settings_row(
            SettingsRowProps::titled("", Text::from("Loading scheduled tasks")).first(),
        )
        .into_element();
    };
    let id = &environment.environment_id;
    let tasks: Vec<_> = data
        .tasks
        .iter()
        .filter(|task| view.scope.contains_project(id, &task.project_id))
        .collect();
    let missing_link = linked.is_some_and(|linked| !tasks.iter().any(|task| &task.id == linked));
    let time_zone = data
        .time_zone
        .as_ref()
        .and_then(Option::as_ref)
        .map(|zone| zone.0.as_str());
    let mut rows = nsh_core::prelude::view();
    if missing_link {
        rows = rows.child(message(
            "Task unavailable",
            "This task was deleted or belongs to a different project. Check your project filter.",
            true,
        ));
    }
    if tasks.is_empty() {
        return rows
            .child(message(
                "No scheduled tasks",
                "No tasks match this environment and project selection.",
                !missing_link,
            ))
            .into_element();
    }
    for (index, task) in tasks.into_iter().enumerate() {
        rows = rows.child(task_row(
            context,
            service,
            pending,
            dialogs,
            id.clone(),
            task,
            time_zone,
            index == 0 && !missing_link,
        ));
    }
    rows.into_element()
}

#[allow(clippy::too_many_arguments)]
fn task_row(
    context: SettingsContext,
    service: Stored<Services>,
    pending: Pending,
    dialogs: TaskDialogs,
    environment: EnvironmentId,
    task: &ScheduledTask,
    time_zone: Option<&str>,
    first: bool,
) -> impl IntoElement {
    let target = stored(EditorTarget {
        environment,
        task: Some(Rc::new(task.clone())),
        thread: None,
    });
    let id = stored(task.id.clone());
    let disabled = move || {
        context.revision();
        target.with(|target| {
            pending.with(|pending| pending.contains(&(target.environment.clone(), id.get())))
                || !service.with(|service| service.0.can_manage_tasks(&target.environment))
        })
    };
    let act = move |action, prompt: Option<(String, ConfirmDialogVariant)>| {
        if disabled() {
            return;
        }
        let environment = target.with(|target| target.environment.clone());
        let key = (environment.clone(), id.get());
        let service = service.get();
        let work = if let Some((message, variant)) = prompt {
            let Some(view) = context.view() else {
                return;
            };
            let Some(answer) = request_confirm_dialog(
                message,
                Some(ConfirmDialogOptions {
                    variant,
                    initial_focus: Some(ConfirmDialogInitialFocus::Cancel),
                }),
            ) else {
                return;
            };
            let scope = view.search.clone();
            let selected = target.with(|target| target.task.clone());
            let Some(task) = selected else { return };
            let scoped_environment = environment.clone();
            let project = task.project_id.clone();
            let confirmation = async move {
                if !answer.await {
                    return Err(ClientError::Cancelled);
                }
                if !context.view().is_some_and(|view| {
                    view.search == scope
                        && view.scope.contains_project(&scoped_environment, &project)
                }) {
                    return Err(ClientError::SessionChanged);
                }
                Ok(())
            }
            .boxed_local();
            service
                .0
                .task_action_after(environment, &task, action, confirmation)
        } else {
            service.0.task_action(environment, action)
        };
        pending.update(|pending| {
            pending.insert(key.clone());
        });
        context.spawn(async move {
            let result = work.await;
            if let Some(mut keys) = pending.try_get() {
                keys.remove(&key);
                pending.try_set(keys);
            }
            action_error("Could not update scheduled task", result);
        });
    };
    let name = stored(task.title.0.clone());
    let enabled = task.enabled;
    let is_webhook = matches!(task.schedule, ScheduledTaskSchedule::Webhook(_));
    let deliveries = stored(deliveries::Target {
        environment: target.with(|target| target.environment.clone()),
        id: task.id.clone(),
        project: task.project_id.clone(),
        title: task.title.0.clone(),
    });
    let control = move || {
        let scoped_label = |label| format!("{} {}", t(label), name.get());
        let prompt = move |message| tr(message, &[("title", t3_i18n::Value::Text(name.get()))]);
        view()
            .app_class(tw("flex flex-row items-center gap-2"))
            .child(switch(
                scoped_label("Enable"),
                ControlState {
                    checked: enabled.into(),
                    disabled: Prop::bind(disabled),
                    ..Default::default()
                },
                SwitchSize::Sm,
                move |enabled| {
                    act(
                        ScheduledTaskAction::SetEnabled {
                            id: id.get(),
                            enabled,
                        },
                        None,
                    )
                },
            ))
            .child(button(
                ButtonContent::Icon {
                    icon: Icon::Pencil,
                    label: scoped_label("Edit"),
                },
                ButtonVariant::Ghost,
                ButtonSize::IconSm,
                disabled,
                move || dialogs.editor.set(Some(target.get())),
            ))
            .child(is_webhook.then(|| {
                button(
                    ButtonContent::Icon {
                        icon: Icon::Inbox,
                        label: scoped_label("Deliveries for"),
                    },
                    ButtonVariant::Ghost,
                    ButtonSize::IconSm,
                    disabled,
                    move || dialogs.deliveries.set(Some(deliveries.get())),
                )
            }))
            .child((!is_webhook).then(|| {
                button(
                    ButtonContent::Icon {
                        icon: Icon::Play,
                        label: scoped_label("Run now"),
                    },
                    ButtonVariant::Ghost,
                    ButtonSize::IconSm,
                    disabled,
                    move || {
                        act(
                            ScheduledTaskAction::RunNow(id.get()),
                            Some((
                                prompt("Run \"{title}\" now?"),
                                ConfirmDialogVariant::Default,
                            )),
                        )
                    },
                )
            }))
            .child(button(
                ButtonContent::Icon {
                    icon: Icon::Trash2,
                    label: scoped_label("Delete"),
                },
                ButtonVariant::DestructiveOutline,
                ButtonSize::IconSm,
                disabled,
                move || {
                    act(
                        ScheduledTaskAction::Delete(id.get()),
                        Some((
                            prompt("Delete \"{title}\"?"),
                            ConfirmDialogVariant::Destructive,
                        )),
                    )
                },
            ))
    };
    let status = schedule_status(task, time_zone);
    let prompt = task.prompt.0.clone();
    let nav = navigator();
    let thread = task
        .thread_id
        .as_ref()
        .filter(|_| {
            !matches!(
                task.thread_mode,
                Some(Some(
                    t3_contracts::scheduled_task::ScheduledTaskThreadMode::NewThread
                ))
            )
        })
        .map(|thread| ThreadKey {
            environment: target.with(|target| target.environment.clone()),
            thread: thread.clone(),
        });
    let row = SettingsRowProps::titled("", Text::content(task.title.0.clone()))
        .description(move || Text::content(prompt.clone()))
        .status(move || Some(Text::content(status.clone())))
        .control(control);
    let row = if let Some(key) = thread {
        row.children(move || {
            let key = key.clone();
            button(
                ButtonContent::Label(t("Open thread")),
                ButtonVariant::Link,
                ButtonSize::Sm,
                || false,
                move || nav.open(Route::Thread(key.clone())),
            )
        })
    } else {
        row
    };
    settings_row(if first { row.first() } else { row })
}

pub(crate) fn schedule_status(task: &ScheduledTask, time_zone: Option<&str>) -> String {
    let schedule = match &task.schedule {
        ScheduledTaskSchedule::Interval(interval) if interval.every_ms % 60_000 == 0 => {
            format!("Every {} min", interval.every_ms / 60_000)
        }
        ScheduledTaskSchedule::Interval(interval) => {
            format!("Every {:.0} sec", interval.every_ms as f64 / 1000.0)
        }
        ScheduledTaskSchedule::FixedTime(schedule) => {
            let days = schedule
                .weekdays
                .as_ref()
                .and_then(Option::as_ref)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let label = match days {
                [] | [0, 1, 2, 3, 4, 5, 6] => "Daily".to_owned(),
                [1, 2, 3, 4, 5] => "Weekdays".to_owned(),
                days => days
                    .iter()
                    .filter_map(|day| {
                        usize::try_from(*day)
                            .ok()
                            .and_then(|day| editor::WEEKDAYS.get(day))
                    })
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            let zone = time_zone.map(|zone| format!(" {zone}")).unwrap_or_default();
            format!("{label} at {}{zone}", schedule.time_of_day.0)
        }
        ScheduledTaskSchedule::Once(schedule) => format!("Once, {}", schedule.run_at.0),
        ScheduledTaskSchedule::Webhook(_) => "On webhook".to_owned(),
    };
    let status = task.blocked_by_policy.clone().unwrap_or_else(|| {
        if !task.enabled {
            return "Paused".to_owned();
        }
        if matches!(task.schedule, ScheduledTaskSchedule::Webhook(_)) {
            return "Listening".to_owned();
        }
        task.next_run_at.as_ref().map_or_else(
            || "Not scheduled".to_owned(),
            |date| format!("Next run {}", date.0),
        )
    });
    let run = match task.last_run_status {
        ScheduledTaskRunStatus::Never => "",
        ScheduledTaskRunStatus::Running => " · Running",
        ScheduledTaskRunStatus::Succeeded => " · Succeeded",
        ScheduledTaskRunStatus::Failed => " · Failed",
    };
    let error = task
        .last_run_error
        .as_ref()
        .map(|error| format!(" · {error}"))
        .unwrap_or_default();
    format!("{schedule} · {status}{run}{error}")
}
