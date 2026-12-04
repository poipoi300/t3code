//! Providers settings for the environment selected by the settings route.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
};

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::{
    ClientError,
    composition::{ClientRuntime, first_run::SetupTerminalState},
    platform::Platform,
    services::{
        providers::{
            BoundProviderSettings, ProviderConfirmation, ProviderConfirmationTarget,
            ProviderSettings, ProviderSettingsRow, ProviderStatusTone,
            chatgpt::{ChatGptSignInRoute, chatgpt_account_email, chatgpt_saved_accounts},
            provider_driver_allowed, provider_override_patch, provider_settings_rows,
            provider_settings_status,
        },
        settings::{scope::ScopeKind, scoped::SettingsPatch, service::SettingsScopeView},
        terminal_sessions::TerminalLaunch,
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::{provider_readiness, shell::models},
};
use t3_contracts::{
    acp_registry::{
        AcpRegistryDeleteSessionInput, AcpRegistryImportSessionInput, AcpRegistryListSessionsInput,
        AcpRegistryListSessionsResult, AcpRegistryManagedBinaryUninstallInput,
    },
    auth::AuthEnvironmentScope as Scope,
    base_schemas::{ProjectId, TrimmedNonEmptyString},
    model_selection::ModelSelection,
    provider_instance::{ProviderInstanceConfig, ProviderInstanceId, ProviderInstanceMutation},
    provider_setup::{
        ProviderAuthCancelInput, ProviderAuthInteraction, ProviderAuthPhase,
        ProviderAuthRemoveMethodInput, ProviderAuthRespondInput, ProviderAuthResponse,
        ProviderAuthStartInput, ProviderAuthState, ProviderBrowserAuthAction,
        ProviderInstallCancelInput, ProviderInstallPhase, ProviderInstallState, ProviderSetupInput,
    },
    server::{ServerConfig, ServerProvider, ServerProviderAuthStatus},
};

use super::shell::{
    SettingsContext, SettingsRowProps, region, settings_group, settings_page_container,
    settings_row, settings_section, use_settings,
};
use crate::{
    i18n::{Text, Value as MsgValue, t, tr},
    runtime::{
        services::{links::link_opener_here, terminal::TerminalServices},
        tasks::{TaskOwner, watch},
    },
    screens::chatgpt_sign_in::{
        AccountRemoval, CHANGE_ACCOUNT, Handoff, SignIn, Stage, account_picker,
    },
    state::url::UrlState,
    theme::{cn, tw},
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        confirm::{ConfirmDialogOptions, ConfirmDialogVariant, request_confirm_dialog},
        icon::{Icon, provider_icon},
        select::{SelectItem, SelectProps, Size as SelectSize, Value as SelectValue, select},
        switch::{ControlState, Size as SwitchSize, switch},
        toast::{ToastOptions, Variant, toast_manager},
    },
};

enum Command {
    Update(SettingsPatch),
    ModelPreferences(SettingsPatch),
    UninstallRegistryBinary(AcpRegistryManagedBinaryUninstallInput),
    Instance(ProviderInstanceMutation),
    Enable(ProviderInstanceId, bool),
    DeleteSession(AcpRegistryDeleteSessionInput),
}

/// This device's own settings: nothing goes to an environment.
enum DeviceCommand {
    Update(SettingsPatch),
    SetLoadWeight(t3_contracts::base_schemas::TrimmedNonEmptyString, i64),
}

enum AuthCommand {
    Start(ProviderAuthStartInput),
    Respond(ProviderAuthRespondInput),
    /// A pasted redirect URL for the flow: passed on, never opened or fetched here.
    Complete(ProviderInstanceId, TrimmedNonEmptyString, String),
    Cancel(ProviderAuthCancelInput),
    Logout(ProviderSetupInput),
    RemoveMethod(ProviderAuthRemoveMethodInput),
}

#[derive(Clone)]
enum InstallCommand {
    Start(ProviderSetupInput),
    Cancel(ProviderInstallCancelInput),
    Remove(ProviderSetupInput),
}

type Call<T> = LocalBoxFuture<'static, Result<T, ClientError>>;
type States<T> = LocalBoxStream<'static, Result<T, ClientError>>;
type Request<I, T = ()> = Rc<dyn Fn(EnvironmentId, I) -> Call<T>>;
type Follow<T> = Rc<dyn Fn(&EnvironmentId, ProviderSetupInput) -> States<T>>;
type Grants = Rc<dyn Fn(&EnvironmentId, Scope) -> bool>;
type BindHandoff =
    Rc<dyn Fn(&EnvironmentId, &ProviderInstanceId) -> Result<Rc<dyn Handoff>, ClientError>>;
type BindConfirmation =
    Rc<dyn Fn(&EnvironmentId, ProviderConfirmationTarget) -> ProviderConfirmation>;
type BindWrites = Rc<dyn Fn(&EnvironmentId) -> Result<Bound, ClientError>>;
type OpenSetupTerminal = Rc<
    dyn Fn(
        &SetupTerminal,
    ) -> Result<(String, LocalBoxStream<'static, SetupTerminalState>), ClientError>,
>;

/// Provider writes on one environment session ([`BoundProviderSettings`]): refused with
/// `SessionChanged` once it is replaced, `DeliveryUnknown` when a reply is lost, never resent.
#[derive(Clone)]
struct Bound {
    command: Rc<dyn Fn(Command) -> Call<()>>,
    auth: Rc<dyn Fn(AuthCommand) -> Call<ProviderAuthState>>,
    install: Rc<dyn Fn(InstallCommand) -> Call<ProviderInstallState>>,
    import_session: Rc<dyn Fn(AcpRegistryImportSessionInput) -> Call<ThreadId>>,
}

impl Bound {
    fn new<P: Platform + Clone + 'static>(bound: BoundProviderSettings<P>) -> Self {
        let (auth, install, import) = (bound.clone(), bound.clone(), bound.clone());
        Self {
            command: Rc::new(move |command| {
                let bound = bound.clone();
                async move {
                    match command {
                        Command::Update(patch) => bound.update(patch).await,
                        Command::ModelPreferences(patch) => {
                            bound.update_model_preferences(patch).await
                        }
                        Command::UninstallRegistryBinary(input) => {
                            bound.uninstall_registry_binary(input).await
                        }
                        Command::Instance(mutation) => bound.mutate_instance(mutation).await,
                        Command::Enable(id, enabled) => bound.set_enabled(id, enabled).await,
                        Command::DeleteSession(input) => bound.delete_session(input).await,
                    }
                }
                .boxed_local()
            }),
            auth: Rc::new(move |command| {
                let bound = auth.clone();
                async move {
                    match command {
                        AuthCommand::Start(input) => bound.start_auth(input).await,
                        AuthCommand::Respond(input) => bound.respond_auth(input).await,
                        AuthCommand::Complete(instance, flow, url) => {
                            bound.complete_auth(instance, flow, &url).await
                        }
                        AuthCommand::Cancel(input) => bound.cancel_auth(input).await,
                        AuthCommand::Logout(input) => bound.logout(input).await,
                        AuthCommand::RemoveMethod(input) => bound.remove_auth_method(input).await,
                    }
                }
                .boxed_local()
            }),
            install: Rc::new(move |command| {
                let bound = install.clone();
                async move {
                    match command {
                        InstallCommand::Start(input) => bound.start_install(input).await,
                        InstallCommand::Cancel(input) => bound.cancel_install(input).await,
                        InstallCommand::Remove(input) => bound.remove_install(input).await,
                    }
                }
                .boxed_local()
            }),
            import_session: Rc::new(move |input| {
                let bound = import.clone();
                async move { bound.import_session(input).await }.boxed_local()
            }),
        }
    }
}

#[derive(Clone)]
pub(super) struct Services {
    grants: Grants,
    confirmation: BindConfirmation,
    /// Binds writes to an environment's current session.
    bind: BindWrites,
    device: Rc<dyn Fn(DeviceCommand) -> Call<()>>,
    /// Asks the environment to check its providers again; `true` after a setup terminal.
    refresh: Request<bool>,
    auth_state: Follow<ProviderAuthState>,
    install_state: Follow<ProviderInstallState>,
    setup_terminal: OpenSetupTerminal,
    terminals: TerminalServices,
    chatgpt_route: Rc<dyn Fn(&EnvironmentId) -> ChatGptSignInRoute>,
    chatgpt_handoff: BindHandoff,
    /// Owned by the settings route: a reconnect rebuilds the page under a sign-in.
    chatgpt: Rc<SignIn>,
    managed_sign_in: Request<
        (
            ProviderInstanceId,
            Option<t3_contracts::base_schemas::TrimmedNonEmptyString>,
        ),
        String,
    >,
    list_sessions: Request<AcpRegistryListSessionsInput, AcpRegistryListSessionsResult>,
    /// A new instance id for an added ChatGPT account (`codex_${randomUUID()}`).
    new_instance_id: Rc<dyn Fn() -> Option<ProviderInstanceId>>,
}

impl Services {
    pub(super) fn new<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> Self {
        let settings = ProviderSettings::new(client);
        let grants = settings.clone();
        let confirmation = settings.clone();
        let binder = settings.clone();
        let refresher = settings.clone();
        let client_settings = client.settings();
        let first_run = client.first_run();
        let terminal_setup = first_run.clone();
        let chatgpt_route = settings.clone();
        let chatgpt_handoff = settings.clone();
        let managed_auth = first_run.clone();
        let auth_state = settings.clone();
        let list_sessions = settings.clone();
        let device_settings = settings.clone();
        let ids = settings.clone();
        Self {
            chatgpt: SignIn::here(),
            grants: Rc::new(move |environment, scope| grants.grants(environment, scope)),
            confirmation: Rc::new(move |environment, target| {
                confirmation.bind_confirmation(environment, target)
            }),
            bind: Rc::new(move |environment| binder.bind(environment).map(Bound::new)),
            device: Rc::new(move |command| {
                let (client_settings, settings) =
                    (client_settings.clone(), device_settings.clone());
                async move {
                    match command {
                        DeviceCommand::Update(patch) => client_settings.update_client(patch).await,
                        DeviceCommand::SetLoadWeight(id, weight) => {
                            settings.set_load_weight(id, weight).await
                        }
                    }
                }
                .boxed_local()
            }),
            refresh: Rc::new(move |environment, after_setup| {
                let (settings, first_run) = (refresher.clone(), first_run.clone());
                async move {
                    if after_setup {
                        first_run.refresh_providers(&environment, None).await
                    } else {
                        settings.refresh(&environment).await
                    }
                }
                .boxed_local()
            }),
            auth_state: Rc::new(move |environment, target| {
                auth_state.auth_state(environment, target)
            }),
            install_state: Rc::new(move |environment, target| {
                settings.install_state(environment, target)
            }),
            setup_terminal: Rc::new(move |setup| {
                let id = terminal_setup.setup_terminal_id(&setup.driver)?;
                let stream = terminal_setup.setup_terminal(
                    setup.key.clone(),
                    id.clone(),
                    setup.cwd.clone(),
                    setup.instance.clone(),
                    setup.command.clone(),
                );
                Ok((id, stream))
            }),
            terminals: TerminalServices::new(client.terminals()),
            chatgpt_route: Rc::new(move |env| chatgpt_route.chatgpt_sign_in_route(env)),
            chatgpt_handoff: Rc::new(move |env, instance| {
                Ok(Rc::new(chatgpt_handoff.chatgpt_handoff(env, instance)?) as Rc<dyn Handoff>)
            }),
            // Bound as the sign-in is asked for, not when its task first runs.
            managed_sign_in: Rc::new(move |env, (instance, method)| {
                managed_auth.sign_in_page(&env, instance, method)
            }),
            list_sessions: Rc::new(move |environment, input| {
                let service = list_sessions.clone();
                async move { service.list_sessions(&environment, input).await }.boxed_local()
            }),
            new_instance_id: Rc::new(move || ids.new_chatgpt_account_id().ok()),
        }
    }
}

#[derive(Clone)]
struct Page {
    services: Services,
    context: SettingsContext,
    tasks: TaskOwner,
    selected: Signal<Option<ProviderInstanceId>>,
    refreshing: Signal<bool>,
    terminal: Signal<Option<SetupTerminal>>,
}

impl Page {
    /// Writes on `env`'s current session, or the session refusal when it has none.
    fn bind(&self, env: &EnvironmentId) -> Option<Bound> {
        let bound = (self.services.bind)(env).ok();
        if bound.is_none() {
            crate::ui::toast::show_session_refusal();
        }
        bound
    }

    /// A write made by one press, bound to the session it is pressed on.
    fn request(&self, env: EnvironmentId, command: Command, error: &'static str) {
        if let Some(bound) = self.bind(&env) {
            self.write(&bound, command, error);
        }
    }

    /// A write on `bound`, under the settings screen (useSettings' updateSettings), so a lost
    /// reply is still reported after a reconnect rebuilds this page.
    fn write(&self, bound: &Bound, command: Command, error: &'static str) {
        let future = (bound.command)(command);
        self.context.spawn(async move {
            if let Err(err) = future.await {
                show_error(error, err);
            }
        });
    }

    fn device(&self, command: DeviceCommand, error: &'static str) {
        let future = (self.services.device)(command);
        self.tasks.spawn(async move {
            if let Err(err) = future.await {
                show_error(error, err);
            }
        });
    }
}

/// A draft's write goes to the session it was started on. A refused write lets the next
/// attempt, made after reviewing it, bind the session shown by then.
#[derive(Clone)]
struct Draft {
    page: Rc<Page>,
    env: EnvironmentId,
    bound: Rc<RefCell<Option<Bound>>>,
}

impl Draft {
    fn new(page: Rc<Page>, env: EnvironmentId) -> Self {
        Self {
            page,
            env,
            bound: Rc::default(),
        }
    }

    /// The draft opens, or is first edited: it belongs to the current session.
    fn start(&self) {
        if self.bound.borrow().is_none() {
            let bound = (self.page.services.bind)(&self.env).ok();
            self.bound.replace(bound);
        }
    }

    /// Starts the draft at its first edit of `value`.
    fn start_on_edit(self, value: Signal<String>) {
        effect(move || {
            if !value.with(String::is_empty) {
                untracked(|| self.start());
            }
        });
    }

    /// The session to send the draft on, taken so a refusal is not reused.
    fn take(&self) -> Option<Bound> {
        let bound = self.bound.take();
        if bound.is_none() {
            return self.page.bind(&self.env);
        }
        bound
    }
}

fn show_error(title: &'static str, error: ClientError) {
    if crate::ui::toast::report_interrupted_write(&error) {
        return;
    }
    toast_manager().add(ToastOptions {
        variant: Variant::Error,
        title: Text::from(title),
        description: Some(Text::content(error.to_string())),
        ..Default::default()
    });
}

pub fn screen() -> AnyElement {
    let context = use_settings();
    let services = use_context::<Services>();
    let url = use_context::<UrlState>();
    let target = move || {
        url.and_then(|url| {
            let url = url.location.get();
            url.search
                .trim_start_matches('?')
                .split('&')
                .find_map(|pair| {
                    let (key, value) = pair.split_once('=')?;
                    let value = percent_encoding::percent_decode_str(value)
                        .decode_utf8()
                        .ok()?;
                    (key == "instanceId" && !value.trim().is_empty())
                        .then(|| ProviderInstanceId(value.trim().to_owned()))
                })
        })
    };
    let page = services.map(|services| {
        Rc::new(Page {
            services,
            context,
            tasks: TaskOwner::here(),
            selected: signal(None),
            refreshing: signal(false),
            terminal: signal(None),
        })
    });
    let target = computed(target);
    let environment = computed(move || {
        context
            .view()?
            .selected
            .representative
            .as_ref()
            .map(|environment| environment.environment_id.clone())
    });
    let terminal = page.as_ref().map(|page| {
        let selected = page.selected;
        let setup = page.terminal;
        let page = page.clone();
        effect(move || {
            environment.get();
            target.get();
            selected.set(None);
        });
        region(
            move || setup.get(),
            move |setup| setup.map(|setup| setup_terminal_dialog(page.clone(), setup)),
        )
    });
    let picker = page
        .as_ref()
        .map(|page| account_picker(page.services.chatgpt.clone()));
    settings_page_container(
        view()
            .child(region(
                move || (environment.get(), target.get()),
                move |(env, target)| {
                    let (Some(page), Some(env)) = (page.clone(), env) else {
                        return empty("Connect an environment to set up its providers.");
                    };
                    environment_panel(page, context, env, target)
                },
            ))
            .child(terminal)
            .child(picker),
    )
    .into_element()
}

fn empty(message: &'static str) -> AnyElement {
    text(t(message))
        .app_class(tw("p-8 text-sm text-muted-foreground"))
        .into_element()
}

fn project_ids(
    scope: &SettingsScopeView,
    env: &EnvironmentId,
    config: &ServerConfig,
) -> Vec<ProjectId> {
    if !matches!(
        scope.scope.kind,
        ScopeKind::Project { .. } | ScopeKind::Checkout { .. }
    ) || config
        .environment
        .capabilities
        .project_provider_instance_overrides
        != Some(true)
    {
        return Vec::new();
    }
    scope
        .scope
        .members
        .iter()
        .filter(|member| &member.environment_id == env)
        .map(|member| member.id.clone())
        .collect()
}

#[derive(Clone)]
struct ProviderEnvironment {
    id: EnvironmentId,
    config: Memo<Option<Rc<ServerConfig>>>,
    can_manage: Memo<bool>,
    can_write: Memo<bool>,
}

fn environment_panel(
    page: Rc<Page>,
    context: SettingsContext,
    env: EnvironmentId,
    target: Option<ProviderInstanceId>,
) -> AnyElement {
    let config = computed({
        let env = env.clone();
        move || {
            let scope = context.view()?;
            let environment = scope.selected.representative.as_ref()?;
            (environment.environment_id == env)
                .then(|| environment.config.clone())
                .flatten()
        }
    });
    let projects = computed({
        let env = env.clone();
        move || match (context.view(), config.get()) {
            (Some(scope), Some(config)) => project_ids(&scope, &env, &config),
            _ => Vec::new(),
        }
    });
    let acp_projects = computed({
        let env = env.clone();
        move || {
            let mut projects = Vec::new();
            if let Some(scope) = context.view() {
                for group in &scope.groups {
                    for member in group.members.iter().filter(|member| {
                        member.environment_id == env
                            && (!scope.scope.is_project_scope()
                                || scope
                                    .scope
                                    .members
                                    .iter()
                                    .any(|scoped| scoped.id == member.id))
                    }) {
                        projects.push((member.id.clone(), group.display_name.clone()));
                    }
                }
            }
            projects
        }
    });
    let rows = computed({
        let target = target.clone();
        move || {
            config.get().map_or_else(Vec::new, |config| {
                provider_settings_rows(&config, &projects.get(), target.as_ref())
            })
        }
    });
    let permissions = computed({
        let (page, env) = (page.clone(), env.clone());
        move || {
            context.revision();
            let grants = &page.services.grants;
            (
                grants(&env, Scope::ProvidersManage),
                grants(&env, Scope::SettingsWrite),
                grants(&env, Scope::OrchestrationRead),
            )
        }
    });
    let can_manage = computed(move || permissions.get().0);
    let can_write = computed(move || permissions.get().1);
    let environment = ProviderEnvironment {
        id: env.clone(),
        config,
        can_manage,
        can_write,
    };
    let selected = page.selected;
    let current = computed({
        let target = target.clone();
        move || {
            let id = selected.get().or_else(|| target.clone());
            let rows = rows.get();
            rows.iter()
                .find(|row| Some(&row.id) == id.as_ref())
                .or_else(|| target.is_none().then(|| rows.first()).flatten())
                .map(|row| row.id.clone())
        }
    });
    let changing = page.refreshing;
    let refresh = {
        let page = page.clone();
        let env = env.clone();
        move || {
            if changing.get_untracked() {
                return;
            }
            changing.set(true);
            let future = (page.services.refresh)(env.clone(), false);
            page.tasks.spawn(async move {
                let result = future.await;
                changing.set(false);
                if let Err(error) = result {
                    log::warn!("Could not refresh provider status: {error}");
                }
            });
        }
    };
    let allowed_drivers = computed(move || {
        config
            .get()?
            .managed_policy
            .as_ref()?
            .limits
            .as_ref()?
            .providers
            .as_ref()?
            .allowed_drivers
            .clone()
    });
    let list = {
        let (page, env) = (page.clone(), env.clone());
        let environment_config = config;
        region(
            move || {
                (
                    rows.get(),
                    current.get(),
                    permissions.get(),
                    projects.get(),
                    allowed_drivers.get(),
                )
            },
            move |(rows, current, (can_manage, can_write, _), projects, _)| {
                let mut list = view().app_class(tw("flex flex-col bg-muted/10"));
                if let Some(config) = config.get_untracked() {
                    for (index, row) in rows.iter().enumerate() {
                        list = list.child(instance_row(
                            page.clone(),
                            &env,
                            environment_config,
                            &config,
                            &projects,
                            row,
                            current.as_ref() == Some(&row.id),
                            can_manage,
                            can_write,
                            index > 0,
                        ));
                    }
                }
                list
            },
        )
    };
    let details = {
        let page = page.clone();
        let environment = environment.clone();
        region(
            move || (current.get(), config.with(|config| config.is_some())),
            move |(current, loaded)| {
                let Some(id) = current else {
                    return empty(if !loaded {
                        "Loading provider settings"
                    } else if target.is_some() {
                        "This provider instance is no longer available on this device."
                    } else {
                        "No providers configured."
                    });
                };
                let row_id = id.clone();
                let row = computed(move || {
                    rows.with(|rows| rows.iter().find(|row| row.id == row_id).cloned())
                });
                instance_detail(
                    page.clone(),
                    context,
                    environment.clone(),
                    acp_projects,
                    id,
                    row,
                )
            },
        )
    };
    let add = add_provider(page.clone(), environment.clone());
    let settings =
        view()
            .app_class(tw("flex flex-col gap-2.5"))
            .child(
                view()
                    .app_class(tw(
                        "flex min-h-7 flex-row items-center justify-between gap-2 px-3 sm:px-4",
                    ))
                    .child(
                        text(t("Providers"))
                            .role(AccessibilityRole::Header)
                            .app_class(tw("text-base font-semibold")),
                    )
                    .child(button(
                        ButtonContent::Icon {
                            icon: Icon::RefreshCw,
                            label: t("Refresh provider status"),
                        },
                        ButtonVariant::GhostMuted,
                        ButtonSize::IconXs,
                        move || !permissions.get().2 || changing.get(),
                        refresh,
                    )),
            )
            .child(region(
                move || can_manage.get(),
                |can_manage| {
                    (!can_manage).then(|| {
                        settings_group(settings_row(
                SettingsRowProps::titled("", "Limited permissions".into()).description(move || {
                    "This session can view providers but can't change their settings.".into()
                }),
            ))
                    })
                },
            ))
            .child(settings_group(
                view()
                    .app_class(move || {
                        tw(if context.content_width.get() >= 768.0 {
                            "flex flex-row overflow-hidden"
                        } else {
                            "flex flex-col overflow-hidden"
                        })
                    })
                    .child(
                        view()
                            .app_class(move || {
                                tw(if context.content_width.get() >= 768.0 {
                                    "w-68 shrink-0 border-r border-border/60"
                                } else {
                                    "border-b border-border/60"
                                })
                            })
                            .child(list)
                            .child(add),
                    )
                    .child(view().app_class(tw("min-w-0 flex-1")).child(details)),
            ));
    let default_choices = computed(move || {
        let (config, scope) = (config.get()?, context.view()?);
        Some(default_model_choices(&config, &scope))
    });
    let machines = computed(move || {
        context.view().map_or_else(Vec::new, |scope| {
            scope
                .all_environments
                .iter()
                .map(|entry| (entry.environment_id.clone(), entry.label.clone()))
                .collect()
        })
    });
    let environment_page = page.clone();
    let balancing = region(
        move || machines.get(),
        move |machines| load_balancing(page.clone(), context, &machines),
    );
    view()
        .app_class(tw("flex flex-col gap-8"))
        .child(settings)
        .child(region(
            move || (default_choices.get(), can_write.get()),
            move |(choices, can_write)| {
                choices
                    .map(|(choices, selected)| default_model(context, choices, selected, can_write))
            },
        ))
        .child(usage_sources(environment_page, environment))
        .child(balancing)
        .into_element()
}

#[allow(clippy::too_many_arguments)]
fn instance_row(
    page: Rc<Page>,
    env: &EnvironmentId,
    current_config: Memo<Option<Rc<ServerConfig>>>,
    config: &ServerConfig,
    projects: &[ProjectId],
    row: &ProviderSettingsRow,
    selected: bool,
    can_manage: bool,
    can_write: bool,
    divided: bool,
) -> AnyElement {
    let id = row.id.clone();
    let name = row.name.clone();
    let select_label = tr("Select {name}", &[("name", MsgValue::Text(name.clone()))]);
    let enable_label = tr("Enable {name}", &[("name", MsgValue::Text(name.clone()))]);
    let enabled = row.enabled;
    let blocked = !can_manage || (!projects.is_empty() && !can_write);
    let enable_blocked = blocked || (!enabled && !provider_driver_allowed(config, &row.driver));
    let state = provider_settings_status(row.provider.as_ref(), enabled);
    let headline = status_headline(&state);
    let tone = state.tone;
    let selection = page.selected;
    let selected_id = id.clone();
    let version = row
        .provider
        .as_ref()
        .and_then(|provider| provider.version.as_ref())
        .map(|v| {
            if v.0.starts_with(|c: char| c.is_ascii_digit()) {
                format!("v{}", v.0)
            } else {
                v.0.clone()
            }
        });
    let clear = if row.project_override.is_some() {
        let (page, env, projects, id) = (page.clone(), env.clone(), projects.to_vec(), id.clone());
        Some(action(
            "Reset to the device setting",
            ButtonVariant::GhostMuted,
            blocked,
            move || {
                let Some(config) = current_config.get_untracked() else {
                    return;
                };
                page.request(
                    env.clone(),
                    Command::Update(provider_override_patch(
                        &config.settings,
                        &projects,
                        &id,
                        None,
                    )),
                    "Could not update provider instance",
                );
            },
        ))
    } else {
        None
    };
    let env = env.clone();
    let projects = projects.to_vec();
    let policy_blocked = !enabled && !provider_driver_allowed(config, &row.driver);
    view().app_class(tw(&cn([
        Some("relative flex min-h-18 flex-row items-center gap-3 px-3 py-3 sm:px-4"),
        selected.then_some("bg-foreground/[0.06]"),
        divided.then_some("border-t border-border/50"),
    ])))
        .child(nsh_base::button()
            .accessibility_label(SharedString::from(select_label))
            .on_press(move || selection.set(Some(selected_id.clone())))
            .app_class(tw("flex min-w-0 flex-1 flex-row items-start gap-3 rounded-md text-left outline-none focus-visible:ring-2 focus-visible:ring-ring"))
            .child(provider_icon(&row.driver, &name, "size-4 shrink-0"))
            .child(view().app_class(tw("min-w-0 flex-1"))
                .child(view().app_class(tw("flex min-w-0 flex-row items-center gap-2"))
                    .child(text(name).app_class(tw("truncate text-sm font-medium text-foreground")))
                    .child(version.map(|version| text(version).app_class(tw("max-w-24 shrink-0 truncate font-mono text-xs text-muted-foreground")))))
                .child(view().app_class(tw("mt-0.5 flex flex-row items-center gap-1.5"))
                    .child(status_dot(tone))
                    .child(text(headline).app_class(tw("text-xs leading-normal text-muted-foreground/80"))))))
        .child(clear)
        .child(policy_blocked.then(|| text(t("Disabled by policy")).app_class(tw("text-xs text-muted-foreground"))))
        .child(switch(enable_label, ControlState {
            checked: enabled.into(), disabled: enable_blocked.into(), ..Default::default()
        }, SwitchSize::Default, move |enabled| {
            let command = if projects.is_empty() {
                Command::Enable(id.clone(), enabled)
            } else {
                let Some(config) = current_config.get_untracked() else { return; };
                Command::Update(provider_override_patch(&config.settings, &projects, &id, Some(enabled)))
            };
            page.request(env.clone(), command, "Could not update provider instance");
        }))
        .into_element()
}

fn status_headline(status: &t3_client::services::providers::ProviderStatus<'_>) -> String {
    let label = Text::client_key(status.headline).resolve().to_string();
    match status.auth_label {
        Some(auth) => format!("{label} · {auth}"),
        None => label,
    }
}

fn status_dot(tone: ProviderStatusTone) -> Option<AnyElement> {
    let color = match tone {
        ProviderStatusTone::Normal => return None,
        ProviderStatusTone::Warning => "size-1.5 shrink-0 rounded-full bg-warning",
        ProviderStatusTone::Error => "size-1.5 shrink-0 rounded-full bg-destructive",
    };
    Some(view().app_class(tw(color)).into_element())
}

fn action(
    label: &'static str,
    variant: ButtonVariant,
    disabled: bool,
    press: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(t(label)),
        variant,
        ButtonSize::Xs,
        move || disabled,
        press,
    )
    .into_element()
}

fn default_model_choices(
    config: &ServerConfig,
    scope: &SettingsScopeView,
) -> (Vec<(Option<ModelSelection>, String)>, usize) {
    let settings = scope.server_settings();
    let model_settings = models::Settings {
        server: &settings,
        legacy_preferences: None,
    };
    let project = scope.target().and_then(|target| target.project_id.as_ref());
    let mut choices = vec![(None, String::new())];
    for entry in models::entries_for(&config.providers.0, &settings, project) {
        if !entry.enabled || !entry.is_available {
            continue;
        }
        for model in models::options_for(&model_settings, entry.snapshot, None) {
            choices.push((
                Some(ModelSelection {
                    instance_id: entry.snapshot.instance_id.clone(),
                    model: model.slug,
                    options: None,
                }),
                model.name,
            ));
        }
    }
    let selected = settings
        .default_model_selection
        .as_ref()
        .map_or(0, |saved| {
            choices
                .iter()
                .position(|(option, _)| {
                    option.as_ref().is_some_and(|choice| {
                        choice.instance_id == saved.instance_id && choice.model == saved.model
                    })
                })
                .unwrap_or_else(|| {
                    let index = choices.len();
                    choices.push((Some(saved.clone()), saved.model.clone()));
                    index
                })
        });
    (choices, selected)
}

fn default_model(
    context: SettingsContext,
    choices: Vec<(Option<ModelSelection>, String)>,
    selected: usize,
    can_write: bool,
) -> AnyElement {
    let (selections, labels): (Vec<_>, Vec<_>) = choices.into_iter().unzip();
    let items = labels
        .into_iter()
        .enumerate()
        .map(|(index, label)| {
            SelectItem::new(
                index.to_string(),
                if index == 0 { t("Automatic") } else { label },
            )
        })
        .collect::<Vec<_>>();
    settings_group(settings_row(
        SettingsRowProps::titled("provider-default-model", "Default model".into())
            .server(&["defaultModelSelection"])
            .control(move || {
                let mut props = SelectProps::new("Default model");
                props.items = items.clone().into();
                props.value = SelectValue::Controlled(Some(selected.to_string().into())).into();
                props.disabled = (!can_write).into();
                props.size = SelectSize::Sm;
                let selections = selections.clone();
                select(props, move |value| {
                    if let Some(next) = value
                        .and_then(|value| value.parse::<usize>().ok())
                        .and_then(|index| selections.get(index))
                    {
                        context.update(json!({"defaultModelSelection":next}));
                    }
                })
            }),
    ))
    .into_element()
}

fn instance_detail(
    page: Rc<Page>,
    context: SettingsContext,
    environment: ProviderEnvironment,
    projects: Memo<Vec<(ProjectId, String)>>,
    id: ProviderInstanceId,
    row: Memo<Option<ProviderSettingsRow>>,
) -> AnyElement {
    let config = environment.config;
    let can_manage = environment.can_manage;
    let can_write = environment.can_write;
    let instance = computed(move || {
        let id = row.get()?.id;
        config.get()?.settings.provider_instances.get(&id).cloned()
    });
    let policy = computed(move || {
        config
            .get()
            .and_then(|config| config.managed_policy.clone())
    });
    let name_draft = signal(None);
    let info = {
        let (page, env) = (page.clone(), environment.id.clone());
        region(
            move || (row.get(), instance.get(), policy.get(), can_manage.get()),
            move |(row, base, policy, can_manage)| {
                row.map(|row| {
                    instance_info(
                        page.clone(),
                        &env,
                        config,
                        &row,
                        base,
                        policy
                            .as_ref()
                            .and_then(|policy| policy.limits.as_ref())
                            .and_then(|limits| limits.providers.as_ref())
                            .and_then(|providers| providers.locked_instance_fields.as_ref())
                            .and_then(|locked| {
                                locked.iter().find(|(driver, _)| driver.0 == row.driver)
                            })
                            .is_some_and(|(_, paths)| {
                                paths.iter().any(|path| path == "displayName")
                            }),
                        can_manage,
                        name_draft,
                    )
                })
            },
        )
    };
    let setup = setup_section(page.clone(), environment.clone(), id, row);
    let sessions = {
        let (page, env) = (page.clone(), environment.id.clone());
        let instance = computed(move || {
            let row = row.get()?;
            (row.driver == "acpRegistry"
                && row
                    .provider
                    .as_ref()
                    .and_then(|provider| provider.native_sessions.as_ref().and_then(Option::as_ref))
                    .is_some_and(|sessions| sessions.can_list))
            .then_some(row.id)
        });
        region(
            move || (instance.get(), projects.get()),
            move |(instance, projects)| {
                instance.map(|id| acp_sessions(page.clone(), env.clone(), id, &projects))
            },
        )
    };
    let models = {
        let env = environment.id;
        let filter = signal(String::new());
        let custom = signal(false);
        let draft = signal(String::new());
        let model_settings = computed(move || {
            config.get().map(|config| {
                (
                    config.settings.favorites.clone(),
                    config.settings.provider_model_preferences.clone(),
                    instance.get(),
                )
            })
        });
        region(
            move || {
                (
                    row.get(),
                    model_settings.get(),
                    can_manage.get(),
                    can_write.get(),
                    context.client_settings(),
                )
            },
            move |(row, _, can_manage, can_write, legacy)| {
                row.zip(config.get_untracked()).map(|(row, config)| {
                    models_section(
                        page.clone(),
                        &env,
                        &config,
                        &row,
                        &legacy,
                        can_manage,
                        can_write,
                        filter,
                        custom,
                        draft,
                    )
                })
            },
        )
    };
    view()
        .app_class(tw("flex flex-col gap-6 py-4"))
        .child(info)
        .child(setup)
        .child(sessions)
        .child(models)
        .into_element()
}

#[allow(clippy::too_many_arguments)]
fn instance_info(
    page: Rc<Page>,
    env: &EnvironmentId,
    current_config: Memo<Option<Rc<ServerConfig>>>,
    row: &ProviderSettingsRow,
    base: Option<ProviderInstanceConfig>,
    name_locked: bool,
    can_manage: bool,
    draft: Signal<Option<String>>,
) -> AnyElement {
    let state = provider_settings_status(row.provider.as_ref(), row.enabled);
    let headline = status_headline(&state);
    let detail = state
        .detail
        .map(str::to_owned)
        .or_else(|| state.fallback_detail.map(t));
    let remove = can_manage
        .then(|| {
            base.as_ref().map(|instance| {
                let default = row.id
                    == t3_contracts::provider_instance::default_instance_id_for_driver(
                        &instance.driver,
                    );
                let (page, env, id, name) =
                    (page.clone(), env.clone(), row.id.clone(), row.name.clone());
                let label = if default {
                    "Reset provider settings"
                } else {
                    "Delete provider instance"
                };
                let cleanup = (!default && instance.driver.0 == "acpRegistry")
                    .then_some(instance.config.as_ref())
                    .flatten()
                    .filter(|config| config.get("source").and_then(Value::as_str) != Some("local"))
                    .and_then(|config| config.get("agentId").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(|id| AcpRegistryManagedBinaryUninstallInput {
                        agent_id: t3_contracts::base_schemas::TrimmedNonEmptyString(id.to_owned()),
                    });
                action(label, ButtonVariant::GhostMuted, false, move || {
                    let message = tr(
                        if default {
                            "Reset the {name} provider to its defaults?"
                        } else {
                            "Remove the {name} provider instance?"
                        },
                        &[("name", MsgValue::Text(name.clone()))],
                    );
                    let options = ConfirmDialogOptions {
                        variant: ConfirmDialogVariant::Destructive,
                        ..Default::default()
                    };
                    if let Some(confirmation) = request_confirm_dialog(message, Some(options)) {
                        let (page, env, id, cleanup) =
                            (page.clone(), env.clone(), id.clone(), cleanup.clone());
                        let confirmed = (page.services.confirmation)(
                            &env,
                            ProviderConfirmationTarget::Instance(id.clone()),
                        );
                        // Bound as the dialog opens: its answer is refused after a reconnect.
                        let bound = (page.services.bind)(&env);
                        page.context.spawn(async move {
                            if !confirmation.await {
                                return;
                            }
                            let bound = match (confirmed.check(), bound) {
                                (Ok(()), Ok(bound)) => bound,
                                (Err(error), _) | (_, Err(error)) => {
                                    let error = match error {
                                        ClientError::Disconnected => ClientError::SessionChanged,
                                        error => error,
                                    };
                                    show_error("Could not update provider instance", error);
                                    return;
                                }
                            };
                            let removed = (bound.command)(Command::Instance(
                                ProviderInstanceMutation::Remove { instance_id: id },
                            ))
                            .await;
                            if let Err(error) = removed {
                                show_error("Could not update provider instance", error);
                                return;
                            }
                            let _ = page.selected.try_set(None);
                            if let Some(input) = cleanup
                                && let Err(error) =
                                    (bound.command)(Command::UninstallRegistryBinary(input)).await
                                && !crate::ui::toast::report_interrupted_write(&error)
                            {
                                toast_manager().add(ToastOptions {
                                    variant: Variant::Warning,
                                    title: Text::from("Provider deleted, but managed files remain"),
                                    description: Some(Text::content(error.to_string())),
                                    ..Default::default()
                                });
                            }
                        });
                    }
                })
            })
        })
        .flatten();
    let can_edit_name = can_manage && !name_locked;
    let name_row = base.map(|instance| {
        let (page, env, id) = (page.clone(), env.clone(), row.id.clone());
        let session = Draft::new(page.clone(), env.clone());
        let edited = signal(String::new());
        session.clone().start_on_edit(edited);
        let old = instance
            .display_name
            .as_ref()
            .and_then(Option::as_ref)
            .cloned()
            .unwrap_or_default();
        settings_row(
            SettingsRowProps::titled("provider-display-name", "Display name".into())
                .description(move || {
                    if name_locked {
                        "The display name is locked by policy.".into()
                    } else {
                        Text::content("")
                    }
                })
                .control(move || {
                    let (page, id, old, session) =
                        (page.clone(), id.clone(), old.clone(), session.clone());
                    let initial = old.clone();
                    crate::ui::input::editable_input()
                        .app_class(tw(
                            "min-w-0 flex-1 rounded-md border border-input px-2 text-sm",
                        ))
                        .label(t("Display name"))
                        .disabled(!can_edit_name)
                        .value(move || draft.get().unwrap_or_else(|| initial.clone()))
                        .on_change(move |value: &str| {
                            edited.set(value.to_owned());
                            draft.set(Some(value.to_owned()));
                        })
                        .on_submit(move |value: &str| {
                            let value = value.trim();
                            if value != old
                                && let Some(mut instance) =
                                    current_config.get_untracked().and_then(|config| {
                                        config.settings.provider_instances.get(&id).cloned()
                                    })
                            {
                                instance.display_name =
                                    Some((!value.is_empty()).then(|| value.to_owned()));
                                if let Some(bound) = session.take() {
                                    page.write(
                                        &bound,
                                        Command::Instance(ProviderInstanceMutation::Upsert {
                                            instance_id: id.clone(),
                                            instance,
                                        }),
                                        "Could not update provider instance",
                                    );
                                }
                            }
                        })
                }),
        )
    });
    settings_section(
        "",
        Text::content(row.name.clone()),
        view()
            .child(settings_row(
                SettingsRowProps::titled("provider-status", "Status".into())
                    .first()
                    .status(move || Some(Text::content(headline.clone())))
                    .description(move || Text::content(detail.clone().unwrap_or_default())),
            ))
            .child(name_row)
            .child(remove),
    )
    .into_element()
}

#[derive(Clone, PartialEq)]
struct SetupTerminal {
    key: ThreadKey,
    instance: ProviderInstanceId,
    driver: String,
    cwd: String,
    command: String,
}

fn setup_section(
    page: Rc<Page>,
    environment: ProviderEnvironment,
    id: ProviderInstanceId,
    row: Memo<Option<ProviderSettingsRow>>,
) -> AnyElement {
    let can_manage = environment.can_manage;
    let provider = computed(move || row.get().and_then(|row| row.provider));
    let config = environment.config;
    let managed = computed(move || {
        row.get().is_some_and(|row| {
            row.driver == "codex"
                && config
                    .get()
                    .and_then(|config| {
                        config
                            .settings
                            .provider_instances
                            .get(&row.id)
                            .and_then(|instance| instance.config.as_ref())
                            .and_then(|config| config.get("setupMode"))
                            .and_then(Value::as_str)
                            .map(|mode| mode == "managed")
                    })
                    .unwrap_or(false)
        })
    });
    let auth = computed(move || {
        provider.get().is_some_and(|provider| {
            provider
                .setup
                .as_ref()
                .and_then(Option::as_ref)
                .is_some_and(|setup| setup.can_authenticate)
                || (provider.driver.0 == "acpRegistry" && provider.installed)
        })
    });
    let install = computed(move || {
        provider.get().is_some_and(|provider| {
            provider
                .setup
                .as_ref()
                .and_then(Option::as_ref)
                .is_some_and(|setup| setup.can_install)
        })
    });
    let terminal = computed({
        let (page, env) = (page.clone(), environment.id.clone());
        move || match (config.get(), row.get(), provider.get()) {
            (Some(config), Some(row), Some(provider)) if can_manage.get() => setup_terminal_action(
                &page,
                &env,
                &config,
                &row,
                &provider,
                auth.get(),
                install.get(),
            ),
            _ => None,
        }
    });
    let available = computed(move || {
        can_manage.get() && (auth.get() || install.get() || terminal.with(Option::is_some))
    });
    region(
        move || available.get(),
        move |available| {
            available.then(|| {
                let (page, env) = (page.clone(), environment.id.clone());
                let target = ProviderSetupInput {
                    instance_id: id.clone(),
                };
                let account = Account::new(page.clone(), env.clone(), target.clone());
                let state = account.state;
                let query_error = account.query_error;
                let auth_active = computed({
                    let chatgpt = page.services.chatgpt.clone();
                    let key = (env.clone(), id.clone());
                    move || {
                        let handoff = !matches!(chatgpt.status(&key).0, Stage::Idle);
                        auth.get() && (handoff || auth_running(state.get().as_ref()))
                    }
                });
                let auth_error = computed(move || auth.get().then(|| query_error.get()).flatten());
                let enabled = computed(move || row.get().is_some_and(|row| row.enabled));
                let name = computed(move || row.get().map_or_else(String::new, |row| row.name));
                let runtime = region(move || install.get(), {
                    let page = page.clone();
                    let env = env.clone();
                    move |can_install: bool| {
                        can_install.then(|| {
                            install_row(
                                page.clone(),
                                env.clone(),
                                target.clone(),
                                auth_active,
                                auth_error,
                            )
                        })
                    }
                });
                let account_ui = region(
                    move || auth.get(),
                    move |can_auth: bool| {
                        can_auth.then(|| {
                            account.follow();
                            auth_row(account.clone(), provider, enabled, name, managed)
                        })
                    },
                );
                let active = page.terminal;
                let terminal_ui = region(
                    move || terminal.get(),
                    move |terminal| {
                        terminal.map(|(title, label, terminal)| {
                            settings_row(SettingsRowProps::titled("", title.into()).control(
                                move || {
                                    let terminal = terminal.clone();
                                    action(label, ButtonVariant::Outline, false, move || {
                                        active.set(Some(terminal.clone()))
                                    })
                                },
                            ))
                        })
                    },
                );
                settings_section(
                    "",
                    "Setup".into(),
                    view().child(runtime).child(terminal_ui).child(account_ui),
                )
            })
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn setup_terminal_action(
    page: &Page,
    env: &EnvironmentId,
    config: &ServerConfig,
    row: &ProviderSettingsRow,
    provider: &ServerProvider,
    has_auth: bool,
    has_install: bool,
) -> Option<(&'static str, &'static str, SetupTerminal)> {
    let os = config.environment.platform.os.clone();
    let key = ThreadKey {
        environment: env.clone(),
        thread: ThreadId("onboarding-agent-setup".into()),
    };
    if row.enabled && page.services.terminals.0.can_operate(&key) {
        provider_readiness::onboarding_install_command(&row.driver, os.clone())
            .and_then(|command| {
                if !provider.installed && !has_install {
                    Some(("Runtime", "Install", command.to_owned()))
                } else if provider.installed
                    && !has_auth
                    && provider.auth.status == ServerProviderAuthStatus::Unauthenticated
                {
                    Some((
                        "Account",
                        "Sign in",
                        provider_readiness::onboarding_login_command(
                            provider,
                            &config.settings,
                            os,
                        ),
                    ))
                } else {
                    None
                }
            })
            .map(|(title, label, command)| {
                (
                    title,
                    label,
                    SetupTerminal {
                        key,
                        instance: row.id.clone(),
                        driver: row.driver.clone(),
                        cwd: config.cwd.0.clone(),
                        command,
                    },
                )
            })
    } else {
        None
    }
}

fn setup_terminal_dialog(page: Rc<Page>, terminal: SetupTerminal) -> AnyElement {
    use crate::ui::dialog::{MaxWidth, PopupOptions, dialog, dialog_popup, dialog_title};
    let close: Rc<dyn Fn()> = {
        let active = page.terminal;
        let env = terminal.key.environment.clone();
        let page = page.clone();
        Rc::new(move || {
            active.set(None);
            let refreshed = (page.services.refresh)(env.clone(), true);
            page.tasks.spawn(async move {
                if let Err(error) = refreshed.await {
                    show_error("Could not refresh provider status", error);
                }
            });
        })
    };
    dialog(signal(true), |dialog_state| {
        let dismiss = close.clone();
        dialog_state.on_open_change(move |open| {
            if !open {
                dismiss();
            }
        });
        dialog_popup(
            dialog_state,
            PopupOptions {
                max_width: MaxWidth::TwoXl,
                ..Default::default()
            },
            move || {
                view()
                    .child(dialog_title(dialog_state, || "Setup terminal".into()))
                    .child(terminal_view(page.clone(), terminal.clone(), close.clone()))
            },
        )
    })
    .into_element()
}

fn terminal_view(page: Rc<Page>, terminal: SetupTerminal, close: Rc<dyn Fn()>) -> AnyElement {
    use SetupTerminalState::*;
    let phase = signal(Preparing);
    let (id, mut events) = match (page.services.setup_terminal)(&terminal) {
        Ok(result) => result,
        Err(error) => {
            return text(error.to_string())
                .app_class(tw("text-sm text-destructive"))
                .into_element();
        }
    };
    watch(async move {
        while let Some(state) = events.next().await {
            phase.set(state);
        }
    });
    let close_viewport = close.clone();
    let command = terminal.command.clone();
    view().app_class(tw("mt-4 overflow-hidden rounded-lg border border-border/70 bg-background text-foreground"))
        .child(view().app_class(tw("flex flex-row items-center justify-between border-b border-border/60 bg-background/60 px-3 py-1.5"))
            .child(text(move || SharedString::from(match phase.get() {
                Preparing => t("Preparing command..."),
                Ready => t("Review the command, then press Enter to run it."),
                OpenFailed => t("Could not open the setup terminal."),
                WriteFailed => tr("Run {command} in this terminal.", &[("command", MsgValue::Text(command.clone()))]),
            })).app_class(tw("text-2xs font-medium text-muted-foreground")))
            .child(action("Close", ButtonVariant::GhostMuted, false, move || close())))
        .child(region(move || phase.get(), move |phase| matches!(phase, Ready | WriteFailed).then(|| {
            view().h(px(240.0)).child(crate::screens::terminal::session::terminal_viewport(
                page.services.terminals.clone(), terminal.key.clone(), id.clone(), t("Setup terminal"),
                TerminalLaunch { cwd: terminal.cwd.clone(), worktree_path: None, env: Default::default() },
                computed(|| true), close_viewport.clone(),
            ))
        }))).into_element()
}

#[derive(Clone)]
struct Account {
    page: Rc<Page>,
    env: EnvironmentId,
    target: ProviderSetupInput,
    state: Signal<Option<ProviderAuthState>>,
    pending: Signal<bool>,
    error: Signal<Option<String>>,
    query_error: Signal<Option<String>>,
    method: Signal<Option<t3_contracts::base_schemas::TrimmedNonEmptyString>>,
    /// Advanced once a Cancel may have applied: a sign-in terminal opened before it sends
    /// nothing more.
    terminal_epoch: Rc<Cell<u64>>,
    /// While Cancel is on its way, the sign-in terminal sends nothing and drops what it queued.
    cancelling: Rc<Cell<bool>>,
    /// Counts Cancel presses. Terminal input queued before the latest one is never sent, even
    /// when the server refuses that Cancel.
    cancel_starts: Rc<Cell<u64>>,
    /// Counts Cancels the server refused. The sign-in terminal then sends its current size,
    /// which it dropped while Cancel was on its way.
    cancel_refusals: Signal<u64>,
}

impl Account {
    fn new(page: Rc<Page>, env: EnvironmentId, target: ProviderSetupInput) -> Rc<Self> {
        Rc::new(Self {
            state: signal(None),
            pending: signal(false),
            error: signal(None),
            query_error: signal(None),
            method: signal(None),
            terminal_epoch: Rc::default(),
            cancelling: Rc::default(),
            cancel_starts: Rc::default(),
            cancel_refusals: signal(0),
            page,
            env,
            target,
        })
    }

    fn follow(&self) {
        let mut events = (self.page.services.auth_state)(&self.env, self.target.clone());
        let state = self.state;
        let error = self.query_error;
        watch(async move {
            while let Some(event) = events.next().await {
                match event {
                    Ok(value) => {
                        error.set(None);
                        state.set(Some(value));
                    }
                    Err(reason) => error.set(Some(reason.to_string())),
                }
            }
        });
    }

    fn run(&self, command: AuthCommand, confirmation: Option<crate::ui::confirm::Confirmation>) {
        self.run_after(command, confirmation, || {});
    }

    fn run_after(
        &self,
        command: AuthCommand,
        confirmation: Option<crate::ui::confirm::Confirmation>,
        success: impl FnOnce() + 'static,
    ) {
        // Bound as the action is asked for: with a confirmation, as its dialog opens.
        let bound = (self.page.services.bind)(&self.env).ok();
        self.run_on(bound, command, confirmation, success);
    }

    /// Runs `command` on `bound`, the session the draft or press it answers was made on. A
    /// refused or lost write is said where the user is; any other failure shows on the row.
    fn run_on(
        &self,
        bound: Option<Bound>,
        command: AuthCommand,
        confirmation: Option<crate::ui::confirm::Confirmation>,
        success: impl FnOnce() + 'static,
    ) {
        if self.pending.get_untracked() {
            return;
        }
        self.pending.set(true);
        self.error.set(None);
        // As ProviderAuthenticationSection, the terminal stays until Cancel's reply: while it is
        // on its way, what was typed and not yet sent is dropped.
        let cancel = matches!(command, AuthCommand::Cancel(_));
        if cancel {
            self.cancel_starts.set(self.cancel_starts.get() + 1);
            self.cancelling.set(true);
        }
        let account = self.clone();
        let confirmed = confirmation.map(|answer| {
            let binding = (self.page.services.confirmation)(
                &self.env,
                ProviderConfirmationTarget::Instance(self.target.instance_id.clone()),
            );
            (answer, binding)
        });
        self.page.context.spawn(async move {
            // `None` when the confirmation is declined or its session was replaced.
            let result = async {
                if let Some((answer, binding)) = confirmed {
                    if !answer.await {
                        return None;
                    }
                    if binding.check().is_err() {
                        crate::ui::toast::show_session_refusal();
                        return None;
                    }
                }
                Some(match bound {
                    Some(bound) => (bound.auth)(command).await,
                    None => Err(ClientError::SessionChanged),
                })
            }
            .await;
            if cancel {
                // A Cancel that applied, or whose reply was lost, ends the terminal for good. One
                // the server refused leaves it interactive.
                let applied = matches!(result, Some(Ok(_) | Err(ClientError::DeliveryUnknown)));
                if applied {
                    account.terminal_epoch.set(account.terminal_epoch.get() + 1);
                }
                account.cancelling.set(false);
                if !applied {
                    let refusals = account.cancel_refusals.get_untracked();
                    let _ = account.cancel_refusals.try_set(refusals + 1);
                }
            }
            match result {
                Some(Ok(value)) => {
                    if value.phase != ProviderAuthPhase::Failed {
                        success();
                    }
                    let _ = account.state.try_set(Some(value));
                }
                Some(Err(error)) if !crate::ui::toast::report_interrupted_write(&error) => {
                    let _ = account.error.try_set(Some(error.to_string()));
                }
                Some(Err(_)) | None => {}
            }
            let _ = account.pending.try_set(false);
        });
    }

    fn respond(
        &self,
        flow: &t3_contracts::base_schemas::TrimmedNonEmptyString,
        interaction: &t3_contracts::base_schemas::TrimmedNonEmptyString,
        response: ProviderAuthResponse,
    ) {
        self.run(
            AuthCommand::Respond(ProviderAuthRespondInput {
                instance_id: self.target.instance_id.clone(),
                flow_id: flow.clone(),
                interaction_id: interaction.clone(),
                response,
            }),
            None,
        );
    }
}

fn auth_running(state: Option<&ProviderAuthState>) -> bool {
    state.is_some_and(|state| {
        matches!(
            state.phase,
            ProviderAuthPhase::Starting | ProviderAuthPhase::Waiting | ProviderAuthPhase::Verifying
        )
    })
}

fn auth_row(
    account: Rc<Account>,
    provider: Memo<Option<ServerProvider>>,
    enabled: Memo<bool>,
    name: Memo<String>,
    managed: Memo<bool>,
) -> AnyElement {
    let route = computed({
        let account = account.clone();
        move || {
            // The route follows this computer's connection as well as the target's.
            account.page.context.revision();
            (account.page.services.chatgpt_route)(&account.env)
        }
    });
    let chatgpt = account.page.services.chatgpt.clone();
    let key = (account.env.clone(), account.target.instance_id.clone());
    let state = account.state;
    let pending = account.pending;
    let error = account.error;
    let query_error = account.query_error;
    let status = computed(move || {
        provider.get().map(|provider| {
            let can_sign_out = provider.auth.can_logout.flatten().unwrap_or_else(|| {
                provider
                    .setup
                    .flatten()
                    .is_some_and(|setup| setup.can_authenticate)
            });
            (provider.auth.status, provider.installed, can_sign_out)
        })
    });
    let interaction = auth_interaction_view(account.clone(), managed);
    // The managed account row is the view a ChatGPT sign-in of this provider belongs to, as
    // TypeScript keys `ManagedCodexSetup` there: whatever takes the row ends the sign-in.
    let hold = region(move || managed.get(), {
        let (chatgpt, key) = (chatgpt.clone(), key.clone());
        move |managed| {
            if managed {
                chatgpt.hold(key.clone());
            }
            None::<AnyElement>
        }
    });
    effect({
        let (chatgpt, key) = (chatgpt.clone(), key.clone());
        move || {
            let linked = matches!(chatgpt.status(&key).0, Stage::Linked);
            if linked
                && status
                    .get()
                    .is_some_and(|(status, ..)| status == ServerProviderAuthStatus::Authenticated)
            {
                chatgpt.settled(&key);
            }
        }
    });
    let account_row = region(
        move || {
            (
                state.get(),
                pending.get(),
                error.get().or_else(|| query_error.get()),
                status.get(),
                enabled.get(),
                name.get(),
                managed.get(),
                route.get(),
                chatgpt.status(&key),
            )
        },
        move |(state, pending, error, status, enabled, name, managed, route, handoff)| {
            let Some((status, installed, can_sign_out)) = status else {
                return view().into_element();
            };
            let signed_in = status == ServerProviderAuthStatus::Authenticated
                || (status == ServerProviderAuthStatus::Unknown
                    && state
                        .as_ref()
                        .is_some_and(|state| state.phase == ProviderAuthPhase::Succeeded));
            let active = auth_running(state.as_ref());
            let interaction = state
                .as_ref()
                .and_then(|s| s.interaction.as_ref())
                .and_then(Option::as_ref);
            let (stage, handoff_error) = handoff;
            let handed_off = managed && matches!(route, ChatGptSignInRoute::Handoff(_));
            let progress = account.page.services.chatgpt.description(&stage);
            let reconnect_email = state
                .as_ref()
                .and_then(|state| chatgpt_account_email(state, "chatgpt"))
                .map(str::to_owned);
            let desc: String = if let Some(progress) = progress {
                progress
            } else if active {
                // ProviderAuthenticationSection's accountDescription while signing in.
                let phase = state.as_ref().map(|state| state.phase.clone());
                match phase {
                    Some(ProviderAuthPhase::Starting) => state
                        .as_ref()
                        .and_then(|state| state.message.clone())
                        .unwrap_or_else(|| t("Starting sign-in…")),
                    Some(ProviderAuthPhase::Verifying) => t("Checking your account…"),
                    _ => t(match interaction {
                        Some(ProviderAuthInteraction::Terminal { .. }) => {
                            "Complete sign-in in the terminal below."
                        }
                        Some(ProviderAuthInteraction::Credentials { .. }) => {
                            "Enter your credentials below."
                        }
                        _ => "Finish signing in in your browser.",
                    }),
                }
            } else if managed && route == ChatGptSignInRoute::Unavailable {
                t("ChatGPT sign-in is unavailable on this remote connection.")
            } else if signed_in {
                t("Signed in.")
            } else if managed {
                reconnect_email.unwrap_or_else(|| t("Use your ChatGPT subscription."))
            } else {
                t("Sign in")
            };
            let flow = state.as_ref().and_then(|s| s.flow_id.clone());
            let message = handoff_error.or(error).or_else(|| {
                state
                    .as_ref()
                    .filter(|s| s.phase == ProviderAuthPhase::Failed)
                    .and_then(|s| s.message.clone())
            });
            let row = SettingsRowProps::titled("provider-account", "Account".into()).description(move || Text::content(desc.clone()))
            .status(move || message.clone().map(Text::content))
            .control({
                let (account, flow, name, state) = (account.clone(), flow.clone(), name.clone(), state.clone());
                move || {
                    let mut buttons = view().app_class(tw("flex min-w-0 flex-row flex-wrap items-center gap-1.5"));
                    if stage != Stage::Idle {
                        return buttons.child(account.page.services.chatgpt.controls(&stage, false));
                    }
                    if active {
                        if let Some(flow) = &flow {
                            let (account, flow) = (account.clone(), flow.clone());
                            buttons = buttons.child(action("Cancel", ButtonVariant::Ghost, pending, move || {
                                account.run(AuthCommand::Cancel(ProviderAuthCancelInput {
                                    instance_id: account.target.instance_id.clone(), flow_id: flow.clone(),
                                }), None);
                            }));
                        }
                        return buttons;
                    }
                    // As TS, a managed ChatGPT row picks the account with its buttons and account
                    // picker (ManagedCodexSetup); other providers offer their methods.
                    if !managed && let Some(methods) = state.as_ref().and_then(|s| s.methods.as_ref()).filter(|methods| methods.len() > 1) {
                        let method = account.method;
                        let mut props = SelectProps::new("Sign-in method");
                        let mut items = vec![SelectItem::new("", t("Provider default"))];
                        items.extend(methods.iter().map(|method| SelectItem::new(method.id.0.clone(), method.name.0.clone())));
                        props.items = items.into();
                        props.value = Prop::bind(move || SelectValue::Controlled(Some(method.get().map_or_else(String::new, |id| id.0).into())));
                        props.disabled = pending.into();
                        props.size = SelectSize::Sm;
                        buttons = buttons.child(select(props, move |value| method.set(value.filter(|v| !v.is_empty()).map(|v| t3_contracts::base_schemas::TrimmedNonEmptyString(v.to_string())))));
                    }
                    let start = account.clone();
                    if handed_off {
                        let bind = {
                            let account = account.clone();
                            move || (account.page.services.chatgpt_handoff)(&account.env, &account.target.instance_id)
                        };
                        let (chatgpt, key) = (account.page.services.chatgpt.clone(), (account.env.clone(), account.target.instance_id.clone()));
                        // Bound as the choice is offered: a choice made after a reconnect is refused.
                        let open: Starter = Rc::new(move || {
                            let bound = RefCell::new(Some(bind()));
                            let (chatgpt, key) = (chatgpt.clone(), key.clone());
                            Rc::new(move |method: String| {
                                if let Some(bound) = bound.take() {
                                    chatgpt.start(key.clone(), bound, method, false);
                                }
                            })
                        });
                        buttons = buttons.child(managed_actions(&account, state.as_ref(), signed_in, !enabled, open));
                    } else if managed {
                        let opener = link_opener_here();
                        let open: Starter = Rc::new(move || {
                            let (start, opener) = (start.clone(), opener.clone());
                            Rc::new(move |method: String| direct_sign_in(&start, &opener, method))
                        });
                        buttons = buttons.child(managed_actions(
                            &account,
                            state.as_ref(),
                            signed_in,
                            pending || !enabled || route != ChatGptSignInRoute::Direct,
                            open,
                        ));
                    } else {
                        buttons = buttons.child(action(if signed_in { "Change account" } else { "Sign in" },
                            ButtonVariant::Outline, pending || !enabled || !installed || state.is_none(), move || {
                                start.run(AuthCommand::Start(ProviderAuthStartInput {
                                    instance_id: start.target.instance_id.clone(), method_id: start.method.get_untracked(),
                                    return_url: None, callback_mode: None,
                                }), None);
                            }));
                    }
                    if signed_in && can_sign_out {
                        let (account, name) = (account.clone(), name.clone());
                        buttons = buttons.child(action("Sign out", ButtonVariant::Ghost, pending || state.is_none(), move || {
                            let message = tr(
                                "Sign out of {name}? This stops running threads that share this sign-in. Thread history is kept.",
                                &[("name", MsgValue::Text(name.clone()))],
                            );
                            if let Some(confirmation) = request_confirm_dialog(message, Some(ConfirmDialogOptions { variant: ConfirmDialogVariant::Destructive, ..Default::default() })) {
                                account.run(AuthCommand::Logout(account.target.clone()), Some(confirmation));
                            }
                        }));
                    }
                    buttons
                }
            });
            settings_row(row).into_element()
        },
    );
    view()
        .child(hold)
        .child(account_row)
        .child(interaction)
        .into_element()
}

/// Offers a sign-in with a chosen auth method; called as the choice is offered.
type Starter = Rc<dyn Fn() -> Rc<dyn Fn(String)>>;

/// A managed ChatGPT sign-in on this environment's own loopback callback. `opener` is taken
/// where the control is built: a press has no owner to find one.
fn direct_sign_in(
    account: &Rc<Account>,
    opener: &crate::runtime::services::links::LinkOpener,
    method: String,
) {
    if account.pending.get_untracked() {
        return;
    }
    account.pending.set(true);
    account.error.set(None);
    let future = (account.page.services.managed_sign_in)(
        account.env.clone(),
        (
            account.target.instance_id.clone(),
            Some(TrimmedNonEmptyString(method)),
        ),
    );
    let (start, opener) = (account.clone(), opener.clone());
    // On the settings screen, as every write: a lost reply is reported after a reconnect
    // remounts the page.
    account.page.context.spawn(async move {
        match future.await {
            Ok(url) if start.pending.try_set(false) => opener.open(url),
            Ok(_) => {}
            Err(error) => {
                // A refused or lost start is said where the user is, as every other write.
                if !crate::ui::toast::report_interrupted_write(&error) {
                    let _ = start.error.try_set(Some(error.to_string()));
                }
            }
        }
        let _ = start.pending.try_set(false);
    });
}

/// ManagedCodexSetup's idle controls: connect, or pick a saved account (removing one) first.
fn managed_actions(
    account: &Rc<Account>,
    state: Option<&ProviderAuthState>,
    signed_in: bool,
    disabled: bool,
    open: Starter,
) -> AnyElement {
    let accounts: Vec<(String, String)> = chatgpt_saved_accounts(state)
        .into_iter()
        .map(|method| (method.id.0.clone(), method.name.0.clone()))
        .collect();
    let chatgpt = account.page.services.chatgpt.clone();
    let key = (account.env.clone(), account.target.instance_id.clone());
    let saved = !accounts.is_empty();
    let label = if signed_in {
        "Change account"
    } else if saved {
        "Reconnect account"
    } else {
        "Continue with ChatGPT"
    };
    let connect = {
        let (open, account) = (open.clone(), account.clone());
        move || {
            // Changing the account asks which one even with none saved.
            if !signed_in && !saved {
                return open()("chatgpt".into());
            }
            let select = open();
            // The saved accounts as the sign-in lists them now, and their removal on the
            // session this dialog opened on.
            let listed = account.state;
            let bound = (account.page.services.bind)(&account.env).ok();
            let remover = account.clone();
            let removal = AccountRemoval {
                accounts: Rc::new(move || {
                    listed.with(|state| {
                        chatgpt_saved_accounts(state.as_ref())
                            .into_iter()
                            .map(|method| {
                                (
                                    method.id.0.clone(),
                                    method.name.0.clone(),
                                    method.can_remove == Some(true),
                                )
                            })
                            .collect()
                    })
                }),
                allowed: (account.page.services.grants)(&account.env, Scope::ProvidersManage),
                busy: account.pending,
                error: account.error,
                remove: Rc::new(move |method: String| {
                    // Each removal goes on the session the picker opened on; once that session
                    // is replaced, every removal from this picker is refused.
                    remover.run_on(
                        bound.clone(),
                        AuthCommand::RemoveMethod(ProviderAuthRemoveMethodInput {
                            instance_id: remover.target.instance_id.clone(),
                            method_id: TrimmedNonEmptyString(method),
                        }),
                        None,
                        || {},
                    );
                }),
            };
            chatgpt.pick_account_with(
                key.clone(),
                accounts.clone(),
                move |method| select(method),
                Some(removal),
            );
        }
    };
    let mut buttons = view()
        .app_class(tw("flex min-w-0 flex-row flex-wrap items-center gap-1.5"))
        .child(action(label, ButtonVariant::Outline, disabled, connect));
    if saved && !signed_in {
        buttons = buttons.child(action(
            "Use a different account",
            ButtonVariant::Ghost,
            disabled,
            move || open()(CHANGE_ACCOUNT.into()),
        ));
    }
    buttons.into_element()
}

/// What a running sign-in shows, keyed so a draft or terminal outlives its flow's updates.
#[derive(Clone, PartialEq)]
enum Shown {
    /// A terminal interaction; its output follows the state without rebuilding it.
    Terminal(TrimmedNonEmptyString, TrimmedNonEmptyString),
    Interaction(TrimmedNonEmptyString, ProviderAuthInteraction),
    /// A sign-in page with no interaction (`authorizationUrl`).
    Page(Option<TrimmedNonEmptyString>, String),
}

fn auth_interaction_view(account: Rc<Account>, managed: Memo<bool>) -> AnyElement {
    let state = account.state;
    let pending = account.pending;
    // A credential draft belongs to the auth interaction. Provider status, name and
    // pending changes can update the account row independently.
    let shown = computed(move || {
        let state = state.get()?;
        if !auth_running(Some(&state)) {
            return None;
        }
        match (state.flow_id, state.interaction.flatten()) {
            (Some(flow), Some(ProviderAuthInteraction::Terminal { id, .. })) => {
                Some(Shown::Terminal(flow, id))
            }
            (Some(flow), Some(interaction)) => Some(Shown::Interaction(flow, interaction)),
            (flow, _) => state.authorization_url.map(|url| Shown::Page(flow, url)),
        }
    });
    // ManagedCodexSetup's callbackCompletion: a waiting ChatGPT sign-in can be finished
    // with the redirect URL pasted from the browser.
    let waiting_page = computed(move || {
        if !managed.get() {
            return None;
        }
        let state = state.get()?;
        if state.phase != ProviderAuthPhase::Waiting {
            return None;
        }
        let url = match state.interaction.flatten() {
            Some(ProviderAuthInteraction::Browser { url, .. }) => Some(url.0),
            _ => state.authorization_url,
        }?;
        Some((state.flow_id?, url))
    });
    let interaction = {
        let account = account.clone();
        region(
            move || (shown.get(), managed.get()),
            move |(shown, managed)| {
                shown.map(|shown| match shown {
                    Shown::Terminal(flow, id) => auth_terminal(account.clone(), flow, id),
                    Shown::Interaction(flow, interaction) => {
                        auth_interaction(account.clone(), flow, interaction, pending, managed)
                    }
                    Shown::Page(flow, url) => view()
                        .child(browser_action(
                            "Open browser",
                            url,
                            pending,
                            |opener, url| opener.open(url),
                        ))
                        .child(
                            flow.filter(|_| !managed)
                                .map(|flow| callback_form(account.clone(), flow)),
                        )
                        .into_element(),
                })
            },
        )
    };
    let fallback = region(
        move || waiting_page.get(),
        move |page| page.map(|(flow, url)| managed_callback(account.clone(), flow, url)),
    );
    view().child(interaction).child(fallback).into_element()
}

/// Keeps a pasted redirect URL within what `provider.auth.complete` takes, as the field's
/// `maxLength` does.
fn bound_callback_draft(value: Signal<String>) {
    use t3_client::services::providers::MAX_CALLBACK_URL_LENGTH;
    effect(move || {
        let long = value.with(|draft| draft.encode_utf16().count() > MAX_CALLBACK_URL_LENGTH);
        if long {
            untracked(|| {
                let draft = value.get_untracked();
                let mut kept = 0;
                let end = draft
                    .char_indices()
                    .find(|(_, character)| {
                        kept += character.len_utf16();
                        kept > MAX_CALLBACK_URL_LENGTH
                    })
                    .map_or(draft.len(), |(index, _)| index);
                value.set(draft[..end].to_owned());
            });
        }
    });
}

/// Sends a pasted redirect URL for `flow` on the session the draft was started on. It is only
/// passed on: the server that started the sign-in checks it, and nothing here opens it.
fn complete_with_pasted_url(
    account: &Rc<Account>,
    session: &Draft,
    flow: &TrimmedNonEmptyString,
    value: Signal<String>,
) {
    let url = value.get_untracked();
    if url.trim().is_empty() || account.pending.get_untracked() {
        return;
    }
    let Some(bound) = session.take() else {
        return;
    };
    account.run_on(
        Some(bound),
        AuthCommand::Complete(account.target.instance_id.clone(), flow.clone(), url),
        None,
        // A new value also drops the field's undo history.
        move || {
            let _ = value.try_set(String::new());
        },
    );
}

/// ProviderAuthenticationSection's callback form, for a browser sign-in that accepts one.
fn callback_form(account: Rc<Account>, flow: TrimmedNonEmptyString) -> AnyElement {
    let value = signal(String::new());
    bound_callback_draft(value);
    let session = Draft::new(account.page.clone(), account.env.clone());
    session.clone().start_on_edit(value);
    let pending = account.pending;
    let submit = Rc::new(move || complete_with_pasted_url(&account, &session, &flow, value));
    let label = t("If the final localhost page does not load, paste its full URL here.");
    view()
        .app_class(tw("flex flex-col gap-2 px-3 py-2 text-sm sm:px-4"))
        .child(text(label.clone()))
        .child(crate::ui::input::masked_text_field(
            value,
            String::new(),
            label,
            move || pending.get(),
            {
                let submit = submit.clone();
                move || submit()
            },
        ))
        .child(button(
            ButtonContent::Label(t("Continue")),
            ButtonVariant::Outline,
            ButtonSize::Xs,
            move || pending.get() || value.with(|url| url.trim().is_empty()),
            move || submit(),
        ))
        .into_element()
}

/// ManagedCodexSetup's "Having trouble signing in?": paste the URL of the final localhost page
/// when the browser cannot return to this machine.
fn managed_callback(account: Rc<Account>, flow: TrimmedNonEmptyString, url: String) -> AnyElement {
    let expanded = signal(false);
    let toggle = nsh_base::button()
        .accessibility_label(SharedString::from(t("Having trouble signing in?")))
        .on_press(move || expanded.set(!expanded.get_untracked()))
        .app_class(tw("flex flex-row items-center gap-1.5 rounded-sm text-left leading-relaxed outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"))
        .child(text(t("Complete sign-in in your browser.")))
        .child(region(
            move || expanded.get(),
            |open| {
                crate::ui::icon::icon_with_class(
                    Icon::ChevronRight,
                    if open {
                        "size-3 shrink-0 rotate-90"
                    } else {
                        "size-3 shrink-0"
                    },
                )
            },
        ));
    let completion = region(
        move || expanded.get(),
        move |open| {
            open.then(|| {
                let value = signal(String::new());
                bound_callback_draft(value);
                let session = Draft::new(account.page.clone(), account.env.clone());
                session.clone().start_on_edit(value);
                let pending = account.pending;
                let submit = {
                    let (account, flow) = (account.clone(), flow.clone());
                    Rc::new(move || complete_with_pasted_url(&account, &session, &flow, value))
                };
                let opener = link_opener_here();
                let page = url.clone();
                let allowed = t3_client::persistence::external_links::is_web_url(&page);
                view()
                    .app_class(tw("flex w-full flex-col gap-3 border-t border-border/50 pt-3"))
                    .child(text(t(
                        "If sign-in doesn't return to T3 Code, paste the URL from the final localhost page.",
                    )))
                    .child(
                        view()
                            .app_class(tw("flex flex-col gap-2 sm:flex-row sm:items-center"))
                            .child(view().app_class(tw("min-w-0 flex-1")).child(
                                crate::ui::input::masked_text_field(
                                    value,
                                    t("Paste the URL from the sign-in tab"),
                                    t("ChatGPT sign-in redirect URL"),
                                    move || pending.get(),
                                    {
                                        let submit = submit.clone();
                                        move || submit()
                                    },
                                ),
                            ))
                            .child(button(
                                ButtonContent::Label(t("Connect")),
                                ButtonVariant::Outline,
                                ButtonSize::Xs,
                                move || pending.get() || value.with(|url| url.trim().is_empty()),
                                move || submit(),
                            )),
                    )
                    .child(button(
                        ButtonContent::Label(t("Try sign-in in your browser")),
                        ButtonVariant::GhostMuted,
                        ButtonSize::Xs,
                        move || !allowed,
                        move || {
                            if allowed {
                                opener.open(page.clone());
                            }
                        },
                    ))
            })
        },
    );
    view()
        .app_class(tw(
            "flex flex-col gap-3 px-3 py-3 text-xs leading-relaxed text-muted-foreground sm:px-4",
        ))
        .child(toggle)
        .child(completion)
        .into_element()
}

/// The UTF-16 length TS measures output and offsets in.
fn utf16_len(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

/// The last `count` UTF-16 units of `text` (`output.slice(-count)`), widened to whole
/// characters.
fn utf16_tail(text: &str, count: u64) -> &str {
    let mut skip = utf16_len(text).saturating_sub(count);
    for (index, character) in text.char_indices() {
        if skip == 0 {
            return &text[index..];
        }
        skip = skip.saturating_sub(character.len_utf16() as u64);
    }
    ""
}

/// `ProviderAuthTerminal`: the sign-in program's output and what is typed into it. Nothing is
/// echoed here: the terminal shows only what the program writes, so a prompt that turns echo
/// off keeps the secret off screen. Input goes out in order, at most
/// [`MAX_TERMINAL_INPUT_LENGTH`] units per response, on the session the terminal opened on, and
/// the queue is dropped (never resent) once one fails.
fn auth_terminal(
    account: Rc<Account>,
    flow: TrimmedNonEmptyString,
    id: TrimmedNonEmptyString,
) -> AnyElement {
    use crate::screens::terminal::emulator::{TerminalSurface, terminal_surface};
    use t3_client::{
        services::providers::MAX_TERMINAL_INPUT_LENGTH,
        view_logic::session::terminal_drawer::TerminalSurfaceSink,
    };
    use t3_contracts::provider_setup::ProviderAuthTerminalSize;
    let surface = TerminalSurface::default();
    let output = computed({
        let (state, flow, id) = (account.state, flow.clone(), id.clone());
        move || {
            state.with(|state| {
                let state = state.as_ref()?;
                if state.flow_id.as_ref() != Some(&flow) {
                    return None;
                }
                match state.interaction.as_ref()?.as_ref()? {
                    ProviderAuthInteraction::Terminal {
                        id: current,
                        output,
                        output_offset,
                    } if *current == id => Some((output.clone(), *output_offset)),
                    _ => None,
                }
            })
        }
    });
    // Output reaches the surface in order, from a task that starts once it is mounted.
    let (updates, mut received) = futures::channel::mpsc::unbounded();
    effect(move || {
        if let Some(next) = output.get() {
            let _ = updates.unbounded_send(next);
        }
    });
    let mut sink = surface.clone();
    watch(async move {
        // The surface's terminal mounts with this build's commit.
        next_frame().await;
        let mut written = 0_u64;
        while let Some((output, offset)) = received.next().await {
            let length = utf16_len(&output);
            let offset = offset.unwrap_or(length);
            if offset > written && offset - written <= length {
                sink.write(utf16_tail(&output, offset - written));
            } else if offset != written {
                sink.reset_and_write(&output);
            }
            written = offset;
        }
    });
    // Each input carries the Cancel count it was typed under.
    let queue: Rc<RefCell<std::collections::VecDeque<(u64, ProviderAuthRespondInput)>>> =
        Rc::default();
    let sending = Rc::new(Cell::new(false));
    let session = Draft::new(account.page.clone(), account.env.clone());
    session.start();
    // Open until the terminal goes away or the flow is cancelled; after that nothing typed into
    // it is sent, including what is already queued.
    let closed = Rc::new(Cell::new(false));
    {
        let closed = closed.clone();
        cleanup(move || closed.set(true));
    }
    let epoch = account.terminal_epoch.get();
    let refusals = account.cancel_refusals;
    let open = {
        let account = account.clone();
        Rc::new(move || {
            !closed.get() && !account.cancelling.get() && account.terminal_epoch.get() == epoch
        })
    };
    let respond = Rc::new(
        move |data: String, size: Option<ProviderAuthTerminalSize>| {
            // Typed while Cancel is on its way, or after the terminal ended: never sent.
            if !open() {
                return;
            }
            let stamp = account.cancel_starts.get();
            {
                let mut queued = queue.borrow_mut();
                let mut chunk = String::new();
                let mut units = 0;
                for character in data.chars() {
                    if units + character.len_utf16() > MAX_TERMINAL_INPUT_LENGTH {
                        queued.push_back((
                            stamp,
                            terminal_input(
                                &account,
                                &flow,
                                &id,
                                std::mem::take(&mut chunk),
                                size.clone(),
                            ),
                        ));
                        units = 0;
                    }
                    units += character.len_utf16();
                    chunk.push(character);
                }
                if !chunk.is_empty() || data.is_empty() {
                    queued.push_back((stamp, terminal_input(&account, &flow, &id, chunk, size)));
                }
            }
            if sending.replace(true) {
                return;
            }
            let (account, queue, sending, session, open) = (
                account.clone(),
                queue.clone(),
                sending.clone(),
                session.clone(),
                open.clone(),
            );
            account.page.context.spawn(async move {
                loop {
                    if !open() {
                        queue.borrow_mut().clear();
                        break;
                    }
                    let Some((stamp, input)) = queue.borrow_mut().pop_front() else {
                        break;
                    };
                    // Queued before a later Cancel: dropped, whatever that Cancel's answer was.
                    if stamp != account.cancel_starts.get() {
                        continue;
                    }
                    if session.bound.borrow().is_none() {
                        session.start();
                    }
                    let bound = session.bound.borrow().clone();
                    let result = match bound {
                        Some(bound) => (bound.auth)(AuthCommand::Respond(input)).await,
                        None => Err(ClientError::SessionChanged),
                    };
                    match result {
                        // A reply for a closed terminal must not bring back its flow.
                        Ok(state) if open() => {
                            let _ = account.state.try_set(Some(state));
                        }
                        Ok(_) => {}
                        Err(error) => {
                            // What was typed after a failure is dropped, never sent later.
                            queue.borrow_mut().clear();
                            if matches!(error, ClientError::SessionChanged) {
                                session.bound.take();
                            }
                            if !crate::ui::toast::report_interrupted_write(&error) && open() {
                                let _ = account.error.try_set(Some(t(
                                    "The provider sign-in terminal is no longer available.",
                                )));
                            }
                            break;
                        }
                    }
                }
                sending.set(false);
            });
        },
    );
    {
        let respond = respond.clone();
        surface.on_data(move |data| respond(data, None));
    }
    {
        // A resize made while Cancel was on its way was dropped; once the server refuses that
        // Cancel, the program learns the size the terminal has now (TS never drops resizes).
        let surface = surface.clone();
        let seen = Cell::new(refusals.get_untracked());
        effect(move || {
            let now = refusals.get();
            if now != seen.replace(now) {
                untracked(|| surface.resend_size());
            }
        });
    }
    surface.on_resize(move |grid| {
        if (1..=500).contains(&grid.cols) && (1..=200).contains(&grid.rows) {
            respond(
                String::new(),
                Some(ProviderAuthTerminalSize {
                    cols: grid.cols,
                    rows: grid.rows,
                }),
            );
        }
    });
    view()
        .app_class(tw("px-3 py-2 sm:px-4"))
        .child(
            view()
                .app_class(tw(
                    "relative overflow-hidden rounded-md border border-border",
                ))
                .h(px(256.0))
                .child(terminal_surface(surface, t("Provider sign-in terminal"))),
        )
        .into_element()
}

fn terminal_input(
    account: &Account,
    flow: &TrimmedNonEmptyString,
    id: &TrimmedNonEmptyString,
    data: String,
    size: Option<t3_contracts::provider_setup::ProviderAuthTerminalSize>,
) -> ProviderAuthRespondInput {
    ProviderAuthRespondInput {
        instance_id: account.target.instance_id.clone(),
        flow_id: flow.clone(),
        interaction_id: id.clone(),
        response: ProviderAuthResponse::Terminal { data, size },
    }
}

fn browser_action(
    label: &'static str,
    url: String,
    pending: Signal<bool>,
    open: impl Fn(crate::runtime::services::links::LinkOpener, String) + 'static,
) -> AnyElement {
    let opener = link_opener_here();
    let allowed = t3_client::persistence::external_links::is_web_url(&url);
    button(
        ButtonContent::Label(t(label)),
        ButtonVariant::Outline,
        ButtonSize::Xs,
        move || pending.get() || !allowed,
        move || {
            if allowed {
                open(opener.clone(), url.clone());
            }
        },
    )
    .into_element()
}

fn auth_interaction(
    account: Rc<Account>,
    flow: TrimmedNonEmptyString,
    interaction: ProviderAuthInteraction,
    pending: Signal<bool>,
    managed: bool,
) -> AnyElement {
    use crate::ui::input::{InputSize, masked_text_field, text_field};
    let panel = view().app_class(tw("flex flex-col gap-2 px-3 py-2 sm:px-4"));
    match interaction {
        ProviderAuthInteraction::Browser {
            id,
            url,
            requires_consent,
            accepts_callback,
        } => {
            let callback = (accepts_callback == Some(true) && !managed)
                .then(|| callback_form(account.clone(), flow.clone()));
            panel
                .child(browser_action(
                    "Open sign-in page",
                    url.0,
                    pending,
                    move |opener, url| {
                        if requires_consent {
                            account.run_after(
                                AuthCommand::Respond(ProviderAuthRespondInput {
                                    instance_id: account.target.instance_id.clone(),
                                    flow_id: flow.clone(),
                                    interaction_id: id.clone(),
                                    response: ProviderAuthResponse::Browser {
                                        action: ProviderBrowserAuthAction::Accept,
                                    },
                                }),
                                None,
                                move || opener.open(url),
                            );
                        } else {
                            opener.open(url);
                        }
                    },
                ))
                .child(callback)
                .into_element()
        }
        ProviderAuthInteraction::DeviceCode { url, user_code, .. } => panel
            .child(text(tr(
                "Enter code {code} in your browser.",
                &[("code", MsgValue::Text(user_code.0))],
            )))
            .child(browser_action(
                "Open sign-in page",
                url.0,
                pending,
                |opener, url| opener.open(url),
            ))
            .into_element(),
        // Mounted by `auth_interaction_view`, keyed so its output does not rebuild it.
        ProviderAuthInteraction::Terminal { .. } => panel.into_element(),
        ProviderAuthInteraction::Credentials { id, fields } => {
            let mut controls = panel;
            let mut values = Vec::new();
            for field in fields {
                let value = signal(String::new());
                let name = field.name.clone();
                let label = field.label.0;
                values.push((name, value));
                controls = controls
                    .child(text(label.clone()).app_class(tw("text-xs text-muted-foreground")));
                controls = if field.secret {
                    controls.child(masked_text_field(
                        value,
                        String::new(),
                        label,
                        move || pending.get(),
                        || {},
                    ))
                } else {
                    controls.child(text_field(
                        value,
                        String::new(),
                        label,
                        InputSize::Default,
                        || {},
                    ))
                };
            }
            controls
                .child(button(
                    ButtonContent::Label(t("Connect")),
                    ButtonVariant::Outline,
                    ButtonSize::Xs,
                    move || pending.get(),
                    move || {
                        account.respond(
                            &flow,
                            &id,
                            ProviderAuthResponse::Credentials {
                                values: values
                                    .iter()
                                    .map(|(name, value)| (name.clone(), value.get_untracked()))
                                    .collect(),
                            },
                        );
                    },
                ))
                .into_element()
        }
    }
}

fn install_row(
    page: Rc<Page>,
    env: EnvironmentId,
    target: ProviderSetupInput,
    auth_active: Memo<bool>,
    auth_error: Memo<Option<String>>,
) -> AnyElement {
    let state = signal(None::<ProviderInstallState>);
    let pending = signal(false);
    let query_error = signal(None::<String>);
    let request_error = signal(None::<String>);
    let instance = target.instance_id.clone();
    let mut events = (page.services.install_state)(&env, target.clone());
    watch(async move {
        while let Some(event) = events.next().await {
            match event {
                Ok(next) => {
                    query_error.set(None);
                    state.set(Some(next));
                }
                Err(reason) => query_error.set(Some(reason.to_string())),
            }
        }
    });
    let run = Rc::new(
        move |op: InstallCommand, confirmation: Option<crate::ui::confirm::Confirmation>| {
            if pending.get_untracked() {
                return;
            }
            pending.set(true);
            request_error.set(None);
            // Bound as the action is asked for: with a confirmation, as its dialog opens.
            let bound = (page.services.bind)(&env).ok();
            let confirmed = confirmation.map(|answer| {
                let binding = (page.services.confirmation)(
                    &env,
                    ProviderConfirmationTarget::Instance(instance.clone()),
                );
                (answer, binding)
            });
            page.context.spawn(async move {
                if let Some((answer, binding)) = confirmed {
                    if !answer.await {
                        let _ = pending.try_set(false);
                        return;
                    }
                    if binding.check().is_err() {
                        crate::ui::toast::show_session_refusal();
                        let _ = pending.try_set(false);
                        return;
                    }
                }
                let result = match bound {
                    Some(bound) => (bound.install)(op).await,
                    None => Err(ClientError::SessionChanged),
                };
                match result {
                    Ok(result) => {
                        let _ = state.try_set(Some(result));
                    }
                    Err(reason) => {
                        if !crate::ui::toast::report_interrupted_write(&reason) {
                            let _ = request_error.try_set(Some(reason.to_string()));
                        }
                    }
                }
                let _ = pending.try_set(false);
            });
        },
    );
    region(
        move || {
            (
                state.get(),
                pending.get(),
                query_error.get().or_else(|| auth_error.get()),
                request_error.get(),
                auth_active.get(),
            )
        },
        move |(state, pending, query_error, request_error, auth_active)| {
            let active = state.as_ref().is_some_and(|state| {
                matches!(
                    state.phase,
                    ProviderInstallPhase::Downloading
                        | ProviderInstallPhase::Extracting
                        | ProviderInstallPhase::Verifying
                )
            });
            let blocked = pending || query_error.is_some();
            let status = installation_status(state.as_ref());
            let message = request_error.or(query_error).or_else(|| {
                state
                    .as_ref()
                    .filter(|_| !active)
                    .and_then(|state| state.message.clone())
            });
            settings_row(
                SettingsRowProps::titled("provider-runtime", "Runtime".into())
                    .description(move || Text::content(status.clone()))
                    .status(move || message.clone().map(Text::content))
                    .control({
                        let run = run.clone();
                        let target = target.clone();
                        move || {
                            let mut row = view().app_class(tw("flex flex-row flex-wrap items-center gap-1.5"));
                            if let Some(state) = &state {
                                if active {
                                    if let Some(operation_id) = &state.operation_id {
                                        let op = InstallCommand::Cancel(ProviderInstallCancelInput {
                                            instance_id: target.instance_id.clone(),
                                            operation_id: operation_id.clone(),
                                        });
                                        let run = run.clone();
                                        row = row.child(action("Cancel installation", ButtonVariant::Outline, blocked, move || run(op.clone(), None)));
                                    }
                                } else {
                                    let start_label = match (&state.installed_version, &state.version, &state.phase) {
                                        (Some(installed), Some(version), _) if version != installed => "Update runtime",
                                        (Some(_), _, _) => "Reinstall runtime",
                                        (_, _, ProviderInstallPhase::Failed | ProviderInstallPhase::Cancelled) => "Retry installation",
                                        _ => "Install managed runtime",
                                    };
                                    let start = InstallCommand::Start(target.clone());
                                    let start_run = run.clone();
                                    row = row.child(action(start_label, ButtonVariant::Outline, blocked || auth_active, move || start_run(start.clone(), None)));
                                    if state.can_remove {
                                        let remove = InstallCommand::Remove(target.clone());
                                        let run = run.clone();
                                        row = row.child(action("Remove runtime", ButtonVariant::Ghost, blocked || auth_active, move || {
                                            if let Some(confirmation) = request_confirm_dialog(
                                                t("Remove the downloaded runtime? Sign-in and thread history are kept."),
                                                Some(ConfirmDialogOptions { variant: ConfirmDialogVariant::Destructive, ..Default::default() }),
                                            ) {
                                                run(remove.clone(), Some(confirmation));
                                            }
                                        }));
                                    }
                                }
                            }
                            row
                        }
                    }),
            )
        },
    )
}

fn installation_status(state: Option<&ProviderInstallState>) -> String {
    let Some(state) = state else {
        return t("Checking the runtime.");
    };
    match state.phase {
        ProviderInstallPhase::Downloading => {
            let downloaded = format!("{:.1}", state.downloaded_bytes as f64 / 1_000_000.0);
            if let Some(total) = state.total_bytes {
                tr(
                    "Downloading {downloaded} MB of {total} MB.",
                    &[
                        ("downloaded", MsgValue::Text(downloaded)),
                        (
                            "total",
                            MsgValue::Text(format!("{:.1}", total as f64 / 1_000_000.0)),
                        ),
                    ],
                )
            } else {
                tr(
                    "Downloading {downloaded} MB.",
                    &[("downloaded", MsgValue::Text(downloaded))],
                )
            }
        }
        ProviderInstallPhase::Extracting => t("Extracting the runtime."),
        ProviderInstallPhase::Verifying => t("Checking the downloaded runtime."),
        _ if state.installed_version.is_some() => t("Installed."),
        _ => t("Not installed."),
    }
}

fn icon_action(icon: Icon, label: String, disabled: bool, run: impl Fn() + 'static) -> AnyElement {
    button(
        ButtonContent::Icon { icon, label },
        ButtonVariant::GhostMuted,
        ButtonSize::IconXs,
        move || disabled,
        run,
    )
    .into_element()
}

#[allow(clippy::too_many_arguments)]
fn models_section(
    page: Rc<Page>,
    env: &EnvironmentId,
    config: &ServerConfig,
    row: &ProviderSettingsRow,
    legacy: &t3_contracts::settings::ClientSettingsSchema,
    can_manage: bool,
    can_write: bool,
    filter: Signal<String>,
    custom: Signal<bool>,
    draft: Signal<String>,
) -> AnyElement {
    let preferences = config
        .settings
        .provider_model_preferences
        .as_ref()
        .unwrap_or(&legacy.provider_model_preferences)
        .get(&row.id);
    let favorites = config
        .settings
        .favorites
        .as_ref()
        .unwrap_or(&legacy.favorites)
        .iter()
        .filter(|favorite| favorite.provider == row.id)
        .map(|favorite| favorite.model.0.clone())
        .collect::<BTreeSet<_>>();
    let hidden = preferences.map_or_else(Vec::new, |p| p.hidden_models.clone());
    let mut reported = row
        .provider
        .iter()
        .flat_map(|provider| &provider.models)
        .filter(|model| !model.is_custom)
        .map(|model| (model.slug.0.clone(), model.name.0.clone(), false))
        .collect::<Vec<_>>();
    for model in models::read_custom_models(&config.settings, &row.id, &row.driver) {
        if !reported.iter().any(|(slug, _, _)| *slug == model.slug) {
            reported.push((model.slug, model.name, true));
        }
    }
    for favorite in &favorites {
        if !reported.iter().any(|(slug, _, _)| slug == favorite) {
            reported.push((favorite.clone(), favorite.clone(), false));
        }
    }
    models::sort_models(
        &mut reported,
        |(slug, _, _)| slug,
        preferences.map_or(&[], |p| p.model_order.as_slice()),
        &favorites,
        true,
    );
    let group = |slug: &str, custom: bool| {
        if favorites.contains(slug) {
            0
        } else if !custom && hidden.iter().any(|candidate| candidate == slug) {
            2
        } else {
            1
        }
    };
    reported.sort_by_key(|(slug, _, custom)| group(slug, *custom));
    let write = {
        let (page, env) = (page.clone(), env.clone());
        move |patch: Value| {
            if let Value::Object(patch) = patch {
                page.request(
                    env.clone(),
                    Command::ModelPreferences(patch),
                    "Could not update model preferences",
                );
            }
        }
    };
    let mut content = view();
    if reported.len() > 8 {
        use crate::ui::input::{InputSize, text_field};
        content = content.child(view().app_class(tw("px-3 py-2 sm:px-4")).child(text_field(
            filter,
            t("Filter models"),
            t("Filter models"),
            InputSize::Default,
            || {},
        )));
    }
    let instance = row.id.clone();
    let custom_rows = can_manage && row.driver != "antigravity";
    let configured = config
        .settings
        .provider_instances
        .get(&row.id)
        .cloned()
        .or_else(|| {
            row.provider
                .as_ref()
                .map(|provider| ProviderInstanceConfig {
                    driver: provider.driver.clone(),
                    enabled: None,
                    display_name: None,
                    accent_color: None,
                    config: None,
                    environment: None,
                })
        });
    if custom_rows && let Some(configured) = configured {
        let (page, env, id) = (page.clone(), env.clone(), instance.clone());
        let names = reported
            .iter()
            .map(|(slug, _, _)| slug.clone())
            .collect::<BTreeSet<_>>();
        content = content
            .child(view().app_class(tw("px-3 py-2 sm:px-4")).child(action(
                "Add custom model",
                ButtonVariant::Outline,
                false,
                move || {
                    draft.set(String::new());
                    custom.set(true);
                },
            )))
            .child(region(
                move || custom.get(),
                move |open| {
                    open.then(|| {
                        let (page, id, configured, names) =
                            (page.clone(), id.clone(), configured.clone(), names.clone());
                        // The form's model goes to the session it was opened on.
                        let session = Draft::new(page.clone(), env.clone());
                        session.start();
                        let save = move || {
                            let draft = draft.get_untracked();
                            let slug = draft.trim();
                            if slug.is_empty()
                                || slug.encode_utf16().count() > models::MAX_CUSTOM_MODEL_LENGTH
                                || names.contains(slug)
                            {
                                return;
                            }
                            let mut instance = configured.clone();
                            let mut config = instance
                                .config
                                .take()
                                .and_then(|value| value.as_object().cloned())
                                .unwrap_or_default();
                            let mut models = config
                                .remove("customModels")
                                .and_then(|value| value.as_array().cloned())
                                .unwrap_or_default();
                            models.push(json!(slug));
                            config.insert("customModels".into(), Value::Array(models));
                            instance.config = Some(Value::Object(config));
                            let Some(bound) = session.take() else {
                                return;
                            };
                            custom.set(false);
                            page.write(
                                &bound,
                                Command::Instance(ProviderInstanceMutation::Upsert {
                                    instance_id: id.clone(),
                                    instance,
                                }),
                                "Could not update provider instance",
                            );
                        };
                        view()
                            .app_class(tw("flex flex-col gap-2 px-3 py-2 sm:px-4"))
                            .child(crate::ui::input::text_field(
                                draft,
                                String::new(),
                                t("Model ID"),
                                crate::ui::input::InputSize::Default,
                                save.clone(),
                            ))
                            .child(action("Add model", ButtonVariant::Outline, false, save))
                            .child(action(
                                "Cancel",
                                ButtonVariant::GhostMuted,
                                false,
                                move || custom.set(false),
                            ))
                    })
                },
            ));
    }
    let rows = region(
        move || filter.get(),
        move |filter| {
            let query = filter.trim().to_lowercase();
            let mut body = view();
            for (index, (slug, name, custom)) in reported.iter().enumerate() {
                if !query.is_empty()
                    && !(slug.to_lowercase().contains(&query)
                        || name.to_lowercase().contains(&query))
                {
                    continue;
                }
                let favorite = favorites.contains(slug);
                let is_hidden = !custom && hidden.iter().any(|candidate| candidate == slug);
                let favorite_label = tr(
                    if favorite {
                        "Remove {name} from favorites"
                    } else {
                        "Add {name} to favorites"
                    },
                    &[("name", MsgValue::Text(name.clone()))],
                );
                let star = {
                    let (write, instance, slug) = (write.clone(), instance.clone(), slug.clone());
                    icon_action(Icon::Star, favorite_label, !can_write, move || {
                        write(
                            json!({"setModelFavorites":[{"provider":instance,"model":slug,"favorite":!favorite}]}),
                        )
                    })
                };
                let toggle = if *custom {
                    None
                } else {
                    let (write, instance, slug) = (write.clone(), instance.clone(), slug.clone());
                    Some(switch(
                        tr("Enable {name}", &[("name", MsgValue::Text(name.clone()))]),
                        ControlState {
                            checked: (!is_hidden).into(),
                            disabled: (!can_write).into(),
                            ..Default::default()
                        },
                        SwitchSize::Sm,
                        move |shown| {
                            write(
                                json!({"setModelsHidden":[{"provider":instance,"model":slug,"hidden":!shown}]}),
                            )
                        },
                    ))
                };
                let mut order = view().app_class(tw("flex flex-row items-center gap-0.5"));
                if !is_hidden && query.is_empty() {
                    for (icon, label, other) in [
                        (Icon::ArrowUp, "Move {name} up", index.checked_sub(1)),
                        (Icon::ArrowDown, "Move {name} down", Some(index + 1)),
                    ] {
                        let other = other.filter(|other| {
                            reported.get(*other).is_some_and(|(id, _, custom_row)| {
                                let other_hidden =
                                    !custom_row && hidden.iter().any(|candidate| candidate == id);
                                let this_group = usize::from(!favorite);
                                let other_group = usize::from(!favorites.contains(id));
                                !other_hidden && this_group == other_group
                            })
                        });
                        let order_patch = other.map(|other| {
                        let mut model_order = reported.iter().map(|(slug, _, _)| slug.clone()).collect::<Vec<_>>();
                        model_order.swap(index, other);
                        json!({"setProviderModelOrder":{"provider":instance,"modelOrder":model_order}})
                    });
                        let write = write.clone();
                        order = order.child(icon_action(
                            icon,
                            tr(label, &[("name", MsgValue::Text(name.clone()))]),
                            !can_write || order_patch.is_none(),
                            move || {
                                if let Some(patch) = &order_patch {
                                    write(patch.clone());
                                }
                            },
                        ));
                    }
                }
                body = body.child(view().app_class(tw("flex min-w-0 flex-row flex-wrap items-center gap-1.5 border-t border-border/60 px-3 py-2 sm:px-4"))
                .child(star)
                .child(view().app_class(tw("flex min-w-0 flex-1 flex-row flex-wrap items-baseline gap-2"))
                    .child(text(name.clone()).app_class(tw("truncate text-sm")))
                    .child((name != slug).then(|| text(slug.clone()).app_class(tw("truncate font-mono text-xs text-muted-foreground"))))
                    .child(custom.then(|| text(t("custom")).app_class(tw("text-xs text-muted-foreground")))))
                .child(order)
                .child(toggle));
            }
            body
        },
    );
    settings_section("provider-models", "Models".into(), content.child(rows)).into_element()
}

type UsageLimitSources = std::collections::BTreeMap<
    t3_contracts::usage_limit_source_id::UsageLimitSourceId,
    t3_contracts::settings::UsageLimitSourceConfig,
>;

fn usage_sources(page: Rc<Page>, environment: ProviderEnvironment) -> AnyElement {
    let config = environment.config;
    let can_manage = environment.can_manage;
    let sources = computed(move || {
        config
            .get()
            .map(|config| config.settings.usage_limit_sources.clone())
            .unwrap_or_default()
    });
    let list = {
        let (page, env) = (page.clone(), environment.id.clone());
        region(
            move || (sources.get(), can_manage.get()),
            move |(sources, can_manage)| {
                usage_source_rows(page.clone(), &env, &sources, can_manage)
            },
        )
    };
    let secret_sources = computed(move || {
        t3_client::services::settings::secret_sources::secret_sources(config.get().as_deref())
    });
    let hub = region(
        move || can_manage.get(),
        move |can_manage| {
            can_manage.then(|| {
                let (page, env) = (page.clone(), environment.id.clone());
                add_usage_source(page, env, sources, secret_sources)
            })
        },
    );
    settings_section(
        "usage-providers",
        "Usage providers".into(),
        view().child(list).child(hub),
    )
    .into_element()
}

fn usage_source_rows(
    page: Rc<Page>,
    env: &EnvironmentId,
    sources: &UsageLimitSources,
    can_manage: bool,
) -> AnyElement {
    let mut list = view();
    for (id, source) in sources.iter() {
        let label = source
            .label
            .as_ref()
            .and_then(Option::as_ref)
            .map(|label| label.0.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or(&source.url.0)
            .to_owned();
        let mut meta = t(if source.enabled {
            "CLI Proxy"
        } else {
            "CLI Proxy · Disabled"
        });
        if label != source.url.0 {
            meta = format!("{meta} · {}", source.url.0);
        }
        let (remove_page, remove_env, id) = (page.clone(), env.clone(), id.clone());
        let title = label.clone();
        let mut row = SettingsRowProps::titled("", Text::content(label))
            .description(move || Text::content(meta.clone()));
        if can_manage {
            row = row.control(move || {
                let (page, env, id, title) = (
                    remove_page.clone(),
                    remove_env.clone(),
                    id.clone(),
                    title.clone(),
                );
                action("Remove", ButtonVariant::Ghost, false, move || {
                    let message = tr(
                        "Remove {label}?",
                        &[("label", MsgValue::Text(title.clone()))],
                    );
                    if let Some(confirmation) = request_confirm_dialog(
                        message,
                        Some(ConfirmDialogOptions {
                            variant: ConfirmDialogVariant::Destructive,
                            ..Default::default()
                        }),
                    ) {
                        let (page, env, id) = (page.clone(), env.clone(), id.clone());
                        let confirmed = (page.services.confirmation)(
                            &env,
                            ProviderConfirmationTarget::UsageLimitSource(id.clone()),
                        );
                        // Bound as the dialog opens: its answer is refused after a reconnect.
                        let bound = (page.services.bind)(&env);
                        page.context.spawn(async move {
                            if !confirmation.await {
                                return;
                            }
                            let bound = match (confirmed.check(), bound) {
                                (Ok(()), Ok(bound)) => bound,
                                _ => {
                                    crate::ui::toast::show_session_refusal();
                                    return;
                                }
                            };
                            let patch = SettingsPatch::from_iter([(
                                "usageLimitSources".into(),
                                json!({id.0: null}),
                            )]);
                            if let Err(err) = (bound.command)(Command::Update(patch)).await {
                                show_error("Could not update usage providers", err);
                            }
                        });
                    }
                })
            });
        }
        list = list.child(settings_row(row));
    }
    if sources.is_empty() {
        list = list.child(settings_row(SettingsRowProps::titled(
            "",
            "No hubs configured.".into(),
        )));
    }
    list.into_element()
}

fn add_usage_source(
    page: Rc<Page>,
    env: EnvironmentId,
    sources: Memo<UsageLimitSources>,
    secret_sources: Memo<Vec<t3_client::services::settings::secret_sources::SecretSource>>,
) -> AnyElement {
    use crate::screens::settings::secrets::input::{
        SecretSourceDraft, SecretSourceInputProps, secret_source_input,
    };
    use crate::ui::dialog::{MaxWidth, PopupOptions, dialog, dialog_popup, dialog_title};
    let sessions = use_context::<t3_client::services::settings::sessions::SettingsSessions>();
    dialog(signal(false), move |dialog_state| {
        view()
            .child(view().app_class(tw("px-3 py-2 sm:px-4")).child(action(
                "Add hub",
                ButtonVariant::Outline,
                false,
                move || dialog_state.show(),
            )))
            .child(dialog_popup(
                dialog_state,
                PopupOptions {
                    max_width: MaxWidth::Md,
                    ..Default::default()
                },
                move || {
                    use crate::ui::input::{InputSize, text_field};
                    let url = signal(String::new());
                    let key = SecretSourceDraft::new();
                    let label = signal(String::new());
                    // The hub write goes to the session this dialog was opened on.
                    let bound = sessions
                        .as_ref()
                        .and_then(|sessions| sessions.bind(&env).ok());
                    let (page, sources) = (page.clone(), sources);
                    // AddUsageLimitSourceDialog: a valid source and a URL and key to save.
                    let can_save = move || !url.get().trim().is_empty() && key.value().is_some();
                    let save = move || {
                        // A closing dialog keeps its fields mounted until the exit transition
                        // ends; a second Return in that window must not save again.
                        if !dialog_state.open.get_untracked() {
                            return;
                        }
                        let (raw_url, raw_label) = (url.get_untracked(), label.get_untracked());
                        let (url, label) = (raw_url.trim(), raw_label.trim());
                        if url.is_empty() || key.value().is_none() {
                            return;
                        }
                        // Refused before sending: the dialog and its key stay for a retry.
                        let Some(bound) = bound.clone() else {
                            crate::ui::toast::show_session_refusal();
                            return;
                        };
                        let Some(key) = key.take() else {
                            return;
                        };
                        let id = t3_client::services::providers::usage_source_id(
                            url,
                            &sources.get_untracked(),
                        );
                        let mut config =
                            json!({"kind":"cliproxy","url":url,"managementKey":key,"enabled":true});
                        if !label.is_empty() {
                            config["label"] = json!(label);
                        }
                        dialog_state.close();
                        let patch = json!({"usageLimitSources": {id.0: config}});
                        // Under the settings screen (useSettings' updateSettings), so a lost
                        // reply is still reported after a reconnect rebuilds this page.
                        page.context.spawn(async move {
                            if let Err(error) = bound.update_settings(patch).await
                                && !crate::ui::toast::report_interrupted_write(&error)
                            {
                                show_error("Could not update usage providers", error);
                            }
                        });
                    };
                    view()
                        .app_class(tw("flex flex-col gap-2 px-3 py-3 sm:px-4"))
                        .child(dialog_title(dialog_state, || {
                            "Add a CLIProxyAPI hub".into()
                        }))
                        .child(text_field(
                            url,
                            "https://hub.example.ts.net:8318".into(),
                            t("Hub URL"),
                            InputSize::Default,
                            save.clone(),
                        ))
                        .child(secret_source_input(SecretSourceInputProps {
                            label: t("Management key"),
                            sources: Rc::new(move || secret_sources.get()),
                            draft: key,
                            configured: Rc::new(|| false),
                            placeholder: None,
                            disabled: Rc::new(|| false),
                            submit: Rc::new(save.clone()),
                            check: None,
                        }))
                        .child(text_field(
                            label,
                            t("Defaults to the hub's host name"),
                            t("Label (optional)"),
                            InputSize::Default,
                            save.clone(),
                        ))
                        .child(
                            view()
                                .app_class(tw("flex flex-row gap-2"))
                                .child(action("Cancel", ButtonVariant::Outline, false, move || {
                                    dialog_state.close()
                                }))
                                .child(button(
                                    ButtonContent::Label(t("Add hub")),
                                    ButtonVariant::Default,
                                    ButtonSize::Xs,
                                    move || !can_save() || !dialog_state.open.get(),
                                    save,
                                )),
                        )
                },
            ))
    })
    .into_element()
}

fn load_balancing(
    page: Rc<Page>,
    context: SettingsContext,
    machines: &[(EnvironmentId, String)],
) -> Option<AnyElement> {
    if machines.len() < 2 {
        return None;
    }
    let enabled = computed(move || context.client_settings().load_balancing_enabled);
    let enabled_write = {
        let page = page.clone();
        move |enabled| {
            page.device(
                DeviceCommand::Update(SettingsPatch::from_iter([(
                    "loadBalancingEnabled".into(),
                    json!(enabled),
                )])),
                "Could not update load balancing",
            );
        }
    };
    let mut entries = view()
        .child(settings_row(SettingsRowProps::titled("", "Automatically balance load".into())
            .description(|| "New threads in shared projects start on the machine with the most free CPU and memory, weighted by each machine's preference.".into())
            .control(move || switch("Automatically balance load", ControlState { checked: Prop::bind(move || enabled.get()), ..Default::default() }, SwitchSize::Default, enabled_write.clone()))));
    for (other, name) in machines {
        let (page, id) = (page.clone(), other.0.clone());
        let name = name.clone();
        let weight_id = t3_contracts::base_schemas::TrimmedNonEmptyString(id.clone());
        entries = entries.child(settings_row(
            SettingsRowProps::titled("", Text::content(name.clone())).control(move || {
                let (page, id) = (page.clone(), id.clone());
                let weight_id = weight_id.clone();
                let mut props = SelectProps::new(Text::content(tr(
                    "{label} load preference",
                    &[("label", MsgValue::Text(name.clone()))],
                )));
                props.items = [
                    ("100", "Prefer"),
                    ("50", "Normal"),
                    ("25", "Less often"),
                    ("0", "Manual only"),
                ]
                .into_iter()
                .map(|(value, label)| SelectItem::new(value, t(label)))
                .collect::<Vec<_>>()
                .into();
                props.value = Prop::bind(move || {
                    let weight = context
                        .client_settings()
                        .load_balancing_weights
                        .get(&weight_id)
                        .copied();
                    SelectValue::Controlled(Some(
                        t3_client::services::providers::load_preference(weight).into(),
                    ))
                });
                props.disabled = Prop::bind(move || !enabled.get());
                props.size = SelectSize::Xs;
                select(props, move |value| {
                    let Some(weight) = value.and_then(|value| value.parse::<i64>().ok()) else {
                        return;
                    };
                    page.device(
                        DeviceCommand::SetLoadWeight(TrimmedNonEmptyString(id.clone()), weight),
                        "Could not update load balancing",
                    );
                })
            }),
        ));
    }
    Some(settings_section("load-balancing", "Load balancing".into(), entries).into_element())
}

#[derive(Clone)]
struct NativeSessions {
    page: Rc<Page>,
    env: EnvironmentId,
    instance: ProviderInstanceId,
    project: Signal<Option<ProjectId>>,
    result: Signal<Option<AcpRegistryListSessionsResult>>,
    pending: Signal<bool>,
}

impl NativeSessions {
    fn fetch(&self, more: bool) {
        let Some(project_id) = self.project.get_untracked() else {
            return;
        };
        if self.pending.get_untracked() {
            return;
        }
        let cursor = more
            .then(|| {
                self.result.with_untracked(|value| {
                    value.as_ref().and_then(|value| value.next_cursor.clone())
                })
            })
            .flatten();
        let future = (self.page.services.list_sessions)(
            self.env.clone(),
            AcpRegistryListSessionsInput {
                instance_id: self.instance.clone(),
                project_id,
                cursor,
            },
        );
        self.pending.set(true);
        let this = self.clone();
        self.page.tasks.spawn(async move {
            match future.await {
                Ok(mut next) => {
                    if more && let Some(Some(previous)) = this.result.try_get() {
                        let mut previous = previous.sessions;
                        next.sessions.retain(|row| {
                            !previous
                                .iter()
                                .any(|known| known.session_id == row.session_id)
                        });
                        previous.append(&mut next.sessions);
                        next.sessions = previous;
                    }
                    let _ = this.result.try_set(Some(next));
                }
                Err(error) => show_error("Could not list ACP sessions", error),
            }
            let _ = this.pending.try_set(false);
        });
    }
}

fn acp_sessions(
    page: Rc<Page>,
    env: EnvironmentId,
    instance: ProviderInstanceId,
    projects: &[(ProjectId, String)],
) -> AnyElement {
    if projects.is_empty() {
        return settings_row(
            SettingsRowProps::titled("provider-native-sessions", "Native sessions".into())
                .description(|| "Add a project before importing sessions.".into()),
        )
        .into_element();
    }
    let can_read = (page.services.grants)(&env, Scope::OrchestrationRead);
    let can_operate = (page.services.grants)(&env, Scope::OrchestrationOperate);
    let subject = Rc::new(NativeSessions {
        page,
        env,
        instance,
        project: signal(projects.first().map(|(id, _)| id.clone())),
        result: signal(None),
        pending: signal(false),
    });
    let items = projects
        .iter()
        .map(|(id, name)| SelectItem::new(id.0.clone(), name.clone()))
        .collect::<Vec<_>>();
    let body = {
        let subject = subject.clone();
        let (result, pending) = (subject.result, subject.pending);
        region(
            move || (result.get(), pending.get()),
            move |(result, pending)| {
                let Some(result) = result else {
                    return view();
                };
                let mut rows = view().app_class(tw("flex flex-col px-3 sm:px-4"));
                let can_import = result.can_load || result.can_resume;
                for session in &result.sessions {
                    let imported = session.imported_thread_id.is_some()
                        && session.native_history_pending != Some(true);
                    let import = {
                        let (subject, session) = (subject.clone(), session.clone());
                        action(
                            if imported { "Imported" } else { "Import" },
                            ButtonVariant::GhostMuted,
                            pending || imported || !can_import || !can_operate,
                            move || {
                                let Some(project_id) = subject.project.get_untracked() else {
                                    return;
                                };
                                let s = subject.clone();
                                if s.pending.get_untracked() {
                                    return;
                                }
                                let Some(bound) = s.page.bind(&s.env) else {
                                    return;
                                };
                                s.pending.set(true);
                                let id = session.session_id.clone();
                                let future =
                                    (bound.import_session)(AcpRegistryImportSessionInput {
                                        instance_id: s.instance.clone(),
                                        project_id,
                                        session_id: id.clone(),
                                        title: session.title.clone().map(|value| {
                                            Some(t3_contracts::base_schemas::TrimmedNonEmptyString(
                                                value,
                                            ))
                                        }),
                                        updated_at: session.updated_at.clone().map(|value| {
                                            Some(t3_contracts::base_schemas::TrimmedNonEmptyString(
                                                value,
                                            ))
                                        }),
                                    });
                                subject.page.context.spawn(async move {
                                    match future.await {
                                        Ok(thread) => {
                                            if let Some(Some(mut list)) = s.result.try_get()
                                                && let Some(row) = list
                                                    .sessions
                                                    .iter_mut()
                                                    .find(|row| row.session_id == id)
                                            {
                                                row.imported_thread_id = Some(thread);
                                                row.native_history_pending = Some(false);
                                                let _ = s.result.try_set(Some(list));
                                            }
                                        }
                                        Err(error) => {
                                            show_error("Could not import ACP session", error)
                                        }
                                    }
                                    let _ = s.pending.try_set(false);
                                });
                            },
                        )
                    };
                    let delete = result.can_delete.then(|| {
                        let (subject, session) = (subject.clone(), session.clone());
                        action(
                            "Delete",
                            ButtonVariant::GhostMuted,
                            pending || session.imported_thread_id.is_some() || !can_operate,
                            move || {
                                let Some(project_id) = subject.project.get_untracked() else {
                                    return;
                                };
                                let confirmation = request_confirm_dialog(
                                    t("Delete this native session?"),
                                    Some(ConfirmDialogOptions {
                                        variant: ConfirmDialogVariant::Destructive,
                                        ..Default::default()
                                    }),
                                );
                                let Some(confirmation) = confirmation else {
                                    return;
                                };
                                if subject.pending.get_untracked() {
                                    return;
                                }
                                subject.pending.set(true);
                                let (s, session_id) = (subject.clone(), session.session_id.clone());
                                let confirmed = (s.page.services.confirmation)(
                                    &s.env,
                                    ProviderConfirmationTarget::Instance(s.instance.clone()),
                                );
                                // Bound as the dialog opens: its answer is refused after a
                                // reconnect.
                                let bound = (s.page.services.bind)(&s.env).ok();
                                subject.page.context.spawn(async move {
                                    if confirmation.await {
                                        let current = s.project.try_get().flatten().as_ref()
                                            == Some(&project_id)
                                            && s.result.try_get().flatten().is_some_and(|list| {
                                                list.sessions
                                                    .iter()
                                                    .any(|session| session.session_id == session_id)
                                            });
                                        let bound =
                                            bound.filter(|_| current && confirmed.check().is_ok());
                                        let Some(bound) = bound else {
                                            crate::ui::toast::show_session_refusal();
                                            let _ = s.pending.try_set(false);
                                            return;
                                        };
                                        let command =
                                            Command::DeleteSession(AcpRegistryDeleteSessionInput {
                                                instance_id: s.instance.clone(),
                                                project_id,
                                                session_id: session_id.clone(),
                                            });
                                        match (bound.command)(command).await {
                                            Ok(()) => {
                                                if let Some(Some(mut list)) = s.result.try_get() {
                                                    list.sessions
                                                        .retain(|row| row.session_id != session_id);
                                                    let _ = s.result.try_set(Some(list));
                                                }
                                            }
                                            Err(error) => {
                                                show_error("Could not delete ACP session", error)
                                            }
                                        };
                                    }
                                    let _ = s.pending.try_set(false);
                                });
                            },
                        )
                    });
                    rows = rows.child(view().app_class(tw("flex flex-row flex-wrap items-center gap-2 border-t border-border/60 py-2"))
                    .child(view().app_class(tw("min-w-0 flex-1"))
                        .child(text(session.title.clone().unwrap_or_else(|| session.session_id.0.clone())).app_class(tw("truncate text-xs")))
                        .child(text(session.session_id.0.clone()).app_class(tw("truncate font-mono text-xs text-muted-foreground"))))
                    .child(import)
                    .child(delete));
                }
                if result.next_cursor.is_some() {
                    let subject = subject.clone();
                    rows = rows.child(action(
                        "Load more",
                        ButtonVariant::Outline,
                        pending || !can_read,
                        move || subject.fetch(true),
                    ));
                }
                rows
            },
        )
    };
    let row = settings_row(
        SettingsRowProps::titled("provider-native-sessions", "Native sessions".into()).control(
            move || {
                let mut props = SelectProps::new("Project for ACP sessions");
                props.items = items.clone().into();
                let project = subject.project;
                let result = subject.result;
                let pending = subject.pending;
                props.value = Prop::bind(move || {
                    SelectValue::Controlled(project.get().map(|value| value.0.into()))
                });
                props.size = SelectSize::Sm;
                props.disabled = Prop::bind(move || pending.get() || !can_read);
                let subject = subject.clone();
                view()
                    .app_class(tw("flex flex-row flex-wrap items-center gap-2"))
                    .child(select(props, move |next| {
                        if let Some(next) = next {
                            project.set(Some(ProjectId(next.to_string())));
                            result.set(None);
                        }
                    }))
                    .child(button(
                        ButtonContent::Label(t("List sessions")),
                        ButtonVariant::Outline,
                        ButtonSize::Xs,
                        move || !can_read || pending.get(),
                        move || subject.fetch(false),
                    ))
            },
        ),
    );
    view().child(row).child(body).into_element()
}

fn add_provider(page: Rc<Page>, environment: ProviderEnvironment) -> AnyElement {
    use t3_contracts::model::PROVIDER_DISPLAY_NAMES;
    let config = environment.config;
    let can_manage = environment.can_manage;
    let drivers = computed(move || match (config.get(), can_manage.get()) {
        (Some(config), true) => PROVIDER_DISPLAY_NAMES
            .iter()
            .filter(|(driver, _)| {
                *driver != "acpRegistry" && provider_driver_allowed(&config, driver)
            })
            .copied()
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    });
    // A policy that owns Codex's launch settings also rules out ChatGPT's own runtime.
    let chatgpt_allowed = computed(move || {
        !config.get().is_some_and(|config| {
            config
                .managed_policy
                .as_ref()
                .and_then(|policy| policy.limits.as_ref())
                .and_then(|limits| limits.providers.as_ref())
                .and_then(|providers| providers.locked_instance_fields.as_ref())
                .and_then(|locked| locked.iter().find(|(driver, _)| driver.0 == "codex"))
                .is_some_and(|(_, paths)| paths.iter().any(|path| path == "config.setupMode"))
        })
    });
    let adding = signal(false);
    let form = {
        let (page, env) = (page.clone(), environment.id.clone());
        region(
            move || (drivers.get(), chatgpt_allowed.get()),
            move |(drivers, chatgpt)| {
                add_provider_form(
                    page.clone(),
                    env.clone(),
                    config,
                    drivers,
                    chatgpt.then_some(adding),
                )
            },
        )
    };
    view()
        .child(form)
        .child(add_chatgpt_account(page, environment, adding))
        .into_element()
}

/// The managed ChatGPT account the new instance signs in with: TS's `ManagedCodexSetup` with
/// `autoStart`, which starts the sign-in once the provider can set up.
fn chatgpt_account_setup(
    page: Rc<Page>,
    environment: ProviderEnvironment,
    id: ProviderInstanceId,
    display: String,
    provider: Memo<Option<ServerProvider>>,
) -> AnyElement {
    let env = environment.id.clone();
    let account = Account::new(
        page.clone(),
        env.clone(),
        ProviderSetupInput {
            instance_id: id.clone(),
        },
    );
    account.follow();
    let started = Rc::new(Cell::new(false));
    let opener = link_opener_here();
    {
        let account = account.clone();
        effect(move || {
            let ready =
                provider.with(|provider| provider.is_some()) && account.state.with(Option::is_some);
            if !ready || started.replace(true) {
                return;
            }
            untracked(
                || match (account.page.services.chatgpt_route)(&account.env) {
                    ChatGptSignInRoute::Direct => {
                        direct_sign_in(&account, &opener, "chatgpt".into())
                    }
                    ChatGptSignInRoute::Handoff(_) => {
                        let bound = (account.page.services.chatgpt_handoff)(
                            &account.env,
                            &account.target.instance_id,
                        );
                        account.page.services.chatgpt.start(
                            (account.env.clone(), account.target.instance_id.clone()),
                            bound,
                            "chatgpt".into(),
                            false,
                        );
                    }
                    ChatGptSignInRoute::Unavailable => {}
                },
            );
        });
    }
    auth_row(
        account,
        provider,
        computed(|| true),
        computed(move || display.clone()),
        computed(|| true),
    )
}

/// `AddCodexAccountDialog`: a ChatGPT account added as its own managed Codex instance, which
/// then signs in. The instance is created on the session the dialog opened on.
fn add_chatgpt_account(
    page: Rc<Page>,
    environment: ProviderEnvironment,
    open: Signal<bool>,
) -> AnyElement {
    use crate::ui::dialog::{
        MaxWidth, PopupOptions, dialog, dialog_description, dialog_popup, dialog_title,
    };
    use crate::ui::input::{InputSize, text_field_with};
    use t3_client::services::providers::chatgpt::uses_chatgpt_sharing;
    const FAQ: &str = "https://github.com/pingdotgg/t3code/blob/main/docs/user/faq.md#can-i-add-a-bunch-of-accounts-for-one-provider";
    let config = environment.config;
    let can_manage = environment.can_manage;
    dialog(open, move |dialog_state| {
        let (page, environment) = (page.clone(), environment.clone());
        dialog_popup(
            dialog_state,
            PopupOptions {
                max_width: MaxWidth::TwoXl,
                ..Default::default()
            },
            move || {
                let env = environment.id.clone();
                let name = signal(t("Personal"));
                let pending = signal(false);
                let created = signal(None::<(ProviderInstanceId, String)>);
                let session = Draft::new(page.clone(), env.clone());
                session.start();
                let provider = computed(move || {
                    let (id, _) = created.get()?;
                    config
                        .get()?
                        .providers
                        .0
                        .iter()
                        .find(|provider| provider.instance_id == id)
                        .cloned()
                });
                // Closes itself once the new account connects.
                effect(move || {
                    if provider.with(|provider| uses_chatgpt_sharing(provider.as_ref())) {
                        untracked(|| dialog_state.close());
                    }
                });
                let create = {
                    let (page, env) = (page.clone(), env.clone());
                    move || {
                        // A closing dialog keeps its fields until it is gone: no second account.
                        if !dialog_state.open.get_untracked() || pending.get_untracked() {
                            return;
                        }
                        let raw = name.get_untracked();
                        let trimmed = raw.trim();
                        if trimmed.is_empty()
                            || !(page.services.grants)(&env, Scope::ProvidersManage)
                        {
                            return;
                        }
                        let Some(id) = (page.services.new_instance_id)() else {
                            return;
                        };
                        let Some(bound) = session.take() else {
                            return;
                        };
                        let display = format!("ChatGPT - {trimmed}");
                        pending.set(true);
                        let future = (bound.command)(Command::Instance(
                            ProviderInstanceMutation::Create {
                                instance_id: id.clone(),
                                instance: ProviderInstanceConfig {
                                    driver: t3_contracts::provider_instance::ProviderDriverKind(
                                        "codex".into(),
                                    ),
                                    display_name: Some(Some(display.clone())),
                                    accent_color: None,
                                    config: Some(json!({"enabled":true,"setupMode":"managed"})),
                                    environment: None,
                                    enabled: Some(true),
                                },
                            },
                        ));
                        let selected = page.selected;
                        page.context.spawn(async move {
                            match future.await {
                                Ok(()) => {
                                    let _ = selected.try_set(Some(id.clone()));
                                    let _ = created.try_set(Some((id, display)));
                                }
                                Err(error) => {
                                    if !crate::ui::toast::report_interrupted_write(&error) {
                                        log::warn!("Could not add the ChatGPT account: {error}");
                                    }
                                }
                            }
                            let _ = pending.try_set(false);
                        });
                    }
                };
                let create = Rc::new(create);
                let note = computed(move || {
                    config.get().is_some_and(|config| {
                        config.providers.0.iter().any(|provider| {
                            provider.driver.0 == "codex"
                                && provider.auth.status == ServerProviderAuthStatus::Authenticated
                        })
                    })
                });
                let form = {
                    let create = create.clone();
                    move || {
                        let submit = create.clone();
                        let opener = link_opener_here();
                        view()
                            .app_class(tw("flex flex-col gap-3"))
                            .child(settings_row(
                                SettingsRowProps::titled("", "Account name".into())
                                    .description(|| "Shown in the provider list and model picker.".into())
                                    .control(move || {
                                        let submit = submit.clone();
                                        text_field_with(
                                            name,
                                            t("e.g. Personal or Work"),
                                            t("Account name"),
                                            InputSize::Default,
                                            move || pending.get(),
                                            move || submit(),
                                        )
                                    }),
                            ))
                            .child(region(
                                move || note.get(),
                                move |shown| {
                                    let opener = opener.clone();
                                    shown.then(|| {
                                        use crate::ui::alert::{self, Slots};
                                        alert::alert(
                                            alert::Props {
                                                variant: alert::Variant::Info,
                                                ..Default::default()
                                            },
                                            move |context| Slots {
                                                icons: vec![alert::alert_icon(context, Icon::Info).into_element()],
                                                content: vec![alert::alert_description(
                                                    context,
                                                    view()
                                                        .app_class(tw("flex flex-row flex-wrap items-baseline gap-1"))
                                                        .child(text(t(
                                                            "We do not recommend managing multiple Codex accounts in T3 Code.",
                                                        )))
                                                        .child(button(
                                                            ButtonContent::Label(t("More info")),
                                                            ButtonVariant::Link,
                                                            ButtonSize::Xs,
                                                            || false,
                                                            move || opener.open(FAQ.to_owned()),
                                                        )),
                                                )
                                                .into_element()],
                                                ..Default::default()
                                            },
                                        )
                                    })
                                },
                            ))
                    }
                };
                let setup = {
                    let (page, environment) = (page.clone(), environment.clone());
                    move |(id, display): (ProviderInstanceId, String)| {
                        let (page, environment) = (page.clone(), environment.clone());
                        region(
                            move || provider.with(|provider| provider.as_ref().is_some_and(|provider| provider.setup.clone().flatten().is_some())),
                            move |ready| {
                                if ready {
                                    chatgpt_account_setup(page.clone(), environment.clone(), id.clone(), display.clone(), provider)
                                } else {
                                    settings_row(
                                        SettingsRowProps::titled("", "Codex runtime".into())
                                            .description(|| "Preparing managed setup.".into()),
                                    )
                                    .into_element()
                                }
                            },
                        )
                    }
                };
                let body = region(
                    move || created.get(),
                    move |created| match created {
                        Some(created) => setup(created).into_element(),
                        None => form().into_element(),
                    },
                );
                let footer = region(
                    move || created.with(Option::is_some),
                    move |finished| {
                        let mut footer = view().app_class(tw("flex flex-row justify-end gap-2"));
                        if finished {
                            footer = footer.child(action("Finish later", ButtonVariant::Outline, false, move || dialog_state.close()));
                        } else {
                            let create = create.clone();
                            footer = footer
                                .child(button(
                                    ButtonContent::Label(t("Cancel")),
                                    ButtonVariant::Outline,
                                    ButtonSize::Xs,
                                    move || pending.get(),
                                    move || dialog_state.close(),
                                ))
                                .child(crate::ui::button::button_reactive(
                                    move || {
                                        t(if pending.get() { "Adding account…" } else { "Continue" })
                                    },
                                    ButtonVariant::Default,
                                    ButtonSize::Xs,
                                    move || {
                                        pending.get()
                                            || name.with(|name| name.trim().is_empty())
                                            || !can_manage.get()
                                            || !dialog_state.open.get()
                                    },
                                    move || create(),
                                ));
                        }
                        footer
                    },
                );
                view()
                    .app_class(tw("flex flex-col gap-3 px-6 py-4"))
                    .child(dialog_title(dialog_state, move || {
                        created.get().map_or_else(
                            || "Add ChatGPT account".into(),
                            |(_, display)| Text::content(display),
                        )
                    }))
                    .child(dialog_description(dialog_state, || {
                        "Each account has its own Codex instance and sign-in. Choose the other account on the sign-in page.".into()
                    }))
                    .child(body)
                    .child(footer)
            },
        )
    })
    .into_element()
}

fn add_provider_form(
    page: Rc<Page>,
    env: EnvironmentId,
    config: Memo<Option<Rc<ServerConfig>>>,
    drivers: Vec<(&'static str, &'static str)>,
    chatgpt: Option<Signal<bool>>,
) -> Option<AnyElement> {
    use crate::ui::input::{InputSize, text_field};
    use t3_contracts::{model::PROVIDER_DISPLAY_NAMES, provider_instance::ProviderDriverKind};
    let first_driver = drivers.first()?.0;
    let open = signal(false);
    let opening = action(
        "Add provider",
        ButtonVariant::GhostMuted,
        false,
        move || open.set(true),
    );
    Some(
        view()
            .app_class(tw(
                "flex flex-col border-t border-border/50 px-3 py-3 sm:px-4",
            ))
            .child(opening)
            .child(region(
                move || open.get(),
                move |visible| {
                    visible.then(|| {
                        let id = signal(String::new());
                        let name = signal(String::new());
                        let driver = signal(first_driver.to_owned());
                        let mut props = SelectProps::new("Provider");
                        props.items = drivers
                            .iter()
                            .map(|(id, label)| SelectItem::new(*id, *label))
                            .collect::<Vec<_>>()
                            .into();
                        props.value =
                            Prop::bind(move || SelectValue::Controlled(Some(driver.get().into())));
                        props.size = SelectSize::Sm;
                        let error = computed(move || {
                            let id = id.get();
                            let key = ProviderInstanceId(id.trim().to_owned());
                            let used = PROVIDER_DISPLAY_NAMES
                                .iter()
                                .any(|(driver, _)| *driver == key.0)
                                || config.get().is_some_and(|config| {
                                    config.settings.provider_instances.contains_key(&key)
                                        || config
                                            .providers
                                            .0
                                            .iter()
                                            .any(|provider| provider.instance_id == key)
                                });
                            t3_client::services::providers::provider_instance_id_error(&key.0, used)
                                .map(|message| (message, id))
                        });
                        // The new instance goes to the session the form was opened on.
                        let session = Draft::new(page.clone(), env.clone());
                        session.start();
                        let page = page.clone();
                        let save = move || {
                            if error.get_untracked().is_some() {
                                return;
                            }
                            let id = ProviderInstanceId(id.get_untracked().trim().to_owned());
                            let name = name.get_untracked().trim().to_owned();
                            let instance = ProviderInstanceConfig {
                                driver: ProviderDriverKind(driver.get_untracked()),
                                display_name: (!name.is_empty()).then_some(Some(name)),
                                accent_color: None,
                                config: None,
                                environment: None,
                                enabled: Some(true),
                            };
                            let Some(bound) = session.take() else {
                                return;
                            };
                            open.set(false);
                            let future = (bound.command)(Command::Instance(
                                ProviderInstanceMutation::Create {
                                    instance_id: id.clone(),
                                    instance,
                                },
                            ));
                            let selected = page.selected;
                            page.context.spawn(async move {
                                match future.await {
                                    Ok(()) => {
                                        let _ = selected.try_set(Some(id));
                                    }
                                    Err(reason) => {
                                        show_error("Could not add provider instance", reason)
                                    }
                                }
                            });
                        };
                        view()
                            .app_class(tw("flex flex-col gap-2"))
                            .child(text(t("Add provider")).role(AccessibilityRole::Header))
                            .child(select(props, move |next| {
                                if let Some(next) = next {
                                    driver.set(next.to_string());
                                }
                            }))
                            .child(text_field(
                                id,
                                String::new(),
                                t("Instance ID"),
                                InputSize::Default,
                                save.clone(),
                            ))
                            .child(text_field(
                                name,
                                String::new(),
                                t("Display name"),
                                InputSize::Default,
                                save.clone(),
                            ))
                            .child(region(
                                move || error.get(),
                                move |error| {
                                    error.filter(|(_, id)| !id.is_empty()).map(|(message, id)| {
                                        text(tr(message, &[("id", MsgValue::Text(id))]))
                                            .app_class(tw("text-xs text-destructive"))
                                    })
                                },
                            ))
                            .child(button(
                                ButtonContent::Label(t("Add provider")),
                                ButtonVariant::Default,
                                ButtonSize::Xs,
                                move || error.get().is_some(),
                                save,
                            ))
                            .child(action("Cancel", ButtonVariant::Outline, false, move || {
                                open.set(false)
                            }))
                            .child(chatgpt.map(|adding| {
                                region(
                                    move || driver.get() == "codex",
                                    move |codex| {
                                        codex.then(|| {
                                            action(
                                                "Continue with ChatGPT",
                                                ButtonVariant::Default,
                                                false,
                                                move || {
                                                    open.set(false);
                                                    adding.set(true);
                                                },
                                            )
                                        })
                                    },
                                )
                            }))
                    })
                },
            ))
            .into_element(),
    )
}
