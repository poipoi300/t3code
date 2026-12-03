mod destinations;
mod filters;
mod validation;

use std::{collections::BTreeSet, rc::Rc};

use futures::FutureExt;
use jiff::tz::TimeZone;

use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ScheduledTaskAction,
    services::settings::{
        scope::settings_scope_environment_label, scoped::resolve_project_settings,
    },
    types::{EnvironmentId, ProjectId, ThreadId, ThreadKey},
    view_logic::shell::search::fold_query,
};
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    model_selection::ModelSelection,
    orchestration_project::OrchestrationProjectShell,
    orchestration_v2::{
        OrchestrationV2ThreadLaunchWorkspaceStrategy as Workspace, OrchestrationV2ThreadShell,
        ThreadLaunchWorkspaceStrategyExistingWorktree, ThreadLaunchWorkspaceStrategyRoot,
        ThreadLaunchWorkspaceStrategyWorktree,
    },
    provider_policy::{ProviderInteractionMode, RuntimeMode},
    scheduled_task::*,
    server::{ServerConfig, ServerProviderAuthStatus, ServerProviderAvailability},
};

use super::{EditorTarget, Services, ThreadTarget, action_error, observe, task_query};
use crate::{
    i18n::{Text, t},
    screens::settings::shell::{SettingsContext, region},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        confirm::{
            ConfirmDialogInitialFocus, ConfirmDialogOptions, ConfirmDialogVariant,
            request_confirm_dialog,
        },
        dialog::{
            PopupOptions, dialog, dialog_description, dialog_footer, dialog_header, dialog_panel,
            dialog_popup, dialog_title,
        },
        select::{SelectItem, SelectProps, Size, Value, select},
        switch::{ControlState, SwitchSize, switch},
    },
};

use filters::FilterRows;
use validation::{is_webhook_dedupe_template, local_run_at, once_run_at, parse_date};

pub(super) const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

type Options = Vec<(String, String)>;

#[derive(Clone, PartialEq)]
struct Catalog {
    config: Option<Rc<ServerConfig>>,
    projects: Vec<OrchestrationProjectShell>,
    threads: Vec<OrchestrationV2ThreadShell>,
}

impl Catalog {
    fn provider_disabled(&self, selection: &ModelSelection) -> bool {
        self.config
            .iter()
            .flat_map(|config| &config.providers.0)
            .any(|provider| provider.instance_id == selection.instance_id && !provider.enabled)
    }

    fn options(&self, current: Option<&ModelSelection>) -> Vec<(ModelSelection, String, bool)> {
        let mut result: Vec<_> = self
            .config
            .iter()
            .flat_map(|config| &config.providers.0)
            .filter(|provider| {
                provider.enabled
                    && provider.installed
                    && provider.auth.status != ServerProviderAuthStatus::Unauthenticated
                    && provider.availability != Some(Some(ServerProviderAvailability::Unavailable))
            })
            .flat_map(|provider| {
                provider
                    .models
                    .iter()
                    .filter(|model| model.is_legacy != Some(Some(true)))
                    .map(|model| {
                        (
                            ModelSelection {
                                instance_id: provider.instance_id.clone(),
                                model: model.slug.0.clone(),
                                options: None,
                            },
                            format!(
                                "{} · {}",
                                provider
                                    .display_name
                                    .as_ref()
                                    .and_then(Option::as_ref)
                                    .map_or(provider.instance_id.0.as_str(), |name| name
                                        .0
                                        .as_str(),),
                                model.name.0
                            ),
                            model.is_default == Some(Some(true)),
                        )
                    })
            })
            .collect();
        if let Some(current) = current.filter(|current| !self.provider_disabled(current))
            && !result
                .iter()
                .any(|(model, _, _)| model_key(model) == model_key(current))
        {
            result.push((
                current.clone(),
                format!("{} · {}", current.instance_id.0, current.model),
                false,
            ));
        }
        result
    }

    fn default_model(&self, project: &ProjectId) -> Option<ModelSelection> {
        let config = self.config.as_ref()?;
        let settings = Rc::new(config.settings.clone());
        let effective = resolve_project_settings(&settings, Some(project));
        let models = self.options(None);
        for candidate in [
            effective.settings.default_model_selection.as_ref(),
            settings.default_model_selection.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if models
                .iter()
                .any(|(model, _, _)| model_key(model) == model_key(candidate))
            {
                return Some(candidate.clone());
            }
        }
        models
            .iter()
            .find(|(_, _, default)| *default)
            .or_else(|| models.first())
            .map(|(model, _, _)| model.clone())
    }
}

fn model_key(model: &ModelSelection) -> String {
    format!("{}:{}", model.instance_id.0, model.model)
}

#[derive(Clone, Copy)]
struct Draft {
    title: Signal<String>,
    prompt: Signal<String>,
    enabled: Signal<bool>,
    project: Signal<String>,
    model: Signal<String>,
    thread: Signal<String>,
    destination: Signal<String>,
    workspace: Signal<String>,
    base_ref: Signal<String>,
    start_from_origin: Signal<bool>,
    checkout: Signal<String>,
    schedule: Signal<String>,
    interval: Signal<String>,
    clock: Signal<String>,
    weekdays: Signal<BTreeSet<i64>>,
    run_date: Signal<String>,
    run_time: Signal<String>,
    saved_run_at: Stored<Option<String>>,
    twelve_hour: bool,
    webhook: WebhookDraft,
}

#[derive(Clone, Copy)]
struct WebhookDraft {
    signature: Signal<bool>,
    header: Signal<String>,
    encoding: Signal<String>,
    prefix: Signal<String>,
    secret: Signal<String>,
    age: Signal<String>,
    replay: Signal<String>,
    coalesce: Signal<String>,
    window: Signal<String>,
    filters: FilterRows,
}

impl Draft {
    fn new(task: Option<&ScheduledTask>, zone: &TimeZone, twelve_hour: bool) -> Self {
        let schedule = task.map(|task| &task.schedule);
        let saved_run_at = match schedule {
            Some(ScheduledTaskSchedule::Once(once)) => Some(once.run_at.0.clone()),
            _ => None,
        };
        let local = saved_run_at
            .as_deref()
            .and_then(|saved| local_run_at(saved, zone));
        let workspace = task.map(|task| &task.workspace_strategy);
        Self {
            title: signal(task.map_or_else(String::new, |task| task.title.0.clone())),
            prompt: signal(task.map_or_else(String::new, |task| task.prompt.0.clone())),
            enabled: signal(task.is_none_or(|task| task.enabled)),
            project: signal(task.map_or_else(String::new, |task| task.project_id.0.clone())),
            model: signal(task.map_or_else(String::new, |task| model_key(&task.model_selection))),
            thread: signal(
                task.and_then(|task| task.thread_id.as_ref())
                    .map_or_else(String::new, |id| id.0.clone()),
            ),
            destination: signal(
                match task
                    .map(thread_mode)
                    .unwrap_or(ScheduledTaskThreadMode::NewThread)
                {
                    ScheduledTaskThreadMode::NewThread => "new",
                    ScheduledTaskThreadMode::Continue => "continue",
                    ScheduledTaskThreadMode::FreshSession => "fresh",
                }
                .into(),
            ),
            workspace: signal(
                match workspace {
                    Some(Workspace::Root(_)) => "root",
                    Some(Workspace::ExistingWorktree(_)) => "existing",
                    _ => "worktree",
                }
                .into(),
            ),
            base_ref: signal(match workspace {
                Some(Workspace::Worktree(worktree)) => worktree.base_ref.0.clone(),
                _ => "main".into(),
            }),
            start_from_origin: signal(match workspace {
                Some(Workspace::Worktree(worktree)) => {
                    worktree.start_from_origin == Some(Some(true))
                }
                _ => true,
            }),
            checkout: signal(match workspace {
                Some(Workspace::ExistingWorktree(worktree)) => worktree.worktree_path.0.clone(),
                _ => String::new(),
            }),
            schedule: signal(
                match schedule {
                    Some(ScheduledTaskSchedule::Interval(_)) => "interval",
                    Some(ScheduledTaskSchedule::Once(_)) => "once",
                    Some(ScheduledTaskSchedule::Webhook(_)) => "webhook",
                    _ => "fixed",
                }
                .into(),
            ),
            interval: signal(match schedule {
                Some(ScheduledTaskSchedule::Interval(interval)) => {
                    (interval.every_ms as f64 / 60_000.0).max(1.0).to_string()
                }
                _ => "15".into(),
            }),
            clock: signal(match schedule {
                Some(ScheduledTaskSchedule::FixedTime(fixed)) => {
                    format!("{:0>5}", fixed.time_of_day.0)
                }
                _ => "09:00".into(),
            }),
            weekdays: signal(match schedule {
                Some(ScheduledTaskSchedule::FixedTime(fixed)) => fixed
                    .weekdays
                    .as_ref()
                    .and_then(Option::as_ref)
                    .filter(|days| !days.is_empty())
                    .map_or_else(|| (0..7).collect(), |days| days.iter().copied().collect()),
                _ => (1..6).collect(),
            }),
            run_date: signal(local.map_or_else(String::new, |local| local.date().to_string())),
            run_time: signal(
                local.map_or_else(String::new, |local| local.strftime("%H:%M").to_string()),
            ),
            saved_run_at: stored(saved_run_at.filter(|_| local.is_some())),
            twelve_hour,
            webhook: WebhookDraft::new(match schedule {
                Some(ScheduledTaskSchedule::Webhook(webhook)) => Some(webhook),
                _ => None,
            }),
        }
    }

    fn unbind(self) {
        if self.thread.get_untracked().is_empty() {
            return;
        }
        self.thread.set(String::new());
        if self
            .workspace
            .with_untracked(|workspace| workspace == "root")
        {
            self.workspace.set("worktree".into());
            self.start_from_origin.set(true);
        }
    }

    fn workspace(self, task: Option<&ScheduledTask>) -> Result<Workspace, &'static str> {
        let branch = task.and_then(|task| match &task.workspace_strategy {
            Workspace::Root(root) => root.branch.clone(),
            Workspace::ExistingWorktree(worktree) => worktree.branch.clone(),
            Workspace::Worktree(worktree) => worktree.branch.clone(),
        });
        Ok(match self.workspace.get_untracked().as_str() {
            "root" => Workspace::Root(Box::new(ThreadLaunchWorkspaceStrategyRoot { branch })),
            "existing" => Workspace::ExistingWorktree(Box::new(
                ThreadLaunchWorkspaceStrategyExistingWorktree {
                    worktree_path: nonempty(&self.checkout.get_untracked())
                        .ok_or("Enter the checkout path.")?,
                    branch,
                },
            )),
            _ => Workspace::Worktree(Box::new(ThreadLaunchWorkspaceStrategyWorktree {
                base_ref: nonempty(&self.base_ref.get_untracked())
                    .unwrap_or_else(|| TrimmedNonEmptyString("main".into())),
                branch: None,
                start_from_origin: Some(Some(self.start_from_origin.get_untracked())),
            })),
        })
    }

    fn schedule(
        self,
        task: Option<&ScheduledTask>,
        catalog: &Catalog,
        time_zone: &TimeZone,
    ) -> Result<ScheduledTaskUpsertSchedule, &'static str> {
        Ok(match self.schedule.get_untracked().as_str() {
            "interval" => {
                let ms = self
                    .interval
                    .get_untracked()
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .map(|minutes| (minutes * 60_000.0).round())
                    .filter(|&ms| (60_000.0..=9_007_199_254_740_991.0).contains(&ms))
                    .ok_or("Enter an interval of at least one minute.")?;
                ScheduledTaskUpsertSchedule::Interval(Box::new(ScheduledTaskScheduleInterval {
                    every_ms: ms as i64,
                }))
            }
            "once" => {
                if !supports_once(catalog) {
                    return Err("This environment does not support one-time schedules.");
                }
                let run_at = once_run_at(
                    &self.run_date.get_untracked(),
                    self.run_time.with_untracked(|time| {
                        if self.twelve_hour && self.saved_run_at.with(|saved| saved.is_none()) {
                            parse_twelve_hour_time(time)
                        } else {
                            parse_run_time(time)
                        }
                    }),
                    self.saved_run_at.get().as_deref(),
                    time_zone,
                )?;
                ScheduledTaskUpsertSchedule::Once(Box::new(ScheduledTaskScheduleOnce { run_at }))
            }
            "webhook" => {
                if self.enabled.get_untracked() && webhook_denied(catalog) {
                    return Err("This environment's policy blocks webhook tasks.");
                }
                ScheduledTaskUpsertSchedule::Webhook(Box::new(self.webhook.schedule(task)?))
            }
            _ => {
                let time = self
                    .clock
                    .with_untracked(|clock| parse_run_time(clock))
                    .ok_or("Enter a time of day in HH:MM format.")?;
                let days = self.weekdays.get_untracked();
                ScheduledTaskUpsertSchedule::FixedTime(Box::new(ScheduledTaskScheduleFixedTime {
                    time_of_day: TrimmedNonEmptyString(time.0.format("%H:%M").to_string()),
                    weekdays: (!days.is_empty() && days.len() < 7)
                        .then(|| Some(days.into_iter().collect())),
                }))
            }
        })
    }
}

impl WebhookDraft {
    fn new(schedule: Option<&ScheduledTaskScheduleWebhook>) -> Self {
        let signature = schedule.and_then(|schedule| schedule.signature.as_ref());
        let dedupe = schedule.and_then(|schedule| schedule.dedupe.as_ref()?.as_ref());
        Self {
            signature: signal(signature.is_some()),
            header: signal(signature.map_or_else(
                || "x-hub-signature-256".into(),
                |signature| signature.header.0.clone(),
            )),
            encoding: signal(
                if signature.is_some_and(|signature| {
                    signature.encoding == ScheduledTaskWebhookSignatureEncoding::Base64
                }) {
                    "base64"
                } else {
                    "hex"
                }
                .into(),
            ),
            prefix: signal(
                signature.map_or_else(|| "sha256=".into(), |signature| signature.prefix.clone()),
            ),
            secret: signal(String::new()),
            age: signal(
                schedule
                    .and_then(|schedule| schedule.max_delivery_age_minutes.flatten())
                    .map_or_else(String::new, |age| age.to_string()),
            ),
            replay: signal(
                dedupe
                    .and_then(|dedupe| dedupe.replay_key.clone().flatten())
                    .unwrap_or_default(),
            ),
            coalesce: signal(
                dedupe
                    .and_then(|dedupe| dedupe.coalesce_key.clone().flatten())
                    .unwrap_or_default(),
            ),
            window: signal(
                dedupe
                    .and_then(|dedupe| dedupe.coalesce_window_seconds.flatten())
                    .map_or_else(String::new, |seconds| seconds.to_string()),
            ),
            filters: FilterRows::new(
                schedule
                    .and_then(|schedule| schedule.filters.as_ref()?.as_deref())
                    .unwrap_or_default(),
            ),
        }
    }

    fn schedule(
        self,
        task: Option<&ScheduledTask>,
    ) -> Result<ScheduledTaskUpsertScheduleWebhook, &'static str> {
        let signature = if self.signature.get_untracked() {
            let header =
                nonempty(&self.header.get_untracked()).ok_or("Enter the signature header.")?;
            let secret = nonempty(&self.secret.get_untracked());
            if secret.is_none()
                && !task.is_some_and(|task| {
                    task.webhook
                        .as_ref()
                        .and_then(Option::as_ref)
                        .is_some_and(|endpoint| endpoint.has_secret)
                })
            {
                return Err("Enter a signing secret.");
            }
            let encoding = if self.encoding.with_untracked(|value| value == "base64") {
                ScheduledTaskWebhookSignatureEncoding::Base64
            } else {
                ScheduledTaskWebhookSignatureEncoding::Hex
            };
            Some(ScheduledTaskUpsertScheduleWebhookSignature {
                header,
                encoding,
                prefix: self.prefix.get_untracked(),
                secret: secret.map(Some),
                secret_ref: None,
            })
        } else {
            None
        };
        let age = integer(self.age, 1, MAX_WEBHOOK_DELIVERY_AGE_MINUTES)
            .map_err(|()| "Enter a valid maximum delivery age in whole minutes.")?;
        let window = integer(self.window, 10, 3600)
            .map_err(|()| "Enter a coalesce window between 10 and 3600 seconds.")?;
        let replay_key = nonempty(&self.replay.get_untracked()).map(|value| value.0);
        let coalesce_key = nonempty(&self.coalesce.get_untracked()).map(|value| value.0);
        if [&replay_key, &coalesce_key]
            .into_iter()
            .flatten()
            .any(|key| !is_webhook_dedupe_template(key))
        {
            return Err("Use a valid request template for the replay and coalesce keys.");
        }
        Ok(ScheduledTaskUpsertScheduleWebhook {
            signature: Some(signature),
            max_delivery_age_minutes: Some(age),
            dedupe: Some(Some(ScheduledTaskWebhookDedupe {
                replay_key: replay_key.map(Some),
                coalesce_key: coalesce_key.map(Some),
                coalesce_window_seconds: window.map(Some),
            })),
            filters: self.filters.edited()?.map(Some),
        })
    }
}

fn nonempty(value: &str) -> Option<TrimmedNonEmptyString> {
    let value = t3_contracts::wire::trim_js(value);
    (!value.is_empty()).then(|| TrimmedNonEmptyString(value.into()))
}

fn integer(value: Signal<String>, min: i64, max: i64) -> Result<Option<i64>, ()> {
    let value = value.get_untracked();
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let value = value.parse().map_err(|_| ())?;
    (min..=max)
        .contains(&value)
        .then_some(Some(value))
        .ok_or(())
}

fn thread_mode(task: &ScheduledTask) -> ScheduledTaskThreadMode {
    task.thread_mode.clone().flatten().unwrap_or_else(|| {
        if task.thread_id.is_some() {
            ScheduledTaskThreadMode::Continue
        } else {
            ScheduledTaskThreadMode::NewThread
        }
    })
}

fn supports_once(catalog: &Catalog) -> bool {
    catalog
        .config
        .as_ref()
        .is_some_and(|config| config.environment.capabilities.one_time_schedules == Some(true))
}

fn offers_once(catalog: &Catalog, task: Option<&ScheduledTask>) -> bool {
    supports_once(catalog)
        || task.is_some_and(|task| matches!(task.schedule, ScheduledTaskSchedule::Once(_)))
}

fn offers_thread_modes(catalog: &Catalog) -> bool {
    catalog.config.as_ref().is_some_and(|config| {
        config.environment.capabilities.scheduled_task_thread_modes == Some(true)
    })
}

fn webhook_denied(catalog: &Catalog) -> bool {
    catalog.config.as_ref().and_then(|config| {
        config
            .managed_policy
            .as_ref()?
            .limits
            .as_ref()?
            .webhook_tasks
    }) == Some(false)
}

fn catalog(
    context: SettingsContext,
    service: Stored<Services>,
    environment: &EnvironmentId,
    current: Option<&ScheduledTask>,
    bound_project: Option<&ProjectId>,
) -> Catalog {
    context.revision();
    let view = context.view();
    let selected = view.as_ref().and_then(|view| {
        view.selected
            .connected
            .iter()
            .find(|entry| &entry.environment_id == environment)
    });
    let store = service.with(|service| service.0.store());
    let snapshot = store.snapshot();
    let shell = snapshot
        .environments
        .get(environment)
        .and_then(|entry| entry.shell.snapshot.as_ref());
    let mut projects = shell
        .iter()
        .flat_map(|shell| &shell.projects)
        .filter(|project| {
            view.as_ref().is_some_and(|view| {
                view.scope.contains_project(environment, &project.id)
                    && (project
                        .archived_at
                        .as_ref()
                        .and_then(Option::as_ref)
                        .is_none()
                        || view.scope.is_project_scope()
                        || current.is_some_and(|task| task.project_id == project.id)
                        || bound_project == Some(&project.id))
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    projects.sort_by_key(|project| {
        (
            project
                .archived_at
                .as_ref()
                .and_then(Option::as_ref)
                .is_some(),
            project
                .pinned_at
                .as_ref()
                .and_then(Option::as_ref)
                .is_none(),
        )
    });
    let mut threads = shell
        .iter()
        .flat_map(|shell| &shell.threads)
        .filter(|thread| {
            thread.archived_at.is_none()
                && !t3_client::view_logic::shell::sidebar::is_hidden_thread(&thread.lineage)
        })
        .cloned()
        .collect::<Vec<_>>();
    threads.sort_by(|left, right| {
        right
            .updated_at
            .0
            .cmp(&left.updated_at.0)
            .then_with(|| left.id.cmp(&right.id))
    });
    Catalog {
        config: selected.and_then(|entry| entry.config.clone()),
        projects,
        threads,
    }
}

pub(super) fn screen(
    context: SettingsContext,
    service: Stored<Services>,
    target: EditorTarget,
    close: impl Fn() + Copy + 'static,
) -> AnyElement {
    let locale = locale_settings();
    let zone_name = locale.time_zone;
    let zone = stored(TimeZone::get(zone_name.as_str()).unwrap_or(TimeZone::UTC));
    let draft = Draft::new(
        target.task.as_deref(),
        &zone.get(),
        locale.hour_cycle.twelve_hour(),
    );
    let thread = stored(target.thread);
    let thread_bound = thread.with(|thread| thread.is_some());
    if let Some(thread) = thread.get() {
        draft.project.set(thread.project.0.clone());
        if draft.destination.with_untracked(|value| value == "new") {
            draft.destination.set("continue".into());
        }
    }
    let task = stored(target.task);
    let environment = signal(target.environment);
    let editing = task.get().is_some();
    let saving = signal(false);
    let error = signal(None::<Text>);
    let open = signal(true);
    let machine_context = computed(move || {
        let id = environment.get();
        let bound = thread.get();
        task.with(|task| {
            catalog(
                context,
                service,
                &id,
                task.as_deref(),
                bound.as_ref().map(|thread| &thread.project),
            )
        })
    });
    let query = signal(None);
    let lease = region(
        move || environment.get(),
        move |id| {
            let data = task_query(service, &id, move || {
                context.revision();
            });
            effect(move || query.set(Some(data.get())));
            view()
        },
    );
    let live_task = computed(move || {
        let editing = task.get()?;
        let snapshot = query.get()?.value?;
        snapshot
            .tasks
            .iter()
            .find(|row| {
                row.id == editing.id
                    && thread.with(|thread| {
                        thread.as_ref().is_none_or(|thread| {
                            row.thread_id.as_ref() == Some(&thread.key.thread)
                                && row.project_id == thread.project
                                && row.created_at == editing.created_at
                        })
                    })
            })
            .cloned()
            .map(Rc::new)
    });
    let actions = EditorActions {
        context,
        service,
        environment,
        thread,
        live_task,
        rotated_from: signal(None),
        saving,
    };
    let project = computed(move || {
        let current = draft.project.get();
        let catalog = machine_context.get();
        let project = if current.is_empty() {
            catalog.projects.first()
        } else {
            catalog
                .projects
                .iter()
                .find(|project| project.id.0 == current)
        };
        project.map(|project| project.id.clone())
    });
    let model = computed(move || {
        let id = draft.model.get();
        let catalog = machine_context.get();
        let source = task
            .get()
            .map(|task| task.model_selection.clone())
            .filter(|source| !catalog.provider_disabled(source));
        if let Some(source) = source.as_ref().filter(|source| model_key(source) == id) {
            return Some(source.clone());
        }
        catalog
            .options(source.as_ref())
            .into_iter()
            .find(|(selection, _, _)| model_key(selection) == id)
            .map(|(selection, _, _)| selection)
            .or_else(|| catalog.default_model(&project.get()?))
    });
    let disabled = move || {
        context.revision();
        let id = environment.get();
        saving.get()
            || machine_context.get().config.is_none()
            || !service.with(|service| service.0.can_manage_tasks(&id))
            || query.with(|query| {
                query.as_ref().is_none_or(|query| {
                    query.error.is_some()
                        || query.value.is_none()
                        || (editing && live_task.with(Option::is_none))
                })
            })
    };
    let submit = move || {
        if disabled() {
            return;
        }
        if !actions.target_is_current() {
            action_error(
                "Could not save scheduled task",
                Err(ClientError::SessionChanged),
            );
            return;
        }
        let target = thread.get();
        let id = environment.get_untracked();
        let catalog = machine_context.get_untracked();
        let source = service.with(|service| service.0.source());
        let task = task.get();
        let request: Result<_, &'static str> = (|| {
            let live_task = live_task.get_untracked();
            let title = nonempty(&draft.title.get_untracked()).ok_or("Enter a title.")?;
            let prompt = nonempty(&draft.prompt.get_untracked()).ok_or("Enter a prompt.")?;
            let project_id = project.get_untracked().ok_or("Choose a project.")?;
            let model_selection = model.get_untracked().ok_or("Choose a model.")?;
            let thread_mode = match draft.destination.get_untracked().as_str() {
                "continue" => ScheduledTaskThreadMode::Continue,
                "fresh" => ScheduledTaskThreadMode::FreshSession,
                _ => ScheduledTaskThreadMode::NewThread,
            };
            let thread_id = if let Some(thread) = target.as_ref() {
                Some(thread.key.thread.clone())
            } else {
                match thread_mode {
                    ScheduledTaskThreadMode::NewThread if offers_thread_modes(&catalog) => None,
                    _ => nonempty(&draft.thread.get_untracked()).map(|id| ThreadId(id.0)),
                }
            };
            let mode = task
                .as_ref()
                .map_or(RuntimeMode::FullAccess, |task| task.runtime_mode);
            let ceiling = catalog.config.as_ref().and_then(|config| {
                config
                    .managed_policy
                    .as_ref()?
                    .limits
                    .as_ref()?
                    .max_runtime_mode
            });
            let runtime_mode = ceiling
                .filter(|ceiling| runtime_rank(*ceiling) < runtime_rank(mode))
                .unwrap_or(mode);
            Ok(ScheduledTaskUpsertInput {
                id: task.as_ref().map(|task| Some(task.id.clone())),
                require_existing: task.as_ref().map(|_| Some(true)),
                command_id: None,
                title,
                prompt,
                enabled: draft.enabled.get_untracked(),
                schedule: draft.schedule(live_task.as_deref(), &catalog, &zone.get())?,
                project_id,
                thread_id: Some(thread_id),
                thread_mode: offers_thread_modes(&catalog).then_some(Some(thread_mode)),
                workspace_strategy: draft.workspace(task.as_deref())?,
                model_selection,
                runtime_mode,
                interaction_mode: task
                    .as_ref()
                    .map_or(ProviderInteractionMode::Default, |task| {
                        task.interaction_mode
                    }),
                created_by: None,
                creation_source: Some(Some(source)),
            })
        })();
        let input = match request {
            Ok(input) => input,
            Err(reason) => {
                error.set(Some(Text::from(reason)));
                return;
            }
        };
        let saving_webhook = matches!(input.schedule, ScheduledTaskUpsertSchedule::Webhook(_));
        saving.set(true);
        error.set(None);
        let call = service.with(|service| {
            service
                .0
                .task_action(id, ScheduledTaskAction::Save(Box::new(input)))
        });
        context.spawn(async move {
            let result = call.await;
            if !saving.try_set(false) {
                return;
            }
            match result {
                Ok(()) => {
                    if open.try_set(false) {
                        close();
                    }
                }
                Err(reason) => {
                    // A webhook upsert can contain a signing secret. Do not present any raw
                    // rejection details for it.
                    if saving_webhook && let ClientError::Rejected { message, .. } = &reason {
                        let _ = error.try_set(Some(Text::from(webhook_save_error(message))));
                    } else {
                        action_error("Could not save scheduled task", Err(reason));
                    }
                }
            }
        });
    };
    let form = move || {
        let connected = region(
            move || {
                context.revision();
                context
                    .view()
                    .map(|view| {
                        view.selected
                            .connected
                            .iter()
                            .filter(|entry| {
                                service.with(|service| {
                                    service.0.can_manage_tasks(&entry.environment_id)
                                })
                            })
                            .map(|entry| {
                                (
                                    entry.environment_id.0.clone(),
                                    settings_scope_environment_label(entry, &view.all_environments),
                                )
                            })
                            .collect::<Options>()
                    })
                    .unwrap_or_default()
            },
            move |options| {
                picker(
                    "Runs on",
                    options,
                    move || environment.get().0,
                    move || thread_bound || editing || saving.get(),
                    move |next| {
                        draft.unbind();
                        draft.project.set(String::new());
                        draft.model.set(String::new());
                        draft.base_ref.set("main".into());
                        draft.checkout.set(String::new());
                        draft.start_from_origin.set(true);
                        query.set(None);
                        environment.set(EnvironmentId(next));
                    },
                )
            },
        );
        let project_picker = region(
            move || {
                machine_context
                    .get()
                    .projects
                    .iter()
                    .map(|p| (p.id.0.clone(), p.title.0.clone()))
                    .collect::<Options>()
            },
            move |options| {
                picker(
                    "Project",
                    options,
                    move || project.get().map_or_else(String::new, |p| p.0),
                    move || thread_bound || saving.get(),
                    move |next| {
                        if draft.project.with_untracked(|old| old != &next) {
                            draft.unbind();
                            draft.project.set(next);
                        }
                    },
                )
            },
        );
        let model_picker = region(
            move || {
                let task = task.get();
                machine_context
                    .get()
                    .options(task.as_ref().map(|task| &task.model_selection))
                    .into_iter()
                    .map(|(selection, label, _)| (model_key(&selection), label))
                    .collect::<Options>()
            },
            move |options| {
                picker(
                    "Model",
                    options,
                    move || {
                        model
                            .get()
                            .map_or_else(String::new, |model| model_key(&model))
                    },
                    move || saving.get(),
                    move |next| draft.model.set(next),
                )
            },
        );
        view()
            .app_class(tw("flex flex-col gap-4"))
            .child(text_field("Title", draft.title, saving, false))
            .child(text_field("Prompt", draft.prompt, saving, true))
            .child(connected)
            .child(project_picker)
            .child(schedule_fields(draft, task, machine_context, actions, zone))
            .child(if thread_bound {
                bound_destination(draft, machine_context, saving)
            } else {
                destination_fields(draft, machine_context, project, actions).into_element()
            })
            .child(workspace_fields(draft, saving))
            .child(model_picker)
            .child(setting_switch("Enabled", draft.enabled, saving))
            .child(region(
                move || machine_context.get().config.is_none(),
                |disconnected| {
                    disconnected.then(|| {
                        text(t("Reconnect this environment before saving."))
                            .app_class(tw("text-sm text-destructive"))
                    })
                },
            ))
            .child(region(
                move || {
                    editing
                        && query
                            .with(|query| query.as_ref().is_some_and(|query| query.value.is_some()))
                        && live_task.with(Option::is_none)
                },
                |missing| {
                    missing.then(|| {
                        text(t("This task is no longer available."))
                            .app_class(tw("text-sm text-destructive"))
                    })
                },
            ))
            .child(region(
                move || error.get(),
                |error| {
                    error.map(|error| {
                        text(error.resolve()).app_class(tw("text-sm text-destructive"))
                    })
                },
            ))
    };
    view()
        .child(lease)
        .child(dialog(open, move |state| {
            state.on_open_change(move |visible| {
                if !visible && !saving.get_untracked() {
                    close();
                }
            });
            dialog_popup(
                state,
                PopupOptions {
                    show_close_button: false,
                    ..PopupOptions::default()
                },
                move || {
                    let header = dialog_header(
                        state,
                        view()
                            .child(dialog_title(state, move || {
                                Text::from(if editing { "Edit task" } else { "New task" })
                            }))
                            .child(dialog_description(state, || {
                                Text::from("Run a prompt automatically on an interval, at a set time, or from a webhook.")
                            })),
                    );
                    let panel = dialog_panel(state, form());
                    let footer = dialog_footer(
                        state,
                        Default::default(),
                        view()
                            .app_class(tw("flex flex-row gap-2"))
                            .child(button(
                                ButtonContent::Label(t("Cancel")),
                                ButtonVariant::Outline,
                                ButtonSize::Sm,
                                move || saving.get(),
                                close,
                            ))
                            .child(button(
                                ButtonContent::Label(t("Save task")),
                                ButtonVariant::Default,
                                ButtonSize::Sm,
                                disabled,
                                submit,
                            )),
                    );
                    vec![header.into_element(), panel.into_element(), footer.into_element()]
                },
            )
        }))
        .into_element()
}

fn runtime_rank(mode: RuntimeMode) -> u8 {
    match mode {
        RuntimeMode::ApprovalRequired => 0,
        RuntimeMode::AutoAcceptEdits => 1,
        RuntimeMode::Auto => 2,
        RuntimeMode::FullAccess => 3,
    }
}

fn schedule_fields(
    draft: Draft,
    task: Stored<Option<Rc<ScheduledTask>>>,
    catalog: Memo<Catalog>,
    actions: EditorActions,
    zone: Stored<TimeZone>,
) -> impl IntoElement {
    let saving = actions.saving;
    let choices = region(
        move || {
            let catalog = catalog.get();
            (
                offers_once(&catalog, task.get().as_deref()),
                webhook_denied(&catalog),
            )
        },
        move |(once, denied)| {
            let mut choices = options(&[("fixed", "Fixed time"), ("interval", "Interval")]);
            if once {
                choices.extend(options(&[("once", "Once")]));
            }
            if !denied || draft.schedule.with_untracked(|value| value == "webhook") {
                choices.extend(options(&[("webhook", "Webhook")]));
            }
            picker(
                "Schedule",
                choices,
                move || draft.schedule.get(),
                move || saving.get(),
                move |next| draft.schedule.set(next),
            )
        },
    );
    view()
        .app_class(tw("flex flex-col gap-3"))
        .child(choices)
        .child(region(
            move || draft.schedule.get(),
            move |schedule| match schedule.as_str() {
                "interval" => {
                    text_field("Interval (minutes)", draft.interval, saving, false).into_element()
                }
                "once" => once_fields(draft, saving, zone).into_element(),
                "webhook" => {
                    let saved = task.with(|task| {
                        task.as_ref().is_some_and(|task| {
                            matches!(task.schedule, ScheduledTaskSchedule::Webhook(_))
                        })
                    });
                    let has_secret = task.with(|task| {
                        task.as_ref()
                            .and_then(|task| task.webhook.as_ref()?.as_ref())
                            .is_some_and(|endpoint| endpoint.has_secret)
                    });
                    webhook_fields(draft.webhook, actions, saved, has_secret).into_element()
                }
                _ => {
                    let mut days = view().app_class(tw("flex flex-row flex-wrap gap-2"));
                    for day in [1, 2, 3, 4, 5, 6, 0] {
                        let label = WEEKDAYS[day as usize];
                        days = days.child(
                            view()
                                .app_class(tw("flex flex-row items-center gap-1.5"))
                                .child(crate::ui::switch::checkbox(
                                    t(label),
                                    ControlState {
                                        checked: Prop::bind(move || {
                                            draft.weekdays.with(|days| days.contains(&day))
                                        }),
                                        disabled: Prop::bind(move || saving.get()),
                                        ..Default::default()
                                    },
                                    crate::ui::switch::CheckboxVariant::Default,
                                    move |checked| {
                                        draft.weekdays.update(|days| {
                                            if checked {
                                                days.insert(day);
                                            } else if days.len() > 1 {
                                                days.remove(&day);
                                            }
                                        })
                                    },
                                ))
                                .child(text(t(label)).app_class(tw("text-xs"))),
                        );
                    }
                    view()
                        .child(text_field("Time of day", draft.clock, saving, false))
                        .child(days)
                        .into_element()
                }
            },
        ))
}

fn parse_run_time(time: &str) -> Option<nsh_base::TimeOfDay> {
    let time = t3_contracts::wire::trim_js(time);
    if time.len() != 5 {
        return None;
    }
    let (hour, minute) = time.split_once(':')?;
    let hour = clock_number(hour)?;
    let minute = clock_number(minute)?;
    format!("{hour:02}:{minute:02}")
        .parse()
        .ok()
        .map(nsh_base::TimeOfDay)
}

fn clock_number(value: &str) -> Option<u8> {
    if value.len() > 2 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn parse_twelve_hour_time(time: &str) -> Option<nsh_base::TimeOfDay> {
    let time = t3_contracts::wire::trim_js(time);
    let (clock, period) = time.split_at_checked(time.len().checked_sub(2)?)?;
    let (hour, minute) = t3_contracts::wire::trim_js(clock).split_once(':')?;
    let hour = clock_number(hour).filter(|hour| (1..=12).contains(hour))?;
    if minute.len() != 2 {
        return None;
    }
    let offset = if period.eq_ignore_ascii_case("am") {
        0
    } else if period.eq_ignore_ascii_case("pm") {
        12
    } else {
        return None;
    };
    parse_run_time(&format!("{:02}:{minute}", hour % 12 + offset))
}

fn webhook_save_error(message: &str) -> &'static str {
    // Only display known diagnostics. Even the top-level message may echo request data.
    match message {
        "Schedule task not found." => "Schedule task not found.",
        "That thread no longer exists." => "That thread no longer exists.",
        "That thread is archived. Unarchive it or pick another destination." => {
            "That thread is archived. Unarchive it or pick another destination."
        }
        "That thread belongs to a different project." => {
            "That thread belongs to a different project."
        }
        "A webhook signature check needs a signing secret." => {
            "A webhook signature check needs a signing secret."
        }
        message if message.ends_with("'s policy does not allow webhook tasks.") => {
            "This environment's policy blocks webhook tasks."
        }
        _ => "Could not save scheduled task",
    }
}

fn once_fields(draft: Draft, saving: Signal<bool>, zone: Stored<TimeZone>) -> impl IntoElement {
    use crate::ui::calendar::{CalendarOptions, calendar, calendar_day, local_today};

    let calendar_open = signal(false);
    let selected = move || {
        let date = parse_date(&draft.run_date.get())?;
        Some(calendar_day(
            i32::from(date.year()),
            date.month() as u8,
            date.day() as u8,
        ))
    };
    let hour_cycle = if draft.twelve_hour {
        nsh_base::HourCycle::H12
    } else {
        nsh_base::HourCycle::H23
    };
    let zone_name = zone.with(|zone| zone.iana_name().unwrap_or("UTC").to_owned());
    let today = move || {
        let Ok(now) = jiff::Timestamp::from_millisecond(crate::state::clock::now_ms()) else {
            return local_today();
        };
        let date = now.to_zoned(zone.get()).date();
        calendar_day(i32::from(date.year()), date.month() as u8, date.day() as u8)
    };
    // NSH's segmented clock starts at midnight and emits changes only when the time
    // changes. An empty text field can represent both an unset time and explicit midnight.
    let has_saved_time = draft.saved_run_at.with(|saved| saved.is_some());
    let time = if !has_saved_time {
        field(
            "Run time",
            crate::ui::input::editable_input()
                .label(t("Run time"))
                .placeholder(t(if hour_cycle == nsh_base::HourCycle::H12 {
                    "h:mm AM/PM"
                } else {
                    "HH:MM (24-hour)"
                }))
                .value(move || draft.run_time.get())
                .disabled(move || saving.get())
                .on_change(move |time: &str| draft.run_time.set(time.to_owned()))
                .app_class(tw(
                    "h-9 w-full rounded-md border border-input bg-background px-3 text-sm",
                )),
        )
        .into_element()
    } else {
        field(
            "Run time",
            view().child(
                crate::ui::input::time_input()
                    .value(move || draft.run_time.with(|time| parse_run_time(time)))
                    .hour_cycle(hour_cycle)
                    .disabled(move || saving.get())
                    .accessibility_label(t("Run time"))
                    .on_change(move |time: &nsh_base::TimeOfDay| {
                        draft.run_time.set(time.0.format("%H:%M").to_string())
                    })
                    .segment_class(tw("rounded px-1 focus:bg-accent"))
                    .app_class(tw(
                        "h-9 min-w-24 rounded-md border border-input px-2 text-sm",
                    )),
            ),
        )
        .into_element()
    };
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(
            view()
                .app_class(tw("flex flex-row items-end gap-2"))
                .child(text_field("Run on", draft.run_date, saving, false))
                .child(button(
                    ButtonContent::Icon {
                        icon: crate::ui::icon::Icon::Calendar,
                        label: t("Choose date"),
                    },
                    ButtonVariant::Outline,
                    ButtonSize::IconSm,
                    move || saving.get(),
                    move || calendar_open.update(|open| *open = !*open),
                ))
                .child(time),
        )
        .child(text(zone_name).app_class(tw("text-xs text-muted-foreground")))
        .child(region(
            move || calendar_open.get() && !saving.get(),
            move |open| {
                open.then(|| {
                    let mut options = CalendarOptions::new(selected, today, move |day| {
                        if let Some(day) = day {
                            draft
                                .run_date
                                .set(format!("{:04}-{:02}-{:02}", day.year, day.month, day.day));
                        }
                        calendar_open.set(false);
                    });
                    options.required = true;
                    calendar(options)
                })
            },
        ))
}

#[derive(Clone, Copy)]
struct EditorActions {
    context: SettingsContext,
    service: Stored<Services>,
    environment: Signal<EnvironmentId>,
    thread: Stored<Option<Rc<ThreadTarget>>>,
    live_task: Memo<Option<Rc<ScheduledTask>>>,
    rotated_from: Signal<Option<ScheduledTaskWebhookEndpoint>>,
    saving: Signal<bool>,
}

impl EditorActions {
    fn awaiting_rotation(self) -> bool {
        self.rotated_from.with(|rotated| {
            rotated.as_ref().is_some_and(|previous| {
                self.live_task.with(|task| {
                    task.as_ref()
                        .and_then(|task| task.webhook.as_ref()?.as_ref())
                        == Some(previous)
                })
            })
        })
    }

    fn webhook_address(self) -> Option<(Option<String>, Option<&'static str>)> {
        let task = self.live_task.get()?;
        self.service
            .with(|service| service.0.webhook_address(&self.environment.get(), &task.id))
    }

    fn copy_webhook_url(self) {
        if self.awaiting_rotation() {
            return;
        }
        let Some((Some(url), _)) = self.webhook_address() else {
            return;
        };
        use crate::ui::toast::{ToastOptions, Variant, toast_manager};

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let write = self.service.with(|service| service.0.copy_webhook_url(url));
            self.context.spawn(async move {
                let (title, variant) = if write.await.is_ok() {
                    ("Copied", Variant::Success)
                } else {
                    (
                        "Failed to copy webhook URL to the clipboard.",
                        Variant::Error,
                    )
                };
                toast_manager().add(ToastOptions {
                    title: Text::from(title),
                    variant,
                    ..Default::default()
                });
            });
        }

        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            // Mobile's NSH clipboard command has no completion result.
            set_clipboard(url);
            toast_manager().add(ToastOptions {
                title: Text::from("Copy requested"),
                variant: Variant::Info,
                ..Default::default()
            });
        }
    }

    fn target_is_current(self) -> bool {
        self.thread.with(|thread| {
            thread
                .as_ref()
                .is_none_or(|thread| self.service.with(|service| thread.is_current(service)))
        })
    }

    fn rotate(self) {
        if !self.target_is_current() {
            action_error(
                "Could not rotate webhook URL",
                Err(ClientError::SessionChanged),
            );
            return;
        }
        let Some(task) = self.live_task.get_untracked() else {
            return;
        };
        let Some(previous_endpoint) = task.webhook.clone().flatten() else {
            return;
        };
        let Some(scope) = self.context.view().map(|view| view.search.clone()) else {
            return;
        };
        let Some(answer) = request_confirm_dialog(
            t("Rotate this webhook URL?\nThe current URL stops working."),
            Some(ConfirmDialogOptions {
                variant: ConfirmDialogVariant::Destructive,
                initial_focus: Some(ConfirmDialogInitialFocus::Cancel),
            }),
        ) else {
            return;
        };
        let environment = self.environment.get_untracked();
        let project = task.project_id.clone();
        let scoped_environment = environment.clone();
        let confirmation = async move {
            if !answer.await {
                return Err(ClientError::Cancelled);
            }
            if !self.target_is_current()
                || (self.thread.with(|thread| thread.is_some())
                    && self.live_task.with(Option::is_none))
                || !self.context.view().is_some_and(|view| {
                    view.search == scope
                        && view.scope.contains_project(&scoped_environment, &project)
                })
            {
                return Err(ClientError::SessionChanged);
            }
            Ok(())
        }
        .boxed_local();
        let call = self.service.with(|service| {
            service.0.task_action_after(
                environment,
                &task,
                ScheduledTaskAction::RotateWebhook(task.id.clone()),
                confirmation,
            )
        });
        self.saving.set(true);
        self.context.spawn(async move {
            let result = call.await;
            if !self.saving.try_set(false) {
                return;
            }
            if result.is_ok() {
                self.rotated_from.set(Some(previous_endpoint));
            }
            if let Err(error) = result {
                // A server's diagnostic may contain the previous or replacement URL.
                if matches!(error, ClientError::DeliveryUnknown) {
                    crate::ui::toast::show_unknown_delivery();
                } else if !crate::ui::toast::report_session_refusal(&error) {
                    crate::ui::toast::toast_manager().add(crate::ui::toast::ToastOptions {
                        variant: crate::ui::toast::Variant::Error,
                        title: Text::from("Could not rotate webhook URL"),
                        ..Default::default()
                    });
                }
            }
        });
    }
}

fn webhook_endpoint(actions: EditorActions, saved: bool) -> impl IntoElement {
    region(
        move || {
            actions.context.revision();
            actions.webhook_address().map(|(url, note)| {
                if actions.awaiting_rotation() {
                    (false, Some("Waiting for the updated URL."))
                } else {
                    (url.is_some(), note)
                }
            })
        },
        move |address| {
            let Some((copyable, note)) = address else {
                return text(t(if saved {
                    "The webhook URL is unavailable in this connection."
                } else {
                    "The URL appears after you save."
                }))
                .app_class(tw("text-xs text-muted-foreground"))
                .into_element();
            };
            view()
                .app_class(tw("flex flex-col gap-1.5"))
                .child(
                    view()
                        .app_class(tw("flex flex-row flex-wrap items-center gap-2"))
                        .child(text(t("Webhook URL")).app_class(tw("text-sm font-medium")))
                        .child(button(
                            ButtonContent::Label(t("Copy")),
                            ButtonVariant::Outline,
                            ButtonSize::Sm,
                            move || !copyable || actions.saving.get(),
                            move || untracked(|| actions.copy_webhook_url()),
                        ))
                        .child(button(
                            ButtonContent::Label(t("Rotate")),
                            ButtonVariant::Outline,
                            ButtonSize::Sm,
                            move || actions.saving.get() || actions.awaiting_rotation(),
                            move || actions.rotate(),
                        )),
                )
                .child(
                    note.map(|note| text(t(note)).app_class(tw("text-xs text-muted-foreground"))),
                )
                .into_element()
        },
    )
}

fn webhook_delivery_hint(actions: EditorActions) -> AnyElement {
    region(
        move || {
            actions.context.revision();
            actions.live_task.with(|task| {
                task.as_ref()?.webhook.as_ref()?.as_ref()?.url.as_ref()?;
                let environment = actions.environment.get();
                let generation = actions
                    .service
                    .with(|service| service.0.automation_session(&environment))?;
                Some((environment, generation))
            })
        },
        move |target| {
            target.map(|(environment, _)| {
                let mode = signal(None);
                let read = actions
                    .service
                    .with(|service| service.0.webhook_delivery_mode(&environment));
                crate::runtime::tasks::watch(async move {
                    let _ = mode.try_set(read.await);
                });
                region(
                    move || mode.get(),
                    |hold| hold.map(webhook_delivery_mode_row),
                )
            })
        },
    )
}

fn webhook_delivery_mode_row(hold: bool) -> impl IntoElement {
    use crate::state::{
        nav::{Route, SettingsPage, navigator},
        url::{UrlRequest, UrlState},
    };

    let nav = navigator();
    let urls = use_context::<UrlState>();
    let hint = if hold {
        "Held for up to 24 hours while this environment is offline."
    } else {
        "Forwarded live. Requests fail while this environment is offline."
    };
    view()
        .app_class(tw("flex flex-col gap-1"))
        .child(text(t(hint)).app_class(tw("text-xs text-muted-foreground")))
        .child(button(
            ButtonContent::Label(t("Change in Sharing & access")),
            ButtonVariant::Link,
            ButtonSize::Xs,
            || false,
            move || {
                let route = Route::Settings(SettingsPage::Access);
                if let Some(urls) = urls
                    && urls.available.get_untracked()
                {
                    urls.request(UrlRequest::Push(route.path()));
                } else {
                    nav.open(route);
                }
            },
        ))
}

/// `has_secret`: the saved task already signs with a secret, which an empty field keeps.
fn webhook_fields(
    draft: WebhookDraft,
    actions: EditorActions,
    saved: bool,
    has_secret: bool,
) -> impl IntoElement {
    let saving = actions.saving;
    view()
        .app_class(tw("flex flex-col gap-3"))
        .child(webhook_endpoint(actions, saved))
        .child(webhook_delivery_hint(actions))
        .child(filters::fields(draft.filters, saving))
        .child(setting_switch("Require signature", draft.signature, saving))
        .child(region(
            move || draft.signature.get(),
            move |signature| {
                signature.then(|| {
                    view()
                        .app_class(tw("flex flex-col gap-2"))
                        .child(text_field("Signature header", draft.header, saving, false))
                        .child(picker(
                            "Signature encoding",
                            options(&[("hex", "Hex"), ("base64", "Base64")]),
                            move || draft.encoding.get(),
                            move || saving.get(),
                            move |next| draft.encoding.set(next),
                        ))
                        .child(text_field("Signature prefix", draft.prefix, saving, false))
                        .child(field(
                            "Signing secret",
                            crate::screens::settings::secrets::input::secret_input(
                                draft.secret,
                                t("Signing secret"),
                                if has_secret {
                                    t("Unchanged")
                                } else {
                                    t("Shared secret")
                                },
                                move || saving.get(),
                                || {},
                            ),
                        ))
                })
            },
        ))
        .child(text_field(
            "Maximum delivery age (minutes)",
            draft.age,
            saving,
            false,
        ))
        .child(text_field(
            "Duplicate request key",
            draft.replay,
            saving,
            false,
        ))
        .child(text_field("Coalesce key", draft.coalesce, saving, false))
        .child(text_field(
            "Coalesce window (seconds)",
            draft.window,
            saving,
            false,
        ))
}

fn bound_destination(draft: Draft, catalog: Memo<Catalog>, saving: Signal<bool>) -> AnyElement {
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(region(
            move || offers_thread_modes(&catalog.get()),
            move |supported| {
                supported.then(|| {
                    picker(
                        "Destination",
                        options(&[
                            ("continue", "One thread, continuing the conversation"),
                            ("fresh", "One thread, fresh session each run"),
                        ]),
                        move || draft.destination.get(),
                        move || saving.get(),
                        move |mode| draft.destination.set(mode),
                    )
                })
            },
        ))
        .child(
            text(t("Each run uses this thread's workspace and model."))
                .app_class(tw("text-xs text-muted-foreground")),
        )
        .into_element()
}

fn destination_fields(
    draft: Draft,
    catalog: Memo<Catalog>,
    project: Memo<Option<ProjectId>>,
    actions: EditorActions,
) -> impl IntoElement {
    let saving = actions.saving;
    const NO_THREAD: &str = " new-thread";
    let mode = region(
        move || offers_thread_modes(&catalog.get()),
        move |supported| {
            supported.then(|| {
                picker(
                    "Destination",
                    options(&[
                        ("new", "New thread each run"),
                        ("continue", "One thread, continuing the conversation"),
                        ("fresh", "One thread, fresh session each run"),
                    ]),
                    move || draft.destination.get(),
                    move || saving.get(),
                    move |mode| {
                        if mode == "new" {
                            draft.unbind();
                        }
                        draft.destination.set(mode);
                    },
                )
            })
        },
    );
    let shown =
        computed(move || !offers_thread_modes(&catalog.get()) || draft.destination.get() != "new");
    let search = signal(String::new());
    let (lease, older) = destinations::search(actions, project, shown, search);
    let title_target = computed(move || {
        let id = draft.thread.get();
        (shown.get()
            && project.get().is_some()
            && !id.is_empty()
            && !catalog.with(|catalog| catalog.threads.iter().any(|row| row.id.0 == id)))
        .then(|| ThreadKey {
            environment: actions.environment.get(),
            thread: ThreadId(id),
        })
    });
    let (title_lease, selected_title) = destinations::selected_title(actions, title_target);
    let older_selection = signal(None::<(EnvironmentId, ProjectId, SelectItem)>);
    let search_field = region(
        move || shown.get() && project.get().is_some(),
        move |show| show.then(|| text_field("Search threads", search, saving, false)),
    );
    let thread = region(
        move || {
            (shown.get() && project.get().is_some()).then(|| offers_thread_modes(&catalog.get()))
        },
        move |supported| {
            supported.map(|supported| {
                let choices = Prop::bind(move || {
                    let catalog = catalog.get();
                    let project = project.get();
                    let current = draft.thread.get();
                    let search = search.get();
                    let search = fold_query(&search);
                    let mut candidates = catalog
                        .threads
                        .into_iter()
                        .chain(older.get())
                        .filter(|thread| project.as_ref() == Some(&thread.project_id))
                        .filter(|thread| {
                            thread.id.0 == current || fold_query(&thread.title).contains(&search)
                        })
                        .collect::<Vec<_>>();
                    candidates.sort_by(|left, right| {
                        right
                            .updated_at
                            .0
                            .cmp(&left.updated_at.0)
                            .then_with(|| left.id.cmp(&right.id))
                    });
                    let mut items = vec![SelectItem::new(
                        NO_THREAD,
                        t(if supported {
                            "Started by the first run"
                        } else {
                            "New thread each run"
                        }),
                    )];
                    if !current.is_empty()
                        && !candidates.iter().any(|thread| thread.id.0 == current)
                    {
                        let cached = older_selection.get().filter(|(environment, id, item)| {
                            *environment == actions.environment.get()
                                && Some(id) == project.as_ref()
                                && item.value.as_str() == current
                        });
                        items.push(
                            selected_title
                                .get()
                                .map(|title| SelectItem::new(current.clone(), title))
                                .or_else(|| cached.map(|(_, _, item)| item))
                                .unwrap_or_else(|| {
                                    SelectItem::new(current.clone(), format!("Thread {current}"))
                                }),
                        );
                    }
                    items.extend(
                        candidates
                            .into_iter()
                            .map(|thread| SelectItem::new(thread.id.0, thread.title)),
                    );
                    items
                });
                choice_picker(
                    t(if supported {
                        "Destination thread"
                    } else {
                        "Destination"
                    }),
                    choices,
                    move || {
                        let thread = draft.thread.get();
                        if thread.is_empty() {
                            NO_THREAD.into()
                        } else {
                            thread
                        }
                    },
                    move || saving.get(),
                    move |next| {
                        older_selection.set(older.with_untracked(|threads| {
                            threads
                                .iter()
                                .find(|thread| thread.id.0 == next)
                                .map(|thread| {
                                    (
                                        actions.environment.get_untracked(),
                                        thread.project_id.clone(),
                                        SelectItem::new(next.clone(), thread.title.clone()),
                                    )
                                })
                        }));
                        if next == NO_THREAD {
                            draft.unbind();
                        } else {
                            draft.thread.set(next);
                            if draft.destination.with_untracked(|mode| mode == "new") {
                                draft.destination.set("continue".into());
                            }
                        }
                    },
                )
            })
        },
    );
    let bound = region(
        move || {
            !draft.thread.get().is_empty()
                && (draft.destination.get() != "new" || !offers_thread_modes(&catalog.get()))
        },
        move |bound| {
            bound.then(|| {
                text(t(
                    "Each run uses the selected thread's workspace and model.",
                ))
                .app_class(tw("text-xs text-muted-foreground"))
            })
        },
    );
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(mode)
        .child(lease)
        .child(title_lease)
        .child(search_field)
        .child(thread)
        .child(bound)
}

fn workspace_fields(draft: Draft, saving: Signal<bool>) -> impl IntoElement {
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(picker(
            "Workspace",
            options(&[
                ("worktree", "Create a new worktree"),
                ("root", "Use the project checkout"),
                ("existing", "Use a specific checkout"),
            ]),
            move || draft.workspace.get(),
            move || saving.get(),
            move |next| draft.workspace.set(next),
        ))
        .child(region(
            move || draft.workspace.get(),
            move |mode| match mode.as_str() {
                "worktree" => view()
                    .child(text_field("Base branch", draft.base_ref, saving, false))
                    .child(setting_switch(
                        "Start from origin",
                        draft.start_from_origin,
                        saving,
                    ))
                    .into_element(),
                "existing" => {
                    text_field("Checkout path", draft.checkout, saving, false).into_element()
                }
                _ => view().into_element(),
            },
        ))
}

fn options(values: &[(&str, &'static str)]) -> Options {
    values
        .iter()
        .map(|(value, name)| ((*value).into(), t(name)))
        .collect()
}

fn text_field(
    label: &'static str,
    value: Signal<String>,
    saving: Signal<bool>,
    multiline: bool,
) -> impl IntoElement {
    text_entry(
        t(label),
        move || value.get(),
        move |text| value.set(text),
        saving,
        multiline,
    )
}

fn text_entry(
    label: String,
    value: impl Fn() -> String + 'static,
    change: impl Fn(String) + 'static,
    saving: Signal<bool>,
    multiline: bool,
) -> impl IntoElement {
    labeled_field(
        label.clone(),
        crate::ui::input::editable_input()
            .label(label)
            .multiline(multiline)
            .disabled(move || saving.get())
            .value(value)
            .on_change(move |value_text: &str| change(value_text.to_owned()))
            .app_class(tw(if multiline {
                "min-h-20 w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
            } else {
                "h-9 w-full rounded-md border border-input bg-background px-3 text-sm"
            })),
    )
}

fn picker(
    label: &'static str,
    options: Options,
    current: impl Fn() -> String + 'static,
    disabled: impl Fn() -> bool + 'static,
    change: impl Fn(String) + 'static,
) -> impl IntoElement {
    labeled_picker(t(label), options, current, disabled, change)
}

fn labeled_picker(
    label: String,
    options: Options,
    current: impl Fn() -> String + 'static,
    disabled: impl Fn() -> bool + 'static,
    change: impl Fn(String) + 'static,
) -> impl IntoElement {
    choice_picker(
        label,
        options
            .into_iter()
            .map(|(value, label)| SelectItem::new(value, label))
            .collect::<Vec<_>>()
            .into(),
        current,
        disabled,
        change,
    )
}

fn choice_picker(
    label: String,
    items: Prop<Vec<SelectItem>>,
    current: impl Fn() -> String + 'static,
    disabled: impl Fn() -> bool + 'static,
    change: impl Fn(String) + 'static,
) -> impl IntoElement {
    let mut props = SelectProps::new(label.clone());
    props.items = items;
    props.value = Prop::bind(move || Value::Controlled(Some(SharedString::from(current()))));
    props.disabled = Prop::bind(move || items.with(Vec::is_empty) || disabled());
    props.size = Size::Sm;
    labeled_field(
        label.clone(),
        select(props, move |next| {
            if let Some(next) = next {
                change(next.to_string());
            }
        }),
    )
}

fn setting_switch(
    label: &'static str,
    value: Signal<bool>,
    saving: Signal<bool>,
) -> impl IntoElement {
    view()
        .app_class(tw("flex flex-row items-center gap-2"))
        .child(switch(
            label,
            ControlState {
                checked: Prop::bind(move || value.get()),
                disabled: Prop::bind(move || saving.get()),
                ..Default::default()
            },
            SwitchSize::Sm,
            move |next| value.set(next),
        ))
        .child(text(t(label)).app_class(tw("text-sm")))
}

fn field(label: &'static str, control: impl IntoElement) -> impl IntoElement {
    labeled_field(t(label), control)
}

fn labeled_field(label: String, control: impl IntoElement) -> impl IntoElement {
    view()
        .app_class(tw("flex min-w-0 flex-col gap-1.5"))
        .child(text(label).app_class(tw("text-sm font-medium")))
        .child(control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twenty_four_hour_times_use_javascript_whitespace_and_two_digit_components() {
        assert_eq!(
            parse_run_time("\u{feff}09:05\u{202f}").map(|time| time.0.format("%H:%M").to_string()),
            Some("09:05".to_owned())
        );
        assert!(parse_run_time("001:2").is_none());
    }

    #[test]
    fn webhook_save_error_only_displays_known_diagnostics() {
        for message in [
            "That thread no longer exists.",
            "That thread is archived. Unarchive it or pick another destination.",
            "That thread belongs to a different project.",
            "A webhook signature check needs a signing secret.",
        ] {
            assert_eq!(webhook_save_error(message), message);
        }
        assert_eq!(
            webhook_save_error("Example Corp's policy does not allow webhook tasks."),
            "This environment's policy blocks webhook tasks."
        );
        assert_eq!(
            webhook_save_error("Unrecognized diagnostic with private data"),
            "Could not save scheduled task"
        );
    }
}
