//! Environment diagnostics, resource telemetry and process controls.
mod export;
mod report;

use std::rc::Rc;

use futures::{StreamExt, future::LocalBoxFuture};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    rpc::{RpcEndpoint, SessionEndpoint},
    services::settings::sessions::{BoundSettingsSession, SettingsSessions},
    types::EnvironmentId,
};
use t3_contracts::{
    auth::AuthEnvironmentScope as Scope,
    environment::ExecutionEnvironmentPlatformOs as Os,
    resource_telemetry::{
        ResourceTelemetryHistory, ResourceTelemetryHistoryInput, ResourceTelemetryProcessCategory,
        ResourceTelemetrySnapshot, ResourceTelemetrySourceStatus, WireOption,
    },
    rpc::*,
    server::{
        ServerProcessDiagnosticsResult, ServerProcessSignal, ServerSignalProcessInput,
        ServerTraceDiagnosticsResult,
    },
};

use super::shell::{
    SettingsContext, SettingsRowProps, region, settings_page_container, settings_row,
    settings_section, use_settings,
};
use crate::{
    i18n::{Text, t},
    runtime::tasks::{TaskOwner, watch},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        confirm::{ConfirmDialogOptions, ConfirmDialogVariant, request_confirm_dialog},
        toast,
    },
};

type Download = Rc<dyn Fn(String) -> LocalBoxFuture<'static, Result<(), ClientError>>>;

#[derive(Clone)]
pub(super) struct DownloadReport(Download);

impl DownloadReport {
    pub(super) fn new<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> Option<Self> {
        let platform = client.plan_services();
        platform.can_download().then(|| {
            Self(Rc::new(move |report| {
                platform.download_text(
                    "t3-diagnostics.json".into(),
                    report,
                    "application/json".into(),
                )
            }))
        })
    }
}

#[derive(Clone, PartialEq)]
struct Environment {
    id: EnvironmentId,
    generation: (u64, u64),
    read: bool,
    maintain: bool,
    signals: ProcessSignals,
}

#[derive(Clone, Copy, PartialEq)]
struct ProcessSignals {
    interrupt: bool,
    kill: bool,
}

#[derive(Clone, PartialEq)]
enum Read<T> {
    Loading,
    Failed,
    Ready(Rc<T>),
}

impl<T> Read<T> {
    fn value(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }
}

impl<T> From<Result<T, ClientError>> for Read<T> {
    fn from(result: Result<T, ClientError>) -> Self {
        match result {
            Ok(value) => Self::Ready(Rc::new(value)),
            Err(_) => Self::Failed,
        }
    }
}

#[derive(Clone, Copy)]
struct Live {
    context: SettingsContext,
    session: Stored<SessionEndpoint>,
    /// The same session, for requests that change the host.
    bound: Stored<BoundSettingsSession>,
    tasks: TaskOwner,
    snapshot: Signal<Read<ResourceTelemetrySnapshot>>,
    history: Signal<Read<ResourceTelemetryHistory>>,
    processes: Signal<Read<ServerProcessDiagnosticsResult>>,
    traces: Signal<Read<ServerTraceDiagnosticsResult>>,
    refreshing: Signal<bool>,
    retrying: Signal<bool>,
    signaling: Signal<bool>,
    status: Signal<&'static str>,
}

impl Live {
    fn observe(
        context: SettingsContext,
        endpoint: SessionEndpoint,
        bound: BoundSettingsSession,
    ) -> Self {
        let live = Self {
            context,
            session: stored(endpoint.clone()),
            bound: stored(bound),
            tasks: TaskOwner::here(),
            snapshot: signal(Read::Loading),
            history: signal(Read::Loading),
            processes: signal(Read::Loading),
            traces: signal(Read::Loading),
            refreshing: signal(false),
            retrying: signal(false),
            signaling: signal(false),
            status: signal(""),
        };
        let mut updates = endpoint.subscribe::<WsSubscribeResourceTelemetryRpc>(Empty {});
        watch(async move {
            while let Some(update) = updates.next().await {
                live.snapshot.set(update.map(scrub_snapshot).into());
            }
            if matches!(live.snapshot.get_untracked(), Read::Loading) {
                live.snapshot.set(Read::Failed);
            }
        });
        live.refresh();
        live
    }

    fn refresh(self) {
        if self.refreshing.get_untracked() {
            return;
        }
        self.refreshing.set(true);
        let session = self.session.get();
        self.tasks.spawn(async move {
            let processes = async {
                self.processes.set(
                    session
                        .call::<WsServerGetProcessDiagnosticsRpc>(Empty {})
                        .await
                        .map(scrub_processes)
                        .into(),
                );
            };
            let traces = async {
                self.traces.set(
                    session
                        .call::<WsServerGetTraceDiagnosticsRpc>(Empty {})
                        .await
                        .map(scrub_traces)
                        .into(),
                );
            };
            let history = async {
                self.history.set(
                    session
                        .call::<WsServerGetResourceTelemetryHistoryRpc>(
                            ResourceTelemetryHistoryInput {
                                window_ms: 15 * 60_000,
                                bucket_ms: 30_000,
                            },
                        )
                        .await
                        .map(scrub_history)
                        .into(),
                );
            };
            futures::join!(processes, traces, history);
            self.refreshing.set(false);
        });
    }

    fn retry(self) {
        let bound = self.bound.get();
        if self.retrying.get_untracked() || !bound.offers(Scope::EnvironmentMaintain) {
            return;
        }
        self.retrying.set(true);
        self.status.set("");
        // Under the settings screen: the reply can outlive this panel.
        self.context.spawn(async move {
            let result = bound
                .send::<WsServerRetryResourceTelemetryRpc>(Empty {})
                .await;
            let interrupted = result
                .as_ref()
                .err()
                .is_some_and(toast::report_interrupted_write);
            if !self.retrying.try_set(false) {
                return;
            }
            match result {
                Ok(result) if result.accepted => {
                    let _ = self
                        .snapshot
                        .try_set(Read::Ready(Rc::new(scrub_snapshot(result.snapshot))));
                }
                _ if interrupted => {}
                _ => {
                    let _ = self
                        .status
                        .try_set("Could not restart the resource monitor.");
                }
            }
        });
    }

    fn send_signal(self, input: ServerSignalProcessInput) {
        let bound = self.bound.get();
        if self.signaling.get_untracked() || !bound.offers(Scope::EnvironmentMaintain) {
            return;
        }
        let confirmation = if input.signal == ServerProcessSignal::SIGKILL {
            let Some(confirm) = request_confirm_dialog(
                format!(
                    "Send SIGKILL to process {}? This cannot be handled by the process.",
                    input.pid
                ),
                Some(ConfirmDialogOptions {
                    variant: ConfirmDialogVariant::Destructive,
                    ..Default::default()
                }),
            ) else {
                return;
            };
            Some(confirm)
        } else {
            None
        };
        self.signaling.set(true);
        self.status.set("");
        // Under the settings screen: the confirmation and the reply can outlive this panel.
        self.context.spawn(async move {
            if let Some(confirm) = confirmation {
                if !confirm.await {
                    let _ = self.signaling.try_set(false);
                    return;
                }
                // A rebuilt panel: the connection or what it shows changed while the
                // confirmation was open, so signal nothing.
                if self.signaling.try_get().is_none() {
                    toast::show_session_refusal();
                    return;
                }
            }
            let result = bound.send::<WsServerSignalProcessRpc>(input).await;
            let interrupted = result
                .as_ref()
                .err()
                .is_some_and(toast::report_interrupted_write);
            if !self.signaling.try_set(false) {
                return;
            }
            match result {
                Ok(result) if result.signaled => {
                    let _ = self.status.try_set("Process signal sent.");
                    self.refresh();
                }
                _ if interrupted => {}
                _ => {
                    let _ = self.status.try_set("Could not signal the process.");
                }
            }
        });
    }

    fn has_report(self) -> bool {
        self.snapshot.with(|s| s.value().is_some())
            || self.history.with(|h| h.value().is_some())
            || self.processes.with(|p| p.value().is_some())
            || self.traces.with(|t| t.value().is_some())
    }

    fn report(self) -> String {
        report::render(
            &self.snapshot.get_untracked(),
            &self.processes.get_untracked(),
            &self.history.get_untracked(),
            &self.traces.get_untracked(),
        )
    }
}

pub fn screen() -> AnyElement {
    let context = use_settings();
    let sessions = stored(use_context::<SettingsSessions>());
    let downloader = stored(use_context::<DownloadReport>());
    settings_page_container(region(
        move || {
            context.revision();
            let scope = context.view()?;
            let selected = scope.selected.representative.as_ref()?;
            let os = &selected.config.as_ref()?.environment.platform.os;
            let (serial, generation, session) =
                sessions.get()?.session(&selected.environment_id)?;
            let maintain = session.grants_scope(Scope::EnvironmentMaintain) == Some(true);
            Some(Environment {
                id: selected.environment_id.clone(),
                generation: (serial, generation),
                read: session.grants_scope(Scope::DiagnosticsRead) == Some(true),
                maintain,
                signals: ProcessSignals {
                    interrupt: maintain && matches!(os, Os::Linux | Os::Darwin),
                    kill: maintain && matches!(os, Os::Linux | Os::Darwin | Os::Windows),
                },
            })
        },
        move |target| {
            let Some(target) = target else {
                return note("Connect an environment to view its diagnostics.").into_element();
            };
            if !target.read {
                return note("This connection lacks permission to read diagnostics.")
                    .into_element();
            }
            let Some((serial, generation, session)) =
                sessions.get().and_then(|s| s.session(&target.id))
            else {
                return view().into_element();
            };
            if (serial, generation) != target.generation {
                return view().into_element();
            }
            let Some(Ok(bound)) = sessions.get().map(|s| s.bind(&target.id)) else {
                return view().into_element();
            };
            panel(context, target, session, bound, downloader.get())
        },
    ))
    .into_element()
}

fn panel(
    context: SettingsContext,
    target: Environment,
    session: SessionEndpoint,
    bound: BoundSettingsSession,
    download: Option<DownloadReport>,
) -> AnyElement {
    let live = Live::observe(context, session, bound);
    let top = view()
        .app_class(tw("flex flex-wrap gap-2 px-4 py-3"))
        .child(action(
            "Refresh diagnostics",
            move || live.refreshing.get(),
            move || live.refresh(),
        ))
        .child(action(
            "Copy diagnostics",
            move || !live.has_report(),
            move || set_clipboard(live.report()),
        ))
        .child(download.map(|download| {
            action(
                "Export diagnostics",
                move || !live.has_report(),
                move || {
                    let future = (download.0)(live.report());
                    live.tasks.spawn(async move {
                        if future.await.is_err() {
                            live.status.set("Could not export diagnostics.");
                        }
                    });
                },
            )
        }));
    let snapshots = region(
        move || live.snapshot.get(),
        move |read| match read {
            Read::Loading => note("Waiting for a resource sample…").into_element(),
            Read::Failed => note("Live resource telemetry is unavailable.").into_element(),
            Read::Ready(snapshot) => {
                let total = &snapshot.groups.all_t3;
                let mut rows = view().child(summary(
                    "T3 processes",
                    format!(
                        "{} processes · {:.1}% CPU · {:.1} MiB RAM",
                        total.process_count,
                        number(&total.current_cpu_percent),
                        mib(total.current_rss_bytes),
                    ),
                ));
                for process in &snapshot.processes {
                    let identity = &process.identity;
                    let controls = matches!(
                        process.category,
                        ResourceTelemetryProcessCategory::ServerChild
                            | ResourceTelemetryProcessCategory::ProviderRoot
                            | ResourceTelemetryProcessCategory::TerminalRoot
                    )
                    .then(|| (live, target.signals, identity.start_time_ms));
                    rows = rows.child(process_row(
                        identity.pid,
                        &process.command,
                        number(&process.cpu_percent),
                        process.resident_bytes,
                        controls,
                    ));
                }
                rows.into_element()
            }
        },
    );
    let processes = region(
        move || {
            (
                matches!(live.snapshot.get(), Read::Ready(_)),
                live.processes.get(),
            )
        },
        move |(has_snapshot, read)| {
            if has_snapshot {
                return None;
            }
            match read {
                Read::Loading => Some(note("Loading backend processes…").into_element()),
                Read::Failed => {
                    Some(note("Backend process diagnostics are unavailable.").into_element())
                }
                Read::Ready(processes) => {
                    let mut rows = view();
                    for process in &processes.processes {
                        rows = rows.child(process_row(
                            process.pid,
                            &process.command.0,
                            match &process.cpu_percent {
                                t3_contracts::auth::EncodedNumber::Finite(number) => number.value(),
                                _ => 0.0,
                            },
                            process.rss_bytes,
                            None,
                        ));
                    }
                    Some(rows.into_element())
                }
            }
        },
    );
    let history = region(
        move || live.history.get(),
        |read| match read {
            Read::Loading => note("Loading resource history…").into_element(),
            Read::Failed => note("Resource history is unavailable.").into_element(),
            Read::Ready(history) => {
                let peak = history
                    .buckets
                    .iter()
                    .map(|bucket| bucket.max_rss_bytes)
                    .max()
                    .unwrap_or_default();
                summary(
                    "Past 15 minutes",
                    format!(
                        "{} samples · {:.1} MiB peak RAM",
                        history.retained_sample_count,
                        mib(peak),
                    ),
                )
            }
        },
    );
    let traces = region(
        move || live.traces.get(),
        |read| match read {
            Read::Loading => note("Loading traces…").into_element(),
            Read::Failed => note("Trace diagnostics are unavailable.").into_element(),
            Read::Ready(traces)
                if matches!(
                    traces.error,
                    t3_contracts::resource_telemetry::WireOption::Some(_)
                ) =>
            {
                note("The server could not read its trace data.").into_element()
            }
            Read::Ready(traces) => summary(
                "Recorded activity",
                format!(
                    "{} records · {} failures · {} slow spans",
                    traces.record_count, traces.failure_count, traces.slow_span_count,
                ),
            ),
        },
    );
    view()
        .app_class(tw("flex flex-col gap-6"))
        .child(settings_section(
            "",
            "Resource telemetry".into(),
            view()
                .child(top)
                .child(
                    text(move || t(live.status.get()))
                        .app_class(tw("px-4 text-xs text-muted-foreground")),
                )
                .child(when(
                    move || target.maintain && live.snapshot.with(needs_monitor_retry),
                    move || {
                        view().app_class(tw("px-4 py-2")).child(action(
                            "Retry resource monitor",
                            move || live.retrying.get(),
                            move || live.retry(),
                        ))
                    },
                ))
                .child(snapshots)
                .child(processes),
        ))
        .child(settings_section(
            "",
            "Resource history".into(),
            view().child(history),
        ))
        .child(settings_section(
            "",
            "Trace diagnostics".into(),
            view().child(traces),
        ))
        .child(export::section(context, live.bound))
        .into_element()
}

fn needs_monitor_retry(read: &Read<ResourceTelemetrySnapshot>) -> bool {
    match read {
        Read::Loading => false,
        Read::Failed => true,
        Read::Ready(snapshot) => matches!(
            snapshot.health.native.status,
            ResourceTelemetrySourceStatus::Degraded
                | ResourceTelemetrySourceStatus::Unavailable
                | ResourceTelemetrySourceStatus::Stopped
        ),
    }
}

fn process_row(
    pid: u64,
    command: &str,
    cpu: f64,
    ram: u64,
    controls: Option<(Live, ProcessSignals, u64)>,
) -> AnyElement {
    let executable = if command.is_empty() {
        t("Process")
    } else {
        command.to_owned()
    };
    let mut row = SettingsRowProps::titled("", Text::content(format!("{executable} · PID {pid}")))
        .description(move || Text::content(format!("{cpu:.1}% CPU · {:.1} MiB RAM", mib(ram))));
    if let Some((live, signals, start_time_ms)) = controls {
        row = row.control(move || process_actions(live, pid, start_time_ms, signals));
    }
    settings_row(row).into_element()
}

fn process_actions(
    live: Live,
    pid: u64,
    start_time_ms: u64,
    signals: ProcessSignals,
) -> AnyElement {
    let mut actions = view().app_class(tw("flex flex-wrap gap-1.5"));
    for (supported, label, signal) in [
        (
            signals.interrupt,
            "Send SIGINT",
            ServerProcessSignal::SIGINT,
        ),
        (signals.kill, "Send SIGKILL", ServerProcessSignal::SIGKILL),
    ] {
        if supported {
            actions = actions.child(action(
                label,
                move || live.signaling.get(),
                move || {
                    live.send_signal(ServerSignalProcessInput {
                        pid,
                        start_time_ms,
                        signal,
                    })
                },
            ));
        }
    }
    actions.into_element()
}

// Only executable basenames are needed for the process table. The full command can carry secrets.
// The wire joins arguments with spaces, so a path containing one can be impossible to split off:
// return nothing then, rather than a path fragment or part of an argument.
fn executable(command: &str) -> &str {
    let command = command.trim_start();
    let path = if let Some(quote) = command.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        command[1..].split_once(quote).map_or("", |(path, _)| path)
    } else {
        unquoted_executable(command)
    };
    path.rsplit(['/', '\\']).next().unwrap_or_default()
}

fn unquoted_executable(command: &str) -> &str {
    let first = command
        .split(char::is_whitespace)
        .next()
        .unwrap_or_default();
    if !absolute(first) {
        return if first.contains(['/', '\\', '=']) {
            ""
        } else {
            first
        };
    }
    let mut can_extend_windows_path = !first.starts_with('/') || first.starts_with("//");
    let program_files_prefix = matches!(first.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
        && first[3..].eq_ignore_ascii_case("Program");
    let mut end = 0;
    for word in command.split_inclusive(char::is_whitespace) {
        let token = word.trim_end();
        if end > 0 {
            let has_separator = token.contains(['/', '\\']);
            let flag = token.len() > 1 && token.starts_with('-') && !has_separator;
            if flag || token.contains("://") || absolute(token) {
                break;
            }
            // Windows puts a separator-free word in the middle of Program Files (x86).
            let program_files_word = program_files_prefix && token.eq_ignore_ascii_case("Files");
            if !has_separator && !matches!(token, "" | "-") && !program_files_word {
                can_extend_windows_path = false;
            }
        }
        end += word.len();
        // A Windows image name marks where a spaced path stops. A space after the last
        // separator would mean the span swallowed arguments.
        let path = command[..end].trim_end();
        if can_extend_windows_path
            && token.to_ascii_lowercase().ends_with(".exe")
            && path
                .rsplit(['/', '\\'])
                .next()
                .is_some_and(|name| !name.contains(char::is_whitespace))
        {
            return path;
        }
    }
    // A later separator means the first space may sit inside the executable's path.
    if command[first.len()..end].contains(['/', '\\']) {
        ""
    } else {
        first
    }
}

fn absolute(token: &str) -> bool {
    token.starts_with(['/', '\\'])
        || matches!(token.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

fn scrub_snapshot(mut value: ResourceTelemetrySnapshot) -> ResourceTelemetrySnapshot {
    for process in &mut value.processes {
        // As in the TypeScript resource view, the sampler's own name wins over the command line.
        let name = match process.name.trim() {
            "" => executable(&process.command),
            name => name,
        };
        process.command = name.to_owned();
        process.name.clear();
        process.status.clear();
        process.electron_service_name = None;
    }
    value.health.native.last_error = WireOption::None;
    value.health.desktop.last_error = WireOption::None;
    value.health.sidecar_version = WireOption::None;
    value.attribution.entries.clear();
    value
}

fn scrub_processes(mut value: ServerProcessDiagnosticsResult) -> ServerProcessDiagnosticsResult {
    for process in &mut value.processes {
        let name = executable(&process.command.0);
        process.command = if name.is_empty() { "Process" } else { name }.into();
        process.status = "[redacted]".into();
        process.elapsed = "[redacted]".into();
    }
    value.error = WireOption::None;
    value
}

fn scrub_history(mut value: ResourceTelemetryHistory) -> ResourceTelemetryHistory {
    value.top_processes.clear();
    value.health.native.last_error = WireOption::None;
    value.health.desktop.last_error = WireOption::None;
    value.health.sidecar_version = WireOption::None;
    value
}

fn scrub_traces(mut value: ServerTraceDiagnosticsResult) -> ServerTraceDiagnosticsResult {
    value.trace_file_path = "[redacted]".into();
    value.scanned_file_paths.clear();
    value.log_level_counts.clear();
    value.top_spans_by_count.clear();
    value.slowest_spans.clear();
    value.common_failures.clear();
    value.latest_failures.clear();
    value.latest_warning_and_error_logs.clear();
    if let WireOption::Some(error) = &mut value.error {
        error.message = "[redacted]".into();
    }
    value
}

fn number(value: &t3_contracts::settings::WireNumber) -> f64 {
    t3_client::services::settings::maintenance::number(value)
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

fn summary(title: &'static str, description: String) -> AnyElement {
    settings_row(
        SettingsRowProps::titled("", title.into())
            .description(move || Text::content(description.clone())),
    )
    .into_element()
}

fn note(message: &str) -> impl IntoElement {
    text(t(message)).app_class(tw("px-4 py-2 text-sm text-muted-foreground"))
}

fn action(
    label: &str,
    disabled: impl Fn() -> bool + 'static,
    run: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(t(label)),
        ButtonVariant::Outline,
        ButtonSize::Xs,
        disabled,
        run,
    )
    .into_element()
}

#[cfg(test)]
mod tests {
    use super::executable;

    #[test]
    fn executable_names_never_include_arguments_or_path_fragments() {
        for (command, name) in [
            ("agent /home/private/project --token fake", "agent"),
            ("./my app/bin/agent", ""),
            ("../secret-dir name/agent", ""),
            ("TOKEN=abc /usr/bin/x", ""),
            (r"..\secret-dir name\agent.exe", ""),
            ("/usr/bin/agent --token fake", "agent"),
            ("/usr/bin/node /srv/app/main.js", "node"),
            ("/usr/bin/fetch https://host.test/path", "fetch"),
            ("\"/Users/Jane Doe/bin/agent\" --token fake", "agent"),
            ("'/Users/Jane Doe/bin/agent' run", "agent"),
            (
                r#""C:\Program Files\x\agent.exe" --token fake"#,
                "agent.exe",
            ),
            (r"C:\Program Files\x\agent.exe --token fake", "agent.exe"),
            (
                r"C:\Program Files (x86)\x\agent.exe --token fake",
                "agent.exe",
            ),
            (r"C:\tools\node.exe app\main.js", "node.exe"),
            ("/Users/Jane Doe/bin/agent --token fake", ""),
            ("/Users/Mary Jane Doe/bin/agent", ""),
            ("/usr/bin/fetch host.test/path?key=fake", ""),
            ("/usr/bin/wine setup.exe", "wine"),
            ("/usr/bin/wine app/setup.exe", ""),
            ("/usr/bin/wine .wine/drive_c/users/Jane/setup.exe", ""),
            (r"C:\tools\run fake-value subdir\other.exe", ""),
            ("\"/Users/Jane Doe/bin/agent", ""),
            ("/Users/Jane - Work/bin/agent --token fake", ""),
            (r"C:\Users\Jane - Work\AppData\Local\agent.exe", "agent.exe"),
            (r"C:\tools\run fake-value other.exe", "run"),
            ("", ""),
        ] {
            assert_eq!(executable(command), name, "{command}");
        }
    }
}
