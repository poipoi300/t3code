//! Version skew and managed server update progress.
use crate::{
    i18n::{Value, t, tr},
    runtime::tasks::{TaskOwner, watch},
    screens::settings::shell::{SettingsRowProps, region, settings_row},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        toast,
    },
};
use futures::StreamExt;
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::{
        ClientRuntime,
        server_updates::{crosses_update_track, managed_server, managed_update_denial},
    },
    platform::Platform,
    services::updates::{ServerUpdateStage, ServerUpdateState},
    types::EnvironmentId,
    view_logic::session::version::{
        VersionMismatch, manual_server_update_command, resolve_server_config_version_mismatch,
    },
};
use t3_contracts::environment::cli_release_channel;

#[derive(Clone, PartialEq)]
struct Notice {
    versions: VersionMismatch,
    action: Action,
}

#[derive(Clone, PartialEq)]
enum Action {
    Update,
    Manual(String),
    Managed(String),
    SwitchTrack,
    None,
}

#[derive(Clone, PartialEq)]
pub(crate) struct TrackTarget {
    pub version: String,
    pub denial: Option<String>,
    pub nightly_denial: Option<String>,
    pub lookup: bool,
    pub maintain: bool,
}

#[derive(Clone, PartialEq, Default)]
struct Snapshot {
    current_version: Option<String>,
    maintain: bool,
    notice: Option<Notice>,
    track: Option<TrackTarget>,
    state: ServerUpdateState,
}

pub(crate) fn live_environments<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
) -> Signal<Vec<(EnvironmentId, String)>> {
    let runtime = client.clone();
    let read = move || {
        runtime
            .environments()
            .into_iter()
            .map(|entry| (entry.id, entry.label))
            .collect()
    };
    let environments = signal(read());
    let mut changes = client.changes();
    watch(async move {
        while changes.next().await.is_some() {
            environments.set(read());
        }
    });
    environments
}

fn live_snapshot<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    id: &EnvironmentId,
    version: Option<&'static str>,
) -> Signal<Snapshot> {
    let resource = client.server_updates().state(id.clone());
    let mut changes = futures::stream::select(client.changes(), resource.observe(0).map(|_| ()));
    let runtime = client.clone();
    let id = id.clone();
    let read = move || {
        let store = runtime.store().snapshot();
        let config = store
            .environments
            .get(&id)
            .and_then(|env| env.config.as_deref());
        let current_version = config.map(|config| config.environment.server_version.0.as_str());
        let state = runtime
            .server_updates()
            .sync_server_version(&id, current_version);
        let maintain = runtime.can_maintain_server(&id);
        let notice = config
            .zip(version)
            .filter(|_| {
                runtime
                    .client(&id)
                    .is_some_and(|client| client.session().is_some())
            })
            .and_then(|(config, version)| {
                let versions = resolve_server_config_version_mismatch(Some(config), version)?;
                let capability = &config.environment.capabilities.server_self_update;
                let action = if let Some(denial) =
                    managed_update_denial(config, Some(cli_release_channel(version)))
                {
                    Action::Managed(denial)
                } else if capability.is_none() {
                    Action::Manual(manual_server_update_command(
                        version,
                        config.environment.capabilities.server_installation.as_ref(),
                    ))
                } else if managed_server(config) && maintain {
                    if crosses_update_track(&versions.server_version, version) {
                        Action::SwitchTrack
                    } else {
                        Action::Update
                    }
                } else {
                    Action::None
                };
                Some(Notice { versions, action })
            });
        let track = config
            .filter(|config| managed_server(config))
            .map(|config| TrackTarget {
                version: config.environment.server_version.0.clone(),
                denial: managed_update_denial(config, None),
                nightly_denial: managed_update_denial(config, Some("nightly")),
                lookup: config.environment.capabilities.npm_release_lookup == Some(true),
                maintain,
            });
        Snapshot {
            current_version: current_version.map(str::to_owned),
            maintain,
            state,
            notice,
            track,
        }
    };
    let snapshot = signal(read());
    watch(async move {
        while changes.next().await.is_some() {
            snapshot.set(read());
        }
    });
    snapshot
}

pub(crate) fn track_state<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    id: &EnvironmentId,
) -> Signal<(Option<TrackTarget>, ServerUpdateState)> {
    let snapshot = live_snapshot(client, id, None);
    let result =
        signal(snapshot.with_untracked(|state| (state.track.clone(), state.state.clone())));
    effect(move || {
        result.set(snapshot.with(|state| (state.track.clone(), state.state.clone())));
    });
    result
}

pub(super) fn row<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    id: EnvironmentId,
    label: String,
    version: Option<&'static str>,
) -> AnyElement {
    let snapshot = live_snapshot(client, &id, version);
    let client = client.clone();
    let tasks = TaskOwner::here();
    region(
        move || snapshot.with(|current| (current.notice.clone(), current.state.clone())),
        move |(notice, state)| {
            if notice.is_none() && state == ServerUpdateState::Idle {
                return None;
            }
            let busy = matches!(state, ServerUpdateState::Running { .. });
            let heading = notice.as_ref().map_or_else(
                || label.clone(),
                |notice| {
                    format!(
                        "{} · {} → {}",
                        label, notice.versions.server_version, notice.versions.client_version
                    )
                },
            );
            let hint = notice.as_ref().and_then(|notice| {
                (matches!(notice.action, Action::None | Action::Manual(_)) && !busy).then(|| {
                    text(t(notice.versions.hint)).app_class(tw("text-xs text-muted-foreground"))
                })
            });
            let action = notice.and_then(|notice| {
                let control = match notice.action {
                    Action::Update if !busy => {
                        let (client, id) = (client.clone(), id.clone());
                        let target = notice.versions.client_version;
                        button(
                            ButtonContent::Label(t("Update server")),
                            ButtonVariant::Outline,
                            ButtonSize::Xs,
                            || false,
                            move || start_update(&client, &id, &target, tasks),
                        )
                        .into_element()
                    }
                    Action::Manual(command) if !busy => text(command)
                        .app_class(tw("font-mono text-xs"))
                        .into_element(),
                    Action::Managed(reason) => text(reason).into_element(),
                    Action::SwitchTrack => {
                        text(t("Switch tracks in About → Update track")).into_element()
                    }
                    _ => return None,
                };
                Some(control)
            });
            Some(
                view()
                    .app_class(tw("flex min-w-0 flex-col gap-1 px-2 py-1"))
                    .child(text(heading).app_class(tw("text-xs font-medium")))
                    .child(hint)
                    .child(action)
                    .child(progress(client.server_updates(), id.clone(), state)),
            )
        },
    )
}

pub(super) fn local_version_row<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    id: EnvironmentId,
    address: Option<String>,
    version: Option<&'static str>,
) -> AnyElement {
    let snapshot = live_snapshot(client, &id, version);
    let client = client.clone();
    let tasks = TaskOwner::here();
    region(
        move || snapshot.get(),
        move |Snapshot {
                  current_version,
                  maintain,
                  notice,
                  state,
                  ..
              }| {
            let running = matches!(state, ServerUpdateState::Running { .. });
            let failed = matches!(state, ServerUpdateState::Failed { .. });
            if !maintain && !running && !failed {
                return None;
            }
            let mut row =
                SettingsRowProps::titled("local-server-version", t("Version").into()).first();
            if !running && !failed {
                let description = current_version
                    .into_iter()
                    .chain(address.clone())
                    .collect::<Vec<_>>()
                    .join(" · ");
                row = row.description(move || {
                    if description.is_empty() {
                        t("Loading…").into()
                    } else {
                        description.clone().into()
                    }
                });
            } else {
                row = row.children(move || {
                    view()
                        .app_class(tw("mt-1 pb-2"))
                        .child(progress_line(&state))
                });
            }
            if let Some(notice) = notice.filter(|_| !running) {
                let client = client.clone();
                let id = id.clone();
                row = row.control(move || match &notice.action {
                    Action::Update => {
                        let target = notice.versions.client_version.clone();
                        let label = if failed {
                            t("Retry update")
                        } else {
                            tr(
                                "Update to {version}",
                                &[("version", Value::Text(target.clone()))],
                            )
                        };
                        let (client, id) = (client.clone(), id.clone());
                        button(
                            ButtonContent::Label(label),
                            ButtonVariant::Outline,
                            ButtonSize::Sm,
                            || false,
                            move || start_update(&client, &id, &target, tasks),
                        )
                        .into_element()
                    }
                    Action::Manual(command) => text(command.clone())
                        .app_class(tw("font-mono text-xs"))
                        .into_element(),
                    Action::Managed(reason) => text(reason.clone()).into_element(),
                    Action::SwitchTrack => {
                        text(t("Switch tracks in About → Update track")).into_element()
                    }
                    Action::None => view().into_element(),
                });
            }
            Some(settings_row(row))
        },
    )
}

fn start_update<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    id: &EnvironmentId,
    target: &str,
    tasks: TaskOwner,
) {
    match client.prepare_server_update(id, target.into()) {
        Ok(update) => {
            let reply = client.start_server_update(update);
            let service = client.server_updates();
            let id = id.clone();
            tasks.spawn(async move {
                if let Err(error) = reply.await
                    && !matches!(error, ClientError::Cancelled)
                {
                    report_start_error(&service, &id, &error);
                }
            });
        }
        Err(error) => report_preparation_error(&error),
    }
}

pub(super) fn progress_line(state: &ServerUpdateState) -> Option<AnyElement> {
    let message = match state {
        ServerUpdateState::Idle => return None,
        ServerUpdateState::Running { stage, .. } => match stage {
            ServerUpdateStage::Downloading | ServerUpdateStage::Installing => t("Downloading…"),
            ServerUpdateStage::Resuming => t("Restarting…"),
        },
        ServerUpdateState::Succeeded { target_version } => tr(
            "Reconnected on t3@{version}.",
            &[("version", Value::Text(target_version.clone()))],
        ),
        ServerUpdateState::Failed { message, .. } => message.clone(),
    };
    let line = text(message);
    Some(if matches!(state, ServerUpdateState::Failed { .. }) {
        line.role(AccessibilityRole::Alert)
            .app_class(tw("text-xs text-destructive"))
            .into_element()
    } else {
        line.app_class(tw("text-xs")).into_element()
    })
}

pub(crate) fn progress(
    service: t3_client::services::updates::ServerUpdateService,
    id: EnvironmentId,
    state: ServerUpdateState,
) -> Option<AnyElement> {
    let status = progress_line(&state)?;
    let settled = matches!(
        state,
        ServerUpdateState::Succeeded { .. } | ServerUpdateState::Failed { .. }
    );
    Some(
        view()
            .app_class(tw("flex min-w-0 flex-col gap-1"))
            .child(status)
            .child(settled.then(|| {
                button(
                    ButtonContent::Custom {
                        label: t("Dismiss server update result"),
                        child: text(t("Dismiss"))
                            .app_class(tw("text-xs font-medium text-muted-foreground"))
                            .into_element(),
                    },
                    ButtonVariant::GhostMuted,
                    ButtonSize::Xs,
                    || false,
                    move || service.dismiss_result(&id),
                )
            }))
            .into_element(),
    )
}

pub(crate) fn report_preparation_error(error: &ClientError) {
    if !toast::report_session_refusal(error) {
        toast::toast_manager().add(toast::ToastOptions {
            variant: toast::Variant::Error,
            title: crate::i18n::Text::content(error.to_string()),
            ..Default::default()
        });
    }
}

pub(crate) fn report_start_error(
    service: &t3_client::services::updates::ServerUpdateService,
    id: &EnvironmentId,
    error: &ClientError,
) {
    let snapshot = service.state(id.clone()).snapshot();
    if !matches!(
        snapshot.value.as_deref(),
        Some(ServerUpdateState::Failed { .. })
    ) {
        report_preparation_error(error);
    }
}
