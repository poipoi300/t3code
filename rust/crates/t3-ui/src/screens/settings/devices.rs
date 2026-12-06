//! DevicesSettingsPanel and DeviceSourcesSettings.
mod editor;
mod sources;
mod versions;
use super::shell::{
    SettingsContext, SettingsRowProps, region, settings_page_container, settings_row,
    settings_section, use_settings,
};
use crate::{
    i18n::{Text, t},
    runtime::tasks::{TaskOwner, watch},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button, button_reactive},
        switch::{ControlState, Size, switch},
        toast::{ToastOptions, Variant, toast_manager},
    },
};
use futures::StreamExt;
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::rc::Rc;
use t3_client::{
    services::settings::{
        devices::{DeviceSession, HostKind, HostRow, SourceWriter, busy, tool_actions},
        scope::settings_scope_environment_label,
        sessions::SettingsSessions,
    },
    types::EnvironmentId,
};
use t3_contracts::device::{DeviceHostKind, DeviceListInput, DeviceServiceState, DeviceUpdateTool};
#[derive(Clone, PartialEq)]
struct Member {
    id: EnvironmentId,
    label: String,
    serial: u64,
    generation: u64,
    writable: bool,
}
#[derive(Clone, Copy)]
struct Live {
    member: Stored<Member>,
    session: Stored<DeviceSession>,
    state: Signal<Option<Rc<DeviceServiceState>>>,
}
#[derive(Clone, Copy)]
struct Page {
    context: SettingsContext,
    sessions: Stored<Option<SettingsSessions>>,
    writer: Stored<Option<SourceWriter>>,
    members: Stored<Vec<Live>>,
    primary: Option<Live>,
    pending: Signal<bool>,
    /// The tool command in flight: `update-hub`, `update-agent` or `check`.
    tool_pending: Signal<Option<&'static str>>,
    /// The last failed update, by tool (`hub` when true).
    tool_error: Signal<Option<(bool, String)>>,
    /// The last failed host retry from `DeviceHostUpdates`.
    retry_error: Signal<Option<String>>,
    tasks: TaskOwner,
    /// Owns tool updates and host retries outside `region` so disconnect rebuilds never cancel them.
    tool_tasks: TaskOwner,
}
impl Page {
    fn project(self) -> bool {
        self.context
            .view()
            .is_some_and(|v| v.scope.is_project_scope())
    }
    fn settings(self) -> Vec<(EnvironmentId, Value)> {
        self.context
            .view()
            .map(|v| {
                v.selected
                    .connected
                    .iter()
                    .filter_map(|e| {
                        let s = &e.config.as_ref()?.settings;
                        Some((
                            e.environment_id.clone(),
                            json!({
                                "enableDeviceSupport":s.enable_device_support,
                                "simlockDeviceHostsEnabled":s.simlock_device_hosts_enabled,
                                "deviceHosts":s.device_hosts,
                                "easDeviceHosts":s.eas_device_hosts,
                                "simlockDeviceHosts":s.simlock_device_hosts,
                            }),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    fn can_edit(self) -> bool {
        !self.project()
            && !self.pending.get()
            && !self.members.with(|m| m.is_empty())
            && self
                .members
                .with(|m| m.iter().any(|m| m.session.get().writable()))
    }
}
pub fn screen() -> AnyElement {
    let c = use_settings();
    let sessions = stored(use_context::<SettingsSessions>());
    let writer = stored(use_context::<SourceWriter>());
    // Kept outside the reactive environment region so a disconnect keeps tool/retry feedback visible
    // until retry or page remount (unlike TS, which keys and remounts on disconnect).
    let tool_pending = signal(None::<&'static str>);
    let tool_error = signal(None::<(bool, String)>);
    let retry_error = signal(None::<String>);
    let tool_tasks = TaskOwner::here();
    settings_page_container(region(
        move || {
            c.revision();
            let scope = c.view();
            let primary = scope.as_ref().and_then(|s| {
                s.selected
                    .representative
                    .as_ref()
                    .map(|e| e.environment_id.clone())
            });
            let members = scope
                .iter()
                .flat_map(|s| {
                    s.selected.connected.iter().filter_map(|e| {
                        let (serial, generation, _) = sessions.get()?.session(&e.environment_id)?;
                        let device = sessions.get()?.device_session(&e.environment_id).ok()?;
                        Some(Member {
                            id: e.environment_id.clone(),
                            label: settings_scope_environment_label(e, &s.selected.environments),
                            serial,
                            generation,
                            writable: device.writable(),
                        })
                    })
                })
                .collect::<Vec<_>>();
            (scope.map(|s| s.search.clone()), primary, members)
        },
        move |(_, primary, members)| {
            let members = members
                .into_iter()
                .filter_map(|m| {
                    let session = sessions.get()?.device_session(&m.id).ok()?;
                    let state = signal(None);
                    let mut updates = session.state();
                    watch(async move {
                        while let Some(next) = updates.next().await {
                            state.set(next.ok().map(Rc::new));
                        }
                    });
                    Some(Live {
                        member: stored(m),
                        session: stored(session),
                        state,
                    })
                })
                .collect::<Vec<_>>();
            let primary = members
                .iter()
                .find(|m| m.member.with(|m| Some(&m.id) == primary.as_ref()))
                .copied();
            let p = Page {
                context: c,
                sessions,
                writer,
                primary,
                members: stored(members),
                pending: signal(false),
                tool_pending,
                tool_error,
                retry_error,
                tasks: TaskOwner::here(),
                tool_tasks,
            };
            view()
                .app_class(tw("flex flex-col gap-8"))
                .child(settings_section(
                    "devices",
                    Text::from("Devices"),
                    view()
                        .child(control(p, true))
                        .child(control(p, false))
                        .child(versions::host_updates(p)),
                ))
                .child(sources::section(p))
        },
    ))
    .into_element()
}
fn control(p: Page, hub: bool) -> AnyElement {
    let (id, key, label, keys): (_, _, _, &'static [&'static str]) = if hub {
        (
            "device-hub",
            "enableDeviceSupport",
            "Device hub",
            &["enableDeviceSupport"],
        )
    } else {
        (
            "agent-device-access",
            "enableAgentDeviceAccess",
            "Agent device access",
            &["enableAgentDeviceAccess"],
        )
    };
    let disabled = move || {
        let Some(primary) = p.primary else {
            return true;
        };
        if p.pending.get() || !primary.session.get().writable() {
            return true;
        }
        if p.project() {
            return hub;
        }
        if primary.state.with(|s| s.as_ref().is_none_or(|s| busy(s))) {
            return true;
        }
        !hub && !p
            .settings()
            .iter()
            .any(|(_, s)| s["enableDeviceSupport"] == true)
    };
    settings_row(
        SettingsRowProps::searchable(id)
            .server(keys)
            .description(move || {
                let version = p
                    .primary
                    .and_then(|m| m.state.get())
                    .and_then(|s| {
                        s.hosts
                            .iter()
                            .find(|h| h.kind == DeviceHostKind::Local)
                            .and_then(|h| h.tools.as_ref()?.as_ref())
                            .map(|tools| {
                                let v = if hub { &tools.hub } else { &tools.agent };
                                v.running_version
                                    .clone()
                                    .or_else(|| {
                                        v.installed_versions
                                            .iter()
                                            .find(|n| *n == &v.required_version)
                                            .cloned()
                                    })
                                    .or_else(|| v.installed_versions.last().cloned())
                                    .map(|s| format!("v{s}"))
                                    .unwrap_or_else(|| t("Not installed"))
                            })
                    })
                    .unwrap_or_else(|| t("Version unknown"));
                let prefix = if hub {
                    "Open simulators and emulators in the Device panel. Hub: {version}"
                } else {
                    "New agent sessions can open and drive these devices. agent-device: {version}"
                };
                Text::content(crate::i18n::tr(
                    prefix,
                    &[("version", crate::i18n::Value::Text(version))],
                ))
            })
            .control(move || {
                view()
                    .app_class(tw("flex flex-row items-center gap-2"))
                    .child(tool_row(p, hub))
                    .child(switch(
                        label,
                        ControlState {
                            checked: Prop::bind(move || {
                                !p.context.mixed(keys) && p.context.setting(key) == true
                            }),
                            mixed: Prop::bind(move || p.context.mixed(keys)),
                            disabled: Prop::bind(disabled),
                            ..Default::default()
                        },
                        Size::Default,
                        move |checked| {
                            if disabled() {
                                return;
                            }
                            if !hub && p.project() {
                                p.context.update(json!({key:checked}));
                                return;
                            }
                            let Some(scope) = p.context.view() else {
                                return;
                            };
                            let members = p.members.get();
                            p.pending.set(true);
                            let targets = scope
                                .selected
                                .environments
                                .iter()
                                .map(|e| {
                                    (
                                        e.label.clone(),
                                        members
                                            .iter()
                                            .find(|m| m.member.get().id == e.environment_id)
                                            .map(|m| m.session.get()),
                                    )
                                })
                                .collect::<Vec<_>>();
                            p.tasks.spawn(async move {
                                let failed = futures::future::join_all(targets.into_iter().map(
                                    |(label, session)| async move {
                                        let Some(session) = session else {
                                            return Some(label);
                                        };
                                        let agent = if hub {
                                            (!checked).then_some(false)
                                        } else {
                                            Some(checked)
                                        };
                                        session
                                            .configure(hub.then_some(checked), agent)
                                            .await
                                            .err()
                                            .map(|_| label)
                                    },
                                ))
                                .await
                                .into_iter()
                                .flatten()
                                .collect::<Vec<_>>();
                                p.pending.set(false);
                                if !failed.is_empty() {
                                    error(
                                        "Device settings not saved on all environments",
                                        format!("Could not update {}.", failed.join(", ")),
                                    );
                                }
                            });
                        },
                    ))
            }),
    )
    .into_element()
}
fn tool_error_alert(p: Page, hub: bool) -> AnyElement {
    dynamic(move || {
        p.tool_error
            .get()
            .filter(|(failed_hub, _)| *failed_hub == hub)
            .map(|(_, message)| {
                text(message)
                    .role(AccessibilityRole::Alert)
                    .app_class(tw("text-xs text-destructive"))
            })
    })
    .into_element()
}
fn run_tool_action(p: Page, primary: Live, hub: bool, busy: bool, check: bool) {
    if p.pending.get_untracked() || p.tool_pending.get_untracked().is_some() || busy {
        return;
    }
    let Some(state) = primary.state.get_untracked() else {
        return;
    };
    let update_key = if hub { "update-hub" } else { "update-agent" };
    p.tool_pending
        .set(Some(if check { "check" } else { update_key }));
    p.tool_error.set(None);
    let session = primary.session.get();
    let tool = if hub {
        DeviceUpdateTool::Hub
    } else {
        DeviceUpdateTool::Agent
    };
    p.tool_tasks.spawn(async move {
        let result = if check {
            session.inspect_tools(&state).await
        } else {
            session.update_tool(&state, tool).await
        };
        match result {
            Ok(state) => {
                let _ = primary.state.try_set(Some(Rc::new(state)));
            }
            Err(err) if !check => {
                let _ = p.tool_error.try_set(Some((hub, err.to_string())));
            }
            _ => {}
        }
        let _ = p.tool_pending.try_set(None);
    });
}
fn tool_row(p: Page, hub: bool) -> AnyElement {
    let Some(primary) = p.primary else {
        return tool_error_alert(p, hub);
    };
    let tool = move || {
        if hub {
            DeviceUpdateTool::Hub
        } else {
            DeviceUpdateTool::Agent
        }
    };
    let update_key = if hub { "update-hub" } else { "update-agent" };
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(region(
            move || {
                primary
                    .state
                    .get()
                    .map(|s| (tool_actions(&s, &tool()), busy(&s)))
            },
            move |state| {
                state.map(|(offered, busy)| {
                    let disabled =
                        move || busy || p.pending.get() || p.tool_pending.get().is_some();
                    view()
                        .app_class(tw("flex flex-wrap gap-2"))
                        .child(offered.update.then(|| {
                            btn_reactive(
                                move || {
                                    if p.tool_pending.get() == Some(update_key) {
                                        "Updating…"
                                    } else {
                                        "Update"
                                    }
                                },
                                disabled,
                                move || run_tool_action(p, primary, hub, busy, false),
                            )
                        }))
                        .child(offered.inspect.then(|| {
                            btn_reactive(
                                move || {
                                    if p.tool_pending.get() == Some("check") {
                                        "Checking…"
                                    } else {
                                        "Check versions"
                                    }
                                },
                                disabled,
                                move || run_tool_action(p, primary, hub, busy, true),
                            )
                        }))
                        .child(versions::versions(p, hub))
                })
            },
        ))
        .child(tool_error_alert(p, hub))
        .into_element()
}
fn btn(
    label: &'static str,
    disabled: impl Fn() -> bool + 'static,
    run: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(t(label)),
        ButtonVariant::Outline,
        ButtonSize::Sm,
        disabled,
        run,
    )
    .into_element()
}
fn btn_reactive(
    label: impl Fn() -> &'static str + 'static,
    disabled: impl Fn() -> bool + 'static,
    run: impl Fn() + 'static,
) -> AnyElement {
    button_reactive(
        move || t(label()),
        ButtonVariant::Outline,
        ButtonSize::Sm,
        disabled,
        run,
    )
    .into_element()
}
fn error(title: &'static str, description: String) {
    toast_manager().add(ToastOptions {
        variant: Variant::Error,
        title: Text::from(title),
        description: Some(Text::content(description)),
        ..Default::default()
    });
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use serde_json::json;
    use std::sync::Mutex;
    use t3_client::{
        ClientStore,
        composition::{ClientRuntime, Spawner},
        testing::{CallKind, environment::FakeEnvironment},
    };
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    static FIXTURE: Mutex<()> = Mutex::new(());

    #[component]
    fn BusyGateHarness() -> impl IntoElement {
        crate::theme::install(&Default::default());
        provide_context(crate::state::nav::Navigator::new(
            crate::state::nav::Route::Settings(crate::state::nav::SettingsPage::Devices),
        ));
        let owner = Owner::current();
        let spawner: Spawner = Rc::new(move |task| {
            owner.run(|| {
                spawn(task);
            });
        });
        let server = FakeEnvironment::new("devices", spawner.clone());
        server.set_permissions(&[
            "orchestration:read",
            "orchestration:operate",
            "settings:write",
        ]);
        server.register("device.list", CallKind::Unary);
        let state_json = json!({
            "supportsToolUpdate": true,
            "supportsToolInspection": true,
            "hostStatus": "ready",
            "hostStatuses": {},
            "devices": [],
            "sessions": [],
            "hosts": [{
                "id": "local",
                "label": "This machine",
                "kind": "local",
                "agentDeviceInstalled": true,
                "hubInstalled": true,
                "platforms": [],
                "tools": {
                    "hub": {"requiredVersion": "2.0.0", "installedVersions": ["1.0.0"], "runningVersion": null},
                    "agent": {"requiredVersion": "2.0.0", "installedVersions": ["2.0.0"], "runningVersion": null}
                }
            }],
            "onboardingCompleted": true,
            "agentAccessEnabled": true,
            "hubBasePath": "/api/device-hub",
            "revision": 1
        });
        server.reply("device.list", Ok(state_json.clone()));
        let client = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawner.clone(),
        );
        let env_id = EnvironmentId("devices".into());
        let context = SettingsContext::for_task_environment(
            crate::runtime::services::settings::settings(&client),
            &env_id,
        );
        let sessions = client.settings_sessions();
        let ready = signal(false);
        let outcome = signal(String::new());
        let pair_client = client.clone();
        let pair_server = server.clone();
        let pair_env = env_id.clone();
        let inspect_server = server.clone();
        on_key("f9", move |_| {
            assert_eq!(
                inspect_server.calls("device.list"),
                [json!({"updateTool": "hub"})]
            );
            outcome.set("calls=1".into());
        });
        spawn(
            async move {
                let mut changes = pair_client.changes();
                pair_client.pair(pair_server.pairing()).await.expect("pair");
                let session = loop {
                    if let Ok(session) = sessions.device_session(&pair_env) {
                        break session;
                    }
                    changes.next().await.expect("client change");
                };
                let parsed: DeviceServiceState =
                    serde_json::from_value(state_json).expect("device state");
                let live = Live {
                    member: stored(Member {
                        id: pair_env,
                        label: "Devices".into(),
                        serial: 1,
                        generation: 1,
                        writable: true,
                    }),
                    session: stored(session),
                    state: signal(Some(Rc::new(parsed))),
                };
                let page = Page {
                    context,
                    sessions: stored(Some(sessions)),
                    writer: stored(None),
                    members: stored(vec![live]),
                    primary: Some(live),
                    pending: signal(false),
                    tool_pending: signal(None),
                    tool_error: signal(None),
                    retry_error: signal(None),
                    tasks: TaskOwner::here(),
                    tool_tasks: TaskOwner::here(),
                };
                // While busy, pending, or another tool command is in flight, the gate drops the run.
                run_tool_action(page, live, true, true, false);
                assert_eq!(page.tool_pending.get_untracked(), None);
                page.pending.set(true);
                run_tool_action(page, live, true, false, false);
                assert_eq!(page.tool_pending.get_untracked(), None);
                page.pending.set(false);
                page.tool_pending.set(Some("check"));
                run_tool_action(page, live, true, false, false);
                assert_eq!(page.tool_pending.get_untracked(), Some("check"));
                assert!(pair_server.calls("device.list").is_empty());

                // Once clear, one run is allowed through.
                page.tool_pending.set(None);
                run_tool_action(page, live, true, false, false);
                assert_eq!(page.tool_pending.get_untracked(), Some("update-hub"));
                ready.set(true);
            }
            .boxed_local(),
        );
        view()
            .child(text(move || if ready.get() { "ready" } else { "waiting" }))
            .child(text(move || outcome.get()))
    }

    #[test]
    fn tool_action_gate_blocks_busy_pending_and_reentrant_runs() {
        let _guard = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
        let mut app = Headless::start(EngineConfig::new(Root::new::<BusyGateHarness>(|| ())))
            .expect("start busy gate harness");
        app.wait_for("ready").expect("gate assertions passed");
        app.settle();
        app.press_key("f9").expect("inspect device.list calls");
        app.wait_for("calls=1")
            .expect("exactly one call sent when clear");
    }
}
