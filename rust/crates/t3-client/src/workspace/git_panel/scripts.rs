use super::*;
use crate::{
    platform::{StorageArea, StorageKey, StorageWrite},
    rpc::{RpcCallError, RpcEndpoint},
    workspace::{ProjectKey, project_ops::scripts as policy},
};
use futures::{future::LocalBoxFuture, stream};
use serde_json::json;
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    project::{ProjectReadFileInput, ProjectReadFileResult, ProjectScript, ProjectScriptIcon},
    rpc::*,
    server::ServerConfig,
    settings::ServerSettings,
    t3_project_file::{T3ProjectFile, T3ProjectFileScript},
    terminal::{TerminalOpenInput, TerminalWriteInput},
};

#[derive(Clone, Debug)]
pub struct NewProjectScriptInput {
    pub script: policy::ProjectScriptInput,
    pub keybinding: Option<Option<String>>,
}
#[derive(Clone, Debug)]
pub struct FailedImport {
    pub input: NewProjectScriptInput,
    pub error: String,
}
type SavedScriptSettings = (Rc<ServerConfig>, Rc<ServerSettings>);

#[derive(Default)]
pub(crate) struct ScriptsState {
    saved: RefCell<BTreeMap<EnvironmentId, SavedScriptSettings>>,
    failed_imports: RefCell<BTreeMap<ThreadKey, FailedImport>>,
    changed: PanelChanges,
    scheduler: super::super::vcs::VcsCommandScheduler,
}
#[derive(Clone, Debug)]
pub struct ProjectScriptsSnapshot {
    pub project: ProjectKey,
    pub scripts: Vec<ProjectScript>,
    pub file_scripts: Vec<T3ProjectFileScript>,
    pub importable_scripts: Vec<T3ProjectFileScript>,
    pub primary_script_id: Option<String>,
    pub preferred_script_id: Option<String>,
    pub can_run: bool,
    pub can_edit: bool,
    pub can_edit_keybindings: bool,
    pub failed_import: Option<FailedImport>,
    pub file_error: Option<String>,
    pub keybindings: Rc<t3_contracts::keybindings::ResolvedKeybindingsConfig>,
}
#[derive(Clone)]
pub struct ProjectScripts<P: Platform + Clone + 'static> {
    service: GitPanel<P>,
    key: ThreadKey,
    file: Option<Rc<crate::composition::QueryLease<ProjectReadFileResult>>>,
}
fn preferred_key() -> StorageKey {
    StorageKey::new("preferences", None, "t3code:last-invoked-script-by-project")
}

pub fn resolve_project_scripts(
    settings: &ServerSettings,
    project: &t3_contracts::orchestration_project::OrchestrationProjectShell,
) -> Vec<ProjectScript> {
    if let Some(scripts) = settings
        .project_settings_overrides
        .get(&project.id)
        .and_then(|s| s.default_project_scripts.as_ref())
    {
        return scripts.clone();
    }
    if settings.project_settings_folded {
        return settings.default_project_scripts.clone();
    }
    match settings.project_script_overrides.get(&project.id) {
        Some(Some(scripts)) => scripts.clone(),
        Some(None) => settings.default_project_scripts.clone(),
        None => {
            if project.scripts.is_empty() {
                settings.default_project_scripts.clone()
            } else {
                project.scripts.clone()
            }
        }
    }
}
pub fn importable_scripts(
    file: &[T3ProjectFileScript],
    scripts: &[ProjectScript],
) -> Vec<T3ProjectFileScript> {
    file.iter()
        .filter(|f| {
            !scripts.iter().any(|s| {
                s.command == f.command || s.name.0.to_lowercase() == f.name.0.to_lowercase()
            })
        })
        .cloned()
        .collect()
}
pub fn import_input(
    file: T3ProjectFileScript,
    can_edit_keybindings: bool,
) -> NewProjectScriptInput {
    let has_preview = file.preview_url.is_some();
    let setup = file.run_on_worktree_create == Some(true);
    NewProjectScriptInput {
        script: policy::ProjectScriptInput {
            name: file.name,
            command: file.command,
            icon: file.icon.unwrap_or(ProjectScriptIcon::Play),
            run_on_worktree_create: setup,
            wait_for_setup: setup && file.r#async == Some(false),
            run_on_settle: file.run_on_settle.unwrap_or(false),
            stop_on_settle: file.stop_on_settle.unwrap_or(false),
            preview_url: file.preview_url,
            auto_open_preview: has_preview && file.auto_open_preview.unwrap_or(false),
        },
        keybinding: can_edit_keybindings.then_some(None),
    }
}
pub fn parse_project_file(contents: &str) -> Option<T3ProjectFile> {
    let mut clean = String::new();
    let mut chars = contents.chars().peekable();
    let (mut quoted, mut escaped) = (false, false);
    while let Some(c) = chars.next() {
        if quoted {
            clean.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
            continue;
        }
        if c == '"' {
            quoted = true;
            clean.push(c);
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            chars.next();
            while chars.peek().is_some_and(|c| !matches!(c, '\r' | '\n')) {
                chars.next();
            }
            clean.push(' ');
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    closed = true;
                    break;
                }
            }
            if !closed {
                return None;
            }
            clean.push(' ');
            continue;
        }
        clean.push(c);
    }
    let mut output = String::new();
    let chars = clean.chars().collect::<Vec<_>>();
    let (mut quoted, mut escaped) = (false, false);
    for (i, c) in chars.iter().copied().enumerate() {
        if !quoted
            && c == ','
            && chars[i + 1..]
                .iter()
                .find(|c| !c.is_whitespace())
                .is_some_and(|c| matches!(c, '}' | ']'))
        {
            continue;
        }
        output.push(c);
        if quoted {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
        } else if c == '"' {
            quoted = true;
        }
    }
    serde_json::from_str(&output).ok()
}
pub fn reusable_script_terminal(
    drawer: &[String],
    active: &str,
    panel: &std::collections::BTreeSet<String>,
    running: &[String],
) -> Option<String> {
    let idle = |id: &String| !panel.contains(id) && !running.contains(id);
    drawer
        .iter()
        .filter(|id| idle(id))
        .find(|id| id.as_str() == active)
        .or_else(|| drawer.iter().find(|id| idle(id)))
        .cloned()
}
/// `keybindingValueForCommand` for a script's run command: its last rule's shortcut.
pub fn script_keybinding_value(
    keybindings: &t3_contracts::keybindings::ResolvedKeybindingsConfig,
    script_id: &str,
) -> Option<String> {
    let command = format!("script.{script_id}.run");
    keybindings
        .0
        .iter()
        .rev()
        .find(|b| b.command.0 == command)
        .map(binding_key)
}
fn binding_key(binding: &t3_contracts::keybindings::ResolvedKeybindingRule) -> String {
    let s = &binding.shortcut;
    let mut parts = Vec::new();
    for (enabled, label) in [
        (s.mod_key, "mod"),
        (s.ctrl_key, "ctrl"),
        (s.meta_key, "meta"),
        (s.alt_key, "alt"),
        (s.shift_key, "shift"),
    ] {
        if enabled {
            parts.push(label.to_owned());
        }
    }
    parts.push(
        match s.key.as_str() {
            " " => "space",
            "escape" => "esc",
            key => key,
        }
        .into(),
    );
    parts.join("+")
}

impl<P: Platform + Clone + 'static> GitPanel<P> {
    pub fn project_scripts(&self, key: &ThreadKey) -> ProjectScripts<P> {
        let file = self.workspace_context(key, None).map(|c| {
            Rc::new(self.runtime.query::<WsProjectsReadFileRpc>(
                &key.environment,
                ProjectReadFileInput {
                    cwd: c.project.workspace_root.clone(),
                    relative_path: "t3.json".into(),
                    allow_missing: Some(Some(true)),
                },
                ResourcePolicy::default(),
            ))
        });
        ProjectScripts {
            service: self.clone(),
            key: key.clone(),
            file,
        }
    }
}
impl<P: Platform + Clone + 'static> ProjectScripts<P> {
    fn settings(&self, config: &Rc<ServerConfig>) -> Rc<ServerSettings> {
        self.service
            .state
            .scripts
            .saved
            .borrow()
            .get(&self.key.environment)
            .filter(|(base, _)| Rc::ptr_eq(base, config))
            .map(|(_, s)| s.clone())
            .unwrap_or_else(|| Rc::new(config.settings.clone()))
    }
    pub fn snapshot(&self) -> LocalBoxFuture<'static, Result<ProjectScriptsSnapshot, ClientError>> {
        let scripts = self.clone();
        async move {
            let context = scripts
                .service
                .workspace_context(&scripts.key, None)
                .ok_or(ClientError::Cancelled)?;
            let config = super::details::environment_config(
                scripts.service.runtime.store(),
                &scripts.key.environment,
            )
            .ok_or(ClientError::Disconnected)?;
            let settings = scripts.settings(&config);
            let saved = resolve_project_scripts(&settings, &context.project);
            let preferred = scripts
                .service
                .platform
                .get(StorageArea::Ordinary, preferred_key())
                .await?
                .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok())
                .and_then(|p| p.get(&context.project.id.0).cloned());
            let primary = preferred
                .as_ref()
                .and_then(|id| saved.iter().find(|s| s.id.0 == *id))
                .or_else(|| policy::primary_project_script(&saved))
                .map(|s| s.id.0.clone());
            let file = scripts.file.as_ref().map(|q| q.resource().snapshot());
            let file_scripts = file
                .as_ref()
                .and_then(|f| f.value.as_ref())
                .filter(|f| !f.truncated)
                .and_then(|f| parse_project_file(&f.contents))
                .and_then(|f| f.scripts)
                .unwrap_or_default();
            let importable_scripts = importable_scripts(&file_scripts, &saved);
            let endpoint = scripts.service.session(&scripts.key.environment).ok();
            let update = serde_json::from_value(json!({"patch":{}}))?;
            let can_edit = endpoint
                .as_ref()
                .is_some_and(|e| e.available::<WsServerUpdateSettingsRpc>(&update));
            let input = TerminalWriteInput {
                thread_id: TrimmedNonEmptyString(scripts.key.thread.0.clone()),
                terminal_id: TrimmedNonEmptyString("availability".into()),
                data: String::new(),
            };
            let can_run = endpoint
                .as_ref()
                .is_some_and(|e| e.available::<WsTerminalWriteRpc>(&input));
            let open = serde_json::from_value(json!({
                "threadId":scripts.key.thread,"terminalId":"availability",
                "cwd":context.worktree_path.as_deref().unwrap_or(&context.project.workspace_root.0),
                "stopOnSettle":false
            }))?;
            let can_run = can_run
                && endpoint
                    .as_ref()
                    .is_some_and(|e| e.available::<WsTerminalOpenRpc>(&open));
            let keybinding =
                serde_json::from_value(json!({"key":"mod+r","command":"script.availability.run"}))?;
            let can_edit_keybindings = endpoint
                .as_ref()
                .is_some_and(|e| e.available::<WsServerUpsertKeybindingRpc>(&keybinding));
            Ok(ProjectScriptsSnapshot {
                project: ProjectKey {
                    environment: scripts.key.environment.clone(),
                    project: context.project.id.clone(),
                },
                scripts: saved,
                file_scripts,
                importable_scripts,
                primary_script_id: primary,
                preferred_script_id: preferred,
                can_run,
                can_edit,
                can_edit_keybindings,
                failed_import: scripts
                    .service
                    .state
                    .scripts
                    .failed_imports
                    .borrow()
                    .get(&scripts.key)
                    .cloned(),
                file_error: file.and_then(|f| f.error),
                keybindings: Rc::new(config.keybindings.clone()),
            })
        }
        .boxed_local()
    }
    pub fn changes(&self) -> LocalBoxStream<'static, Result<ProjectScriptsSnapshot, ClientError>> {
        let scripts = self.clone();
        let mut changes = stream::select(
            scripts.service.changes(),
            scripts.service.state.scripts.changed.subscribe(),
        )
        .boxed_local();
        if let Some(file) = &scripts.file {
            changes = stream::select(
                changes,
                file.resource()
                    .observe(scripts.service.platform.monotonic_ms())
                    .map(|_| ())
                    .boxed_local(),
            )
            .boxed_local();
        }
        stream::unfold(
            (true, scripts, changes),
            |(first, scripts, mut changes)| async move {
                if !first {
                    changes.next().await?;
                }
                let value = scripts.snapshot().await;
                Some((value, (false, scripts, changes)))
            },
        )
        .boxed_local()
    }
    async fn persist(
        &self,
        before: Vec<ProjectScript>,
        after: Vec<ProjectScript>,
        script_id: &str,
        keybinding: Option<Option<String>>,
    ) -> Result<(), ClientError> {
        let config =
            super::details::environment_config(self.service.runtime.store(), &self.key.environment)
                .ok_or(ClientError::Disconnected)?;
        let settings = self.settings(&config);
        let c = self
            .service
            .workspace_context(&self.key, None)
            .ok_or(ClientError::Cancelled)?;
        let command = format!("script.{script_id}.run");
        let previous = config
            .keybindings
            .0
            .iter()
            .rev()
            .find(|b| b.command.0 == command)
            .map(binding_key);
        let deleting = !after.iter().any(|s| s.id.0 == script_id);
        let endpoint = self.service.session(&self.key.environment)?;
        let normalized = keybinding
            .as_ref()
            .and_then(|v| v.as_ref())
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let changed = keybinding.is_some() && normalized != previous;
        let probe = serde_json::from_value(json!({"key":"mod+r","command":command}))?;
        let can_keys = endpoint.available::<WsServerUpsertKeybindingRpc>(&probe);
        let changed = changed && (!deleting || can_keys);
        if changed && !can_keys {
            return Err(ClientError::PermissionDenied {
                method: "server.upsertKeybinding".into(),
            });
        }
        if changed
            && normalized
                .as_ref()
                .is_some_and(|k| crate::view_logic::shell::keybindings::parse_shortcut(k).is_none())
        {
            return Err(ClientError::InvalidPayload("Invalid keybinding.".into()));
        }
        let patch = if config.environment.capabilities.project_settings_overrides == Some(true) {
            let mut entry = settings
                .project_settings_overrides
                .get(&c.project.id)
                .map(serde_json::to_value)
                .transpose()?
                .unwrap_or(json!({}));
            entry["defaultProjectScripts"] = serde_json::to_value(&after)?;
            json!({"projectSettingsOverrides":{c.project.id.0.clone():entry}})
        } else {
            json!({"projectScriptOverrides":{c.project.id.0.clone():after}})
        };
        let input = serde_json::from_value(json!({"patch":patch}))?;
        let saved = endpoint
            .command::<WsServerUpdateSettingsRpc>(input)
            .await
            .map_err(RpcCallError::into_client_error)?;
        self.service.state.scripts.saved.borrow_mut().insert(
            self.key.environment.clone(),
            (config.clone(), Rc::new(saved)),
        );
        self.service.state.scripts.changed.notify();
        if !changed {
            return Ok(());
        }
        if !endpoint.available::<WsServerUpsertKeybindingRpc>(&probe) {
            return Err(ClientError::Rejected{message:if deleting{"The script was deleted, but its keyboard shortcut could not be removed because permission changed."}else{"The script was saved, but this connection can no longer change keyboard shortcuts."}.into(),detail:None});
        }
        if normalized.is_none() && !before.iter().any(|s| s.id.0 == script_id) {
            return Ok(());
        }
        let retained = deleting
            && (settings
                .default_project_scripts
                .iter()
                .any(|s| s.id.0 == script_id)
                || settings
                    .project_settings_overrides
                    .iter()
                    .any(|(id, entry)| {
                        id != &c.project.id
                            && entry
                                .default_project_scripts
                                .as_ref()
                                .is_some_and(|scripts| scripts.iter().any(|s| s.id.0 == script_id))
                    })
                || self
                    .service
                    .runtime
                    .store()
                    .shared_shell(&self.key.environment)
                    .is_some_and(|shell| {
                        shell
                            .projects
                            .iter()
                            .filter(|p| p.id != c.project.id)
                            .any(|p| {
                                resolve_project_scripts(&settings, p)
                                    .iter()
                                    .any(|s| s.id.0 == script_id)
                            })
                    }));
        if normalized.is_none() && retained {
            return Ok(());
        }
        let prior = config
            .keybindings
            .0
            .iter()
            .filter(|b| b.command.0 == command && b.when_ast.as_ref().is_none_or(Option::is_none))
            .map(binding_key)
            .collect::<Vec<_>>();
        let remove = if normalized.is_some() {
            prior.len().saturating_sub(1)
        } else {
            prior.len()
        };
        for key in prior.iter().take(remove) {
            endpoint
                .command::<WsServerRemoveKeybindingRpc>(serde_json::from_value(
                    json!({"key":key,"command":command}),
                )?)
                .await
                .map_err(RpcCallError::into_client_error)?;
        }
        if let Some(key) = normalized {
            let mut input = json!({"key":key,"command":command});
            if let Some(previous) = prior.last().filter(|p| **p != key) {
                input["replace"] = json!({"key":previous,"command":command});
            }
            endpoint
                .command::<WsServerUpsertKeybindingRpc>(serde_json::from_value(input)?)
                .await
                .map_err(RpcCallError::into_client_error)?;
        }
        Ok(())
    }
    pub fn add(
        &self,
        input: NewProjectScriptInput,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let scripts = self.clone();
        async move {
            let _lease = scripts
                .service
                .state
                .scripts
                .scheduler
                .acquire(CheckoutKey {
                    environment: scripts.key.environment.clone(),
                    cwd: "settings".into(),
                })
                .await;
            let before = scripts.snapshot().await?.scripts;
            let id = policy::next_project_script_id(
                &input.script.name.0,
                before.iter().map(|s| s.id.0.as_str()),
                scripts.service.platform.now_epoch_ms(),
            );
            let mut after = before
                .iter()
                .map(|s| policy::release_claimed_roles(s, &input.script))
                .collect::<Vec<_>>();
            after.push(policy::build_project_script(
                TrimmedNonEmptyString(id.clone()),
                input.script,
            ));
            scripts.persist(before, after, &id, input.keybinding).await
        }
        .boxed_local()
    }
    pub fn update(
        &self,
        id: String,
        input: NewProjectScriptInput,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let scripts = self.clone();
        async move {
            let _lease = scripts
                .service
                .state
                .scripts
                .scheduler
                .acquire(CheckoutKey {
                    environment: scripts.key.environment.clone(),
                    cwd: "settings".into(),
                })
                .await;
            let before = scripts.snapshot().await?.scripts;
            if !before.iter().any(|s| s.id.0 == id) {
                return Err(ClientError::Rejected {
                    message: "Script not found.".into(),
                    detail: None,
                });
            }
            let replacement = policy::build_project_script(
                TrimmedNonEmptyString(id.clone()),
                input.script.clone(),
            );
            let after = before
                .iter()
                .map(|s| {
                    if s.id.0 == id {
                        replacement.clone()
                    } else {
                        policy::release_claimed_roles(s, &input.script)
                    }
                })
                .collect();
            scripts.persist(before, after, &id, input.keybinding).await
        }
        .boxed_local()
    }
    pub fn delete(&self, id: String) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let scripts = self.clone();
        async move {
            let _lease = scripts
                .service
                .state
                .scripts
                .scheduler
                .acquire(CheckoutKey {
                    environment: scripts.key.environment.clone(),
                    cwd: "settings".into(),
                })
                .await;
            let before = scripts.snapshot().await?.scripts;
            let after = before.iter().filter(|s| s.id.0 != id).cloned().collect();
            scripts.persist(before, after, &id, Some(None)).await
        }
        .boxed_local()
    }
    pub fn import(
        &self,
        file: T3ProjectFileScript,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let scripts = self.clone();
        async move {
            let snapshot = scripts.snapshot().await?;
            let input = import_input(file, snapshot.can_edit_keybindings);
            let result = scripts.add(input.clone()).await;
            match &result {
                Ok(()) => {
                    scripts
                        .service
                        .state
                        .scripts
                        .failed_imports
                        .borrow_mut()
                        .remove(&scripts.key);
                }
                Err(ClientError::Cancelled) => (),
                Err(error) => {
                    scripts
                        .service
                        .state
                        .scripts
                        .failed_imports
                        .borrow_mut()
                        .insert(
                            scripts.key.clone(),
                            FailedImport {
                                input,
                                error: error.to_string(),
                            },
                        );
                }
            }
            scripts.service.state.scripts.changed.notify();
            result
        }
        .boxed_local()
    }
    pub fn run(&self, id: String) -> LocalBoxFuture<'static, Result<String, ClientError>> {
        let scripts = self.clone();
        async move {
            let snapshot = scripts.snapshot().await?;
            let script = snapshot
                .scripts
                .iter()
                .find(|s| s.id.0 == id)
                .ok_or(ClientError::Cancelled)?;
            if !snapshot.can_run {
                return Err(ClientError::PermissionDenied {
                    method: "terminal.open".into(),
                });
            }
            let c = scripts
                .service
                .workspace_context(&scripts.key, None)
                .ok_or(ClientError::Cancelled)?;
            let endpoint = scripts.service.session(&scripts.key.environment)?;
            let mut preferred = scripts
                .service
                .platform
                .get(StorageArea::Ordinary, preferred_key())
                .await?
                .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok())
                .unwrap_or_default();
            preferred.insert(c.project.id.0.clone(), id);
            scripts
                .service
                .platform
                .write(
                    StorageArea::Ordinary,
                    vec![StorageWrite {
                        key: preferred_key(),
                        value: Some(serde_json::to_vec(&preferred)?),
                    }],
                )
                .await?;
            let terminal_id = format!(
                "script-{}",
                crate::operations::allocate_command_id(&scripts.service.platform, None)?.0
            );
            let cwd = c
                .worktree_path
                .clone()
                .unwrap_or_else(|| c.project.workspace_root.0.clone());
            let mut env = BTreeMap::from([(
                "T3CODE_PROJECT_ROOT".into(),
                c.project.workspace_root.0.clone(),
            )]);
            if let Some(path) = &c.worktree_path {
                env.insert("T3CODE_WORKTREE_PATH".into(), path.clone());
            }
            let launch = crate::services::terminal_sessions::LaunchLocation {
                cwd,
                worktree_path: c.worktree_path,
            };
            let terminals = scripts.service.runtime.terminals();
            let pending = terminals.stage_script_launch(&scripts.key, launch.clone());
            endpoint
                .command::<WsTerminalOpenRpc>(TerminalOpenInput {
                    thread_id: TrimmedNonEmptyString(scripts.key.thread.0.clone()),
                    terminal_id: TrimmedNonEmptyString(terminal_id.clone()),
                    cwd: TrimmedNonEmptyString(launch.cwd),
                    worktree_path: Some(launch.worktree_path.map(TrimmedNonEmptyString)),
                    cols: Some(Some(120)),
                    rows: Some(Some(30)),
                    env: Some(Some(env)),
                    provider_instance_id: None,
                    stop_on_settle: script.stop_on_settle,
                })
                .await
                .map_err(RpcCallError::into_client_error)?;
            pending.accept();
            // The attach stream can open a missing session. Mount the tab once the shell exists.
            terminals.place(
                &scripts.key,
                &terminal_id,
                crate::services::terminal_sessions::Placement::New,
            );
            endpoint
                .command::<WsTerminalWriteRpc>(TerminalWriteInput {
                    thread_id: TrimmedNonEmptyString(scripts.key.thread.0.clone()),
                    terminal_id: TrimmedNonEmptyString(terminal_id.clone()),
                    data: format!(" {}\r", script.command.0),
                })
                .await
                .map_err(RpcCallError::into_client_error)?;
            scripts.service.state.scripts.changed.notify();
            Ok(terminal_id)
        }
        .boxed_local()
    }
}

#[cfg(test)]
mod terminal_drawer_tests {
    use super::*;
    use crate::{
        ClientStore,
        composition::{ClientRuntime, Spawner},
        services::terminal_sessions::{Placement, TerminalSessions},
        testing::environment::{EnvironmentPlatform, FakeEnvironment, shell},
        types::ThreadId,
    };
    use futures::{
        channel::oneshot,
        executor::LocalPool,
        future::{AbortHandle, Abortable},
        task::LocalSpawnExt,
    };
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    #[test]
    fn project_script_places_terminal_in_drawer_and_supplies_its_launch_location() {
        script_launch_after_pending_open(DuringOpen::Stay);
    }

    #[test]
    fn project_script_cannot_restore_an_override_cleared_during_open() {
        script_launch_after_pending_open(DuringOpen::Switch);
    }

    #[test]
    fn project_script_keeps_the_drawer_unchanged_when_open_is_rejected() {
        script_launch_after_pending_open(DuringOpen::Reject);
    }

    #[test]
    fn project_script_keeps_the_drawer_unchanged_when_open_is_cancelled() {
        script_launch_after_pending_open(DuringOpen::Cancel);
    }

    #[test]
    fn project_script_open_pending_does_not_attach_a_second_shell() {
        script_launch_after_pending_open(DuringOpen::ConcurrentOpen);
    }

    #[derive(Clone, Copy)]
    enum DuringOpen {
        Stay,
        Switch,
        Reject,
        Cancel,
        ConcurrentOpen,
    }

    fn script_launch_after_pending_open(change: DuringOpen) {
        let mut pool = LocalPool::new();
        let tasks = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| tasks.spawn_local(future).expect("local tasks"));
        let server = FakeEnvironment::new("env", spawn.clone());
        let mut workspace = shell(&[("thread", "Terminal thread"), ("other", "Other thread")]);
        workspace["threads"][0]["worktreePath"] = json!("/workspace/script-worktree");
        server.set_shell(workspace);
        server.set_permissions(&["orchestration:read", "terminal:read", "terminal:operate"]);
        server.edit_config(|config| {
            config["settings"]["defaultProjectScripts"] = json!([{
                "id":"run-project","name":"Run","command":"printf fake","icon":"play",
                "runOnWorktreeCreate":false
            }]);
            config["settings"]["projectSettingsFolded"] = json!(true);
        });
        let store = ClientStore::default();
        let client = ClientRuntime::new(
            server.platform(),
            store.clone(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(client.pair(server.pairing()))
            .expect("fake pair");
        pool.run_until_stalled();
        let key = ThreadKey {
            environment: EnvironmentId("env".into()),
            thread: ThreadId("thread".into()),
        };
        let scripts = client.git_panel().project_scripts(&key);
        let terminals = client.terminals();
        let drawer = terminals.drawer(&key, None);
        terminals.set_open(&key, true);
        let snapshot_preference = server.defer_read(preferred_key());
        let release_open = server.defer_reply("terminal.open");
        let (abort, pending) = AbortHandle::new_pair();
        let (completed, completion) = oneshot::channel();
        pool.spawner()
            .spawn_local(async move {
                completed
                    .send(Abortable::new(scripts.run("run-project".into()), pending).await)
                    .expect("script receiver");
            })
            .expect("script task");
        pool.run_until_stalled();
        let preference = server.defer_read(preferred_key());
        snapshot_preference
            .send(None)
            .expect("resolve the script snapshot");
        pool.run_until_stalled();
        assert!(server.calls("terminal.open").is_empty());
        let generation = store.snapshot().environments[&key.environment].session;
        store.update_shell(&key.environment, generation, |state| {
            Rc::make_mut(state.snapshot.as_mut().expect("live shell")).threads[0].worktree_path =
                Some(TrimmedNonEmptyString("/workspace/changed-worktree".into()));
            true
        });
        preference.send(None).expect("resume the script launch");
        pool.run_until_stalled();
        let opens = server.calls("terminal.open");
        assert_eq!(opens[0]["cwd"], "/workspace/script-worktree");
        let id = opens[0]["terminalId"].as_str().expect("script terminal id");

        match change {
            DuringOpen::Stay | DuringOpen::Switch => {
                assert_eq!(
                    drawer.view().cwd.as_deref(),
                    Some("/workspace/script-worktree"),
                    "the override is available while the script opens"
                );
                assert_eq!(terminals.ui_state(&key).terminal_ids, ["term-1"]);
                if matches!(change, DuringOpen::Switch) {
                    terminals.clear_script_launch(&key);
                }
            }
            DuringOpen::Reject => {
                release_open
                    .send(Err(json!({"message":"fixture refused the open"})))
                    .expect("reject fake open");
                assert!(
                    pool.run_until(completion)
                        .expect("script task")
                        .expect("not aborted")
                        .is_err()
                );
                assert_eq!(terminals.ui_state(&key).terminal_ids, ["term-1"]);
                assert_eq!(terminals.ui_state(&key).active_terminal_id, "term-1");
                assert!(server.calls("terminal.write").is_empty());
                return;
            }
            DuringOpen::Cancel => {
                abort.abort();
                assert!(pool.run_until(completion).expect("script task").is_err());
                assert_eq!(terminals.ui_state(&key).terminal_ids, ["term-1"]);
                assert_eq!(
                    drawer.view().cwd.as_deref(),
                    Some("/workspace/changed-worktree")
                );
                assert!(server.calls("terminal.write").is_empty());
                return;
            }
            DuringOpen::ConcurrentOpen => {
                let (second, opened) = terminals
                    .launch_drawer_terminal(&key, Placement::New, None)
                    .expect("launch a drawer terminal while the script opens");
                pool.run_until(opened).expect("second terminal opened");
                let view = drawer.view();
                let leases: Vec<_> = view
                    .terminal_ids
                    .iter()
                    .map(|terminal| {
                        let launch = view.launch(terminal).expect("terminal launch");
                        terminals.session(
                            &key.environment,
                            TerminalSessions::<EnvironmentPlatform>::attach_input(
                                &key, terminal, &launch,
                            ),
                        )
                    })
                    .collect();
                pool.run_until_stalled();
                let attached = server.calls("terminal.attach");
                assert!(attached.iter().any(|call| call["terminalId"] == second));
                assert!(
                    attached.iter().all(|call| call["terminalId"] != id),
                    "{attached:?}"
                );
                drop(leases);
                abort.abort();
                assert!(pool.run_until(completion).expect("script task").is_err());
                return;
            }
        }
        release_open
            .send(Ok(json!({
                "threadId":"thread","terminalId":opens[0]["terminalId"],
                "cwd":"/workspace/script-worktree","worktreePath":"/workspace/script-worktree",
                "status":"running","pid":1,"history":"","exitCode":null,"exitSignal":null,
                "label":"","updatedAt":"2026-06-20T00:00:00.000Z"
            })))
            .expect("complete fake open");
        let script_id = pool
            .run_until(completion)
            .expect("script task")
            .expect("not aborted")
            .expect("fake script");
        let terminals = client.terminals();
        let ui = terminals.ui_state(&key);
        assert!(ui.terminal_open);
        assert_eq!(ui.terminal_ids, ["term-1", script_id.as_str()]);
        assert_eq!(
            terminals
                .default_launch_location(&key)
                .expect("new thread location")
                .cwd,
            "/workspace/changed-worktree"
        );
        let (_, opened) = terminals
            .launch_drawer_terminal(&key, Placement::Split, None)
            .expect("split drawer");
        pool.run_until(opened).expect("fake terminal opens");
        let calls = server.calls("terminal.open");
        let expected = if matches!(change, DuringOpen::Stay) {
            "/workspace/script-worktree"
        } else {
            "/workspace/changed-worktree"
        };
        assert_eq!(calls[1]["cwd"], expected);
        assert_eq!(calls[1]["worktreePath"], expected);
        assert_eq!(calls[1]["env"]["T3CODE_WORKTREE_PATH"], expected);

        let other = ThreadKey {
            thread: ThreadId("other".into()),
            ..key.clone()
        };
        let (_, opened) = terminals
            .launch_drawer_terminal(&other, Placement::New, None)
            .expect("other drawer");
        pool.run_until(opened).expect("other terminal opens");
        assert_eq!(
            server.calls("terminal.open")[2]["cwd"],
            "/workspace/project"
        );

        terminals.set_open(&key, false);
        let (_, opened) = terminals
            .launch_drawer_terminal(&key, Placement::New, None)
            .expect("reopen drawer");
        pool.run_until(opened).expect("fake terminal opens");
        assert_eq!(
            server.calls("terminal.open")[3]["cwd"],
            "/workspace/changed-worktree"
        );
    }

    // Pending script launches: the open is held until the test releases it.

    type HeldOpen = oneshot::Sender<Result<serde_json::Value, serde_json::Value>>;

    struct PendingScript {
        pool: LocalPool,
        server: FakeEnvironment,
        store: ClientStore,
        client: ClientRuntime<EnvironmentPlatform>,
        key: ThreadKey,
    }

    fn pending_script_setup() -> PendingScript {
        let pool = LocalPool::new();
        let tasks = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| tasks.spawn_local(future).expect("local tasks"));
        let server = FakeEnvironment::new("env", spawn.clone());
        let mut workspace = shell(&[("thread", "Terminal thread"), ("other", "Other thread")]);
        workspace["threads"][0]["worktreePath"] = json!("/workspace/script-worktree");
        server.set_shell(workspace);
        server.set_permissions(&["orchestration:read", "terminal:read", "terminal:operate"]);
        server.edit_config(|config| {
            config["settings"]["defaultProjectScripts"] = json!([{
                "id":"run-project","name":"Run","command":"printf fake","icon":"play",
                "runOnWorktreeCreate":false
            }]);
            config["settings"]["projectSettingsFolded"] = json!(true);
        });
        let store = ClientStore::default();
        let client = ClientRuntime::new(
            server.platform(),
            store.clone(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let mut fx = PendingScript {
            pool,
            server,
            store,
            client,
            key: ThreadKey {
                environment: EnvironmentId("env".into()),
                thread: ThreadId("thread".into()),
            },
        };
        fx.pool
            .run_until(fx.client.pair(fx.server.pairing()))
            .expect("fake pair");
        fx.pool.run_until_stalled();
        fx
    }

    impl PendingScript {
        /// Starts the script with its open held; returns the release, the completion and the id.
        fn start_script(
            &mut self,
        ) -> (
            HeldOpen,
            oneshot::Receiver<Result<String, ClientError>>,
            String,
        ) {
            let scripts = self.client.git_panel().project_scripts(&self.key);
            let before = self.server.calls("terminal.open").len();
            let release = self.server.defer_reply("terminal.open");
            let snapshot_preference = self.server.defer_read(preferred_key());
            let (completed, completion) = oneshot::channel();
            self.pool
                .spawner()
                .spawn_local(async move {
                    let _ = completed.send(scripts.run("run-project".into()).await);
                })
                .expect("script task");
            self.pool.run_until_stalled();
            // The thread's checkout moves before the launch is
            // staged, so the script's location differs from the default and is an override.
            let preference = self.server.defer_read(preferred_key());
            snapshot_preference.send(None).expect("snapshot preference");
            self.pool.run_until_stalled();
            self.change_worktree();
            preference.send(None).expect("preference");
            self.pool.run_until_stalled();
            let opens = self.server.calls("terminal.open");
            assert_eq!(opens.len(), before + 1, "the script open is in flight");
            let id = opens[before]["terminalId"].as_str().expect("id").to_owned();
            (release, completion, id)
        }

        fn change_worktree(&self) {
            let generation = self.store.snapshot().environments[&self.key.environment].session;
            self.store
                .update_shell(&self.key.environment, generation, |state| {
                    Rc::make_mut(state.snapshot.as_mut().expect("live shell")).threads[0]
                        .worktree_path =
                        Some(TrimmedNonEmptyString("/workspace/changed-worktree".into()));
                    true
                });
        }

        fn ack(&self, id: &str) -> Result<serde_json::Value, serde_json::Value> {
            Ok(json!({
                "threadId":"thread","terminalId":id,
                "cwd":"/workspace/script-worktree","worktreePath":"/workspace/script-worktree",
                "status":"running","pid":1,"history":"","exitCode":null,"exitSignal":null,
                "label":"","updatedAt":"2026-06-20T00:00:00.000Z"
            }))
        }

        fn next_new_terminal_cwd(&mut self) -> String {
            let terminals = self.client.terminals();
            let (_, opened) = terminals
                .launch_drawer_terminal(&self.key, Placement::New, None)
                .expect("new drawer terminal");
            self.pool.run_until(opened).expect("fake terminal opens");
            let calls = self.server.calls("terminal.open");
            calls.last().expect("open")["cwd"]
                .as_str()
                .expect("cwd")
                .to_owned()
        }
    }

    /// The common case: the drawer is closed when the user runs a script. While the open is
    /// in flight the UI's drawer watcher reads the view (closed drawer). TS opens the drawer
    /// at click time and keeps the context, so after the ack new terminals start in the
    /// script's checkout.
    #[test]
    fn pending_script_closed_drawer_keeps_pending_override() {
        let mut fx = pending_script_setup();
        let terminals = fx.client.terminals();
        let drawer = terminals.drawer(&fx.key, None);
        let (release, completion, id) = fx.start_script();
        // The UI's watcher recomputes the view on every ui_changes notification.
        let _ = drawer.view();
        fx.pool.run_until_stalled();
        release.send(fx.ack(&id)).expect("ack");
        fx.pool
            .run_until(completion)
            .expect("script task")
            .expect("fake script");
        let ui = terminals.ui_state(&fx.key);
        assert!(ui.terminal_open);
        assert_eq!(ui.terminal_ids, [id.as_str()]);
        assert_eq!(
            drawer.view().cwd.as_deref(),
            Some("/workspace/script-worktree")
        );
        assert_eq!(fx.next_new_terminal_cwd(), "/workspace/script-worktree");
    }

    /// A rejected open leaves no override behind.
    #[test]
    fn pending_script_rejected_open_leaves_no_override() {
        let mut fx = pending_script_setup();
        let terminals = fx.client.terminals();
        let drawer = terminals.drawer(&fx.key, None);
        terminals.set_open(&fx.key, true);
        let (release, completion, _) = fx.start_script();
        assert_eq!(
            drawer.view().cwd.as_deref(),
            Some("/workspace/script-worktree")
        );
        release
            .send(Err(json!({"message":"fixture refused the open"})))
            .expect("reject");
        assert!(fx.pool.run_until(completion).expect("script task").is_err());
        assert_eq!(
            drawer.view().cwd.as_deref(),
            Some("/workspace/changed-worktree"),
            "a rejected script open left its override"
        );
        assert_eq!(fx.next_new_terminal_cwd(), "/workspace/changed-worktree");
    }

    /// An older pending launch that fails must not clear a newer launch's override.
    #[test]
    fn pending_script_failed_older_launch_keeps_newer_override() {
        let mut fx = pending_script_setup();
        let terminals = fx.client.terminals();
        let drawer = terminals.drawer(&fx.key, None);
        terminals.set_open(&fx.key, true);
        let (release, completion, _) = fx.start_script();
        terminals.place_script_terminal(
            &fx.key,
            "term-1",
            crate::services::terminal_sessions::LaunchLocation {
                cwd: "/workspace/newer".into(),
                worktree_path: Some("/workspace/newer".into()),
            },
        );
        release
            .send(Err(json!({"message":"fixture refused the open"})))
            .expect("reject");
        assert!(fx.pool.run_until(completion).expect("script task").is_err());
        assert_eq!(
            drawer.view().cwd.as_deref(),
            Some("/workspace/newer"),
            "the older launch's failure cleared the newer override"
        );
    }

    /// Double open while the first is pending: the script's terminal and a user-launched one
    /// each end with exactly one open and at most one attach, before and after placement.
    #[test]
    fn pending_script_double_open_one_attach_each() {
        let mut fx = pending_script_setup();
        let terminals = fx.client.terminals();
        let drawer = terminals.drawer(&fx.key, None);
        terminals.set_open(&fx.key, true);
        let (release, completion, id) = fx.start_script();
        let (second, opened) = terminals
            .launch_drawer_terminal(&fx.key, Placement::New, None)
            .expect("second launch");
        fx.pool.run_until(opened).expect("second opened");
        let lease_all = |fx: &mut PendingScript| {
            let view = drawer.view();
            let leases: Vec<_> = view
                .terminal_ids
                .iter()
                .map(|terminal| {
                    let launch = view.launch(terminal).expect("launch");
                    terminals.session(
                        &fx.key.environment,
                        TerminalSessions::<EnvironmentPlatform>::attach_input(
                            &fx.key, terminal, &launch,
                        ),
                    )
                })
                .collect();
            fx.pool.run_until_stalled();
            leases
        };
        let first = lease_all(&mut fx);
        release.send(fx.ack(&id)).expect("ack");
        fx.pool
            .run_until(completion)
            .expect("script task")
            .expect("fake script");
        let after = lease_all(&mut fx);
        let count = |method: &str, terminal: &str| {
            fx.server
                .calls(method)
                .iter()
                .filter(|call| call["terminalId"] == terminal)
                .count()
        };
        assert_eq!(count("terminal.open", &id), 1);
        assert_eq!(
            count("terminal.attach", &id),
            1,
            "script shell attached twice"
        );
        assert_eq!(count("terminal.open", &second), 1);
        assert!(count("terminal.attach", &second) <= 1);
        drop((first, after));
    }

    /// After the ack, closing the script's last tab closes the drawer (no `set_open`); TS
    /// then drops the context (`!terminalUiState.terminalOpen`), so the next drawer
    /// terminal starts at the thread's default location.
    #[test]
    fn pending_script_closing_last_tab_after_ack_drops_override() {
        let mut fx = pending_script_setup();
        let terminals = fx.client.terminals();
        let drawer = terminals.drawer(&fx.key, None);
        let (release, completion, id) = fx.start_script();
        release.send(fx.ack(&id)).expect("ack");
        fx.pool
            .run_until(completion)
            .expect("script task")
            .expect("fake script");
        assert_eq!(
            drawer.view().cwd.as_deref(),
            Some("/workspace/script-worktree")
        );
        terminals.close_tab(&fx.key, &id);
        let ui = terminals.ui_state(&fx.key);
        assert!(!ui.terminal_open, "closing the last tab closes the drawer");
        // The UI's watcher reads the view on the change.
        let _ = drawer.view();
        assert_eq!(fx.next_new_terminal_cwd(), "/workspace/changed-worktree");
    }
}
