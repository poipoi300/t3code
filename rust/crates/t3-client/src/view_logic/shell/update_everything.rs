//! Port of apps/web/src/components/sidebar/updateEverything.logic.ts: which machines an
//! "Update everything" run updates, what its dialog lists, how each machine's progress reads and
//! what the run reports when it ends. The track switch (`collectChannelSwitchTargets`) stays in
//! About, which switches one server at a time.
//!
//! Sentences are English keys the UI translates; machine labels, versions and server messages
//! inside them are content.

use crate::composition::server_updates::managed_update_denial;
use crate::services::updates::{ServerUpdateStage, ServerUpdateState};
use crate::types::EnvironmentId;
use crate::view_logic::session::version::resolve_version_mismatch;
use t3_contracts::environment::{ServerSelfUpdateCapability, cli_release_channel};
use t3_contracts::server::ServerConfig;

/// One saved machine, as the run planner sees it (`UpdateEverythingMachine`).
#[derive(Debug, Clone)]
pub struct Machine<'a> {
    pub environment: EnvironmentId,
    pub label: String,
    pub config: Option<&'a ServerConfig>,
    pub connected: bool,
    /// A server this desktop app runs: it updates with the app.
    pub hosted_by_this_app: bool,
    pub can_maintain: bool,
    pub update_state: &'a ServerUpdateState,
}

/// A remote server the run updates (`ServerUpdateTarget`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerTarget {
    pub environment: EnvironmentId,
    pub label: String,
    pub self_update: ServerSelfUpdateCapability,
    pub target_version: String,
}

impl ServerTarget {
    /// A remote desktop app updates itself from its own feed; others install `target_version`.
    pub fn desktop_app(&self) -> bool {
        self.self_update == ServerSelfUpdateCapability::DesktopManaged
    }
}

/// Why a machine is left out, as the dialog's "skipped" list says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// An English key: "not connected", "no permission", "already updating",
    /// "needs a manual update", "needs a newer desktop app".
    Key(&'static str),
    /// "on the {channel} channel".
    OnChannel(&'static str),
    /// The organization's policy sentence (content).
    Policy(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub environment: EnvironmentId,
    pub label: String,
    pub reason: SkipReason,
}

fn unavailable(machine: &Machine<'_>) -> Option<&'static str> {
    if machine.config.is_none() || !machine.connected {
        return Some("not connected");
    }
    if !machine.can_maintain {
        return Some("no permission");
    }
    if matches!(machine.update_state, ServerUpdateState::Running { .. }) {
        return Some("already updating");
    }
    None
}

/// `collectServerUpdateTargets`: current and app-hosted servers are left out; the latter update
/// with the app and would relaunch mid-run. Each server's updater checks the release itself
/// before it restarts.
pub fn collect_server_update_targets(
    machines: &[Machine<'_>],
    target_version: &str,
) -> (Vec<ServerTarget>, Vec<Skipped>) {
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    for machine in machines {
        if machine.hosted_by_this_app {
            continue;
        }
        if let Some(config) = machine.config
            && resolve_version_mismatch(
                Some(config.environment.server_version.0.as_str()),
                target_version,
            )
            .is_none()
        {
            continue;
        }
        let mut skip = |reason| {
            skipped.push(Skipped {
                environment: machine.environment.clone(),
                label: machine.label.clone(),
                reason,
            })
        };
        let (Some(config), None) = (machine.config, unavailable(machine)) else {
            skip(SkipReason::Key(
                unavailable(machine).unwrap_or("not connected"),
            ));
            continue;
        };
        let capability = config.environment.capabilities.server_self_update.clone();
        let desktop = capability == Some(ServerSelfUpdateCapability::DesktopManaged);
        // A desktop app picks its own version, so only a policy that refuses every update applies.
        let track = (!desktop).then(|| cli_release_channel(target_version));
        if let Some(denial) = managed_update_denial(config, track) {
            skip(SkipReason::Policy(denial));
            continue;
        }
        let Some(self_update) = capability else {
            skip(SkipReason::Key("needs a manual update"));
            continue;
        };
        if desktop && config.environment.capabilities.desktop_app_update != Some(true) {
            skip(SkipReason::Key("needs a newer desktop app"));
            continue;
        }
        let server_channel = cli_release_channel(&config.environment.server_version.0);
        if !desktop && server_channel != cli_release_channel(target_version) {
            skip(SkipReason::OnChannel(server_channel));
            continue;
        }
        targets.push(ServerTarget {
            environment: machine.environment.clone(),
            label: machine.label.clone(),
            self_update,
            target_version: target_version.to_owned(),
        });
    }
    (targets, skipped)
}

/// What a row's T3 Code column says (`APP_LABELS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppUpdate {
    ThisApp,
    Server,
    DesktopApp,
}

/// One machine in the dialog's table (`UpdateEverythingRow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// `None` for this app when it hosts no server.
    pub environment: Option<EnvironmentId>,
    pub label: String,
    pub app: Option<AppUpdate>,
    pub skipped: Option<SkipReason>,
    pub providers: Vec<String>,
}

/// A machine with provider updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMachine {
    pub environment: EnvironmentId,
    pub label: String,
    pub providers: Vec<String>,
}

pub struct Plan<'a> {
    /// The version this app updates to, when it updates.
    pub local_version: Option<&'a str>,
    /// Machines whose servers this app hosts; its update restarts them.
    pub local_machines: &'a [(EnvironmentId, String)],
    pub servers: &'a [ServerTarget],
    pub provider_machines: &'a [ProviderMachine],
    pub skipped: &'a [Skipped],
}

/// What the run updates, for the summary sentence: "Update {parts}".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    pub this_app: bool,
    pub servers: usize,
    pub providers: usize,
    /// The T3 Code version the dialog names.
    pub version: Option<String>,
    pub rows: Vec<Row>,
}

/// `describeUpdateEverything`: one row per machine, this app's first, then servers,
/// provider-only machines and skipped ones.
pub fn describe(plan: &Plan<'_>) -> Description {
    let mut rows: Vec<Row> = Vec::new();
    let mut update =
        |environment: Option<EnvironmentId>, label: &str, change: &dyn Fn(&mut Row)| {
            let index = match rows.iter().position(|row| row.environment == environment) {
                Some(index) => index,
                None => {
                    rows.push(Row {
                        environment,
                        label: label.to_owned(),
                        app: None,
                        skipped: None,
                        providers: Vec::new(),
                    });
                    rows.len() - 1
                }
            };
            change(&mut rows[index]);
        };
    if plan.local_version.is_some() {
        if plan.local_machines.is_empty() {
            update(None, "This app", &|row| row.app = Some(AppUpdate::ThisApp));
        }
        for (environment, label) in plan.local_machines {
            update(Some(environment.clone()), label, &|row| {
                row.app = Some(AppUpdate::ThisApp)
            });
        }
    }
    for server in plan.servers {
        let app = if server.desktop_app() {
            AppUpdate::DesktopApp
        } else {
            AppUpdate::Server
        };
        update(Some(server.environment.clone()), &server.label, &|row| {
            row.app = Some(app)
        });
    }
    for machine in plan.provider_machines {
        update(Some(machine.environment.clone()), &machine.label, &|row| {
            row.providers = machine.providers.clone()
        });
    }
    for machine in plan.skipped {
        update(Some(machine.environment.clone()), &machine.label, &|row| {
            row.skipped = Some(machine.reason.clone())
        });
    }
    Description {
        this_app: plan.local_version.is_some(),
        servers: plan.servers.len(),
        providers: plan
            .provider_machines
            .iter()
            .map(|machine| machine.providers.len())
            .sum(),
        version: plan.local_version.map(str::to_owned).or_else(|| {
            plan.servers
                .iter()
                .find(|server| !server.desktop_app())
                .map(|server| server.target_version.clone())
        }),
        rows,
    }
}

/// A machine's part in a run (`UpdateRunMachine`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunMachine {
    pub environment: EnvironmentId,
    pub label: String,
    pub updates_providers: bool,
    pub server: Option<ServerTarget>,
    pub started_at: u64,
    pub result: Option<RunResult>,
    pub failure: Option<String>,
    pub provider_failure: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunResult {
    Done,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPhase {
    Providers,
    Servers,
    /// This app restarts at `restart_at` (milliseconds) unless postponed.
    Countdown {
        restart_at: u64,
    },
    Installing,
}

/// A run in progress (`UpdateEverythingRun`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The version this app installs last; `None` once it will not.
    pub local_version: Option<String>,
    pub phase: RunPhase,
    pub machines: Vec<RunMachine>,
}

/// The machines in run order: provider machines first, servers after, one entry per machine.
pub fn run_machines(
    provider_machines: &[ProviderMachine],
    servers: &[ServerTarget],
    started_at: u64,
) -> Vec<RunMachine> {
    let mut machines: Vec<RunMachine> = provider_machines
        .iter()
        .map(|machine| RunMachine {
            environment: machine.environment.clone(),
            label: machine.label.clone(),
            updates_providers: true,
            server: None,
            started_at,
            result: None,
            failure: None,
            provider_failure: None,
        })
        .collect();
    for server in servers {
        match machines
            .iter_mut()
            .find(|machine| machine.environment == server.environment)
        {
            Some(machine) => {
                machine.label = server.label.clone();
                machine.server = Some(server.clone());
            }
            None => machines.push(RunMachine {
                environment: server.environment.clone(),
                label: server.label.clone(),
                updates_providers: false,
                server: Some(server.clone()),
                started_at,
                result: None,
                failure: None,
                provider_failure: None,
            }),
        }
    }
    machines
}

impl Run {
    /// `settleUpdateRunMachine`: `failure` is `None` when the machine's work succeeded.
    pub fn settle(
        &mut self,
        environment: &EnvironmentId,
        failure: Option<String>,
        server_updated: bool,
        provider_failure: Option<Option<String>>,
    ) {
        for machine in &mut self.machines {
            if &machine.environment != environment {
                continue;
            }
            machine.result = Some(if failure.is_none() {
                RunResult::Done
            } else {
                RunResult::Failed
            });
            machine.failure = failure.clone();
            if server_updated {
                machine.server = None;
            }
            if let Some(provider_failure) = provider_failure.clone() {
                machine.provider_failure = provider_failure;
            }
        }
    }

    /// `dismissSettledUpdateRunMachines`.
    pub fn dismiss_settled(&mut self) {
        self.machines.retain(|machine| machine.result.is_none());
    }

    /// `closeFinishedUpdateRun`: a run whose servers all finished, with nothing left to install,
    /// closes.
    pub fn finished(&self) -> bool {
        self.phase == RunPhase::Servers
            && self.local_version.is_none()
            && self
                .machines
                .iter()
                .all(|machine| machine.result == Some(RunResult::Done))
    }
}

/// How a machine reads in the capsule (`UpdateRunMachineStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineStatus {
    Providers,
    Waiting,
    Downloading,
    Restarting,
    Done,
    Failed,
}

impl MachineStatus {
    /// `RUN_STATUS_LABELS`: an English key.
    pub fn label(self) -> &'static str {
        match self {
            MachineStatus::Providers => "updating providers",
            MachineStatus::Waiting => "waiting",
            MachineStatus::Downloading => "downloading",
            MachineStatus::Restarting => "restarting",
            MachineStatus::Done => "done",
            MachineStatus::Failed => "failed",
        }
    }

    fn active(self) -> bool {
        !matches!(self, MachineStatus::Done | MachineStatus::Failed)
    }
}

/// `resolveUpdateRunMachineStatus`.
pub fn machine_status(
    machine: &RunMachine,
    phase: RunPhase,
    server_state: &ServerUpdateState,
) -> MachineStatus {
    match machine.result {
        Some(RunResult::Done) => return MachineStatus::Done,
        Some(RunResult::Failed) => return MachineStatus::Failed,
        None => {}
    }
    if phase == RunPhase::Providers && machine.updates_providers {
        return MachineStatus::Providers;
    }
    if machine.server.is_some()
        && let ServerUpdateState::Running { stage, .. } = server_state
    {
        return if *stage == ServerUpdateStage::Resuming {
            MachineStatus::Restarting
        } else {
            MachineStatus::Downloading
        };
    }
    MachineStatus::Waiting
}

/// This app's part of a run (`UpdateRunLocalState`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LocalState {
    Downloading { percent: Option<f64> },
    Waiting,
}

/// The capsule's label.
#[derive(Debug, Clone, PartialEq)]
pub enum CapsuleLabel {
    /// "Restart in {seconds}s".
    RestartIn(u64),
    /// "Restarting…".
    Restarting,
    /// The slowest machine's label (content), with its status and elapsed time.
    Slow {
        label: String,
        status: MachineStatus,
        elapsed: String,
    },
    /// "{done} of {total} updated".
    Progress { done: usize, total: usize },
    /// "Downloading" or "Downloading {percent}%".
    Downloading(Option<u64>),
    /// "{label} failed" (content label).
    OneFailed(String),
    /// "{count} failed".
    Failed(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapsuleTone {
    Default,
    Slow,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapsuleAction {
    Later,
    Retry,
    Dismiss,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Capsule {
    pub tone: CapsuleTone,
    pub label: CapsuleLabel,
    pub action: Option<CapsuleAction>,
}

/// A machine that has been at it this long reads as slow.
pub const UPDATE_SLOW_AFTER_MS: u64 = 3 * 60 * 1000;

/// `formatUpdateElapsed`.
pub fn format_elapsed(ms: u64) -> String {
    let minutes = ms / 60_000;
    match minutes {
        0 => "<1m".into(),
        1..=59 => format!("{minutes}m"),
        _ => format!("{}h {}m", minutes / 60, minutes % 60),
    }
}

/// `describeUpdateCapsule`.
pub fn describe_capsule(
    run: &Run,
    machines: &[(RunMachine, MachineStatus)],
    local: Option<LocalState>,
    now: u64,
) -> Capsule {
    let capsule = |tone, label, action| Capsule {
        tone,
        label,
        action,
    };
    match run.phase {
        RunPhase::Countdown { restart_at } => {
            return capsule(
                CapsuleTone::Default,
                CapsuleLabel::RestartIn(restart_at.saturating_sub(now).div_ceil(1000)),
                Some(CapsuleAction::Later),
            );
        }
        RunPhase::Installing => {
            return capsule(CapsuleTone::Default, CapsuleLabel::Restarting, None);
        }
        RunPhase::Providers | RunPhase::Servers => {}
    }
    let slowest = machines
        .iter()
        .filter(|(_, status)| status.active() && *status != MachineStatus::Waiting)
        .min_by_key(|(machine, _)| machine.started_at);
    if let Some((machine, status)) = slowest
        && now.saturating_sub(machine.started_at) >= UPDATE_SLOW_AFTER_MS
    {
        return capsule(
            CapsuleTone::Slow,
            CapsuleLabel::Slow {
                label: machine.label.clone(),
                status: *status,
                elapsed: format_elapsed(now - machine.started_at),
            },
            None,
        );
    }
    let done = machines
        .iter()
        .filter(|(_, status)| *status == MachineStatus::Done)
        .count();
    let progress = CapsuleLabel::Progress {
        done,
        total: machines.len(),
    };
    if machines.iter().any(|(_, status)| status.active()) {
        return capsule(CapsuleTone::Default, progress, None);
    }
    if let Some(LocalState::Downloading { percent }) = local {
        return capsule(
            CapsuleTone::Default,
            CapsuleLabel::Downloading(
                percent
                    .filter(|p| p.is_finite())
                    .map(|p| p.clamp(0.0, 100.0).floor() as u64),
            ),
            None,
        );
    }
    let failed: Vec<&RunMachine> = machines
        .iter()
        .filter(|(_, status)| *status == MachineStatus::Failed)
        .map(|(machine, _)| machine)
        .collect();
    if let [first, ..] = failed.as_slice() {
        let label = if failed.len() == 1 {
            CapsuleLabel::OneFailed(first.label.clone())
        } else {
            CapsuleLabel::Failed(failed.len())
        };
        let action = if failed.iter().any(|machine| machine.server.is_some()) {
            CapsuleAction::Retry
        } else {
            CapsuleAction::Dismiss
        };
        return capsule(CapsuleTone::Failed, label, Some(action));
    }
    capsule(CapsuleTone::Default, progress, None)
}

/// How a server's update ended, for the run's result (`ServerUpdateOutcome`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerOutcome {
    Updated,
    /// The update did not run: it was interrupted (`isAtomCommandInterrupted`), as when the
    /// client shuts down or the session that would send it is replaced.
    Skipped,
    Failed(String),
}

/// A retried server whose update was skipped (`retryFailedUpdateRunServers`).
pub const NOT_STARTED: &str = "Could not start the update";

impl ServerOutcome {
    /// How the server's machine settles (`settleUpdateRunMachine`): the failure it shows and
    /// whether its server counts as updated. The run (`updateServers`) leaves every server that
    /// did not fail done; a retry (`retryFailedUpdateRunServers`) only one that updated, and
    /// shows [`NOT_STARTED`] for one that was skipped.
    pub fn settlement(
        &self,
        provider_failure: Option<String>,
        retry: bool,
    ) -> (Option<String>, bool) {
        match self {
            ServerOutcome::Failed(message) => (Some(message.clone()), false),
            ServerOutcome::Updated => (provider_failure, true),
            ServerOutcome::Skipped if retry => (Some(NOT_STARTED.to_owned()), false),
            ServerOutcome::Skipped => (provider_failure, true),
        }
    }
}

/// How one provider update ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderOutcome {
    Updated,
    Interrupted,
    /// The line the result names (`{machine} · {provider}: {message}`).
    Failed(String),
}

/// What a finished run reports (`UpdateEverythingResult`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunReport {
    pub local_version: Option<String>,
    pub updated_servers: usize,
    pub updated_providers: usize,
    pub failures: Vec<String>,
    pub restarting: Vec<String>,
}

/// `collectUpdateEverythingResult`: this app's failures first, then servers', then providers'.
pub fn collect_report(
    local_version: Option<String>,
    local_failures: &[String],
    servers: &[(String, ServerOutcome)],
    providers: &[ProviderOutcome],
) -> RunReport {
    RunReport {
        local_version,
        updated_servers: servers
            .iter()
            .filter(|(_, outcome)| *outcome == ServerOutcome::Updated)
            .count(),
        updated_providers: providers
            .iter()
            .filter(|outcome| **outcome == ProviderOutcome::Updated)
            .count(),
        restarting: Vec::new(),
        failures: local_failures
            .iter()
            .map(|failure| format!("This app: {failure}"))
            .chain(servers.iter().filter_map(|(label, outcome)| match outcome {
                ServerOutcome::Failed(message) => Some(format!("{label}: {message}")),
                _ => None,
            }))
            .chain(providers.iter().filter_map(|outcome| match outcome {
                ProviderOutcome::Failed(line) => Some(line.clone()),
                _ => None,
            }))
            .collect(),
    }
}

/// What the result toast's title lists: "this app", servers and providers that updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportToast {
    pub error: bool,
    /// `None`: "Update failed".
    pub updated: Option<UpdatedParts>,
    /// Failure lines, then who is still restarting; content joined by newlines.
    pub description: Vec<ReportLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdatedParts {
    pub this_app: bool,
    pub servers: usize,
    pub providers: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportLine {
    /// A failure line (content).
    Failure(String),
    /// "{labels} is/are still restarting."
    StillRestarting(Vec<String>),
}

/// `getUpdateEverythingToastView`; `None` when nothing updated and nothing failed.
pub fn report_toast(report: &RunReport, app_version: &str) -> Option<ReportToast> {
    let parts = UpdatedParts {
        this_app: report.local_version.as_deref() == Some(app_version),
        servers: report.updated_servers,
        providers: report.updated_providers,
    };
    let any = parts.this_app || parts.servers > 0 || parts.providers > 0;
    let restarting = (!report.restarting.is_empty())
        .then(|| ReportLine::StillRestarting(report.restarting.clone()));
    if report.failures.is_empty() {
        return any.then(|| ReportToast {
            error: false,
            updated: Some(parts),
            description: restarting.into_iter().collect(),
        });
    }
    Some(ReportToast {
        error: true,
        updated: any.then_some(parts),
        description: report
            .failures
            .iter()
            .cloned()
            .map(ReportLine::Failure)
            .chain(restarting)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn config(
        version: &str,
        self_update: Option<&str>,
        edit: impl FnOnce(&mut Value),
    ) -> ServerConfig {
        let mut config: Value = serde_json::from_str(
            include_str!("../../../../../fixtures/samples/ServerConfig.jsonl")
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        config["environment"]["serverVersion"] = json!(version);
        let capabilities = &mut config["environment"]["capabilities"];
        if let Some(object) = capabilities.as_object_mut() {
            object.remove("serverSelfUpdate");
            object.remove("desktopAppUpdate");
        }
        if let Some(self_update) = self_update {
            capabilities["serverSelfUpdate"] = json!(self_update);
            if self_update == "desktop-managed" {
                capabilities["desktopAppUpdate"] = json!(true);
            }
        }
        if let Some(object) = config.as_object_mut() {
            object.remove("managedPolicy");
        }
        edit(&mut config);
        serde_json::from_value(config).unwrap()
    }

    fn id(value: &str) -> EnvironmentId {
        EnvironmentId(value.into())
    }

    const IDLE: ServerUpdateState = ServerUpdateState::Idle;

    fn machine<'a>(name: &str, config: Option<&'a ServerConfig>) -> Machine<'a> {
        Machine {
            environment: id(name),
            label: name.into(),
            config,
            connected: true,
            hosted_by_this_app: false,
            can_maintain: true,
            update_state: &IDLE,
        }
    }

    #[test]
    fn updates_remote_servers_that_can_move_and_names_every_skipped_one() {
        let old = config("0.0.40", Some("boot-service"), |_| {});
        let nightly = config("0.0.49-nightly.20261001.3", Some("boot-service"), |_| {});
        let desktop = config("0.0.49-nightly.20261001.3", Some("desktop-managed"), |_| {});
        let old_desktop = config("0.0.40", Some("desktop-managed"), |c| {
            c["environment"]["capabilities"]["desktopAppUpdate"] = json!(false);
        });
        let local = config("0.0.40", Some("desktop-managed"), |_| {});
        let current = config("0.0.50", Some("boot-service"), |_| {});
        let manual = config("0.0.40", None, |_| {});
        let running = ServerUpdateState::Running {
            stage: ServerUpdateStage::Downloading,
            from_version: "0.0.40".into(),
            target_version: "0.0.50".into(),
        };
        let machines = vec![
            Machine {
                hosted_by_this_app: true,
                ..machine("this-app", Some(&local))
            },
            machine("service", Some(&old)),
            machine("nightly-service", Some(&nightly)),
            machine("other-desktop", Some(&desktop)),
            machine("old-desktop", Some(&old_desktop)),
            Machine {
                connected: false,
                ..machine("offline", Some(&old))
            },
            machine("never-connected", None),
            Machine {
                can_maintain: false,
                ..machine("no-scope", Some(&old))
            },
            Machine {
                update_state: &running,
                ..machine("busy", Some(&old))
            },
            machine("current", Some(&current)),
            Machine {
                connected: false,
                ..machine("current-offline", Some(&current))
            },
            machine("manual", Some(&manual)),
        ];
        let (targets, skipped) = collect_server_update_targets(&machines, "0.0.50");
        assert_eq!(
            targets
                .iter()
                .map(|t| (t.label.as_str(), t.target_version.as_str(), t.desktop_app()))
                .collect::<Vec<_>>(),
            [
                ("service", "0.0.50", false),
                ("other-desktop", "0.0.50", true)
            ]
        );
        assert_eq!(
            skipped
                .iter()
                .map(|s| (s.label.as_str(), s.reason.clone()))
                .collect::<Vec<_>>(),
            [
                ("nightly-service", SkipReason::OnChannel("nightly")),
                ("old-desktop", SkipReason::Key("needs a newer desktop app")),
                ("offline", SkipReason::Key("not connected")),
                ("never-connected", SkipReason::Key("not connected")),
                ("no-scope", SkipReason::Key("no permission")),
                ("busy", SkipReason::Key("already updating")),
                ("manual", SkipReason::Key("needs a manual update")),
            ]
        );
    }

    #[test]
    fn a_refusing_policy_skips_with_its_own_message() {
        let managed = |updates: Value, self_update: &str, version: &str| {
            config(version, Some(self_update), move |c| {
                c["managedPolicy"] = json!({"organization":"Example Corp","lockedSettings":[],"limits":{"updates":updates}});
            })
        };
        let off = managed(json!({"mode":"off"}), "boot-service", "0.0.40");
        let no_nightly = managed(
            json!({"mode":"auto","allowNightly":false}),
            "boot-service",
            "0.0.40",
        );
        let desktop = managed(
            json!({"mode":"auto","allowNightly":false}),
            "desktop-managed",
            "0.0.40",
        );
        let machines = [
            machine("off", Some(&off)),
            machine("no-nightly", Some(&no_nightly)),
            machine("desktop-no-nightly", Some(&desktop)),
        ];
        let (_, skipped) = collect_server_update_targets(&machines, "0.0.50");
        assert_eq!(
            skipped
                .iter()
                .map(|s| (s.label.as_str(), s.reason.clone()))
                .collect::<Vec<_>>(),
            [(
                "off",
                SkipReason::Policy("Example Corp manages T3 Code updates.".into())
            )]
        );
        let nightly_off = managed(
            json!({"mode":"off"}),
            "boot-service",
            "0.0.49-nightly.20261001.1",
        );
        let nightly_refused = managed(
            json!({"mode":"auto","allowNightly":false}),
            "boot-service",
            "0.0.49-nightly.20261001.1",
        );
        let nightly_desktop = managed(
            json!({"mode":"auto","allowNightly":false}),
            "desktop-managed",
            "0.0.49-nightly.20261001.1",
        );
        let machines = [
            machine("off", Some(&nightly_off)),
            machine("no-nightly", Some(&nightly_refused)),
            machine("desktop-no-nightly", Some(&nightly_desktop)),
        ];
        let (targets, skipped) =
            collect_server_update_targets(&machines, "0.0.50-nightly.20261028.1");
        assert_eq!(
            skipped.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(),
            ["off", "no-nightly"]
        );
        assert_eq!(targets.len(), 1);
    }

    #[test]
    fn each_machine_gets_one_row_in_order() {
        let servers = [ServerTarget {
            environment: id("npm"),
            label: "bb-1".into(),
            self_update: ServerSelfUpdateCapability::Respawn,
            target_version: "1.1.0".into(),
        }];
        let providers = [
            ProviderMachine {
                environment: id("npm"),
                label: "bb-1".into(),
                providers: vec!["Codex".into(), "Claude".into()],
            },
            ProviderMachine {
                environment: id("local"),
                label: "Mainbook".into(),
                providers: vec!["Codex".into()],
            },
            ProviderMachine {
                environment: id("manual"),
                label: "alvin".into(),
                providers: vec!["Claude".into()],
            },
        ];
        let skipped = [
            Skipped {
                environment: id("manual"),
                label: "alvin".into(),
                reason: SkipReason::Key("needs a manual update"),
            },
            Skipped {
                environment: id("offline"),
                label: "TheoRoom".into(),
                reason: SkipReason::Key("not connected"),
            },
        ];
        let local = [
            (id("local"), "Mainbook".to_owned()),
            (id("wsl"), "Mainbook WSL".to_owned()),
        ];
        let description = describe(&Plan {
            local_version: Some("1.1.0"),
            local_machines: &local,
            servers: &servers,
            provider_machines: &providers,
            skipped: &skipped,
        });
        assert_eq!(
            description
                .rows
                .iter()
                .map(|r| (
                    r.label.as_str(),
                    r.app,
                    r.skipped.clone(),
                    r.providers.len()
                ))
                .collect::<Vec<_>>(),
            [
                ("Mainbook", Some(AppUpdate::ThisApp), None, 1),
                ("Mainbook WSL", Some(AppUpdate::ThisApp), None, 0),
                ("bb-1", Some(AppUpdate::Server), None, 2),
                (
                    "alvin",
                    None,
                    Some(SkipReason::Key("needs a manual update")),
                    1
                ),
                ("TheoRoom", None, Some(SkipReason::Key("not connected")), 0),
            ]
        );
        assert_eq!((description.servers, description.providers), (1, 4));
        assert_eq!(description.version.as_deref(), Some("1.1.0"));
        let alone = describe(&Plan {
            local_version: Some("1.1.0"),
            local_machines: &[],
            servers: &[],
            provider_machines: &[],
            skipped: &[],
        });
        assert_eq!(alone.rows[0].environment, None);
        assert_eq!(alone.rows[0].label, "This app");
    }

    fn run_machine(name: &str, server: bool, providers: bool, started_at: u64) -> RunMachine {
        RunMachine {
            environment: id(name),
            label: name.into(),
            updates_providers: providers,
            server: server.then(|| ServerTarget {
                environment: id(name),
                label: name.into(),
                self_update: ServerSelfUpdateCapability::BootService,
                target_version: "1.1.0".into(),
            }),
            started_at,
            result: None,
            failure: None,
            provider_failure: None,
        }
    }

    #[test]
    fn the_capsule_counts_flags_slow_machines_and_offers_retry_for_servers() {
        let mut run = Run {
            local_version: None,
            phase: RunPhase::Servers,
            machines: vec![
                run_machine("a", true, false, 0),
                run_machine("b", true, false, 0),
                run_machine("c", false, true, 0),
            ],
        };
        let running = ServerUpdateState::Running {
            stage: ServerUpdateStage::Downloading,
            from_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
        };
        let views = |run: &Run, states: [&ServerUpdateState; 3]| {
            run.machines
                .iter()
                .zip(states)
                .map(|(m, s)| (m.clone(), machine_status(m, run.phase, s)))
                .collect::<Vec<_>>()
        };
        let capsule = describe_capsule(&run, &views(&run, [&running, &IDLE, &IDLE]), None, 1_000);
        assert_eq!(capsule.label, CapsuleLabel::Progress { done: 0, total: 3 });
        let capsule = describe_capsule(
            &run,
            &views(&run, [&running, &IDLE, &IDLE]),
            None,
            UPDATE_SLOW_AFTER_MS + 61_000,
        );
        assert_eq!(capsule.tone, CapsuleTone::Slow);
        assert_eq!(
            capsule.label,
            CapsuleLabel::Slow {
                label: "a".into(),
                status: MachineStatus::Downloading,
                elapsed: "4m".into()
            }
        );
        run.settle(&id("a"), None, true, None);
        run.settle(
            &id("b"),
            Some("Archive checksum verification failed.".into()),
            false,
            None,
        );
        run.settle(&id("c"), None, false, None);
        let capsule = describe_capsule(&run, &views(&run, [&IDLE, &IDLE, &IDLE]), None, 2_000);
        assert_eq!(capsule.tone, CapsuleTone::Failed);
        assert_eq!(capsule.label, CapsuleLabel::OneFailed("b".into()));
        assert_eq!(capsule.action, Some(CapsuleAction::Retry));
        assert!(!run.finished());
        run.dismiss_settled();
        assert!(run.machines.is_empty());

        let mut provider_only = Run {
            local_version: None,
            phase: RunPhase::Servers,
            machines: vec![
                run_machine("p", false, true, 0),
                run_machine("q", false, true, 0),
            ],
        };
        provider_only.settle(&id("p"), Some("Codex failed".into()), false, None);
        provider_only.settle(&id("q"), Some("Claude failed".into()), false, None);
        let states = provider_only
            .machines
            .iter()
            .map(|m| (m.clone(), machine_status(m, provider_only.phase, &IDLE)))
            .collect::<Vec<_>>();
        let capsule = describe_capsule(&provider_only, &states, None, 0);
        assert_eq!(capsule.label, CapsuleLabel::Failed(2));
        assert_eq!(capsule.action, Some(CapsuleAction::Dismiss));

        let countdown = Run {
            local_version: Some("1.1.0".into()),
            phase: RunPhase::Countdown { restart_at: 5_000 },
            machines: vec![],
        };
        let capsule = describe_capsule(&countdown, &[], None, 1_100);
        assert_eq!(capsule.label, CapsuleLabel::RestartIn(4));
        assert_eq!(capsule.action, Some(CapsuleAction::Later));
        let downloading = Run {
            local_version: Some("1.1.0".into()),
            phase: RunPhase::Servers,
            machines: vec![],
        };
        assert_eq!(
            describe_capsule(
                &downloading,
                &[],
                Some(LocalState::Downloading {
                    percent: Some(42.7)
                }),
                0
            )
            .label,
            CapsuleLabel::Downloading(Some(42))
        );
    }

    #[test]
    fn statuses_follow_the_phase_and_server_state() {
        let both = run_machine("m", true, true, 0);
        let resuming = ServerUpdateState::Running {
            stage: ServerUpdateStage::Resuming,
            from_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
        };
        assert_eq!(
            machine_status(&both, RunPhase::Providers, &resuming),
            MachineStatus::Providers
        );
        assert_eq!(
            machine_status(&both, RunPhase::Servers, &resuming),
            MachineStatus::Restarting
        );
        assert_eq!(
            machine_status(&both, RunPhase::Servers, &IDLE),
            MachineStatus::Waiting
        );
        let order = run_machines(
            &[ProviderMachine {
                environment: id("m"),
                label: "provider label".into(),
                providers: vec!["Codex".into()],
            }],
            &[
                ServerTarget {
                    environment: id("s"),
                    label: "s".into(),
                    self_update: ServerSelfUpdateCapability::BootService,
                    target_version: "1.1.0".into(),
                },
                ServerTarget {
                    environment: id("m"),
                    label: "m".into(),
                    self_update: ServerSelfUpdateCapability::BootService,
                    target_version: "1.1.0".into(),
                },
            ],
            7,
        );
        assert_eq!(
            order
                .iter()
                .map(|m| (m.label.as_str(), m.updates_providers, m.server.is_some()))
                .collect::<Vec<_>>(),
            [("m", true, true), ("s", false, true)]
        );
    }

    #[test]
    fn a_skipped_update_settles_as_the_web_does() {
        let provider = || Some("alpha · Codex: denied".to_owned());
        // The run (`updateServers`): anything but a failure leaves the server done.
        assert_eq!(
            ServerOutcome::Skipped.settlement(provider(), false),
            (provider(), true)
        );
        assert_eq!(ServerOutcome::Updated.settlement(None, false), (None, true));
        assert_eq!(
            ServerOutcome::Failed("Connection lost.".into()).settlement(provider(), false),
            (Some("Connection lost.".into()), false)
        );
        // Retry (`retryFailedUpdateRunServers`): only an update is done; a skipped one could
        // not start.
        assert_eq!(
            ServerOutcome::Skipped.settlement(provider(), true),
            (Some(NOT_STARTED.to_owned()), false)
        );
        assert_eq!(
            ServerOutcome::Updated.settlement(provider(), true),
            (provider(), true)
        );
        assert_eq!(
            ServerOutcome::Failed("Connection lost.".into()).settlement(None, true),
            (Some("Connection lost.".into()), false)
        );
        // The result counts a skipped server neither as updated nor as failed.
        let report = collect_report(None, &[], &[("gamma".into(), ServerOutcome::Skipped)], &[]);
        assert_eq!((report.updated_servers, report.failures.len()), (0, 0));
    }

    #[test]
    fn the_report_lists_failures_after_what_updated() {
        let report = collect_report(
            None,
            &["Could not download update: offline".into()],
            &[
                ("alpha".into(), ServerOutcome::Updated),
                (
                    "beta".into(),
                    ServerOutcome::Failed("Connection lost.".into()),
                ),
                ("gamma".into(), ServerOutcome::Skipped),
            ],
            &[
                ProviderOutcome::Updated,
                ProviderOutcome::Failed("alpha · Codex: denied".into()),
                ProviderOutcome::Interrupted,
            ],
        );
        assert_eq!(report.updated_servers, 1);
        assert_eq!(report.updated_providers, 1);
        assert_eq!(
            report.failures,
            [
                "This app: Could not download update: offline",
                "beta: Connection lost.",
                "alpha · Codex: denied"
            ]
        );
        let toast = report_toast(&report, "1.1.0").unwrap();
        assert!(toast.error);
        assert_eq!(
            toast.updated,
            Some(UpdatedParts {
                this_app: false,
                servers: 1,
                providers: 1
            })
        );
        assert_eq!(toast.description.len(), 3);
        assert_eq!(report_toast(&RunReport::default(), "1.1.0"), None);
        let failed = report_toast(
            &collect_report(
                None,
                &[],
                &[("x".into(), ServerOutcome::Failed("no".into()))],
                &[],
            ),
            "1.1.0",
        )
        .unwrap();
        assert_eq!(failed.updated, None);
        let local = report_toast(
            &RunReport {
                local_version: Some("1.1.0".into()),
                ..RunReport::default()
            },
            "1.1.0",
        )
        .unwrap();
        assert!(!local.error && local.updated.unwrap().this_app);
    }

    #[test]
    fn elapsed_time_reads_in_minutes_and_hours() {
        assert_eq!(format_elapsed(59_999), "<1m");
        assert_eq!(format_elapsed(60_000), "1m");
        assert_eq!(format_elapsed(3_600_000 + 120_000), "1h 2m");
    }
}
