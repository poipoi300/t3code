//! CommandPalette add-project flow and useNewProject composition.
use crate::{
    ClientError,
    composition::{ClientRuntime, project_clones::project_write_error},
    connection::Phase,
    navigation::new_thread::Destination,
    operations,
    platform::Platform,
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    services::{
        resources::{Resource, ResourcePolicy},
        sessions::SessionBoundAction,
    },
    types::{EnvironmentId, Generation, ProjectId, ThreadKey},
    workspace::{
        ProjectKey,
        project_ops::{ProjectCommands, paths, source_control::SourceControl},
        projects::EnvironmentProject,
    },
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};
use t3_contracts::{rpc::*, server::ServerConfig, source_control::SourceControlDiscoveryResult};

const PROVIDERS: &[(&str, &str, &str)] = &[
    ("github", "GitHub", "owner/repo"),
    ("cursor-origin", "Cursor Origin", "owner/repo"),
    ("gitlab", "GitLab", "group/project"),
    ("gitcafe", "GitCafe", "owner/repo"),
    ("forgejo", "Forgejo / Gitea", "owner/repo"),
    ("bitbucket", "Bitbucket", "workspace/repository"),
    ("azure-devops", "Azure DevOps", "project/repository"),
];

fn repository_placeholder(source: &str) -> Label {
    if source == "url" {
        return Label::key("Enter Git clone URL");
    }
    let (_, label, path) = PROVIDERS
        .iter()
        .copied()
        .find(|(kind, _, _)| *kind == source)
        .unwrap_or((source, source, "owner/repo"));
    Label::Key(format!("Enter {label} repository ({path})"))
}

fn source_control_rejection(result: RpcCallError) -> ClientError {
    if let RpcCallError::Rejected(errors) = &result
        && let Some((provider, operation, detail)) = errors.iter().find_map(|error| {
            (error["_tag"] == "SourceControlRepositoryError").then_some((
                error["provider"].as_str()?,
                error["operation"].as_str()?,
                error["detail"].as_str()?,
            ))
        })
    {
        return ClientError::Rejected {
            message: format!(
                "Source control repository operation {operation} failed for {provider}: {detail}"
            ),
            detail: None,
        };
    }
    project_write_error(result)
}

enum SubmitError {
    Action(ClientError),
    OpenExisting(ClientError),
}

impl SubmitError {
    fn into_client_error(self) -> ClientError {
        match self {
            Self::Action(error) | Self::OpenExisting(error) => error,
        }
    }
}

impl From<ClientError> for SubmitError {
    fn from(error: ClientError) -> Self {
        Self::Action(error)
    }
}

impl From<serde_json::Error> for SubmitError {
    fn from(error: serde_json::Error) -> Self {
        ClientError::from(error).into()
    }
}

#[derive(Debug)]
pub struct SubmitFailure {
    pub title: Option<&'static str>,
    pub error: ClientError,
}

impl SubmitFailure {
    fn for_step(step: Step, error: ClientError, environment_label: Option<&str>) -> Self {
        let (title, error) = match (step, error) {
            (
                _,
                error @ (ClientError::Cancelled
                | ClientError::SessionChanged
                | ClientError::DeliveryUnknown),
            ) => (None, error),
            (_, ClientError::Disconnected) => (
                Some("Environment unavailable"),
                ClientError::InvalidPayload(format!(
                    "{} is not connected.",
                    environment_label.unwrap_or("The selected environment")
                )),
            ),
            (Step::Repository, error @ ClientError::InvalidPayload(_)) => {
                (Some("Repository name incomplete"), error)
            }
            (Step::Repository, error) => (Some("Repository lookup failed"), error),
            (Step::LocalFolder, ClientError::PermissionDenied { .. }) => (
                Some("Cannot add project"),
                ClientError::InvalidPayload("This connection cannot add projects.".into()),
            ),
            (Step::CloneDestination, ClientError::PermissionDenied { .. }) => (
                Some("Clone unavailable"),
                ClientError::InvalidPayload(
                    "This connection needs permission to write source control and add projects."
                        .into(),
                ),
            ),
            (Step::LocalFolder, error) => (Some("Failed to add project"), error),
            (Step::CloneDestination, error) => (Some("Clone failed"), error),
            (_, error) => (None, error),
        };
        let error = match (step, error) {
            (Step::LocalFolder | Step::CloneDestination, ClientError::InvalidPayload(message)) => {
                ClientError::InvalidPayload(match message.as_str() {
                    "Relative paths require an active project in this environment." => {
                        "Relative paths require an active project.".into()
                    }
                    "Windows-style paths are only supported on Windows environments." => {
                        "Windows-style paths are only supported on Windows.".into()
                    }
                    _ => message,
                })
            }
            (_, error) => error,
        };
        Self { title, error }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Label {
    Key(String),
    Content(String),
}
impl Label {
    fn key(value: &str) -> Self {
        Self::Key(value.into())
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Step {
    #[default]
    Environments,
    Sources,
    LocalFolder,
    NewProject,
    Repository,
    CloneDestination,
}

impl Step {
    fn reports_unavailable_in_palette(self) -> bool {
        matches!(
            self,
            Self::LocalFolder | Self::Repository | Self::CloneDestination
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Environment,
    Folder,
    ParentFolder,
    NewRepository,
    Repository,
    Settings,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub title: Label,
    pub description: Option<Label>,
    pub glyph: Glyph,
    pub disabled: bool,
    pub setup_required: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub label: Label,
    pub items: Vec<Item>,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Summary {
    New {
        name: String,
        path: String,
        root: String,
        environment: Option<String>,
    },
    Repository {
        title: String,
        url: String,
    },
}
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub revision: u64,
    pub step: Step,
    pub query: String,
    pub placeholder: Label,
    pub groups: Vec<Group>,
    pub summary: Option<Summary>,
    pub can_submit: bool,
    /// Enter on the palette's Repository step reports a disconnected host even with no query.
    pub can_report_unavailable: bool,
    pub submit_label: Label,
    pub submit_accessibility: Label,
    pub can_go_back: bool,
    pub folder_picker_label: Option<Label>,
    pub can_pick_folder: bool,
    pub loading_folders: bool,
    pub error: Option<String>,
    pub empty_message: Option<Label>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub title: String,
    pub description: String,
    pub warning: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishTarget {
    pub kind: String,
    pub label: String,
    pub owner: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publishing {
    pub title: Label,
    pub selected: PublishTarget,
    pub targets: Vec<PublishTarget>,
    pub publishes: bool,
    pub can_change: bool,
    pub repository: String,
}
#[derive(Clone, Default)]
struct Draft {
    step: Step,
    environment: Option<EnvironmentId>,
    query: String,
    source: String,
    remote: Option<String>,
    repository: Option<String>,
    stack: Vec<(Step, String)>,
    publishes: bool,
    publish_kind: Option<String>,
}
struct State {
    draft: RefCell<Draft>,
    revision: Cell<u64>,
    busy: Cell<bool>,
    completed: Cell<Option<u64>>,
    flow: Cell<u64>,
    changed: Resource<()>,
    errors: RefCell<Option<String>>,
    notices: RefCell<Vec<Notice>>,
    discoveries: RefCell<BTreeMap<EnvironmentId, Option<Rc<SourceControlDiscoveryResult>>>>,
    active_project: RefCell<Option<ProjectKey>>,
    selected_session: RefCell<Option<SessionBoundAction<EnvironmentId>>>,
    watchers: Cell<usize>,
    preset: Cell<bool>,
    generations: RefCell<BTreeMap<EnvironmentId, Generation>>,
    browses: RefCell<
        BTreeMap<(EnvironmentId, String), Rc<t3_contracts::filesystem::FilesystemBrowseResult>>,
    >,
    browse_errors: RefCell<BTreeMap<(EnvironmentId, String), String>>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            draft: RefCell::default(),
            revision: Cell::new(0),
            busy: Cell::new(false),
            completed: Cell::new(None),
            flow: Cell::new(0),
            changed: Resource::new(ResourcePolicy::default(), Generation::default()),
            errors: RefCell::default(),
            notices: RefCell::default(),
            discoveries: RefCell::default(),
            active_project: RefCell::default(),
            selected_session: RefCell::default(),
            watchers: Cell::new(0),
            preset: Cell::new(false),
            generations: RefCell::default(),
            browses: RefCell::default(),
            browse_errors: RefCell::default(),
        }
    }
}
#[derive(Clone)]
pub struct AddProjectSession<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    platform: P,
    state: Rc<State>,
    projects: ProjectCommands,
    source_control: SourceControl,
    spawn: Rc<dyn Fn(LocalBoxFuture<'static, ()>)>,
}
struct Busy(Rc<State>);
struct Demand(Rc<State>);
impl Drop for Demand {
    fn drop(&mut self) {
        self.0.watchers.set(self.0.watchers.get().saturating_sub(1));
    }
}
impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.set(false);
        self.0.changed.invalidate();
    }
}
impl<P: Platform + Clone + 'static> AddProjectSession<P> {
    pub fn new(
        runtime: ClientRuntime<P>,
        platform: P,
        spawn: Rc<dyn Fn(LocalBoxFuture<'static, ()>)>,
    ) -> Self {
        Self {
            runtime,
            platform,
            state: Rc::default(),
            projects: ProjectCommands::default(),
            source_control: SourceControl::default(),
            spawn,
        }
    }
    pub fn set_active_project(&self, project: Option<ProjectKey>) {
        *self.state.active_project.borrow_mut() = project;
    }
    pub fn set_route(&self, route: &crate::navigation::Route) {
        let project = match route {
            crate::navigation::Route::Draft(id) => self.runtime.draft_project_key(id),
            route => route.thread().and_then(|key| {
                let shell = self.runtime.store().shared_shell(&key.environment)?;
                let project = shell
                    .threads
                    .iter()
                    .find(|thread| thread.id == key.thread)?
                    .project_id
                    .clone();
                Some(ProjectKey {
                    environment: key.environment.clone(),
                    project,
                })
            }),
        };
        self.set_active_project(project);
    }

    fn bind_environment(&self, environment: &EnvironmentId) -> Result<(), ClientError> {
        let binding = self
            .runtime
            .bind_action(environment, environment.clone())
            .map_err(|_| ClientError::SessionChanged)?;
        self.state.selected_session.replace(Some(binding));
        Ok(())
    }

    fn selected_endpoint(
        &self,
        environment: &EnvironmentId,
    ) -> Result<SessionEndpoint, ClientError> {
        self.state
            .selected_session
            .borrow()
            .as_ref()
            .ok_or(ClientError::SessionChanged)?
            .endpoint(&self.runtime, Some(environment))
    }

    pub fn start_new_project(&self) -> Result<(), ClientError> {
        if self.state.busy.get() {
            return Err(ClientError::Cancelled);
        }
        let environment = self
            .runtime
            .environments()
            .into_iter()
            .find(|e| {
                e.state.phase == Phase::Connected
                    && self
                        .config(&e.id)
                        .ok()
                        .is_some_and(|c| c.new_projects_root.is_some())
            })
            .ok_or(ClientError::Disconnected)?;
        self.bind_environment(&environment.id)?;
        *self.state.draft.borrow_mut() = Draft {
            step: Step::NewProject,
            environment: Some(environment.id),
            ..Default::default()
        };
        self.state.preset.set(self.state.watchers.get() == 0);
        self.state.errors.borrow_mut().take();
        self.state.completed.set(None);
        self.changed();
        Ok(())
    }
    pub fn publishing(&self) -> Option<Publishing> {
        let draft = self.state.draft.borrow();
        if draft.step != Step::NewProject {
            return None;
        }
        let environment = draft.environment.as_ref()?;
        let config = self.config(environment).ok()?;
        let discovery = self
            .state
            .discoveries
            .borrow()
            .get(environment)
            .cloned()
            .flatten()?;
        let settings = serde_json::to_value(&config.settings).ok()?;
        let mut targets = vec![];
        for kind in ["github", "cursor-origin", "gitlab", "gitcafe", "forgejo"] {
            if !settings["offeredSourceControlProviders"]
                .get(kind)
                .and_then(Value::as_bool)
                .unwrap_or(kind == "github")
            {
                continue;
            }
            if !operations::add_project_remote_source_readiness(Some(&discovery), kind).ready {
                continue;
            }
            let provider = discovery
                .source_control_providers
                .iter()
                .find(|p| p.kind.0 == kind)?;
            let owner = match &provider.auth.account {
                t3_contracts::source_control::WireOption::Some { value } => Some(value.0.clone()),
                t3_contracts::source_control::WireOption::None => None,
            };
            if matches!(kind, "gitcafe" | "forgejo") && owner.is_none() {
                continue;
            }
            targets.push(PublishTarget {
                kind: kind.into(),
                label: provider.label.0.clone(),
                owner,
            });
        }
        let selected = targets
            .iter()
            .find(|t| Some(t.kind.as_str()) == draft.publish_kind.as_deref())
            .or_else(|| targets.first())?
            .clone();
        let folder = new_project_folder_name(draft.query.trim());
        let repository = if draft.query.trim().is_empty() {
            selected
                .owner
                .clone()
                .unwrap_or_else(|| format!("Your {} account", selected.label))
        } else {
            selected
                .owner
                .as_ref()
                .map_or_else(|| folder.clone(), |owner| format!("{owner}/{folder}"))
        };
        Some(Publishing {
            title: Label::key(&if targets.len() > 1 {
                "Create private repository".into()
            } else {
                format!("Create private repository on {}", selected.label)
            }),
            selected,
            targets,
            publishes: draft.publishes,
            can_change: !self.state.busy.get(),
            repository,
        })
    }
    pub fn set_publishing(&self, publishes: bool, kind: Option<String>) -> Result<(), ClientError> {
        let view = self
            .publishing()
            .filter(|v| v.can_change)
            .ok_or(ClientError::Cancelled)?;
        if kind
            .as_ref()
            .is_some_and(|kind| !view.targets.iter().any(|target| &target.kind == kind))
        {
            return Err(ClientError::Cancelled);
        }
        let mut draft = self.state.draft.borrow_mut();
        draft.publishes = publishes;
        draft.publish_kind = kind.or(Some(view.selected.kind));
        drop(draft);
        self.changed();
        Ok(())
    }
    pub fn notices(&self) -> Vec<Notice> {
        self.state.notices.borrow().clone()
    }
    pub fn completed(&self) -> LocalBoxStream<'static, ()> {
        let state = self.state.clone();
        let flow = state.flow.get();
        self.state
            .changed
            .observe(self.platform.monotonic_ms())
            .filter_map(move |_| {
                futures::future::ready((state.completed.get() == Some(flow)).then_some(()))
            })
            .take(1)
            .boxed_local()
    }
    fn changed(&self) {
        self.state
            .revision
            .set(self.state.revision.get().wrapping_add(1));
        self.state.changed.invalidate();
    }
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        futures::stream::select(
            self.runtime.store().subscribe().map(|_| ()),
            self.state
                .changed
                .observe(self.platform.monotonic_ms())
                .map(|_| ()),
        )
        .boxed_local()
    }
    fn environment_is_connected(&self, environment: &EnvironmentId) -> bool {
        self.runtime
            .environments()
            .iter()
            .any(|entry| &entry.id == environment && entry.state.phase == Phase::Connected)
    }

    fn endpoint(&self, environment: &EnvironmentId) -> Result<SessionEndpoint, ClientError> {
        if !self.environment_is_connected(environment) {
            return Err(ClientError::Disconnected);
        }
        self.runtime
            .client(environment)
            .and_then(|c| c.session())
            .ok_or(ClientError::Disconnected)
    }
    fn config(&self, environment: &EnvironmentId) -> Result<Rc<ServerConfig>, ClientError> {
        self.runtime
            .store()
            .snapshot()
            .environments
            .get(environment)
            .and_then(|e| e.config.clone())
            .ok_or(ClientError::Disconnected)
    }
    fn all_projects(&self) -> Vec<EnvironmentProject> {
        self.runtime
            .store()
            .snapshot()
            .environments
            .iter()
            .flat_map(|(env, state)| {
                state.shell.snapshot.iter().flat_map(move |shell| {
                    shell
                        .projects
                        .iter()
                        .map(move |project| EnvironmentProject {
                            environment: env.clone(),
                            project: project.clone(),
                            is_scratch: false,
                        })
                })
            })
            .collect()
    }
    fn current_cwd(&self, environment: &EnvironmentId) -> Option<String> {
        let key = self.state.active_project.borrow().clone()?;
        if &key.environment != environment {
            return None;
        }
        self.all_projects()
            .iter()
            .find(|project| project.key() == key)
            .map(|p| p.project.workspace_root.0.clone())
    }
    fn path(&self, environment: &EnvironmentId, raw: &str) -> Result<String, ClientError> {
        let config = self.config(environment)?;
        let windows = config.environment.platform.os
            == t3_contracts::environment::ExecutionEnvironmentPlatformOs::Windows;
        operations::resolve_add_project_path(
            raw,
            self.current_cwd(environment).as_deref(),
            if windows { "win32" } else { "linux" },
        )
        .map_err(|message| ClientError::InvalidPayload(message.into()))
    }
    async fn lookup_path(&self, environment: &EnvironmentId, path: &str) -> String {
        if !matches!(path.as_bytes(), [b'~'] | [b'~', b'/' | b'\\', ..])
            || !self
                .runtime
                .project_files()
                .read_access(environment)
                .allowed
        {
            return path.into();
        }
        let result = async {
            let endpoint = self.endpoint(environment)?;
            let input = serde_json::from_value(json!({"partialPath":"~"}))?;
            endpoint.call::<WsFilesystemBrowseRpc>(input).await
        }
        .await;
        result.map_or_else(
            |_| path.into(),
            |reply| {
                format!(
                    "{}{}",
                    reply.parent_path.0.trim_end_matches(['/', '\\']),
                    &path[1..]
                )
            },
        )
    }
    fn push(&self, step: Step, query: String) {
        let mut draft = self.state.draft.borrow_mut();
        let prior = (draft.step, draft.query.clone());
        draft.stack.push(prior);
        draft.step = step;
        draft.query = query;
        self.state.errors.borrow_mut().take();
        drop(draft);
        self.changed();
    }
    pub fn set_query(&self, query: String) -> Result<(), ClientError> {
        if self.state.busy.get() {
            return Err(ClientError::Cancelled);
        }
        let mut draft = self.state.draft.borrow_mut();
        if query.is_empty() && draft.step == Step::LocalFolder && !draft.stack.is_empty() {
            drop(draft);
            return self.back();
        }
        draft.query = if matches!(draft.step, Step::LocalFolder | Step::CloneDestination) {
            crate::services::settings::panels::resolve_pasted_path(&draft.query, &query)
        } else {
            query
        };
        drop(draft);
        self.state.errors.borrow_mut().take();
        self.changed();
        Ok(())
    }
    pub fn back(&self) -> Result<(), ClientError> {
        if self.state.busy.get() {
            return Err(ClientError::Cancelled);
        }
        let mut draft = self.state.draft.borrow_mut();
        if let Some((step, query)) = draft.stack.pop() {
            draft.step = step;
            draft.query = query;
        }
        drop(draft);
        self.state.errors.borrow_mut().take();
        self.changed();
        Ok(())
    }
    fn item(
        id: String,
        title: Label,
        description: Option<Label>,
        glyph: Glyph,
        disabled: bool,
    ) -> Item {
        Item {
            id,
            title,
            description,
            glyph,
            disabled,
            setup_required: false,
        }
    }
    pub fn watch(&self) -> LocalBoxStream<'static, Rc<View>> {
        if self.state.watchers.get() == 0 {
            self.state.flow.set(self.state.flow.get().wrapping_add(1));
        }
        if self.state.watchers.get() == 0 && !self.state.preset.replace(false) {
            *self.state.draft.borrow_mut() = Draft::default();
            self.state.selected_session.borrow_mut().take();
            self.state.errors.borrow_mut().take();
            self.state.completed.set(None);
            self.changed();
        }
        self.state.watchers.set(self.state.watchers.get() + 1);
        let demand = Demand(self.state.clone());
        let this = self.clone();
        let changes = self.changes();
        futures::stream::unfold(
            (this, changes, 0u8, demand),
            |(this, mut changes, phase, demand)| async move {
                if phase == 0 {
                    let view = this.resolve_io(false).await;
                    return Some((Rc::new(view), (this, changes, 1, demand)));
                }
                if phase == 2 {
                    changes.next().await?;
                }
                loop {
                    let outcome = {
                        let job = this.resolve_io(true);
                        futures::pin_mut!(job);
                        match futures::future::select(job, changes.next()).await {
                            futures::future::Either::Left((view, _)) => Some(Some(view)),
                            futures::future::Either::Right((Some(_), _)) => Some(None),
                            futures::future::Either::Right((None, _)) => None,
                        }
                    };
                    match outcome {
                        Some(Some(view)) => {
                            return Some((Rc::new(view), (this, changes, 2, demand)));
                        }
                        Some(None) => {}
                        None => return None,
                    }
                }
            },
        )
        .boxed_local()
    }
    pub async fn resolve(&self) -> View {
        self.resolve_io(true).await
    }
    async fn resolve_io(&self, io: bool) -> View {
        if self.state.draft.borrow().step == Step::Environments
            && self.state.draft.borrow().stack.is_empty()
        {
            let environments = self.runtime.environments();
            if environments.len() == 1
                && environments[0].state.phase == Phase::Connected
                && self.bind_environment(&environments[0].id).is_ok()
            {
                let mut draft = self.state.draft.borrow_mut();
                draft.step = Step::Sources;
                draft.environment = Some(environments[0].id.clone());
            }
        }
        let draft = self.state.draft.borrow().clone();
        let mut view = View {
            revision: self.state.revision.get(),
            step: draft.step,
            query: draft.query.clone(),
            placeholder: Label::key("Search..."),
            groups: vec![],
            summary: None,
            can_submit: false,
            can_report_unavailable: false,
            submit_label: Label::key("Add project"),
            submit_accessibility: Label::key("Add project"),
            can_go_back: !draft.stack.is_empty(),
            folder_picker_label: None,
            can_pick_folder: false,
            loading_folders: false,
            error: self.state.errors.borrow().clone(),
            empty_message: None,
        };
        if draft.step == Step::Environments {
            let items = self
                .runtime
                .environments()
                .iter()
                .map(|environment| {
                    Self::item(
                        format!("environment:{}", environment.id.0),
                        Label::Content(environment.label.clone()),
                        Some(Label::Content(environment.id.0.clone())),
                        Glyph::Environment,
                        environment.state.phase != Phase::Connected,
                    )
                })
                .collect::<Vec<_>>();
            view.placeholder = Label::key("Search...");
            view.groups.push(Group {
                label: Label::key("Environments"),
                items,
            });
            if self.runtime.environments().is_empty() {
                view.groups[0].items.push(Self::item(
                    "connect".into(),
                    Label::key("Connect an environment"),
                    Some(Label::key("No connected environment can add a project")),
                    Glyph::Settings,
                    false,
                ));
            }
            filter_choices(&mut view.groups, &draft.query);
            return view;
        }
        let Some(environment) = draft.environment.as_ref() else {
            return view;
        };
        let busy = self.state.busy.get();
        let query = t3_contracts::wire::trim_js(&draft.query);
        let has_query = !query.is_empty();
        view.can_report_unavailable =
            !busy && draft.step == Step::Repository && !self.environment_is_connected(environment);
        if self.selected_endpoint(environment).is_err() {
            view.error = Some(ClientError::SessionChanged.to_string());
        }
        let config = match self.config(environment) {
            Ok(config) => config,
            Err(error) => {
                if view.error.is_none() {
                    view.error = Some(error.to_string());
                }
                return view;
            }
        };
        if let Some(generation) = self.generation(environment)
            && self
                .state
                .generations
                .borrow_mut()
                .insert(environment.clone(), generation)
                != Some(generation)
        {
            self.state.discoveries.borrow_mut().remove(environment);
            self.state
                .browses
                .borrow_mut()
                .retain(|(env, _), _| env != environment);
            self.state
                .browse_errors
                .borrow_mut()
                .retain(|(env, _), _| env != environment);
            self.source_control.begin_session(environment, generation);
            self.projects.begin_session(environment.clone(), generation);
        }
        if io
            && matches!(
                draft.step,
                Step::Sources | Step::NewProject | Step::Repository
            )
            && !self.state.discoveries.borrow().contains_key(environment)
            && let Ok(endpoint) = self.endpoint(environment)
        {
            let discovery = self
                .source_control
                .discovery(environment, &endpoint, Empty {})
                .await
                .ok()
                .map(Rc::new);
            self.state
                .discoveries
                .borrow_mut()
                .insert(environment.clone(), discovery);
            self.state.changed.invalidate();
        }
        if draft.step == Step::Sources {
            view.placeholder = Label::key("Search...");
            let connected = self.selected_endpoint(environment).is_ok();
            let mut items = vec![];
            if config.new_projects_root.is_some() {
                items.push(Self::item(
                    "new".into(),
                    Label::key("New project"),
                    Some(Label::key("Start a new Git repository from a name")),
                    Glyph::NewRepository,
                    !connected,
                ));
            }
            items.push(Self::item(
                "local".into(),
                Label::key("Local folder"),
                Some(Label::key("Browse a folder on disk")),
                Glyph::Folder,
                !connected,
            ));
            items.push(Self::item(
                "source:url".into(),
                Label::key("Git URL"),
                Some(Label::key("Clone from a remote URL")),
                Glyph::Repository,
                !connected,
            ));
            let discovery = self
                .state
                .discoveries
                .borrow()
                .get(environment)
                .cloned()
                .flatten();
            let mut providers = PROVIDERS.to_vec();
            providers.sort_by(|a, b| {
                let ready = |kind: &str| {
                    operations::add_project_remote_source_readiness(discovery.as_deref(), kind)
                        .ready
                };
                ready(b.0)
                    .cmp(&ready(a.0))
                    .then_with(|| a.1.cmp(b.1))
                    .then_with(|| a.0.cmp(b.0))
            });
            let settings = serde_json::to_value(&config.settings).unwrap_or_default();
            for (kind, label, hint) in providers {
                let offered = settings["offeredSourceControlProviders"]
                    .get(kind)
                    .and_then(Value::as_bool)
                    .unwrap_or(kind == "github");
                if !offered {
                    continue;
                }
                let ready =
                    operations::add_project_remote_source_readiness(discovery.as_deref(), kind);
                let mut item = Self::item(
                    format!("source:{kind}"),
                    Label::Key(format!("{label} repository")),
                    Some(Label::Key(format!("Clone {label} {hint}"))),
                    Glyph::Repository,
                    !ready.ready || !connected,
                );
                item.setup_required = !ready.ready;
                items.push(item);
            }
            view.groups.push(Group {
                label: Label::key("Sources"),
                items,
            });
            filter_choices(&mut view.groups, &draft.query);
            return view;
        }
        view.can_submit = has_query && !busy && self.selected_endpoint(environment).is_ok();
        match draft.step {
            Step::NewProject => {
                view.placeholder = Label::key("Project name");
                view.submit_label = Label::key(if busy { "Creating" } else { "Create" });
                view.submit_accessibility = view.submit_label.clone();
                let root = config
                    .new_projects_root
                    .as_ref()
                    .map(|p| p.0.clone())
                    .unwrap_or_default();
                view.can_submit &= !root.is_empty();
                view.summary = Some(Summary::New {
                    name: draft.query.trim().into(),
                    path: operations::get_clone_destination_path(
                        &root,
                        Some(&new_project_folder_name(draft.query.trim())),
                    ),
                    root,
                    environment: self
                        .runtime
                        .environments()
                        .iter()
                        .find(|e| e.id == *environment)
                        .map(|e| e.label.clone()),
                });
            }
            Step::Repository => {
                let label = if draft.source == "url" {
                    "Continue"
                } else {
                    "Lookup"
                };
                view.placeholder = repository_placeholder(&draft.source);
                view.empty_message = Some(Label::key(if draft.source == "url" {
                    "Enter a Git clone URL and press Enter to continue."
                } else {
                    "Enter a repository path and press Enter to look it up."
                }));
                view.submit_label = Label::key(if busy { "Working" } else { label });
                view.submit_accessibility = Label::Key(format!("{label} (Enter)"));
            }
            Step::LocalFolder | Step::CloneDestination => {
                view.placeholder = Label::key("Enter path (e.g. ~/projects/my-app)");
                let clone = draft.step == Step::CloneDestination;
                if clone {
                    view.summary = Some(Summary::Repository {
                        title: draft.repository.clone().unwrap_or_default(),
                        url: draft.remote.clone().unwrap_or_default(),
                    });
                }
                let windows = config.environment.platform.os
                    == t3_contracts::environment::ExecutionEnvironmentPlatformOs::Windows;
                let cwd = self.current_cwd(environment);
                let relative_without_project =
                    crate::workspace::project_ops::paths::is_explicit_relative_project_path(query)
                        && cwd.is_none();
                view.empty_message = if clone {
                    Some(Label::key(
                        "Choose a destination path and press Enter to clone.",
                    ))
                } else if relative_without_project {
                    Some(Label::key("Relative paths require an active project."))
                } else {
                    None
                };
                let browse = crate::services::filesystem::filesystem_browse_path(
                    &draft.query,
                    if windows { "win32" } else { "linux" },
                    true,
                );
                if browse.browsing && self.is_local_picker_environment(environment) {
                    view.folder_picker_label = Some(Label::key("Open in Files"));
                    view.can_pick_folder = !busy;
                }
                let endpoint = self.selected_endpoint(environment);
                let allowed = endpoint.as_ref().is_ok_and(|endpoint| {
                    use t3_contracts::auth::AuthEnvironmentScope;
                    endpoint.grants_scope(AuthEnvironmentScope::OrchestrationOperate) == Some(true)
                        && (!clone
                            || endpoint.grants_scope(AuthEnvironmentScope::SourceControlWrite)
                                == Some(true))
                });
                view.can_submit &= browse.browsing && allowed && !relative_without_project;
                let mut create_folder = false;
                if browse.browsing
                    && !relative_without_project
                    && let Ok(endpoint) = self.endpoint(environment)
                {
                    let access = self.runtime.project_files().read_access(environment);
                    if !access.allowed {
                        view.loading_folders = access.pending;
                        if !access.pending {
                            view.error = Some(access.error.unwrap_or_else(|| {
                                "This connection cannot browse host folders.".into()
                            }));
                        }
                        return view;
                    }
                    let key = (environment.clone(), browse.directory_path.clone());
                    let input = serde_json::from_value(
                        json!({"partialPath":browse.directory_path,"cwd":cwd}),
                    );
                    if io
                        && !self.state.browses.borrow().contains_key(&key)
                        && let Ok(input) = input
                    {
                        match endpoint.call::<WsFilesystemBrowseRpc>(input).await {
                            Ok(result) => {
                                self.state.browse_errors.borrow_mut().remove(&key);
                                self.state
                                    .browses
                                    .borrow_mut()
                                    .insert(key.clone(), Rc::new(result));
                            }
                            Err(error) => {
                                self.state
                                    .browse_errors
                                    .borrow_mut()
                                    .insert(key.clone(), error.to_string());
                            }
                        }
                    }
                    if let Some(result) = self.state.browses.borrow().get(&key).cloned() {
                        let (entries, exact) = if clone {
                            crate::view_logic::shell::palette::filter_pinned_browse(
                                &result.entries,
                                &browse.filter_query,
                                &operations::get_clone_directory_name(
                                    draft
                                        .repository
                                        .as_deref()
                                        .or(draft.remote.as_deref())
                                        .unwrap_or_default(),
                                ),
                                !windows,
                            )
                        } else {
                            crate::services::filesystem::filter_browse_entries(
                                &result.entries,
                                &browse.filter_query,
                            )
                        };
                        create_folder = !browse.filter_query.is_empty() && exact.is_none();
                        if !clone && view.can_submit && create_folder {
                            view.empty_message = Some(Label::key(
                                "Press Enter to create this folder and add it as a project.",
                            ));
                        }
                        let mut items = Vec::new();
                        if browse.can_browse_up && browse.parent_path.is_some() {
                            items.push(Self::item(
                                "browse:up".into(),
                                Label::key(".."),
                                None,
                                Glyph::ParentFolder,
                                false,
                            ));
                        }
                        items.extend(entries.into_iter().map(|entry| {
                            Self::item(
                                format!("folder:{}", entry.full_path.0),
                                Label::Content(entry.name.0.clone()),
                                None,
                                Glyph::Folder,
                                false,
                            )
                        }));
                        view.groups.push(Group {
                            label: Label::key(if clone {
                                "Select where to clone"
                            } else {
                                "Directories"
                            }),
                            items,
                        });
                    } else if let Some(error) = self.state.browse_errors.borrow().get(&key) {
                        view.error = Some(error.clone());
                    } else {
                        view.loading_folders = true;
                    }
                }
                let label = match (clone, create_folder) {
                    (true, true) => "Create & Clone",
                    (true, false) => "Clone",
                    (false, true) => "Create & Add",
                    (false, false) => "Add",
                };
                view.submit_label = Label::key(if clone && busy { "Cloning" } else { label });
                view.submit_accessibility = Label::Key(format!("{label} (Enter)"));
            }
            _ => {}
        }
        view
    }
    pub fn complete_path(&self, highlighted: Option<String>) -> Result<(), ClientError> {
        if self.state.busy.get() {
            return Ok(());
        }
        let draft = self.state.draft.borrow().clone();
        let Some(environment) = draft.environment.as_ref() else {
            return Ok(());
        };
        let config = self.config(environment)?;
        let windows = config.environment.platform.os
            == t3_contracts::environment::ExecutionEnvironmentPlatformOs::Windows;
        let browse = crate::services::filesystem::filesystem_browse_path(
            &draft.query,
            if windows { "win32" } else { "linux" },
            true,
        );
        if !browse.browsing {
            return Ok(());
        }
        if highlighted.as_deref() == Some("browse:up") {
            return self.browse_up(&draft, &browse);
        }
        let result = self
            .state
            .browses
            .borrow()
            .get(&(environment.clone(), browse.directory_path.clone()))
            .cloned();
        let Some(result) = result else {
            return Ok(());
        };
        let repo = draft
            .repository
            .as_deref()
            .or(draft.remote.as_deref())
            .unwrap_or_default();
        let pinned = (draft.step == Step::CloneDestination)
            .then(|| operations::get_clone_directory_name(repo));
        let entries = if let Some(pinned) = &pinned {
            crate::view_logic::shell::palette::filter_pinned_browse(
                &result.entries,
                &browse.filter_query,
                pinned,
                !windows,
            )
            .0
        } else {
            crate::services::filesystem::filter_browse_entries(
                &result.entries,
                &browse.filter_query,
            )
            .0
        };
        let exact = highlighted
            .as_deref()
            .and_then(|id| id.strip_prefix("folder:"))
            .and_then(|path| entries.iter().find(|entry| entry.full_path.0 == path));
        let selection = exact.map(|entry| (entry.name.0.clone(), true)).or_else(|| {
            let entries = entries
                .iter()
                .map(|entry| (**entry).clone())
                .collect::<Vec<_>>();
            crate::services::filesystem::browse_tab_completion(&entries, &browse.filter_query)
        });
        let Some((name, complete)) = selection else {
            return Ok(());
        };
        if complete {
            let path = entries
                .iter()
                .find(|entry| entry.name.0 == name)
                .map(|entry| entry.full_path.0.clone())
                .ok_or(ClientError::SessionChanged)?;
            return self.select_folder_path(&draft, &path);
        }
        if pinned.is_none() {
            self.set_query(format!("{}{name}", browse.directory_path))?;
        }
        Ok(())
    }

    fn browse_up(
        &self,
        draft: &Draft,
        browse: &crate::services::filesystem::FilesystemBrowsePath,
    ) -> Result<(), ClientError> {
        let Some(parent) = &browse.parent_path else {
            return Ok(());
        };
        self.select_folder_path(draft, parent)
    }

    fn select_folder_path(&self, draft: &Draft, path: &str) -> Result<(), ClientError> {
        let path = if draft.step == Step::CloneDestination {
            let config = self.config(
                draft
                    .environment
                    .as_ref()
                    .ok_or(ClientError::SessionChanged)?,
            )?;
            operations::get_clone_destination_for_picked_folder(
                path,
                &operations::get_clone_directory_name(
                    draft
                        .repository
                        .as_deref()
                        .or(draft.remote.as_deref())
                        .unwrap_or_default(),
                ),
                config.environment.platform.os
                    != t3_contracts::environment::ExecutionEnvironmentPlatformOs::Windows,
            )
        } else {
            paths::ensure_browse_directory_path(path)
        };
        self.set_query(path)
    }

    pub async fn select_item(&self, id: &str) -> Result<Option<Destination>, ClientError> {
        let view = self.resolve_io(false).await;
        if self.state.busy.get()
            || !view
                .groups
                .iter()
                .flat_map(|g| &g.items)
                .any(|item| item.id == id && !item.disabled)
        {
            return Err(ClientError::Cancelled);
        }
        if id == "connect" {
            let route =
                crate::navigation::Route::Settings(crate::navigation::SettingsPage::Connections);
            self.runtime
                .navigation()
                .navigate(crate::navigation::AppUrlRequest::Push(
                    route.address().ok_or(ClientError::Cancelled)?,
                ))
                .await?;
            return Ok(None);
        }
        if let Some(environment) = id.strip_prefix("environment:") {
            let environment = EnvironmentId(environment.into());
            self.bind_environment(&environment)?;
            self.state.draft.borrow_mut().environment = Some(environment);
            self.push(Step::Sources, String::new());
        } else if id == "new" {
            self.push(Step::NewProject, String::new());
        } else if id == "local" {
            let environment = self
                .state
                .draft
                .borrow()
                .environment
                .clone()
                .ok_or(ClientError::Cancelled)?;
            let config = self.config(&environment)?;
            let base = config.settings.add_project_base_directory.0.trim();
            self.push(
                Step::LocalFolder,
                if base.is_empty() {
                    "~/".into()
                } else {
                    paths::ensure_browse_directory_path(base)
                },
            );
        } else if let Some(source) = id.strip_prefix("source:") {
            self.state.draft.borrow_mut().source = source.into();
            self.push(Step::Repository, String::new());
        } else if id == "browse:up" {
            let draft = self.state.draft.borrow().clone();
            let config = self.config(
                draft
                    .environment
                    .as_ref()
                    .ok_or(ClientError::SessionChanged)?,
            )?;
            let platform = if config.environment.platform.os
                == t3_contracts::environment::ExecutionEnvironmentPlatformOs::Windows
            {
                "win32"
            } else {
                "linux"
            };
            let browse =
                crate::services::filesystem::filesystem_browse_path(&draft.query, platform, true);
            self.browse_up(&draft, &browse)?;
        } else if let Some(path) = id.strip_prefix("folder:") {
            let draft = self.state.draft.borrow().clone();
            self.select_folder_path(&draft, path)?;
        }
        Ok(None)
    }
    fn begin(&self, revision: u64) -> Result<Busy, ClientError> {
        if revision != self.state.revision.get() || self.state.busy.replace(true) {
            return Err(ClientError::Cancelled);
        }
        self.state.changed.invalidate();
        Ok(Busy(self.state.clone()))
    }
    pub async fn submit(&self, revision: u64) -> Result<Option<Destination>, ClientError> {
        self.run_submit(revision, None, true)
            .await
            .map_err(SubmitError::into_client_error)
    }

    pub async fn submit_for_palette(
        &self,
        revision: u64,
    ) -> Result<Option<Destination>, SubmitFailure> {
        self.submit_palette_path(revision, None).await
    }

    async fn submit_palette_path(
        &self,
        revision: u64,
        path: Option<String>,
    ) -> Result<Option<Destination>, SubmitFailure> {
        let draft = self.state.draft.borrow().clone();
        self.run_submit(revision, path, false)
            .await
            .map_err(|error| self.palette_failure(&draft, error))
    }

    fn palette_failure(&self, draft: &Draft, error: SubmitError) -> SubmitFailure {
        let entry = self
            .runtime
            .environments()
            .into_iter()
            .find(|entry| Some(&entry.id) == draft.environment.as_ref());
        let opening_existing = matches!(error, SubmitError::OpenExisting(_));
        let mut failure = SubmitFailure::for_step(
            draft.step,
            error.into_client_error(),
            entry.as_ref().map(|entry| entry.label.as_str()),
        );
        if opening_existing && failure.title.is_some() {
            failure.title = Some("Failed to open project");
        }
        failure
    }

    async fn run_submit(
        &self,
        revision: u64,
        path: Option<String>,
        inline: bool,
    ) -> Result<Option<Destination>, SubmitError> {
        let _busy = self.begin(revision)?;
        let flow = self.state.flow.get();
        let result = self.submit_inner(flow, path, inline).await;
        if inline
            && let Err(SubmitError::Action(error) | SubmitError::OpenExisting(error)) = &result
            && self.state.flow.get() == flow
        {
            *self.state.errors.borrow_mut() = Some(error.to_string());
        }
        self.state.changed.invalidate();
        result
    }
    async fn submit_inner(
        &self,
        flow: u64,
        path: Option<String>,
        inline: bool,
    ) -> Result<Option<Destination>, SubmitError> {
        let mut draft = self.state.draft.borrow().clone();
        if let Some(path) = path {
            draft.query = path;
        }
        let environment = draft.environment.clone().ok_or(ClientError::Cancelled)?;
        let palette_checks_availability = !inline && draft.step.reports_unavailable_in_palette();
        if (palette_checks_availability || self.state.selected_session.borrow().is_none())
            && !self.environment_is_connected(&environment)
        {
            return Err(ClientError::Disconnected.into());
        }
        let endpoint = self.selected_endpoint(&environment)?;
        match draft.step {
            Step::Repository => {
                if let Some(message) = operations::github_incomplete_owner_repository_message(
                    &draft.source,
                    draft.query.trim(),
                ) {
                    return Err(ClientError::InvalidPayload(message.into()).into());
                }
                let config = self.config(&environment)?;
                let (remote, name) = if draft.source == "url" {
                    (
                        operations::normalize_pasted_clone_url(draft.query.trim()),
                        None,
                    )
                } else {
                    let input = serde_json::from_value(
                        json!({"provider":draft.source,"repository":draft.query.trim()}),
                    )?;
                    let repository = self
                        .source_control
                        .repository(&environment, &endpoint, input)
                        .await
                        .map_err(|error| match error {
                            RpcCallError::NotSent(_) => ClientError::SessionChanged,
                            RpcCallError::Rejected(_) => source_control_rejection(error),
                            RpcCallError::Interrupted => ClientError::Cancelled,
                            _ => ClientError::Rejected {
                                message: "An error occurred.".into(),
                                detail: None,
                            },
                        })?;
                    let https = matches!(
                        repository.provider.0.as_str(),
                        "github" | "cursor-origin" | "forgejo"
                    );
                    (
                        operations::get_default_clone_url(&repository, https).into(),
                        Some(repository.name_with_owner.0),
                    )
                };
                self.selected_endpoint(&environment)?;
                let ghq = config.settings.ghq_clone_layout;
                let base = paths::ensure_browse_directory_path(
                    config.settings.add_project_base_directory.0.trim(),
                );
                let base = if base.is_empty() { "~/".into() } else { base };
                let destination = operations::get_clone_destination_path(
                    &base,
                    Some(&operations::get_clone_directory_path(
                        &remote,
                        ghq,
                        name.as_deref(),
                    )),
                );
                {
                    let mut state = self.state.draft.borrow_mut();
                    state.remote = Some(remote);
                    state.repository = name.or(Some(draft.query));
                    state.step = Step::CloneDestination;
                    state.query = destination;
                }
                self.changed();
                Ok(None)
            }
            Step::LocalFolder => {
                let path = self.path(&environment, &draft.query)?;
                let lookup_path = self.lookup_path(&environment, &path).await;
                let endpoint = self.selected_endpoint(&environment)?;
                if let Some(existing) = operations::find_existing_add_project(
                    &self.all_projects(),
                    &environment,
                    &lookup_path,
                )
                .cloned()
                {
                    return self
                        .open_existing_project(existing)
                        .await
                        .map(Some)
                        .map_err(SubmitError::OpenExisting);
                }
                let id = ProjectId(operations::allocate_command_id(&self.platform, None)?.0);
                let changes = self.runtime.store().subscribe();
                let generation = self.generation(&environment);
                let command = operations::build_project_create_command(
                    operations::allocate_command_id(&self.platform, None)?,
                    id.clone(),
                    path,
                );
                if !endpoint.available::<WsProjectsMutateRpc>(&command) {
                    return Err(ClientError::PermissionDenied {
                        method: "projects.mutate".into(),
                    }
                    .into());
                }
                self.projects
                    .mutate(environment.clone(), &endpoint, command)
                    .await
                    .map_err(project_write_error)?;
                let key = ProjectKey {
                    environment,
                    project: id,
                };
                self.wait_project(&key, generation, changes, 10_000).await?;
                self.open_draft(key)
                    .await
                    .map(Some)
                    .map_err(SubmitError::from)
            }
            Step::NewProject => {
                let publish = self
                    .publishing()
                    .filter(|p| p.publishes)
                    .map(|p| p.selected);
                let generation = self.generation(&environment);
                let changes = self.runtime.store().subscribe();
                let result = self
                    .projects
                    .create_new(
                        environment.clone(),
                        &endpoint,
                        serde_json::from_value(json!({"name":draft.query.trim()}))?,
                    )
                    .await
                    .map_err(project_write_error)?;
                let value = serde_json::to_value(&result)?;
                let warning = value["commitError"].as_str();
                self.state.notices.borrow_mut().push(Notice {
                    title: if warning.is_some() {
                        format!("Created {} without a first commit", draft.query.trim())
                    } else {
                        format!("Created {}", draft.query.trim())
                    },
                    description: warning.map_or_else(
                        || result.workspace_root.0.clone(),
                        |error| format!("{error} The project is in {}.", result.workspace_root.0),
                    ),
                    warning: warning.is_some(),
                });
                if let Some(target) = publish {
                    let this = self.clone();
                    let endpoint = endpoint.clone();
                    let env = environment.clone();
                    let cwd = result.workspace_root.0.clone();
                    (self.spawn)(async move {
                        let folder=operations::infer_project_title_from_path(&cwd);
                        let repository=target.owner.as_ref().map_or(folder.clone(),|owner|format!("{owner}/{folder}"));
                        let result=async {
                            let input=serde_json::from_value(json!({"cwd":cwd,"provider":target.kind,"repository":repository,"visibility":"private"}))?;
                            this.source_control.publish_repository(env,&endpoint,&this.platform,input).await.map_err(RpcCallError::into_client_error)
                        }.await;
                        let notice=match result {Ok(reply)=>Notice {title:format!("Published to {}",target.label),description:reply.repository.name_with_owner.0,warning:false},
                            Err(error)=>Notice{title:format!("Could not create the {} repository",target.label),description:format!("{error} Use Publish Repository in the Git menu to try again."),warning:true}};
                        this.state.notices.borrow_mut().push(notice);this.state.changed.invalidate();
                    }.boxed_local());
                }
                let key = ProjectKey {
                    environment,
                    project: result.project_id,
                };
                let opened = async {
                    self.wait_project(&key, generation, changes, 10_000).await?;
                    self.open_draft(key).await
                }
                .await;
                match opened {
                    Ok(destination) => Ok(Some(destination)),
                    Err(error) => {
                        self.state.notices.borrow_mut().push(Notice {
                            title: "Failed to open project".into(),
                            description: error.to_string(),
                            warning: true,
                        });
                        self.state.completed.set(Some(flow));
                        Ok(None)
                    }
                }
            }
            Step::CloneDestination => {
                use t3_contracts::auth::AuthEnvironmentScope;
                if endpoint.grants_scope(AuthEnvironmentScope::SourceControlWrite) != Some(true)
                    || endpoint.grants_scope(AuthEnvironmentScope::OrchestrationOperate)
                        != Some(true)
                {
                    return Err(ClientError::PermissionDenied {
                        method: "projectClone.start".into(),
                    }
                    .into());
                }
                let path = self.path(&environment, &draft.query)?;
                let remote = draft.remote.ok_or(ClientError::Cancelled)?;
                let lookup = self.lookup_path(&environment, &path).await;
                let endpoint = self.selected_endpoint(&environment)?;
                if let Some(existing) = operations::find_existing_add_project(
                    &self.all_projects(),
                    &environment,
                    &lookup,
                )
                .filter(|project| {
                    project
                        .project
                        .repository_identity
                        .as_ref()
                        .and_then(Option::as_ref)
                        .is_some_and(|identity| identity.canonical_key.0 == repository_key(&remote))
                })
                .cloned()
                {
                    return self
                        .open_existing_project(existing)
                        .await
                        .map(Some)
                        .map_err(SubmitError::OpenExisting);
                }
                let id = ProjectId(operations::allocate_command_id(&self.platform, None)?.0);
                let input = serde_json::from_value(
                    json!({"projectId":id,"title":operations::infer_project_title_from_path(&path),"createdAt":crate::time::iso_from_epoch_ms(self.platform.now_epoch_ms()),"remoteUrl":remote,"destinationPath":path}),
                )?;
                let changes = self.runtime.store().subscribe();
                let generation = self.generation(&environment);
                let result = self
                    .source_control
                    .start_project_clone(environment.clone(), &endpoint, input)
                    .await
                    .map_err(source_control_rejection)?;
                self.state.completed.set(Some(flow));
                let this = self.clone();
                (self.spawn)(
                    async move {
                        let key = ProjectKey {
                            environment,
                            project: result.project_id,
                        };
                        let _ = this.wait_project(&key, generation, changes, 3_000).await;
                        if this.generation(&key.environment) != generation {
                            return;
                        }
                        let opened = async {
                            let Destination::Draft(id) = this.open_draft(key).await? else {
                                return Err(ClientError::Cancelled);
                            };
                            let path = crate::navigation::Route::Draft(id)
                                .address()
                                .ok_or(ClientError::Cancelled)?;
                            this.runtime
                                .navigation()
                                .navigate(crate::navigation::AppUrlRequest::Push(path))
                                .await
                        }
                        .await;
                        if let Err(error) = opened {
                            this.state.notices.borrow_mut().push(Notice {
                                title: "Failed to open project".into(),
                                description: error.to_string(),
                                warning: true,
                            });
                            this.state.changed.invalidate();
                        }
                    }
                    .boxed_local(),
                );
                Ok(None)
            }
            _ => Err(ClientError::Cancelled.into()),
        }
    }
    async fn open_draft(&self, key: ProjectKey) -> Result<Destination, ClientError> {
        self.runtime
            .new_threads()
            .open_project(key, None, None)
            .await
            .map(Destination::Draft)
    }
    async fn open_existing_project(
        &self,
        existing: EnvironmentProject,
    ) -> Result<Destination, ClientError> {
        if existing
            .project
            .archived_at
            .as_ref()
            .is_some_and(Option::is_some)
        {
            let endpoint = self.endpoint(&existing.environment)?;
            let unarchive = self.unarchive_project(&existing, &endpoint).await;
            self.report_unarchive_result(unarchive);
        }
        self.open_existing(existing.key()).await
    }
    fn report_unarchive_result(&self, unarchive: Result<(), ClientError>) {
        if let Err(error) = unarchive {
            self.state.notices.borrow_mut().push(Notice {
                title: "Failed to unarchive project".into(),
                description: error.to_string(),
                warning: true,
            });
        }
    }
    async fn unarchive_project(
        &self,
        project: &EnvironmentProject,
        endpoint: &SessionEndpoint,
    ) -> Result<(), ClientError> {
        let input = serde_json::from_value(
            json!({"type":"project.update","commandId":operations::allocate_command_id(&self.platform,None)?,"projectId":project.project.id,"archived":false}),
        )?;
        self.projects
            .update(project.environment.clone(), endpoint, input)
            .await
            .map_err(project_write_error)?;
        Ok(())
    }
    async fn open_existing(&self, key: ProjectKey) -> Result<Destination, ClientError> {
        let shell = self.runtime.store().shared_shell(&key.environment);
        let order = if self
            .runtime
            .settings()
            .client_settings()
            .sidebar_thread_sort_order
            == t3_contracts::settings::SidebarThreadSortOrder::CreatedAt
        {
            crate::thread_views::threads::sort::SortOrder::CreatedAt
        } else {
            crate::thread_views::threads::sort::SortOrder::LatestUserMessage
        };
        let timestamp = |thread: &t3_contracts::orchestration_v2::OrchestrationV2ThreadShell| {
            crate::thread_views::threads::sort::get_thread_sort_timestamp(
                &crate::thread_views::threads::sort::ThreadSortInput {
                    created_at: &thread.created_at.0,
                    updated_at: &thread.updated_at.0,
                    latest_user_message_at: thread
                        .latest_user_message_at
                        .as_ref()
                        .map(|d| d.0.as_str()),
                    latest_user_authored_message_at: thread
                        .latest_user_authored_message_at
                        .as_ref()
                        .map(|d| d.as_ref().map(|d| d.0.as_str())),
                    messages: &[],
                },
                order,
                &crate::time::epoch_ms,
            )
        };
        let latest = shell.as_ref().and_then(|s| {
            s.threads
                .iter()
                .filter(|t| t.project_id == key.project && t.archived_at.is_none())
                .max_by(|a, b| {
                    timestamp(a)
                        .cmp(&timestamp(b))
                        .then_with(|| a.id.cmp(&b.id))
                })
        });
        if let Some(thread) = latest {
            let value = serde_json::to_value(thread)?;
            if value["settledOverride"] != "settled" {
                return Ok(Destination::Thread(ThreadKey {
                    environment: key.environment,
                    thread: thread.id.clone(),
                }));
            }
        }
        self.open_draft(key).await
    }
    fn generation(&self, environment: &EnvironmentId) -> Option<Generation> {
        self.runtime
            .store()
            .snapshot()
            .environments
            .get(environment)
            .map(|e| e.session)
    }
    async fn wait_project(
        &self,
        key: &ProjectKey,
        generation: Option<Generation>,
        mut changes: crate::store::Subscription,
        timeout_ms: u64,
    ) -> Result<(), ClientError> {
        let timeout = self.platform.sleep(timeout_ms);
        futures::pin_mut!(timeout);
        loop {
            if self.generation(&key.environment) != generation {
                return Err(ClientError::Cancelled);
            }
            if self.all_projects().iter().any(|p| p.key() == *key) {
                return Ok(());
            }
            match futures::future::select(changes.next(), timeout.as_mut()).await {
                futures::future::Either::Left((Some(_), _)) => {}
                futures::future::Either::Left((None, _)) => return Err(ClientError::Disconnected),
                futures::future::Either::Right(_) => {
                    return Err(ClientError::Rejected {
                        message: "Failed to open project".into(),
                        detail: Some(
                            "It will appear in the sidebar once this client catches up.".into(),
                        ),
                    });
                }
            }
        }
    }
    fn is_local_picker_environment(&self, environment: &EnvironmentId) -> bool {
        self.runtime.settings().primary_environment().as_ref() == Some(environment)
    }

    /// OS paths can only go to the desktop's own environment, through its local route.
    pub fn desktop_drop_ready(&self, environment: &EnvironmentId) -> bool {
        let Some(client) = self.runtime.client(environment) else {
            return false;
        };
        let Some(active) = client.active_route_id() else {
            return false;
        };
        self.runtime.environments().iter().any(|entry| {
            &entry.id == environment
                && entry.routes.iter().any(|route| {
                    route.id == active
                        && matches!(
                            route.mode,
                            crate::connection::ConnectionMode::Local
                                | crate::connection::ConnectionMode::Remote
                        )
                })
        }) && client
            .http_base_url()
            .is_some_and(|url| crate::thread_views::link_request::is_loopback_url(&url))
            && self.endpoint(environment).is_ok()
            && self.config(environment).is_ok()
            && self.runtime.store().shared_shell(environment).is_some()
    }

    pub async fn open_dropped_folder(
        &self,
        environment: &EnvironmentId,
        workspace_root: String,
        desktop_os: t3_contracts::environment::ExecutionEnvironmentPlatformOs,
    ) -> Result<Destination, ClientError> {
        if !self.desktop_drop_ready(environment) {
            return Err(ClientError::Disconnected);
        }
        let config = self.config(environment)?;
        let server_os = &config.environment.platform.os;
        if server_os != &desktop_os {
            let host = platform_name(&desktop_os);
            let server = platform_name(server_os);
            return Err(ClientError::Rejected {
                message: format!(
                    "The command path is for {host}, but the desktop app's primary environment uses {server}. Cross-platform path mapping is not supported."
                ),
                detail: None,
            });
        }
        let endpoint = self.endpoint(environment)?;
        let generation = self.generation(environment);
        let (key, unarchive) = if let Some(existing) = operations::find_existing_add_project(
            &self.all_projects(),
            environment,
            &workspace_root,
        ) {
            let unarchive = if existing
                .project
                .archived_at
                .as_ref()
                .is_some_and(Option::is_some)
            {
                self.unarchive_project(existing, &endpoint).await
            } else {
                Ok(())
            };
            (existing.key(), unarchive)
        } else {
            let project_id = ProjectId(operations::allocate_command_id(&self.platform, None)?.0);
            let command = operations::build_project_create_command(
                operations::allocate_command_id(&self.platform, None)?,
                project_id.clone(),
                workspace_root,
            );
            let t3_contracts::project::ProjectMutation::Create(mut command) = command else {
                return Err(ClientError::Cancelled);
            };
            command.create_workspace_root_if_missing = Some(Some(false));
            let changes = self.runtime.store().subscribe();
            self.projects
                .create(environment.clone(), &endpoint, command)
                .await
                .map_err(project_write_error)?;
            let key = ProjectKey {
                environment: environment.clone(),
                project: project_id,
            };
            self.wait_project(&key, generation, changes, 10_000).await?;
            (key, Ok(()))
        };
        if self.generation(environment) != generation || !self.desktop_drop_ready(environment) {
            return Err(ClientError::SessionChanged);
        }
        self.report_unarchive_result(unarchive);
        self.open_draft(key).await
    }

    pub async fn submit_picked_folder(
        &self,
        revision: u64,
        path: String,
    ) -> Result<Option<Destination>, SubmitFailure> {
        let draft = self.state.draft.borrow().clone();
        let picked = (|| {
            if revision != self.state.revision.get()
                || !matches!(draft.step, Step::LocalFolder | Step::CloneDestination)
            {
                return Err(ClientError::Cancelled);
            }
            let environment = draft
                .environment
                .as_ref()
                .ok_or(ClientError::SessionChanged)?;
            if !self.environment_is_connected(environment) {
                return Err(ClientError::Disconnected);
            }
            self.selected_endpoint(environment)?;
            if !self.is_local_picker_environment(environment) {
                return Err(ClientError::SessionChanged);
            }
            if draft.step == Step::LocalFolder {
                return Ok(path);
            }
            let config = self.config(environment)?;
            let remote = draft.remote.as_deref().ok_or(ClientError::Cancelled)?;
            let directory = operations::get_clone_directory_path(
                remote,
                config.settings.ghq_clone_layout,
                draft.repository.as_deref(),
            );
            let leaf = directory.rsplit('/').next().unwrap_or_default();
            let case_sensitive = config.environment.platform.os
                != t3_contracts::environment::ExecutionEnvironmentPlatformOs::Windows;
            Ok(operations::get_clone_destination_for_picked_folder(
                &path,
                leaf,
                case_sensitive,
            ))
        })();
        let picked = picked.map_err(|error| self.palette_failure(&draft, error.into()))?;
        self.submit_palette_path(revision, Some(picked)).await
    }
}

fn platform_name(os: &t3_contracts::environment::ExecutionEnvironmentPlatformOs) -> &'static str {
    use t3_contracts::environment::ExecutionEnvironmentPlatformOs as Os;
    match os {
        Os::Linux => "linux",
        Os::Darwin => "darwin",
        Os::Windows => "windows",
        Os::Unknown => "unknown",
    }
}

fn filter_choices(groups: &mut [Group], query: &str) {
    fn text(label: &Label) -> &str {
        match label {
            Label::Key(value) | Label::Content(value) => value,
        }
    }
    let query = query.to_lowercase();
    for group in groups {
        group.items.retain(|item| {
            let label = text(&item.title);
            let description = item.description.as_ref().map_or("", text);
            let searchable = format!("{label} {description}").to_lowercase();
            query
                .split_whitespace()
                .all(|word| searchable.contains(word))
        });
    }
}

pub fn new_project_folder_name(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let mut slug = String::new();
    let mut separator = false;
    for character in name
        .nfkd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .flat_map(char::to_lowercase)
    {
        if character.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(character);
            separator = false;
        } else {
            separator = true;
        }
        if slug.len() >= 64 {
            slug.truncate(64);
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        return "project".into();
    }
    if matches!(slug, "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|prefix| {
            slug.strip_prefix(prefix).is_some_and(|suffix| {
                suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
            })
        })
    {
        format!("{slug}-project")
    } else {
        slug.into()
    }
}

/// shared/git.ts normalizeGitRemoteUrl plus the registry's Azure SSH spelling.
pub fn repository_key(raw: &str) -> String {
    let raw = t3_contracts::wire::trim_js(raw).to_lowercase();
    let lower = raw.trim_end_matches('/');
    let lower = lower.strip_suffix(".git").unwrap_or(lower);
    let parsed = if ["ssh://", "http://", "https://", "git://"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
    {
        url::Url::parse(&raw).ok().and_then(|url| {
            let path = url.path().trim_end_matches('/');
            let path = path.strip_suffix(".git").unwrap_or(path);
            let segments = path
                .split('/')
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>();
            let host = url.host_str()?.to_owned();
            (segments.len() > 1).then(|| (host, segments.join("/")))
        })
    } else {
        lower.split_once(':').and_then(|(host, path)| {
            if host.len() == 1 && host.as_bytes()[0].is_ascii_alphabetic() {
                return None;
            }
            let host = if let Some((user, host)) = host.split_once('@') {
                if user.is_empty()
                    || !user
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                {
                    return None;
                }
                host
            } else {
                host
            };
            if host.is_empty()
                || host
                    .chars()
                    .any(|c| "@:/\\".contains(c) || c.is_whitespace())
            {
                return None;
            }
            let path = path.strip_prefix('/').unwrap_or(path);
            let segments = path.split('/').collect::<Vec<_>>();
            (segments.len() > 1
                && segments
                    .iter()
                    .all(|p| !p.is_empty() && !p.chars().any(char::is_whitespace)))
            .then(|| (host.into(), path.into()))
        })
    };
    let Some((host, path)) = parsed else {
        return lower.into();
    };
    let segments = path.split('/').collect::<Vec<_>>();
    if matches!(
        host.as_str(),
        "ssh.dev.azure.com" | "vs-ssh.visualstudio.com"
    ) && segments.len() == 4
        && segments[0] == "v3"
    {
        if host == "ssh.dev.azure.com" {
            format!(
                "dev.azure.com/{}/{}/_git/{}",
                segments[1], segments[2], segments[3]
            )
        } else {
            format!(
                "{}.visualstudio.com/{}/_git/{}",
                segments[1], segments[2], segments[3]
            )
        }
    } else {
        format!("{host}/{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submission_fixture(
        scopes: &[&str],
        step: Step,
    ) -> (
        futures::executor::LocalPool,
        crate::testing::environment::FakeEnvironment,
        AddProjectSession<crate::testing::environment::EnvironmentPlatform>,
    ) {
        use crate::testing::{CallKind, environment::FakeEnvironment};
        use futures::task::LocalSpawnExt;
        let mut pool = futures::executor::LocalPool::new();
        let spawner = pool.spawner();
        let spawn: crate::composition::Spawner =
            Rc::new(move |future| spawner.spawn_local(future).expect("fixture task"));
        let server = FakeEnvironment::new("palette-fixture", spawn.clone());
        server.set_label("Palette fixture");
        server.set_permissions(scopes);
        server.edit_config(|config| {
            config["environment"]["platform"]["os"] = json!("linux");
            config["settings"]["offeredSourceControlProviders"] =
                json!({"github":true,"forgejo":true});
        });
        server.register("projectClone.start", CallKind::Unary);
        server.register("projects.mutate", CallKind::Unary);
        server.register("projects.readFile", CallKind::Unary);
        server.register("filesystem.browse", CallKind::Unary);
        server.edit_config(|config| {
            config["settings"]["defaultThreadEnvMode"] = Value::Null;
        });
        server.set_shell(crate::testing::environment::shell(&[]));
        let client = ClientRuntime::new(
            server.platform(),
            crate::ClientStore::default(),
            t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
            spawn,
        );
        let environment = pool
            .run_until(client.pair(server.pairing()))
            .expect("pair localhost");
        pool.run_until_stalled();
        let session = client.add_project();
        session
            .bind_environment(&environment)
            .expect("bind palette action");
        *session.state.draft.borrow_mut() = Draft {
            step,
            environment: Some(environment),
            query: "/tmp/s04".into(),
            remote: Some("https://localhost/team/project.git".into()),
            ..Draft::default()
        };
        (pool, server, session)
    }

    const TS_PALETTE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../apps/web/src/components/CommandPalette.tsx"
    ));

    const SCOPES: &[&str] = &[
        "orchestration:read",
        "orchestration:operate",
        "source-control:write",
        "filesystem:read",
    ];

    #[test]
    fn palette_path_toasts_use_the_short_typescript_validation_bodies() {
        for (step, title) in [
            (Step::LocalFolder, "Failed to add project"),
            (Step::CloneDestination, "Clone failed"),
        ] {
            for (path, message) in [
                ("./relative", "Relative paths require an active project."),
                (
                    r"C:\repo",
                    "Windows-style paths are only supported on Windows.",
                ),
            ] {
                assert!(TS_PALETTE.contains(&format!("title: {title:?}")));
                assert!(TS_PALETTE.contains(&format!("description: {message:?}")));
                let (mut pool, server, session) = submission_fixture(SCOPES, step);
                session.state.draft.borrow_mut().query = path.into();
                let failure = pool.run_until(session.submit_for_palette(0)).unwrap_err();
                assert_eq!(failure.title, Some(title), "{path}");
                assert!(
                    matches!(failure.error, ClientError::InvalidPayload(body) if body == message),
                    "{path}"
                );
                assert!(server.calls("projects.mutate").is_empty());
                assert!(server.calls("projectClone.start").is_empty());
            }
        }
    }

    #[test]
    fn bound_disconnected_environment_uses_the_palette_toast_before_any_write() {
        for step in [Step::LocalFolder, Step::Repository, Step::CloneDestination] {
            let (mut pool, server, session) = submission_fixture(SCOPES, step);
            assert!(
                !pool
                    .run_until(session.resolve_io(false))
                    .can_report_unavailable
            );
            server.disconnect_sockets();
            pool.run_until_stalled();
            assert_eq!(
                pool.run_until(session.resolve_io(false))
                    .can_report_unavailable,
                step == Step::Repository,
            );
            session.state.busy.set(true);
            assert!(
                !pool
                    .run_until(session.resolve_io(false))
                    .can_report_unavailable
            );
            session.state.busy.set(false);
            let failure = pool.run_until(session.submit_for_palette(0)).unwrap_err();
            assert_eq!(failure.title, Some("Environment unavailable"), "{step:?}");
            assert!(
                matches!(failure.error, ClientError::InvalidPayload(body) if body == "Palette fixture is not connected.")
            );
            assert!(server.calls("projects.mutate").is_empty());
            assert!(server.calls("projectClone.start").is_empty());
            session.state.draft.borrow_mut().query.clear();
            assert_eq!(
                pool.run_until(session.resolve_io(false))
                    .can_report_unavailable,
                step == Step::Repository,
            );
        }
    }

    #[test]
    fn picking_a_folder_after_disconnect_uses_the_same_palette_toast() {
        for step in [Step::LocalFolder, Step::CloneDestination] {
            let (mut pool, server, session) = submission_fixture(SCOPES, step);
            let environment = session.state.draft.borrow().environment.clone().unwrap();
            session.runtime.supply_test_primary_route(&environment);
            server.disconnect_sockets();
            pool.run_until_stalled();
            let failure = pool
                .run_until(session.submit_picked_folder(0, "/tmp/picked".into()))
                .unwrap_err();
            assert_eq!(failure.title, Some("Environment unavailable"));
            assert!(
                matches!(failure.error, ClientError::InvalidPayload(body) if body == "Palette fixture is not connected.")
            );
            assert!(server.calls("projects.mutate").is_empty());
            assert!(server.calls("projectClone.start").is_empty());
        }
    }

    #[test]
    fn reconnected_environment_refuses_submission_from_the_previous_session() {
        let (mut pool, server, session) = submission_fixture(SCOPES, Step::CloneDestination);
        let environment = session.state.draft.borrow().environment.clone().unwrap();
        server.disconnect_sockets();
        pool.run_until_stalled();
        pool.run_until(session.runtime.reconnect(&environment))
            .unwrap();
        pool.run_until_stalled();
        assert!(session.endpoint(&environment).is_ok());
        for path in ["./relative", "/tmp/s04"] {
            session.state.draft.borrow_mut().query = path.into();
            let failure = pool.run_until(session.submit_for_palette(0)).unwrap_err();
            assert!(failure.title.is_none(), "{path}");
            assert!(
                matches!(failure.error, ClientError::SessionChanged),
                "{path}"
            );
        }
        assert!(server.calls("projectClone.start").is_empty());
    }

    #[test]
    fn opening_an_already_added_folder_has_its_own_toast_title() {
        let (mut pool, server, session) = submission_fixture(SCOPES, Step::LocalFolder);
        let environment = session.state.draft.borrow().environment.clone().unwrap();
        let generation = session.generation(&environment).unwrap();
        let store = session.runtime.store();
        let erase_existing = || {
            store.update_shell(&environment, generation, |shell| {
                Rc::make_mut(shell.snapshot.as_mut().unwrap())
                    .projects
                    .clear();
                true
            })
        };
        let remove_during_open = server.defer_reply("projects.readFile");
        session.state.draft.borrow_mut().query = "/workspace/project".into();
        let mut run = Box::pin(session.submit_for_palette(0));
        pool.run_until_stalled();
        assert!(run.as_mut().now_or_never().is_none());
        pool.run_until_stalled();
        assert_eq!(server.calls("projects.readFile").len(), 1);
        erase_existing();
        remove_during_open
            .send(Err(
                json!({"_tag":"ProjectReadFileError","message":"Fixture read was refused."}),
            ))
            .unwrap();
        let failure = pool.run_until(run).unwrap_err();
        assert!(TS_PALETTE.contains(r#"title: "Failed to open project""#));
        assert_eq!(failure.title, Some("Failed to open project"));
        assert!(
            matches!(failure.error, ClientError::InvalidPayload(body) if body == "The project is no longer available.")
        );
        assert!(server.calls("projects.mutate").is_empty());
    }

    #[test]
    fn palette_empty_hints_cover_repository_lookup_and_unbound_relative_paths() {
        for (step, source, query, wording) in [
            (
                Step::Repository,
                "github",
                "",
                "Enter a repository path and press Enter to look it up.",
            ),
            (
                Step::LocalFolder,
                "local",
                "../tools",
                "Relative paths require an active project.",
            ),
        ] {
            let (mut pool, server, session) = submission_fixture(SCOPES, step);
            server.reply(
                "filesystem.browse",
                Ok(json!({"parentPath": "/tmp", "entries": []})),
            );
            session.state.draft.borrow_mut().source = source.into();
            session.set_query(query.into()).expect("set palette query");
            let view = pool.run_until(session.resolve_io(true));
            assert!(server.calls("filesystem.browse").is_empty());
            assert!(TS_PALETTE.contains(wording));
            assert_eq!(view.empty_message, Some(Label::key(wording)));
            assert!(!view.can_submit);
            assert!(!view.can_report_unavailable);
            assert!(view.groups.iter().all(|group| group.items.is_empty()));
            if step == Step::LocalFolder {
                session
                    .set_query("/tmp/tools".into())
                    .expect("set absolute path");
                pool.run_until(session.resolve_io(true));
                assert_eq!(server.calls("filesystem.browse").len(), 1);
            }
        }
    }

    #[test]
    fn create_folder_hint_requires_permission_to_add_a_project() {
        for (scopes, can_add) in [
            (SCOPES, true),
            (&["orchestration:read", "filesystem:read"][..], false),
        ] {
            let (mut pool, server, session) = submission_fixture(scopes, Step::LocalFolder);
            server.reply(
                "filesystem.browse",
                Ok(json!({"parentPath": "/", "entries": []})),
            );
            session.set_query("/new-folder".into()).expect("set path");
            let view = pool.run_until(session.resolve_io(true));
            assert_eq!(server.calls("filesystem.browse").len(), 1);
            assert_eq!(view.can_submit, can_add);
            assert!(view.groups.iter().all(|group| group.items.is_empty()));
            let hint = Label::key("Press Enter to create this folder and add it as a project.");
            assert_eq!(view.empty_message, can_add.then_some(hint));
        }
    }

    #[test]
    fn source_rows_show_the_typescript_description_even_before_provider_setup() {
        let (mut pool, _, session) = submission_fixture(SCOPES, Step::Sources);
        session.state.draft.borrow_mut().query.clear();
        let view = pool.run_until(session.resolve_io(false));
        for (id, title, description) in [
            (
                "source:github",
                "GitHub repository",
                "Clone GitHub owner/repo",
            ),
            (
                "source:forgejo",
                "Forgejo / Gitea repository",
                "Clone Forgejo / Gitea owner/repo",
            ),
        ] {
            let item = view
                .groups
                .iter()
                .flat_map(|group| &group.items)
                .find(|item| item.id == id)
                .unwrap();
            assert_eq!(item.title, Label::key(title));
            assert_eq!(item.description, Some(Label::key(description)));
            assert!(item.disabled && item.setup_required);
        }
    }

    #[test]
    fn clone_submission_requires_both_scopes_before_starting_a_write() {
        for scope in ["orchestration:operate", "source-control:write"] {
            let (mut pool, server, session) =
                submission_fixture(&["orchestration:read", scope], Step::CloneDestination);
            let failure = pool.run_until(session.submit_for_palette(0)).unwrap_err();
            assert_eq!(failure.title, Some("Clone unavailable"), "{scope}");
            assert!(server.calls("projectClone.start").is_empty());
        }
    }

    #[test]
    fn picker_cannot_submit_a_native_folder_to_a_remote_environment() {
        let (mut pool, server, session) = submission_fixture(
            &["orchestration:read", "orchestration:operate"],
            Step::LocalFolder,
        );
        let failure = pool
            .run_until(session.submit_picked_folder(0, "/tmp/s04".into()))
            .unwrap_err();
        assert!(matches!(failure.error, ClientError::SessionChanged));
        assert!(server.calls("projects.mutate").is_empty());
    }

    #[test]
    fn an_unbound_unavailable_environment_uses_the_palette_title_and_label() {
        let (mut pool, server, session) = submission_fixture(
            &["orchestration:read", "orchestration:operate"],
            Step::LocalFolder,
        );
        session.state.selected_session.borrow_mut().take();
        server.disconnect_sockets();
        pool.run_until_stalled();
        let failure = pool.run_until(session.submit_for_palette(0)).unwrap_err();
        assert_eq!(failure.title, Some("Environment unavailable"));
        assert!(
            matches!(failure.error, ClientError::InvalidPayload(message) if message == "Palette fixture is not connected.")
        );
        assert!(server.calls("projects.mutate").is_empty());
    }

    #[test]
    fn repository_placeholders_use_the_typescript_provider_hints() {
        let repository_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .unwrap();
        for kind in [
            "github",
            "cursor-origin",
            "gitlab",
            "gitcafe",
            "forgejo",
            "bitbucket",
            "azure-devops",
        ] {
            let definition = std::fs::read_to_string(repository_root.join(format!(
                "packages/source-control-{kind}/src/shared/definition.ts"
            )))
            .unwrap();
            let field = |prefix| {
                definition
                    .lines()
                    .find_map(|line| line.trim_start().strip_prefix(prefix)?.strip_suffix("\","))
                    .unwrap()
            };
            let label = field("pickerLabel: \"");
            let hint = field("repositoryPathHint: \"");
            assert_eq!(
                repository_placeholder(kind),
                Label::key(&format!("Enter {label} repository ({hint})"))
            );
        }
    }

    #[test]
    fn palette_submission_titles_and_bodies_follow_the_failing_stage() {
        use Step::*;
        let rejected = || ClientError::Rejected {
            message: "Request rejected.".into(),
            detail: None,
        };
        let denied = || ClientError::PermissionDenied {
            method: "test".into(),
        };
        for message in [
            "This connection cannot add projects.",
            "This connection needs permission to write source control and add projects.",
            "An error occurred.",
        ] {
            assert!(TS_PALETTE.contains(&format!("{message:?}")));
        }
        assert!(
            TS_PALETTE.contains(
                r#"${environment?.label ?? "The selected environment"} is not connected."#
            )
        );
        let incomplete = "Enter the full owner/repository name.";
        let ts_operations = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../packages/client-runtime/src/operations/projects.ts"
        ));
        assert!(ts_operations.contains(&format!(
            "INCOMPLETE_GITHUB_OWNER_REPOSITORY_MESSAGE = {incomplete:?}"
        )));
        let cases = [
            (
                Repository,
                rejected(),
                "Repository lookup failed",
                "Request rejected.",
            ),
            (
                Repository,
                ClientError::InvalidPayload(
                    operations::github_incomplete_owner_repository_message("github", "owner/")
                        .unwrap()
                        .into(),
                ),
                "Repository name incomplete",
                incomplete,
            ),
            (
                LocalFolder,
                ClientError::Disconnected,
                "Environment unavailable",
                "Fixture host is not connected.",
            ),
            (
                LocalFolder,
                denied(),
                "Cannot add project",
                "This connection cannot add projects.",
            ),
            (
                LocalFolder,
                rejected(),
                "Failed to add project",
                "Request rejected.",
            ),
            (
                CloneDestination,
                denied(),
                "Clone unavailable",
                "This connection needs permission to write source control and add projects.",
            ),
            (
                CloneDestination,
                rejected(),
                "Clone failed",
                "Request rejected.",
            ),
        ];
        for (step, error, title, message) in cases {
            assert!(TS_PALETTE.contains(&format!("title: {title:?}")));
            let failure = SubmitFailure::for_step(step, error, Some("Fixture host"));
            assert_eq!(failure.title, Some(title));
            match failure.error {
                ClientError::InvalidPayload(body) => assert_eq!(body, message),
                error => assert_eq!(error.to_string(), message),
            }
        }
        for error in [ClientError::SessionChanged, ClientError::DeliveryUnknown] {
            let wording = error.to_string();
            let failure = SubmitFailure::for_step(CloneDestination, error, None);
            assert!(failure.title.is_none());
            assert_eq!(failure.error.to_string(), wording);
        }
    }

    #[test]
    fn provider_rejection_uses_the_typescript_error_message() {
        let error = RpcCallError::Rejected(vec![json!({
            "_tag": "SourceControlRepositoryError",
            "provider": "github",
            "operation": "lookup",
            "detail": "Repository unavailable."
        })]);
        assert_eq!(
            source_control_rejection(error).to_string(),
            "Source control repository operation lookup failed for github: Repository unavailable."
        );
    }
}
