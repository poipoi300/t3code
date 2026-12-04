//! Port of KeybindingsUpdateToast.tsx and KeybindingsConfigWarning.tsx.

use std::rc::Rc;

use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    rpc::RpcCallError,
    types::EnvironmentId,
    view_logic::shell::keybindings::{UpdateToast, UpdateToastController},
    workspace::project_ops::editor::{PreferredEditorError, open_in_preferred_editor},
};
use t3_contracts::{
    auth::AuthEnvironmentScope, rpc::WsShellOpenInEditorError, server::ServerConfig,
};

use crate::{
    i18n::Text,
    runtime::{backend::EnvironmentEntry, tasks::TaskOwner},
    ui::{
        button::ButtonVariant,
        toast::{
            Action, ThreadToastData, ToastOptions, Variant, stacked_thread_toast, toast_manager,
        },
    },
};

pub(super) fn install<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    platform: P,
    primary: Signal<Option<EnvironmentId>>,
    catalogue: Signal<Vec<EnvironmentEntry>>,
) {
    let controller = stored(UpdateToastController::default());
    let owner = Owner::current();
    let tasks = TaskOwner::here();
    let environment = computed({
        let client = client.clone();
        move || {
            catalogue.with(|_| ());
            primary
                .get()
                .or_else(|| client.settings().primary_environment())
        }
    });
    effect(move || {
        let Some(environment) = environment.get() else {
            return;
        };
        let client = client.clone();
        let platform = platform.clone();
        let store = client.store().clone();
        let subscription = store.subscribe_config_events(environment.clone(), move |event| {
            owner.run(|| {
                let now = platform.now_epoch_ms() as i64;
                let decision = controller.with(|controller| controller.handle(Some(event), now));
                match decision {
                    Some(UpdateToast::Success) => {
                        toast_manager().add(ToastOptions {
                            variant: Variant::Success,
                            title: Text::client_key("Keybindings updated"),
                            description: Some(Text::client_key(
                                "Keybindings configuration reloaded successfully.",
                            )),
                            ..ToastOptions::default()
                        });
                    }
                    Some(UpdateToast::InvalidConfiguration(message)) => {
                        let config = client
                            .store()
                            .snapshot()
                            .environments
                            .get(&environment)
                            .and_then(|state| state.config.clone());
                        config_warning(
                            &client,
                            &platform,
                            environment.clone(),
                            config,
                            message,
                            tasks,
                        );
                    }
                    None => {}
                }
            });
        });
        cleanup(move || drop(subscription));
    });
}

fn config_warning<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    platform: &P,
    environment: EnvironmentId,
    config: Option<Rc<ServerConfig>>,
    message: String,
    tasks: TaskOwner,
) {
    let can_operate = |client: &ClientRuntime<P>, environment: &EnvironmentId| {
        client
            .client(environment)
            .and_then(|connection| connection.session())
            .and_then(|endpoint| endpoint.grants_scope(AuthEnvironmentScope::OrchestrationOperate))
            == Some(true)
    };
    let disabled = !can_operate(client, &environment)
        || config.as_ref().is_none_or(|config| {
            config.keybindings_config_path.0.is_empty() || config.available_editors.0.is_empty()
        });
    let client = client.clone();
    let platform = platform.clone();
    let open = move || {
        let Some(config) = config.clone() else { return };
        let environment = environment.clone();
        let client = client.clone();
        let platform = platform.clone();
        tasks.spawn(async move {
            let open = async {
                let binding = client.bind_action(&environment, ())?;
                let endpoint = client
                    .client(&environment)
                    .and_then(|connection| connection.session())
                    .ok_or(ClientError::Disconnected)?;
                open_in_preferred_editor(
                    Some(&environment),
                    &config.available_editors.0,
                    None,
                    &config.keybindings_config_path.0,
                    &endpoint,
                    &platform,
                    |environment| {
                        client
                            .bind_action(environment, ())
                            .is_ok_and(|current| current == binding)
                            && can_operate(&client, environment)
                    },
                )
                .await
            };
            if let Err(error) = open.await {
                let error: PreferredEditorError = error;
                let description = match error {
                    PreferredEditorError::Rpc(error) => editor_rpc_description(error),
                    error => error.to_string(),
                };
                toast_manager().add(stacked_thread_toast(ToastOptions {
                    variant: Variant::Error,
                    title: Text::client_key("Unable to open keybindings file"),
                    description: Some(Text::content(description)),
                    ..ToastOptions::default()
                }));
            }
        });
    };
    toast_manager().add(stacked_thread_toast(ToastOptions {
        variant: Variant::Warning,
        title: Text::client_key("Invalid keybindings configuration"),
        description: Some(Text::content(message)),
        action: Some(Action {
            label: Text::client_key("Open keybindings.json"),
            disabled,
            on_press: Rc::new(open),
        }),
        data: ThreadToastData {
            action_variant: Some(ButtonVariant::Outline),
            keep_open_on_action: true,
            ..ThreadToastData::default()
        },
        ..ToastOptions::default()
    }));
}

fn editor_rpc_description(error: RpcCallError) -> String {
    if let RpcCallError::Rejected(rejections) = &error
        && let Some(rejection) = rejections.iter().find_map(|value| {
            serde_json::from_value::<WsShellOpenInEditorError>(value.clone()).ok()
        })
    {
        return match rejection {
            WsShellOpenInEditorError::EnvironmentAuthorizationError(error) => error.message,
            WsShellOpenInEditorError::ExternalLauncherError(error) => launcher_description(*error),
        };
    }
    error.into_client_error().to_string()
}

fn launcher_description(error: t3_contracts::editor::ExternalLauncherError) -> String {
    use t3_contracts::editor::{
        ExternalLauncherBrowserSpawnError, ExternalLauncherCommandNotFoundError,
        ExternalLauncherEditorSpawnError, ExternalLauncherError,
        ExternalLauncherUnknownEditorError, ExternalLauncherUnsupportedEditorError,
        ExternalLauncherUnsupportedTargetError,
    };

    match error {
        ExternalLauncherError::UnknownEditor(
            ExternalLauncherUnknownEditorError::ExternalLauncherUnknownEditorError { editor },
        ) => format!("Unknown editor: {editor}"),
        ExternalLauncherError::UnsupportedEditor(
            ExternalLauncherUnsupportedEditorError::ExternalLauncherUnsupportedEditorError {
                editor,
            },
        ) => format!("Unsupported editor: {}", editor_wire_id(editor)),
        ExternalLauncherError::CommandNotFound(
            ExternalLauncherCommandNotFoundError::ExternalLauncherCommandNotFoundError {
                command,
                ..
            },
        ) => format!("Editor command not found: {command}"),
        ExternalLauncherError::UnsupportedTarget(
            ExternalLauncherUnsupportedTargetError::ExternalLauncherUnsupportedTargetError {
                editor,
            },
        ) => format!(
            "{} cannot open a path containing line breaks or double quotes",
            editor_wire_id(editor)
        ),
        ExternalLauncherError::BrowserSpawn(
            ExternalLauncherBrowserSpawnError::ExternalLauncherBrowserSpawnError {
                command,
                args,
                target,
                ..
            },
        ) => {
            let command_line = std::iter::once(command)
                .chain(args)
                .collect::<Vec<_>>()
                .join(" ");
            format!("Failed to launch browser target '{target}' with '{command_line}'")
        }
        ExternalLauncherError::EditorSpawn(
            ExternalLauncherEditorSpawnError::ExternalLauncherEditorSpawnError {
                command,
                args,
                editor,
                target,
                ..
            },
        ) => {
            let command_line = std::iter::once(command)
                .chain(args)
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "Failed to launch '{target}' in {} with '{command_line}'",
                editor_wire_id(editor)
            )
        }
    }
}

fn editor_wire_id(editor: t3_contracts::editor::EditorId) -> String {
    match serde_json::to_value(editor) {
        Ok(serde_json::Value::String(id)) => id,
        _ => format!("{editor:?}"),
    }
}
