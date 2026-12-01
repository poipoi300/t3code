//! Version skew and managed server update progress.
use crate::{
    i18n::{Value, t, tr},
    runtime::tasks::{TaskOwner, watch},
    screens::settings::shell::region,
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
    services::updates::{ServerUpdateStage, ServerUpdateState, update_state_for_server_version},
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
        let state = update_state_for_server_version(
            resource
                .snapshot()
                .value
                .as_deref()
                .cloned()
                .unwrap_or_default(),
            current_version,
        );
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
                            move || match client.prepare_server_update(&id, target.clone()) {
                                Ok(update) => {
                                    let reply = client.start_server_update(update);
                                    let service = client.server_updates();
                                    let id = id.clone();
                                    tasks.spawn(async move {
                                        if let Err(error) = reply.await {
                                            report_start_error(&service, &id, &error);
                                        }
                                    });
                                }
                                Err(error) => report_preparation_error(&error),
                            },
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

pub(crate) fn progress(
    service: t3_client::services::updates::ServerUpdateService,
    id: EnvironmentId,
    state: ServerUpdateState,
) -> Option<AnyElement> {
    let (message, failed, settled) = match state {
        ServerUpdateState::Idle => return None,
        ServerUpdateState::Running { stage, .. } => (
            match stage {
                ServerUpdateStage::Downloading | ServerUpdateStage::Installing => t("Downloading…"),
                ServerUpdateStage::Resuming => t("Restarting…"),
            },
            false,
            false,
        ),
        ServerUpdateState::Succeeded { target_version } => (
            tr(
                "Reconnected on t3@{version}.",
                &[("version", Value::Text(target_version))],
            ),
            false,
            true,
        ),
        ServerUpdateState::Failed { message, .. } => (message, true, true),
    };
    let status = text(message);
    let status = if failed {
        status
            .role(AccessibilityRole::Alert)
            .app_class(tw("text-xs text-destructive"))
    } else {
        status.app_class(tw("text-xs"))
    };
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
