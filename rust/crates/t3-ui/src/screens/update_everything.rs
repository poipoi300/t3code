//! The sidebar's update control: SidebarUpdatePill.tsx (SidebarUpdateControl),
//! UpdateEverythingDialog.tsx, SidebarUpdateCapsule.tsx, useUpdateEverything.ts and
//! updateEverythingRun.tsx.
//!
//! One press updates every machine that can update: provider installs first (this app's
//! download runs beside them), then every remote server and desktop app at once, and this app
//! last. The five-second countdown starts once every server has handed off or finished. The
//! user can postpone the restart. The capsule names failed machines and offers Retry for servers.
//! The planning, statuses and report are `t3_client::view_logic::shell::update_everything`.
//!
//! Not ported: the running-thread counts in the dialog, the saved result that reports a run
//! after this app restarts, and the track switch (About switches tracks one server at a time).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use futures::channel::oneshot;
use futures::future::{join_all, select};
use futures::{FutureExt, StreamExt};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    connection::{ConnectionMode, Phase},
    platform::Platform,
    services::{
        resources::Resource,
        updates::{
            ServerUpdateStage, ServerUpdateState,
            providers::{Candidate, candidates, check, update},
        },
        usage::overview::driver_label,
    },
    types::EnvironmentId,
    view_logic::shell::{
        desktop_update::{
            DesktopUpdateButtonAction, DisabledReason, action_error, button_action,
            button_disabled, button_tooltip, can_check, downloaded_version, idle_tooltip,
            install_confirmation,
        },
        release_notes::release_notes,
        update_everything::{
            AppUpdate, Capsule, CapsuleAction, CapsuleLabel, CapsuleTone, Description, LocalState,
            Machine, MachineStatus, NOT_STARTED, Plan, ProviderMachine, ProviderOutcome,
            ReportLine, Run, RunMachine, RunPhase, RunReport, RunResult, ServerOutcome,
            ServerTarget, SkipReason, Skipped, UpdatedParts, collect_report,
            collect_server_update_targets, describe, describe_capsule, format_elapsed,
            machine_status, report_toast, run_machines,
        },
    },
};
use t3_contracts::ipc::{DesktopUpdateStateSchema, DesktopUpdateStatusSchema};

use super::desktop_update::{
    DesktopUpdateHandle, StatusIcon, desktop_update_here, notify_not_applied, release_notes_panel,
    release_repository, report_update_error, show_downloaded_toast, status_icon,
};
use crate::i18n::{Text, Value, t, tr};
use crate::runtime::services::links::link_opener_here;
use crate::runtime::tasks::{TaskOwner, watch};
use crate::screens::settings::shell::region;
use crate::theme::tw;
use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
use crate::ui::collapsible::{CollapsibleHandle, collapsible_panel, collapsible_trigger};
use crate::ui::confirm::{ConfirmDialogInitialFocus, ConfirmDialogOptions, request_confirm_dialog};
use crate::ui::dialog::*;
use crate::ui::icon::{Icon, icon_with_class};
use crate::ui::popover::{PreviewCardOptions, preview_card};
use crate::ui::toast::{ToastOptions, Variant, stacked_thread_toast, toast_manager};

/// `UPDATE_RESTART_DELAY_MS`.
pub const UPDATE_RESTART_DELAY: Duration = Duration::from_secs(5);

/// The run in progress, kept above any screen (`updateEverythingRunAtom`).
#[derive(Clone, Debug, Default, PartialEq)]
struct RunSlot(Option<Run>);

fn run_slot() -> Signal<RunSlot> {
    global::<RunSlot>()
}

fn update_run(change: impl FnOnce(&mut Run)) {
    run_slot().update(|slot| {
        if let Some(run) = slot.0.as_mut() {
            change(run);
            if run.finished() {
                slot.0 = None;
            }
        }
    });
}

thread_local! {
    /// `decideRestart`: answers the countdown early ("Later" postpones the restart).
    static DECIDE_RESTART: RefCell<Option<oneshot::Sender<bool>>> = const { RefCell::new(None) };
}

fn now_ms() -> u64 {
    nsh_core::time::unix_ms().max(0.0) as u64
}

/// What a run updates, read from the client (`useUpdateEverything`).
#[derive(Clone, Debug, PartialEq, Default)]
struct Snapshot {
    servers: Vec<ServerTarget>,
    skipped: Vec<Skipped>,
    candidates: Vec<Candidate>,
    provider_machines: Vec<ProviderMachine>,
    local_machines: Vec<(EnvironmentId, String)>,
}

impl Snapshot {
    fn has_updates(&self) -> bool {
        !self.servers.is_empty() || !self.provider_machines.is_empty()
    }

    fn describe(&self, local_version: Option<&str>) -> Description {
        describe(&Plan {
            local_version,
            local_machines: &self.local_machines,
            servers: &self.servers,
            provider_machines: &self.provider_machines,
            skipped: &self.skipped,
        })
    }
}

fn server_state<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    id: &EnvironmentId,
) -> ServerUpdateState {
    client
        .server_updates()
        .state(id.clone())
        .snapshot()
        .value
        .as_deref()
        .cloned()
        .unwrap_or_default()
}

/// Servers on a local route are the ones this desktop app runs (`isHostedByThisApp`).
fn snapshot<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    target_version: Option<&str>,
    desktop: bool,
) -> Snapshot {
    let store = client.store().snapshot();
    let entries = client.environments();
    let states: Vec<ServerUpdateState> = entries
        .iter()
        .map(|entry| server_state(client, &entry.id))
        .collect();
    let hosted = |entry: &t3_client::composition::EnvironmentEntry| {
        desktop
            && entry
                .routes
                .iter()
                .any(|route| route.mode == ConnectionMode::Local)
    };
    let machines: Vec<Machine<'_>> = entries
        .iter()
        .zip(&states)
        .map(|(entry, state)| Machine {
            environment: entry.id.clone(),
            label: entry.label.clone(),
            config: store
                .environments
                .get(&entry.id)
                .and_then(|environment| environment.config.as_deref()),
            connected: entry.state.phase == Phase::Connected,
            hosted_by_this_app: hosted(entry),
            can_maintain: client.can_maintain_server(&entry.id),
            update_state: state,
        })
        .collect();
    let (servers, skipped) = target_version
        .map(|version| collect_server_update_targets(&machines, version))
        .unwrap_or_default();
    let candidates = candidates(client);
    let mut by_machine: BTreeMap<EnvironmentId, ProviderMachine> = BTreeMap::new();
    for candidate in &candidates {
        let machine = by_machine
            .entry(candidate.environment.clone())
            .or_insert_with(|| ProviderMachine {
                environment: candidate.environment.clone(),
                label: candidate.machine.clone(),
                providers: Vec::new(),
            });
        let name = driver_label(&candidate.driver.0).to_string();
        if !machine.providers.contains(&name) {
            machine.providers.push(name);
        }
    }
    // Catalogue order, as the web lists machines.
    let provider_machines = entries
        .iter()
        .filter_map(|entry| by_machine.remove(&entry.id))
        .collect();
    Snapshot {
        servers,
        skipped,
        candidates,
        provider_machines,
        local_machines: entries
            .iter()
            .filter(|entry| hosted(entry))
            .map(|entry| (entry.id.clone(), entry.label.clone()))
            .collect(),
    }
}

fn join_list(parts: Vec<String>) -> String {
    match parts.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => tr(
            "{first} and {second}",
            &[
                ("first", Value::Text(first.clone())),
                ("second", Value::Text(second.clone())),
            ],
        ),
        [head @ .., last] => tr(
            "{list}, and {last}",
            &[
                ("list", Value::Text(head.join(", "))),
                ("last", Value::Text(last.clone())),
            ],
        ),
    }
}

fn count_part(count: usize, one: &str, many: &str) -> Option<String> {
    match count {
        0 => None,
        1 => Some(t(one)),
        _ => Some(tr(many, &[("count", Value::Int(count as i64))])),
    }
}

fn parts(this_app: bool, servers: usize, providers: usize) -> Vec<String> {
    [
        this_app.then(|| t("this app")),
        count_part(servers, "1 server", "{count} servers"),
        count_part(providers, "1 provider", "{count} providers"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// "Update this app, 2 servers, and 1 provider".
fn summary(description: &Description) -> String {
    tr(
        "Update {parts}",
        &[(
            "parts",
            Value::Text(join_list(parts(
                description.this_app,
                description.servers,
                description.providers,
            ))),
        )],
    )
}

fn skip_reason(reason: &SkipReason) -> String {
    match reason {
        SkipReason::Key(key) => t(key),
        SkipReason::OnChannel(channel) => tr(
            "on the {channel} channel",
            &[("channel", Value::Text((*channel).to_owned()))],
        ),
        SkipReason::Policy(sentence) => sentence.clone(),
    }
}

fn error_message<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    id: &EnvironmentId,
    error: &ClientError,
) -> String {
    if let ServerUpdateState::Failed { message, .. } = server_state(client, id) {
        return message;
    }
    match error {
        ClientError::Rejected { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// `useServerUpdate` in quiet mode: one server or remote desktop app, never a toast.
async fn update_server<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    target: &ServerTarget,
) -> ServerOutcome {
    let prepared = if target.desktop_app() {
        client.prepare_desktop_app_update(&target.environment, target.target_version.clone())
    } else {
        client.prepare_server_update(&target.environment, target.target_version.clone())
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            return ServerOutcome::Failed(error_message(client, &target.environment, &error));
        }
    };
    match client.start_server_update(prepared).await {
        Ok(_) => ServerOutcome::Updated,
        Err(ClientError::Cancelled) => ServerOutcome::Skipped,
        Err(error) => ServerOutcome::Failed(error_message(client, &target.environment, &error)),
    }
}

/// `waitForServerUpdateHandoff`: a server can be ready to restart before it has reconnected.
async fn wait_for_server_update_handoff(state: Resource<ServerUpdateState>) {
    let mut changes = state.observe(0);
    while changes.next().await.is_some() {
        if matches!(
            state.snapshot().value.as_deref(),
            Some(ServerUpdateState::Running {
                stage: ServerUpdateStage::Resuming,
                ..
            })
        ) {
            return;
        }
    }
    // If the resource closes, the update's own outcome still releases the wait.
    std::future::pending().await
}

/// `downloadLocalUpdate`; `Ok(completed)`, with failures reported through `report`.
async fn download_local(
    handle: &DesktopUpdateHandle,
    notify: bool,
    report: &dyn Fn(&'static str, String),
) -> bool {
    match handle.actions.download().await {
        Ok(result) => {
            if result.completed && notify {
                show_downloaded_toast(link_opener_here_or_web(), &result.state);
            }
            if let Some(error) = action_error(&result) {
                report("Could not download update", error);
            }
            result.completed
        }
        Err(error) => {
            report("Could not start update download", error);
            false
        }
    }
}

/// `installLocalUpdate`.
async fn install_local(
    handle: &DesktopUpdateHandle,
    report: &dyn Fn(&'static str, String),
    expected: Option<String>,
) -> bool {
    match handle.actions.install(expected).await {
        Ok(result) if !result.accepted => {
            show_downloaded_toast(link_opener_here_or_web(), &result.state);
            false
        }
        Ok(result) => match action_error(&result) {
            Some(error) => {
                report("Could not install update", error);
                false
            }
            None => true,
        },
        Err(error) => {
            report("Could not install update", error);
            false
        }
    }
}

thread_local! {
    static OPENER: RefCell<Option<crate::runtime::services::links::LinkOpener>> = const { RefCell::new(None) };
}

/// The opener captured where the control was built: handlers run outside the component.
fn link_opener_here_or_web() -> crate::runtime::services::links::LinkOpener {
    OPENER
        .with_borrow(Clone::clone)
        .unwrap_or_else(link_opener_here)
}

/// `showUpdateEverythingResult`.
fn show_report(report: &RunReport, app_version: &str) {
    let Some(view) = report_toast(report, app_version) else {
        return;
    };
    let title = match view.updated {
        Some(UpdatedParts {
            this_app,
            servers,
            providers,
        }) => tr(
            "Updated {parts}",
            &[(
                "parts",
                Value::Text(join_list(parts(this_app, servers, providers))),
            )],
        ),
        None => t("Update failed"),
    };
    let description = view
        .description
        .iter()
        .map(|line| match line {
            ReportLine::Failure(line) => line.clone(),
            ReportLine::StillRestarting(labels) => {
                if labels.len() == 1 {
                    tr(
                        "{labels} is still restarting.",
                        &[("labels", Value::Text(labels[0].clone()))],
                    )
                } else {
                    tr(
                        "{labels} are still restarting.",
                        &[("labels", Value::Text(join_list(labels.clone())))],
                    )
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    toast_manager().add(stacked_thread_toast(ToastOptions {
        variant: if view.error {
            Variant::Error
        } else {
            Variant::Success
        },
        title: Text::content(title),
        description: (!description.is_empty()).then(|| Text::content(description)),
        ..ToastOptions::default()
    }));
}

/// Waits out the countdown: `true` restarts, `false` was postponed (`waitForUpdateRestart`).
async fn wait_for_restart() -> bool {
    let (decide, decided) = oneshot::channel();
    DECIDE_RESTART.with_borrow_mut(|slot| *slot = Some(decide));
    update_run(|run| {
        run.phase = RunPhase::Countdown {
            restart_at: now_ms() + UPDATE_RESTART_DELAY.as_millis() as u64,
        }
    });
    let timer = set_timeout(UPDATE_RESTART_DELAY, || decide_restart(true));
    let restart = decided.await.unwrap_or(false);
    timer.cancel();
    restart
}

fn decide_restart(restart: bool) {
    if let Some(decide) = DECIDE_RESTART.with_borrow_mut(Option::take) {
        let _ = decide.send(restart);
    }
}

struct LocalSteps {
    handle: DesktopUpdateHandle,
    download: bool,
    install: Option<String>,
}

/// The run (`useUpdateEverything().run`).
async fn run_everything<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    plan: Snapshot,
    local: Option<LocalSteps>,
    app_version: String,
) {
    let started_at = now_ms();
    run_slot().set(RunSlot(Some(Run {
        local_version: local.as_ref().and_then(|local| local.install.clone()),
        phase: RunPhase::Providers,
        machines: run_machines(&plan.provider_machines, &plan.servers, started_at),
    })));
    let local_failures = Rc::new(RefCell::new(Vec::<String>::new()));
    let failures = local_failures.clone();
    let report = move |title: &'static str, description: String| {
        failures
            .borrow_mut()
            .push(format!("{}: {description}", t(title)));
    };
    let download = async {
        match &local {
            Some(steps) if steps.download => download_local(&steps.handle, false, &report).await,
            _ => true,
        }
    };
    let remote = async {
        // Provider installs finish before any server restarts.
        let replies = join_all(
            plan.candidates
                .iter()
                .map(|candidate| update(&client, candidate)),
        )
        .await;
        let mut provider_failures: BTreeMap<EnvironmentId, String> = BTreeMap::new();
        let mut provider_outcomes = Vec::new();
        for (candidate, reply) in plan.candidates.iter().zip(replies) {
            match reply {
                Ok(_) => provider_outcomes.push(ProviderOutcome::Updated),
                Err(ClientError::Cancelled) => {
                    provider_failures
                        .entry(candidate.environment.clone())
                        .or_insert_with(|| t("Provider update interrupted"));
                    provider_outcomes.push(ProviderOutcome::Interrupted);
                }
                Err(error) => {
                    let message = match error {
                        ClientError::Rejected { message, .. } => message,
                        _ => t("Provider update failed."),
                    };
                    let line = format!(
                        "{} · {}: {message}",
                        candidate.machine,
                        driver_label(&candidate.driver.0)
                    );
                    provider_failures
                        .entry(candidate.environment.clone())
                        .or_insert_with(|| line.clone());
                    provider_outcomes.push(ProviderOutcome::Failed(line));
                }
            }
        }
        let servers_started_at = now_ms();
        update_run(|run| {
            for machine in plan.provider_machines.iter() {
                if !plan
                    .servers
                    .iter()
                    .any(|server| server.environment == machine.environment)
                {
                    run.settle(
                        &machine.environment,
                        provider_failures.get(&machine.environment).cloned(),
                        false,
                        None,
                    );
                }
            }
            run.phase = RunPhase::Servers;
            for machine in &mut run.machines {
                if machine.server.is_some() {
                    machine.started_at = servers_started_at;
                }
            }
        });
        // Keep all server updates running while the desktop waits for handoffs.
        let servers: Vec<_> = plan
            .servers
            .iter()
            .cloned()
            .map(|server| {
                let client = client.clone();
                let provider_failure = provider_failures.get(&server.environment).cloned();
                let state = client.server_updates().state(server.environment.clone());
                let run = watch(async move {
                    let outcome = update_server(&client, &server).await;
                    let (failure, updated) = outcome.settlement(provider_failure.clone(), false);
                    update_run(|run| {
                        run.settle(
                            &server.environment,
                            failure,
                            updated,
                            Some(provider_failure),
                        )
                    });
                    (server.label, outcome)
                })
                .shared();
                (state, run)
            })
            .collect();
        join_all(servers.iter().map(|(state, run)| async move {
            let handoff = pin!(wait_for_server_update_handoff(state.clone()));
            let _ = select(run.clone(), handoff).await;
        }))
        .await;
        (provider_outcomes, servers)
    };
    let (local_ready, (providers, servers)) = futures::future::join(download, remote).await;
    if local_ready
        && let Some(steps) = &local
        && let Some(version) = steps.install.clone()
        && wait_for_restart().await
    {
        update_run(|run| run.phase = RunPhase::Installing);
        if install_local(&steps.handle, &report, Some(version)).await {
            // This app restarts now.
            return;
        }
    }
    update_run(|run| {
        run.phase = RunPhase::Servers;
        run.local_version = None;
    });
    let servers = join_all(servers.into_iter().map(|(_, run)| run)).await;
    let local_failures = local_failures.borrow().clone();
    show_report(
        &collect_report(None, &local_failures, &servers, &providers),
        &app_version,
    );
}

/// `retryFailedUpdateRunServers`: a server that already came back on its target is done.
fn retry_failed<P: Platform + Clone + 'static>(client: &ClientRuntime<P>, tasks: TaskOwner) {
    let Some(run) = run_slot().get_untracked().0 else {
        return;
    };
    let store = client.store().snapshot();
    let mut pending = Vec::new();
    for machine in &run.machines {
        let (Some(RunResult::Failed), Some(server)) = (machine.result, machine.server.clone())
        else {
            continue;
        };
        let current = store
            .environments
            .get(&machine.environment)
            .and_then(|environment| environment.config.as_deref())
            .is_some_and(|config| {
                t3_client::view_logic::session::version::resolve_version_mismatch(
                    Some(&config.environment.server_version.0),
                    &server.target_version,
                )
                .is_none()
            });
        if current && !server.desktop_app() {
            update_run(|run| {
                run.settle(
                    &machine.environment,
                    machine.provider_failure.clone(),
                    true,
                    None,
                )
            });
        } else {
            pending.push((server, machine.provider_failure.clone()));
        }
    }
    let started_at = now_ms();
    update_run(|run| {
        for machine in &mut run.machines {
            if pending
                .iter()
                .any(|(server, _)| server.environment == machine.environment)
            {
                machine.result = None;
                machine.failure = None;
                machine.started_at = started_at;
            }
        }
    });
    for (server, provider_failure) in pending {
        let client = client.clone();
        tasks.spawn(async move {
            let outcome = update_server(&client, &server).await;
            let (failure, updated) = outcome.settlement(provider_failure, true);
            let failure = failure.map(|failure| match failure == NOT_STARTED {
                true => t(NOT_STARTED),
                false => failure,
            });
            update_run(|run| run.settle(&server.environment, failure, updated, None));
        });
    }
}

fn status_label(status: MachineStatus) -> String {
    t(status.label())
}

fn capsule_label(label: &CapsuleLabel) -> String {
    match label {
        CapsuleLabel::RestartIn(seconds) => tr(
            "Restart in {seconds}s",
            &[("seconds", Value::Int(*seconds as i64))],
        ),
        CapsuleLabel::Restarting => t("Restarting…"),
        CapsuleLabel::Slow { label, .. } => label.clone(),
        CapsuleLabel::Progress { done, total } => tr(
            "{done} of {total} updated",
            &[
                ("done", Value::Int(*done as i64)),
                ("total", Value::Int(*total as i64)),
            ],
        ),
        CapsuleLabel::Downloading(None) => t("Downloading"),
        CapsuleLabel::Downloading(Some(percent)) => tr(
            "Downloading {percent}%",
            &[("percent", Value::Int(*percent as i64))],
        ),
        CapsuleLabel::OneFailed(label) => {
            tr("{label} failed", &[("label", Value::Text(label.clone()))])
        }
        CapsuleLabel::Failed(count) => {
            tr("{count} failed", &[("count", Value::Int(*count as i64))])
        }
    }
}

fn local_status_label(run: &Run, local: Option<LocalState>, now: u64) -> String {
    match run.phase {
        RunPhase::Countdown { restart_at } => tr(
            "restarts in {seconds}s",
            &[(
                "seconds",
                Value::Int(restart_at.saturating_sub(now).div_ceil(1000) as i64),
            )],
        ),
        RunPhase::Installing => t("restarting"),
        _ => match local {
            Some(LocalState::Downloading { percent: Some(p) }) if p.is_finite() => tr(
                "downloading {percent}%",
                &[("percent", Value::Int(p.clamp(0.0, 100.0).floor() as i64))],
            ),
            Some(LocalState::Downloading { .. }) => t("downloading"),
            _ => t("restarts after the servers"),
        },
    }
}

#[derive(Clone, PartialEq)]
enum CapsuleAppRow {
    Status(String),
    Restart(String),
}

#[derive(Clone, PartialEq)]
struct CapsuleModel {
    run: Run,
    machines: Vec<(RunMachine, MachineStatus)>,
    app: Option<CapsuleAppRow>,
    capsule: Capsule,
    now: u64,
}

/// SidebarUpdateCapsule.
fn capsule<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    model: Memo<Option<CapsuleModel>>,
    icon: Memo<(StatusIcon, Option<f64>)>,
    tasks: TaskOwner,
    desktop: Option<DesktopUpdateHandle>,
) -> AnyElement {
    let open = signal(false);
    let retry_client = client.clone();
    let run_action: Rc<dyn Fn(CapsuleAction)> = Rc::new(move |action| match action {
        CapsuleAction::Later => decide_restart(false),
        CapsuleAction::Retry => retry_failed(&retry_client, tasks),
        CapsuleAction::Dismiss => update_run(Run::dismiss_settled),
    });
    let pressed = run_action.clone();
    let trigger_label = move || {
        model.with(|model| {
            model
                .as_ref()
                .map_or_else(String::new, |model| match &model.capsule.label {
                    CapsuleLabel::Slow {
                        label,
                        status,
                        elapsed,
                    } => format!("{label} {} {elapsed}", status_label(*status)),
                    other => capsule_label(other),
                })
        })
    };
    let action_button = Rc::new(move || {
        let pressed = pressed.clone();
        region(
            move || model.with(|model| model.as_ref().and_then(|model| model.capsule.action)),
            move |action| {
                let label = match action? {
                    CapsuleAction::Later => t("Later"),
                    CapsuleAction::Retry => t("Retry"),
                    CapsuleAction::Dismiss => t("Dismiss"),
                };
                let action = action?;
                Some(button(
                    ButtonContent::Label(label),
                    ButtonVariant::Link,
                    ButtonSize::Xs,
                    || false,
                    {
                        let pressed = pressed.clone();
                        move || pressed(action)
                    },
                ))
            },
        )
    });
    let details = move || -> AnyElement {
        let Some(current) = model.get_untracked() else {
            return view().into_element();
        };
        let desktop = desktop.clone();
        let app = region(
            move || model.with(|model| model.as_ref().and_then(|model| model.app.clone())),
            move |app| {
                let content = match app? {
                    CapsuleAppRow::Status(status) => text(status)
                        .app_class(tw("text-muted-foreground"))
                        .into_element(),
                    CapsuleAppRow::Restart(version) => {
                        let handle = desktop.clone()?;
                        button(
                            ButtonContent::Label(t("Restart to update")),
                            ButtonVariant::Outline,
                            ButtonSize::Xs,
                            || false,
                            move || {
                                let handle = handle.clone();
                                let expected = Some(version.clone());
                                tasks.spawn(async move {
                                    install_local(&handle, &report_update_error, expected).await;
                                });
                            },
                        )
                        .into_element()
                    }
                };
                Some(
                    view()
                        .app_class(tw("flex flex-row items-center justify-between gap-3"))
                        .child(text(t("This app")))
                        .child(content),
                )
            },
        );
        let mut rows = view()
            .app_class(tw("flex flex-col gap-1 text-xs"))
            .child(app);
        for (machine, status) in &current.machines {
            let elapsed = if matches!(
                status,
                MachineStatus::Done | MachineStatus::Failed | MachineStatus::Waiting
            ) {
                String::new()
            } else {
                format!(
                    " {}",
                    format_elapsed(current.now.saturating_sub(machine.started_at))
                )
            };
            rows = rows.child(
                view()
                    .test_id(&format!("update-run-machine-{}", machine.environment.0))
                    .app_class(tw("flex min-w-0 flex-col"))
                    .child(
                        view()
                            .app_class(tw("flex flex-row items-center justify-between gap-3"))
                            .child(text(machine.label.clone()).app_class(tw("truncate")))
                            .child(
                                text(format!("{}{elapsed}", status_label(*status))).app_class(tw(
                                    if *status == MachineStatus::Failed {
                                        "shrink-0 text-destructive"
                                    } else {
                                        "shrink-0 text-muted-foreground"
                                    },
                                )),
                            ),
                    )
                    .child(
                        machine
                            .failure
                            .clone()
                            .map(|failure| text(failure).app_class(tw("text-muted-foreground"))),
                    ),
            );
        }
        rows.into_element()
    };
    view()
        .test_id("sidebar-update-capsule")
        .app_class(move || {
            Some(tw(
                match model.with(|m| m.as_ref().map(|m| m.capsule.tone)) {
                    Some(CapsuleTone::Slow) => "relative flex h-8 flex-1 flex-row items-center rounded-full bg-sidebar-control-surface ring-1 ring-warning/40 ring-inset",
                    Some(CapsuleTone::Failed) => "relative flex h-8 flex-1 flex-row items-center rounded-full bg-sidebar-control-surface ring-1 ring-destructive/40 ring-inset",
                    _ => "relative flex h-8 flex-1 flex-row items-center rounded-full bg-sidebar-control-surface",
                },
            ))
        })
        .child(
            nsh_base::button()
                .accessibility_label(move || Some(SharedString::from(trigger_label())))
                .on_press(move || open.update(|open| *open = !*open))
                .app_class(tw("min-w-0 flex-1 pl-3 text-left text-xs"))
                .child(text(move || {
                    model.with(|model| {
                        model
                            .as_ref()
                            .map(|model| capsule_label(&model.capsule.label))
                            .unwrap_or_default()
                    })
                }).app_class(tw("truncate")))
                .child(region(
                    move || model.with(|model| model.as_ref().and_then(|model| match &model.capsule.label {
                        CapsuleLabel::Slow { elapsed, .. } => Some(elapsed.clone()),
                        _ => None,
                    })),
                    |elapsed| elapsed.map(|elapsed| text(format!(" {elapsed}")).app_class(tw("text-warning"))),
                )),
        )
        .child(region(
            move || model.with(|model| model.as_ref().is_some_and(|model| model.capsule.action.is_some())),
            move |has_action| {
                if has_action {
                    action_button()
                } else {
                    region(move || icon.get(), |(state, percent)| status_icon(state, percent))
                }
            },
        ))
        .child(dialog(open, move |state| {
            dialog_popup(state, PopupOptions::default(), move || {
                let settled = model.with_untracked(|model| {
                    model.as_ref().is_some_and(|model| {
                        model.run.local_version.is_none()
                            && model.machines.iter().all(|(_, status)| {
                                matches!(
                                    status,
                                    MachineStatus::Done | MachineStatus::Failed | MachineStatus::Waiting
                                )
                            })
                            && model
                                .machines
                                .iter()
                                .any(|(_, status)| *status == MachineStatus::Failed)
                    })
                });
                let retry = model.with_untracked(|model| {
                    model.as_ref().and_then(|model| model.capsule.action) == Some(CapsuleAction::Retry)
                });
                view()
                    .child(dialog_title(state, || t("Update progress").into()))
                    .child(dialog_panel(state, details()))
                    .child(settled.then(|| {
                        view()
                            .app_class(tw("flex flex-row justify-end gap-1"))
                            .child(retry.then(|| {
                                button(
                                    ButtonContent::Label(t("Retry")),
                                    ButtonVariant::Outline,
                                    ButtonSize::Xs,
                                    || false,
                                    {
                                        let run_action = run_action.clone();
                                        move || {
                                            open.set(false);
                                            run_action(CapsuleAction::Retry)
                                        }
                                    },
                                )
                            }))
                            .child(button(
                                ButtonContent::Label(t("Dismiss")),
                                ButtonVariant::Ghost,
                                ButtonSize::Xs,
                                || false,
                                move || {
                                    open.set(false);
                                    update_run(Run::dismiss_settled)
                                },
                            ))
                    }))
            })
        }))
        .into_element()
}

/// UpdateEverythingDialog.
fn confirm_dialog(
    open: Signal<bool>,
    reviewed: Signal<Option<Description>>,
    checking: Signal<bool>,
    on_confirm: Rc<dyn Fn()>,
) -> AnyElement {
    alert_dialog(open, move |state| {
        let cancel = element_ref();
        let on_confirm = on_confirm.clone();
        alert_dialog_popup(
            state,
            AlertPopupOptions {
                initial_focus: Some(cancel),
                ..Default::default()
            },
            move || {
                let Some(description) = reviewed.get_untracked() else {
                    return view().into_element();
                };
                let updating: Vec<_> = description
                    .rows
                    .iter()
                    .filter(|row| row.app.is_some() || !row.providers.is_empty())
                    .cloned()
                    .collect();
                let skipped: Vec<_> = description
                    .rows
                    .iter()
                    .filter(|row| row.skipped.is_some())
                    .cloned()
                    .collect();
                let title = if updating.len() == 1 {
                    t("Update 1 machine?")
                } else {
                    tr(
                        "Update {count} machines?",
                        &[("count", Value::Int(updating.len() as i64))],
                    )
                };
                let version = description.version.clone();
                let providers = description.providers;
                let subtitle = move || {
                    let mut parts = Vec::new();
                    if let Some(version) = &version {
                        parts.push(tr(
                            "T3 Code {version}",
                            &[("version", Value::Text(version.clone()))],
                        ));
                    }
                    if providers == 1 {
                        parts.push(t("1 provider update"));
                    } else if providers > 1 {
                        parts.push(tr(
                            "{count} provider updates",
                            &[("count", Value::Int(providers as i64))],
                        ));
                    }
                    if checking.get() {
                        parts.push(t("Checking for more…"));
                    }
                    Text::content(parts.join(" · "))
                };
                let mut table = view()
                    .role(AccessibilityRole::Table)
                    .app_class(tw("flex flex-col text-sm"))
                    .child(
                        view()
                            .role(AccessibilityRole::Row)
                            .app_class(tw("flex flex-row gap-4 border-b pb-1.5 text-xs text-muted-foreground"))
                            .child(text(t("Machine")).app_class(tw("w-32")))
                            .child(text(t("T3 Code")).app_class(tw("w-24")))
                            .child(text(t("Providers")).app_class(tw("flex-1"))),
                    );
                for row in &updating {
                    let app = row.app.map(|app| match app {
                        AppUpdate::ThisApp => t("This app"),
                        AppUpdate::Server => t("Server"),
                        AppUpdate::DesktopApp => t("Desktop app"),
                    });
                    table = table.child(
                        view()
                            .role(AccessibilityRole::Row)
                            .app_class(tw("flex flex-row gap-4 border-b border-border/50 py-1.5"))
                            .child(text(row.label.clone()).app_class(tw("w-32 truncate")))
                            .child(
                                view()
                                    .app_class(tw("flex w-24 flex-col"))
                                    .child(app.map(text))
                                    .child((row.app.is_none() && row.skipped.is_some()).then(|| {
                                        text(t("Skipped")).app_class(tw("text-muted-foreground"))
                                    }))
                                    .child((row.app == Some(AppUpdate::ThisApp)).then(|| {
                                        text(t("restarts last"))
                                            .app_class(tw("text-xs text-muted-foreground"))
                                    })),
                            )
                            .child(text(row.providers.join(", ")).app_class(tw("flex-1"))),
                    );
                }
                let skipped_list = (!skipped.is_empty()).then(|| {
                    let disclosure = CollapsibleHandle::new(false);
                    let count = skipped.len();
                    let mut list = view().app_class(tw("flex flex-col gap-0.5 pt-1.5 ps-4.5 text-xs text-muted-foreground"));
                    for row in &skipped {
                        list = list.child(
                            view()
                                .app_class(tw("flex flex-row gap-3"))
                                .child(text(row.label.clone()).app_class(tw("max-w-32 truncate")))
                                .child(text(row.skipped.as_ref().map(skip_reason).unwrap_or_default())),
                        );
                    }
                    let label = tr("{count} skipped", &[("count", Value::Int(count as i64))]);
                    view()
                        .child(collapsible_trigger(
                            disclosure,
                            Text::content(label.clone()),
                            view()
                                .app_class(tw("flex flex-row items-center gap-1 text-xs text-muted-foreground"))
                                .child(icon_with_class(Icon::ChevronRight, "size-3.5"))
                                .child(text(label)),
                            "",
                        ))
                        .child(collapsible_panel(disclosure, false, list))
                });
                let on_confirm = on_confirm.clone();
                view()
                    .child(dialog_header(
                        state,
                        view()
                            .child(dialog_title(state, move || Text::content(title.clone())))
                            .child(dialog_description(state, subtitle)),
                    ))
                    .child(dialog_panel(
                        state,
                        view()
                            .app_class(tw("flex flex-col gap-3"))
                            .child(table)
                            .child(skipped_list),
                    ))
                    .child(
                        view()
                            .app_class(tw("flex flex-row justify-end gap-2"))
                            .child(dialog_close_with_ref(
                                state,
                                ButtonContent::Label(t("Cancel")),
                                ButtonVariant::Outline,
                                ButtonSize::Sm,
                                || false,
                                cancel,
                            ))
                            .child(button(
                                ButtonContent::Label(t("Update")),
                                ButtonVariant::Default,
                                ButtonSize::Sm,
                                || false,
                                move || on_confirm(),
                            )),
                    )
                    .into_element()
            },
        )
    })
    .into_element()
}

fn tooltip_sentence(sentence: &t3_client::view_logic::shell::desktop_update::Sentence) -> String {
    tr(
        sentence.key,
        &sentence
            .args
            .iter()
            .map(|(name, value)| (*name, Value::Text(value.clone())))
            .collect::<Vec<_>>(),
    )
}

/// SidebarUpdatePill over the app's client.
pub fn sidebar_update_pill() -> Option<AnyElement> {
    let client = crate::runtime::rt().backend().client()?;
    Some(sidebar_update_control(
        &client,
        option_env!("T3_APP_VERSION"),
    ))
}

/// SidebarUpdateControl: the desktop app's update button, or the "update everything" run when
/// any machine has an update. `version` is this app's version (servers update to it).
pub fn sidebar_update_control<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    version: Option<&'static str>,
) -> AnyElement {
    let desktop = desktop_update_here();
    OPENER.with_borrow_mut(|opener| *opener = Some(link_opener_here()));
    let tasks = TaskOwner::here();
    let desktop_state: Signal<Option<DesktopUpdateStateSchema>> = desktop
        .as_ref()
        .map_or_else(|| signal(None), |handle| handle.state);
    // `startDesktopUpdateLaunchNotice`: an update that installed but did not apply says so once.
    effect(move || {
        desktop_state.with(|state| {
            if let Some(state) = state {
                untracked(|| notify_not_applied(state, version));
            }
        })
    });
    let tick = signal(0_u64);
    let mut changes = client.changes();
    watch(async move {
        while changes.next().await.is_some() {
            tick.update(|tick| *tick += 1);
        }
    });
    let action = computed(move || {
        desktop_state.with(|state| {
            state
                .as_ref()
                .map_or(DesktopUpdateButtonAction::None, button_action)
        })
    });
    let local_version = computed(move || {
        desktop_state.with(|state| {
            state
                .as_ref()
                .filter(|_| action.get() != DesktopUpdateButtonAction::None)
                .and_then(|state| downloaded_version(state).map(str::to_owned))
        })
    });
    let has_desktop = desktop.is_some();
    let planner = client.clone();
    let plan = computed(move || {
        tick.get();
        let local = local_version.get();
        snapshot(&planner, local.as_deref().or(version), has_desktop)
    });
    let downloading = computed(move || {
        desktop_state.with(|state| {
            state
                .as_ref()
                .is_some_and(|state| state.status == DesktopUpdateStatusSchema::Downloading)
        })
    });
    let runs_everything = computed(move || plan.with(Snapshot::has_updates) && !downloading.get());
    let run = computed(move || run_slot().get().0);
    let pending = signal(false);
    let checking = signal(false);
    let confirming = signal(false);
    let checking_more = signal(false);
    let reviewed = signal(None::<Description>);
    let show_check = computed(move || {
        checking.get()
            || desktop_state.with(|state| {
                state
                    .as_ref()
                    .is_some_and(|state| state.status == DesktopUpdateStatusSchema::Checking)
            })
    });
    let show_details = computed(move || {
        action.get() != DesktopUpdateButtonAction::None
            || runs_everything.get()
            || run.with(Option::is_some)
            || downloading.get()
    });
    let icon_state = computed(move || {
        let state = if show_check.get() {
            StatusIcon::Checking
        } else if downloading.get() {
            StatusIcon::Downloading
        } else if let Some(run) = run.get() {
            if run.local_version.is_some() && action.get() == DesktopUpdateButtonAction::Install {
                StatusIcon::Downloaded
            } else {
                StatusIcon::Everything
            }
        } else if runs_everything.get() {
            StatusIcon::Everything
        } else {
            match action.get() {
                DesktopUpdateButtonAction::Install => StatusIcon::Downloaded,
                DesktopUpdateButtonAction::Download => StatusIcon::Available,
                DesktopUpdateButtonAction::None => StatusIcon::Idle,
            }
        };
        let percent = desktop_state.with(|state| {
            state
                .as_ref()
                .and_then(|state| match &state.download_percent {
                    Some(t3_contracts::settings::WireNumber::Finite(n)) => Some(n.value()),
                    _ => None,
                })
        });
        (state, percent)
    });
    // The desktop updates this machine; a policy on it is the local server's (`usePrimaryManagedPolicy`).
    let denial_client = client.clone();
    let updates_denial = computed(move || {
        tick.get();
        let store = denial_client.store().snapshot();
        denial_client
            .environments()
            .into_iter()
            .find(|entry| {
                entry
                    .routes
                    .iter()
                    .any(|route| route.mode == ConnectionMode::Local)
            })
            .and_then(|entry| {
                let config = store.environments.get(&entry.id)?.config.clone()?;
                t3_client::composition::server_updates::managed_update_denial(&config, None)
            })
    });
    let tooltip = computed(move || {
        if runs_everything.get() {
            return (
                summary(&plan.with(|plan| plan.describe(local_version.get().as_deref()))),
                None,
            );
        }
        if show_details.get() {
            return (
                desktop_state.with(|state| {
                    state.as_ref().map_or_else(
                        || t("Update available"),
                        |state| tooltip_sentence(&button_tooltip(state)),
                    )
                }),
                None,
            );
        }
        if show_check.get() {
            return (t("Checking for updates…"), None);
        }
        let denial = updates_denial.get();
        let (title, detail) =
            desktop_state.with(|state| idle_tooltip(state.as_ref(), denial.as_deref()));
        (
            t(title),
            detail.map(|detail| match detail {
                DisabledReason::Key(key) => t(key),
                DisabledReason::Content(content) => content,
            }),
        )
    });
    let disabled = computed(move || {
        if show_check.get() {
            true
        } else if runs_everything.get() {
            false
        } else if show_details.get() {
            desktop_state.with(|state| button_disabled(state.as_ref()))
        } else {
            !desktop_state.with(|state| can_check(state.as_ref()))
        }
    });
    let interaction_disabled =
        computed(move || disabled.get() || pending.get() || run.with(Option::is_some));

    let runner = client.clone();
    let run_desktop = desktop.clone();
    let start_run: Rc<dyn Fn()> = Rc::new(move || {
        confirming.set(false);
        if run_slot().with_untracked(|slot| slot.0.is_some()) {
            return;
        }
        pending.set(true);
        let local = run_desktop.clone().and_then(|handle| {
            let action = action.get_untracked();
            (action != DesktopUpdateButtonAction::None).then(|| LocalSteps {
                download: action == DesktopUpdateButtonAction::Download,
                install: local_version.get_untracked(),
                handle,
            })
        });
        let plan = plan.get_untracked();
        let client = runner.clone();
        let app_version = version.unwrap_or_default().to_owned();
        tasks.spawn(async move {
            run_everything(client, plan, local, app_version).await;
            pending.set(false);
        });
    });

    let presser = client.clone();
    let press_desktop = desktop.clone();
    let press =
        move || {
            if interaction_disabled.get_untracked() {
                return;
            }
            if runs_everything.get_untracked() {
                reviewed.set(Some(plan.with_untracked(|plan| {
                    plan.describe(local_version.get_untracked().as_deref())
                })));
                confirming.set(true);
                // Machines that still cache an older version add their rows while the dialog is open.
                checking_more.set(true);
                let checker = presser.clone();
                tasks.spawn(async move {
                    let _ = check(&checker).await;
                    checking_more.set(false);
                    if confirming.get_untracked() {
                        reviewed.set(Some(plan.with_untracked(|plan| {
                            plan.describe(local_version.get_untracked().as_deref())
                        })));
                    }
                });
                return;
            }
            let Some(handle) = press_desktop.clone() else {
                return;
            };
            let Some(state) = handle.state.get_untracked() else {
                return;
            };
            pending.set(true);
            match action.get_untracked() {
                DesktopUpdateButtonAction::Download => {
                    tasks.spawn(async move {
                        download_local(&handle, true, &|title, description| {
                            report_update_error(title, description)
                        })
                        .await;
                        pending.set(false);
                    });
                }
                DesktopUpdateButtonAction::Install => {
                    let message = tooltip_sentence(&install_confirmation(&state));
                    let confirmation = request_confirm_dialog(
                        message,
                        Some(ConfirmDialogOptions {
                            initial_focus: Some(ConfirmDialogInitialFocus::Confirm),
                            ..ConfirmDialogOptions::default()
                        }),
                    );
                    let expected = downloaded_version(&state).map(str::to_owned);
                    tasks.spawn(async move {
                        let confirmed = match confirmation {
                            Some(answer) => answer.await,
                            None => false,
                        };
                        if confirmed {
                            install_local(
                                &handle,
                                &|title, description| report_update_error(title, description),
                                expected,
                            )
                            .await;
                        }
                        pending.set(false);
                    });
                }
                DesktopUpdateButtonAction::None => {
                    checking.set(true);
                    let denial = updates_denial.get_untracked();
                    let checker = presser.clone();
                    tasks.spawn(async move {
                        let app =
                            async {
                                match handle.actions.check().await {
                            Ok(result) if result.checked => {}
                            Ok(result) => report_update_error(
                                "Could not check for updates",
                                denial.clone().or(result.state.message.clone()).unwrap_or_else(
                                    || t("Automatic updates are not available in this build."),
                                ),
                            ),
                            Err(error) => report_update_error("Could not check for updates", error),
                        }
                            };
                        let providers = async {
                            let _ = check(&checker).await;
                        };
                        futures::future::join(app, providers).await;
                        checking.set(false);
                        pending.set(false);
                    });
                }
            }
        };

    let capsule_client = client.clone();
    let capsule_now = signal(now_ms());
    // Elapsed times and the countdown move once a second, only while a run shows.
    effect(move || {
        if run.with(Option::is_some) {
            let ticker = set_interval(Duration::from_secs(1), move || capsule_now.set(now_ms()));
            cleanup(move || ticker.cancel());
        }
    });
    let model = computed(move || {
        tick.get();
        let run = run.get()?;
        let now = capsule_now.get().max(now_ms());
        let machines: Vec<(RunMachine, MachineStatus)> = run
            .machines
            .iter()
            .map(|machine| {
                let state = server_state(&capsule_client, &machine.environment);
                (machine.clone(), machine_status(machine, run.phase, &state))
            })
            .collect();
        let local = run.local_version.as_ref().map(|_| {
            desktop_state.with(|state| match state {
                Some(state) if state.status == DesktopUpdateStatusSchema::Downloading => {
                    LocalState::Downloading {
                        percent: match &state.download_percent {
                            Some(t3_contracts::settings::WireNumber::Finite(n)) => Some(n.value()),
                            _ => None,
                        },
                    }
                }
                _ => LocalState::Waiting,
            })
        });
        let capsule = describe_capsule(&run, &machines, local, now);
        let app = if run.local_version.is_some() {
            Some(CapsuleAppRow::Status(local_status_label(&run, local, now)))
        } else if action.get() == DesktopUpdateButtonAction::Install {
            local_version.get().map(CapsuleAppRow::Restart)
        } else {
            None
        };
        Some(CapsuleModel {
            run,
            machines,
            app,
            capsule,
            now,
        })
    });
    // Server update states change outside `client.changes()`; follow each run machine's.
    let follow_client = client.clone();
    effect(move || {
        let Some(run) = run.get() else { return };
        for machine in &run.machines {
            let mut observe = follow_client
                .server_updates()
                .state(machine.environment.clone())
                .observe(0);
            let task = watch(async move {
                while observe.next().await.is_some() {
                    tick.update(|tick| *tick += 1);
                }
            });
            cleanup(move || task.cancel());
        }
    });

    let notes_open = signal(false);
    let notes = computed(move || {
        let show = show_details.get() && run.with(Option::is_none);
        desktop_state.with(|state| {
            let state = state.as_ref().filter(|_| show)?;
            release_notes(state, release_repository())
                .map(|notes| (notes, state.status == DesktopUpdateStatusSchema::Available))
        })
    });
    let confirm = confirm_dialog(confirming, reviewed, checking_more, start_run);
    let visible = has_desktop;
    let capsule_runtime = client.clone();
    let view_root = region(
        move || (run.with(Option::is_some), visible || runs_everything.get()),
        move |(running, shown)| {
            if !shown && !running {
                return None;
            }
            Some(if running {
                view()
                    .app_class(tw("ml-auto flex flex-1"))
                    .child(capsule(
                        capsule_runtime.clone(),
                        model,
                        icon_state,
                        tasks,
                        desktop.clone(),
                    ))
                    .into_element()
            } else {
                let press = press.clone();
                let tooltip_label = move || {
                    tooltip.with(|(title, detail)| match detail {
                        Some(detail) => format!("{title}: {detail}"),
                        None => title.clone(),
                    })
                };
                let trigger = nsh_base::button()
                    .test_id("sidebar-update-button")
                    .accessibility_label(move || Some(SharedString::from(tooltip_label())))
                    .disabled(move || interaction_disabled.get())
                    .on_press(press)
                    .app_class(move || {
                        Some(tw(if show_details.get() && !show_check.get() {
                            "inline-flex size-8 items-center justify-center rounded-full bg-sidebar-control-surface text-sidebar-foreground hover:bg-sidebar-row-hover"
                        } else {
                            "inline-flex size-8 items-center justify-center rounded-full text-(--sidebar-icon-color) hover:bg-sidebar-row-hover hover:text-sidebar-foreground"
                        }))
                    })
                    .child(region(move || icon_state.get(), |(state, percent)| {
                        status_icon(state, percent)
                    }));
                view()
                    .app_class(tw("ml-auto shrink-0"))
                    .child(preview_card(
                        PreviewCardOptions {
                            open: Some(notes_open),
                            side: Placement::Top,
                            align: Align::Center,
                            open_delay: 300.0,
                            close_delay: 150.0,
                            ..PreviewCardOptions::default()
                        },
                        trigger,
                        move || {
                            let title = tooltip.with_untracked(|(title, _)| title.clone());
                            match notes.get_untracked() {
                                Some((notes, available)) => view()
                                    .app_class(tw("p-2"))
                                    .child(release_notes_panel(notes, available, title))
                                    .into_element(),
                                None => text(title).app_class(tw("p-2 text-xs")).into_element(),
                            }
                        },
                    ))
                    .into_element()
            })
        },
    );
    view().child(view_root).child(confirm).into_element()
}
