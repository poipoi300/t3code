//! Cross-machine project clone and the client-mediated relay of selected ignored files.
use std::rc::Rc;

use crate::workspace::ignored_files::{INVALID_COPY_PATH, is_project_relative_copy_path};
use futures::{FutureExt, StreamExt, future::join_all, stream::LocalBoxStream};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    base_schemas::TrimmedNonEmptyString,
    project::{ProjectReadFileInput, ProjectWriteFileInput},
    project_clone::{ProjectClonePhase, ProjectCloneStartInput},
    rpc::{WsProjectCloneStartRpc, WsProjectsReadFileRpc, WsProjectsWriteFileRpc},
};

use crate::{
    ClientError,
    composition::{ClientRuntime, project_clones::project_write_error},
    connection::Phase,
    navigation::ignored_selection::IgnoredFilesSession,
    operations::{allocate_command_id, get_clone_destination_path, get_clone_directory_path},
    platform::Platform,
    rpc::RpcEndpoint,
    services::sessions::SessionBoundAction,
    types::{EnvironmentId, ProjectId},
    workspace::{ProjectKey, project_ops::paths},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloneProtocol {
    Ssh,
    Https,
}

impl CloneProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::Https => "https",
        }
    }
}

pub(crate) struct CloneUrl<'a> {
    protocol: CloneProtocol,
    pub host: &'a str,
    pub path: &'a str,
    custom_port: bool,
    scp: bool,
}

const JS_LINE_TERMINATORS: [char; 4] = ['\r', '\n', '\u{2028}', '\u{2029}'];

fn js_space(c: char) -> bool {
    t3_contracts::wire::trim_js(c.encode_utf8(&mut [0; 4])).is_empty()
}

fn bracketed_host(value: &str) -> Option<(&str, &str)> {
    let inner = value.strip_prefix('[')?.split_once(']')?.0;
    if inner.is_empty() || inner.contains(['@', '/']) || inner.contains(js_space) {
        return None;
    }
    Some(value.split_at(inner.len() + 2))
}

fn uri_host(value: &str) -> Option<(&str, bool)> {
    let port = |suffix: &str| {
        if suffix.is_empty() {
            Some(false)
        } else {
            let digits = suffix.strip_prefix(':')?;
            (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(true)
        }
    };
    if let Some((host, custom_port)) =
        bracketed_host(value).and_then(|(host, suffix)| Some((host, port(suffix)?)))
    {
        return Some((host, custom_port));
    }
    let (host, suffix) = value.split_at(value.find(':').unwrap_or(value.len()));
    (!host.is_empty()).then_some((host, port(suffix)?))
}

fn scp_host_and_path(value: &str) -> Option<(&str, &str)> {
    let split = bracketed_host(value).or_else(|| {
        let (host, rest) = value.split_at(value.find(':')?);
        (!host.is_empty() && !host.contains(['/', '[', ']']) && !host.contains(js_space))
            .then_some((host, rest))
    })?;
    let path = split.1.strip_prefix(':')?;
    (!path.is_empty() && !path.starts_with('/') && !path.contains(JS_LINE_TERMINATORS))
        .then_some((split.0, path))
}

pub(crate) fn parse_clone_url(url: &str) -> Option<CloneUrl<'_>> {
    let url = t3_contracts::wire::trim_js(url);
    for (scheme, protocol) in [
        ("ssh://", CloneProtocol::Ssh),
        ("https://", CloneProtocol::Https),
        ("http://", CloneProtocol::Https),
    ] {
        let Some(rest) = url.strip_prefix(scheme) else {
            continue;
        };
        let (authority, path) = rest.split_once('/')?;
        if path.is_empty() || authority.contains(js_space) || path.contains(JS_LINE_TERMINATORS) {
            return None;
        }
        let (host, custom_port) = uri_host(authority.rsplit('@').next()?)?;
        return Some(CloneUrl {
            protocol,
            host,
            path,
            custom_port,
            scp: false,
        });
    }
    // The optional userinfo is tried first, then the host may itself contain '@'.
    let (host, path) = url
        .split_once('@')
        .filter(|(user, _)| !user.is_empty() && !user.contains('/') && !user.contains(js_space))
        .and_then(|(_, rest)| scp_host_and_path(rest))
        .or_else(|| scp_host_and_path(url))?;
    Some(CloneUrl {
        protocol: CloneProtocol::Ssh,
        host,
        path,
        custom_port: false,
        scp: true,
    })
}

pub fn clone_url_protocol(url: &str) -> Option<CloneProtocol> {
    Some(parse_clone_url(url)?.protocol)
}

pub fn clone_url_for_protocol(url: &str, protocol: CloneProtocol) -> Option<String> {
    let parsed = parse_clone_url(url)?;
    if parsed.protocol == protocol {
        return Some(t3_contracts::wire::trim_js(url).into());
    }
    if parsed.custom_port {
        return None;
    }
    let CloneUrl {
        host, path, scp, ..
    } = parsed;
    if host.eq_ignore_ascii_case("ssh.dev.azure.com") && protocol == CloneProtocol::Https {
        let ["v3", organization, team, repository] = path.split('/').collect::<Vec<_>>()[..] else {
            return None;
        };
        if [organization, team, repository]
            .iter()
            .any(|p| p.is_empty() || p.contains(['?', '#']))
        {
            return None;
        }
        return Some(format!(
            "https://dev.azure.com/{organization}/{team}/_git/{repository}"
        ));
    }
    if host.eq_ignore_ascii_case("dev.azure.com") && protocol == CloneProtocol::Ssh {
        let [organization, team, "_git", repository] = path.split('/').collect::<Vec<_>>()[..]
        else {
            return None;
        };
        if [organization, team, repository]
            .iter()
            .any(|p| p.is_empty() || p.contains(['?', '#']))
        {
            return None;
        }
        return Some(format!(
            "git@ssh.dev.azure.com:v3/{organization}/{team}/{repository}"
        ));
    }
    match protocol {
        CloneProtocol::Ssh => {
            for (index, byte) in path.bytes().enumerate() {
                if byte == b'%'
                    && !path
                        .as_bytes()
                        .get(index + 1..index + 3)
                        .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
                {
                    return None;
                }
            }
            let path = percent_encoding::percent_decode_str(path)
                .decode_utf8()
                .ok()?;
            Some(format!("git@{host}:{path}"))
        }
        CloneProtocol::Https if scp => {
            let path = path
                .split('/')
                .map(crate::navigation::encode_component)
                .collect::<Vec<_>>()
                .join("/");
            Some(format!("https://{host}/{path}"))
        }
        CloneProtocol::Https => Some(format!("https://{host}/{path}")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineTarget {
    pub environment: EnvironmentId,
    pub label: String,
    pub default_path: String,
    windows: bool,
    session: SessionBoundAction<EnvironmentId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceProject {
    pub key: ProjectKey,
    pub name: String,
    pub label: String,
    pub title: String,
    pub path: String,
    pub remote_url: String,
    pub can_list_files: bool,
    subdirectory: String,
}

#[derive(Clone)]
pub struct MachineClone<P: Platform + Clone + 'static> {
    client: ClientRuntime<P>,
    platform: P,
    source: SourceProject,
    source_session: SessionBoundAction<ProjectKey>,
    ignored: IgnoredFilesSession<P>,
}

pub struct StartedClone {
    pub project: ProjectKey,
    pub copy: Option<CopyAfterClone>,
}

pub struct CopyAfterClone {
    pub target_label: String,
    pub run: futures::future::LocalBoxFuture<'static, Vec<String>>,
}

impl<P: Platform + Clone + 'static> MachineClone<P> {
    pub fn new(
        client: ClientRuntime<P>,
        platform: P,
        key: ProjectKey,
    ) -> Result<Self, ClientError> {
        let source = source_project(&client, &key).ok_or(ClientError::SessionChanged)?;
        let source_session = client
            .bind_action(&key.environment, key.clone())
            .map_err(|_| ClientError::SessionChanged)?;
        let ignored = client.ignored_files(key);
        Ok(Self {
            client,
            platform,
            source,
            source_session,
            ignored,
        })
    }

    pub fn source(&self) -> &SourceProject {
        &self.source
    }

    pub fn source_exists(&self) -> bool {
        self.client
            .new_threads()
            .projects()
            .iter()
            .any(|project| project.key() == self.source.key)
    }

    pub fn ignored(&self) -> IgnoredFilesSession<P> {
        self.ignored.clone()
    }

    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        let settings = self.client.settings();
        futures::stream::select(
            self.client.store().subscribe().map(|_| ()),
            futures::stream::select(self.client.changes(), settings.changes()),
        )
        .boxed_local()
    }

    pub fn targets(&self) -> Vec<MachineTarget> {
        targets(&self.client, &self.source)
    }

    pub async fn start(
        &self,
        target: MachineTarget,
        remote: String,
        path: String,
    ) -> Result<StartedClone, ClientError> {
        self.start_with_silencer(target, remote, path, |_| {}).await
    }

    pub async fn start_with_silencer(
        &self,
        target: MachineTarget,
        remote: String,
        path: String,
        silence: impl Fn(&ProjectKey),
    ) -> Result<StartedClone, ClientError> {
        let path = t3_contracts::wire::trim_js(&path);
        if path.is_empty() {
            return Err(ClientError::InvalidPayload(
                "Choose a folder on the other machine.".into(),
            ));
        }
        self.check_target(&target)?;
        let source_endpoint = self.source_endpoint()?;
        if self.source.can_list_files && self.ignored.base_loading() {
            return Err(ClientError::Cancelled);
        }
        let windows = self.ignored.uses_windows_paths() || target.windows;
        let files = join_all(self.ignored.selected().into_iter().map(|file| {
            let endpoint = source_endpoint.clone();
            let cwd = TrimmedNonEmptyString(self.source.path.clone());
            async move {
                let name = file.path.0;
                let result = read_copy_file(&endpoint, cwd, &name, windows).await;
                (name, result)
            }
        }))
        .await;
        self.source_endpoint()?;
        let endpoint = self.check_target(&target)?;
        let project_id = ProjectId(allocate_command_id(&self.platform, None)?.0);
        let requested = ProjectKey {
            environment: target.environment.clone(),
            project: project_id.clone(),
        };
        let clones = self.client.watch_project_clones(&target.environment);
        silence(&requested);
        let result = endpoint
            .command::<WsProjectCloneStartRpc>(ProjectCloneStartInput {
                project_id,
                title: self.source.title.clone().into(),
                created_at: t3_contracts::WireDateTime(crate::time::iso_from_epoch_ms(
                    self.platform.now_epoch_ms(),
                )),
                provider: None,
                repository: None,
                remote_url: Some(Some(remote.into())),
                destination_path: path.into(),
                protocol: None,
            })
            .await
            .map_err(project_write_error)?;
        let project = ProjectKey {
            project: result.project_id,
            environment: requested.environment.clone(),
        };
        if project != requested {
            silence(&project);
        }
        let copy = (!files.is_empty()).then(|| {
            let client = self.client.clone();
            let key = project.clone();
            let label = target.label.clone();
            let subdirectory = self.source.subdirectory.clone();
            let run = async move {
                finish_copy(client, key, target, result.cwd, subdirectory, files, clones).await
            }
            .boxed_local();
            CopyAfterClone {
                target_label: label,
                run,
            }
        });
        Ok(StartedClone { project, copy })
    }

    pub async fn open_draft(
        &self,
        project: ProjectKey,
        draft_id: Option<String>,
    ) -> Result<Option<String>, ClientError> {
        let binding = self
            .client
            .bind_action(&project.environment, project.clone())
            .map_err(|_| ClientError::SessionChanged)?;
        let mut changes = self
            .client
            .store()
            .subscribe_environment(&project.environment);
        let timeout = self.platform.sleep(3_000);
        futures::pin_mut!(timeout);
        loop {
            binding.check(&self.client, Some(&project))?;
            if self
                .client
                .new_threads()
                .projects()
                .iter()
                .any(|item| item.key() == project)
            {
                break;
            }
            match futures::future::select(changes.next(), timeout.as_mut()).await {
                futures::future::Either::Left((Some(_), _)) => {}
                futures::future::Either::Left((None, _)) => {
                    return Err(ClientError::SessionChanged);
                }
                futures::future::Either::Right(_) => {
                    return Err(ClientError::Rejected {
                        message: "It will appear in the sidebar once this client catches up."
                            .into(),
                        detail: None,
                    });
                }
            }
        }
        let threads = self.client.new_threads();
        if let Some(id) = draft_id
            && self.client.draft_project_key(&id).as_ref() == Some(&self.source.key)
            && threads.move_unpromoted_project(&id, &project).await?
        {
            return Ok(None);
        }
        threads.open_project(project, None, None).await.map(Some)
    }

    fn source_endpoint(&self) -> Result<crate::rpc::SessionEndpoint, ClientError> {
        let current = source_project(&self.client, &self.source.key).filter(|project| {
            project.path == self.source.path && project.remote_url == self.source.remote_url
        });
        self.source_session
            .endpoint(&self.client, current.as_ref().map(|p| &p.key))
    }

    fn check_target(
        &self,
        target: &MachineTarget,
    ) -> Result<crate::rpc::SessionEndpoint, ClientError> {
        let current = self
            .targets()
            .into_iter()
            .find(|candidate| candidate.environment == target.environment);
        target.session.endpoint(
            &self.client,
            current.as_ref().map(|current| &current.environment),
        )
    }
}

type ReadFile = (String, Result<String, String>);

async fn read_copy_file(
    endpoint: &impl RpcEndpoint,
    cwd: TrimmedNonEmptyString,
    path: &str,
    windows: bool,
) -> Result<String, String> {
    if !is_project_relative_copy_path(path, windows) {
        return Err(INVALID_COPY_PATH.into());
    }
    let file = endpoint
        .call::<WsProjectsReadFileRpc>(ProjectReadFileInput {
            cwd,
            relative_path: path.into(),
            allow_missing: None,
        })
        .await
        .map_err(copy_failure_message)?;
    if file.truncated {
        return Err("Too large to copy.".into());
    }
    Ok(file.contents)
}

fn copy_failure_message(error: ClientError) -> String {
    match error {
        ClientError::Rejected { message, .. } | ClientError::ServerPermissionDenied(message) => {
            message
        }
        ClientError::SessionChanged | ClientError::DeliveryUnknown => error.to_string(),
        _ => "An error occurred.".into(),
    }
}

fn pending_copy_failures(files: Vec<ReadFile>) -> Vec<String> {
    files
        .into_iter()
        .map(|(path, _)| format!("{path}: {}", ClientError::SessionChanged))
        .collect()
}

async fn finish_copy<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    project: ProjectKey,
    target: MachineTarget,
    cwd: TrimmedNonEmptyString,
    subdirectory: String,
    files: Vec<ReadFile>,
    mut clones: LocalBoxStream<'static, Rc<t3_contracts::project_clone::ProjectCloneListEvent>>,
) -> Vec<String> {
    let mut seen = false;
    let mut connections = client.changes();
    loop {
        futures::select_biased! {
            change = connections.next().fuse() => {
                if change.is_none() || !target.session.is_current(&client, &target.environment) {
                    return pending_copy_failures(files);
                }
            }
            frame = clones.next().fuse() => {
                let Some(frame) = frame else { return pending_copy_failures(files) };
                match frame.iter().find(|clone| clone.project_id == project.project) {
                    Some(clone) if clone.phase == ProjectClonePhase::Done => break,
                    Some(_) => seen = true,
                    None if seen => return Vec::new(),
                    None => {}
                }
            }
        }
    }
    let mut failed = Vec::new();
    for (path, file) in files {
        let result = async {
            let contents = file?;
            let endpoint = target
                .session
                .endpoint(&client, Some(&target.environment))
                .map_err(copy_failure_message)?;
            let relative_path = if subdirectory.is_empty() {
                path.clone()
            } else {
                format!("{subdirectory}/{path}")
            };
            if !is_project_relative_copy_path(&path, target.windows)
                || !is_project_relative_copy_path(&relative_path, target.windows)
            {
                return Err(INVALID_COPY_PATH.into());
            }
            endpoint
                .command::<WsProjectsWriteFileRpc>(ProjectWriteFileInput {
                    cwd: cwd.clone(),
                    relative_path,
                    contents,
                })
                .await
                .map_err(project_write_error)
                .map_err(copy_failure_message)?;
            Ok::<_, String>(())
        }
        .await;
        if let Err(error) = result {
            failed.push(format!("{path}: {error}"));
        }
    }
    failed
}

pub fn machine_targets<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    project: &ProjectKey,
) -> Vec<MachineTarget> {
    source_project(client, project).map_or_else(Vec::new, |source| targets(client, &source))
}

fn targets<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    source: &SourceProject,
) -> Vec<MachineTarget> {
    let mut existing = vec![source.key.environment.clone()];
    if let Some(group) = client.settings().groups().into_iter().find(|group| {
        group.members.iter().any(|member| {
            member.id == source.key.project && member.environment_id == source.key.environment
        })
    }) {
        existing.extend(
            group
                .members
                .into_iter()
                .map(|member| member.environment_id),
        );
    }
    let store = client.store().snapshot();
    let mut targets: Vec<_> = client
        .environments()
        .into_iter()
        .filter_map(|entry| {
            if existing.contains(&entry.id) || entry.state.phase != Phase::Connected {
                return None;
            }
            let live = client.client(&entry.id)?.live_store_endpoint()?.1;
            if live.grants_scope(AuthEnvironmentScope::SourceControlWrite) != Some(true) {
                return None;
            }
            let config = store.environments.get(&entry.id)?.config.as_ref()?;
            let base = paths::ensure_browse_directory_path(
                config.settings.add_project_base_directory.0.trim(),
            );
            let base = if base.is_empty() { "~/" } else { &base };
            let directory = get_clone_directory_path(
                &source.remote_url,
                config.settings.ghq_clone_layout,
                None,
            );
            let default_path = get_clone_destination_path(base, Some(&directory));
            let session = client.bind_action(&entry.id, entry.id.clone()).ok()?;
            Some(MachineTarget {
                environment: entry.id,
                label: entry.label,
                default_path,
                windows: config.environment.platform.os
                    == t3_contracts::environment::ExecutionEnvironmentPlatformOs::Windows,
                session,
            })
        })
        .collect();
    targets.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.environment.cmp(&b.environment))
    });
    targets
}

fn source_project<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    key: &ProjectKey,
) -> Option<SourceProject> {
    let snapshot = client.store().snapshot();
    let state = snapshot.environments.get(&key.environment)?;
    let project = state
        .shell
        .snapshot
        .as_ref()?
        .projects
        .iter()
        .find(|project| project.id == key.project)?;
    let repository = project.repository_identity.as_ref()?.as_ref()?;
    let remote = repository
        .origin
        .as_ref()
        .and_then(|origin| origin.remote_url.as_ref())
        .unwrap_or(&repository.locator.remote_url);
    Some(SourceProject {
        key: key.clone(),
        name: repository
            .display_name
            .as_ref()
            .unwrap_or(&project.title)
            .0
            .clone(),
        label: client
            .environments()
            .into_iter()
            .find(|environment| environment.id == key.environment)
            .map_or_else(|| "This machine".into(), |environment| environment.label),
        title: project.title.0.clone(),
        path: project.workspace_root.0.clone(),
        remote_url: remote.0.clone(),
        can_list_files: state.config.as_ref().is_some_and(|config| {
            config.environment.capabilities.ignored_file_listing == Some(true)
        }),
        subdirectory: project_subdirectory(
            repository.root_path.as_ref().map(|root| root.0.as_str()),
            &project.workspace_root.0,
        ),
    })
}

fn project_subdirectory(root: Option<&str>, workspace: &str) -> String {
    root.and_then(|root| workspace.strip_prefix(root.trim_end_matches(['/', '\\'])))
        .and_then(|rest| rest.strip_prefix(['/', '\\']))
        .map_or_else(String::new, |rest| rest.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ClientStore,
        composition::Spawner,
        testing::{
            CallKind,
            environment::{EnvironmentPlatform, FakeEnvironment, shell},
        },
    };
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use serde_json::json;
    use std::cell::RefCell;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    struct Fixture {
        pool: LocalPool,
        source: FakeEnvironment,
        target: FakeEnvironment,
        transfer: MachineClone<EnvironmentPlatform>,
    }

    fn fixture() -> Fixture {
        fixture_with_listing(true)
    }

    fn fixture_with_listing(load_listing: bool) -> Fixture {
        fixture_with_copy_paths(
            load_listing,
            "linux",
            "linux",
            json!([
                {"path":".env","byteLength":5},{"path":"private.txt","byteLength":5}
            ]),
        )
    }

    fn fixture_with_copy_paths(
        load_listing: bool,
        source_os: &str,
        target_os: &str,
        files: serde_json::Value,
    ) -> Fixture {
        let mut pool = LocalPool::new();
        let executor = pool.spawner();
        let spawn: Spawner =
            Rc::new(move |future| executor.spawn_local(future).expect("fixture task"));
        let source = FakeEnvironment::at_origin("source", "https://127.0.0.1", spawn.clone());
        let target = FakeEnvironment::at_origin("target", "https://localhost", spawn.clone());
        source.set_permissions(&[
            "orchestration:read",
            "filesystem:read",
            "source-control:write",
        ]);
        let read_only = FakeEnvironment::at_origin("read-only", "https://127.0.0.2", spawn.clone());
        read_only.set_permissions(&["orchestration:read"]);
        target.set_permissions(&[
            "orchestration:read",
            "orchestration:operate",
            "source-control:write",
            "filesystem:write",
        ]);
        target.edit_config(|config| config["environment"]["platform"]["os"] = json!(target_os));
        source.edit_config(|config| {
            config["environment"]["platform"]["os"] = json!(source_os);
            config["environment"]["capabilities"]["ignoredFileListing"] = json!(true);
            config["environment"]["capabilities"]["ignoredFileSearch"] = json!(true);
        });
        for method in ["projects.listIgnoredFiles", "projects.readFile"] {
            source.register(method, CallKind::Unary);
        }
        for method in ["projectClone.start", "projects.writeFile"] {
            target.register(method, CallKind::Unary);
        }
        target.register("subscribeProjectClones", CallKind::Stream);
        let mut projects = shell(&[]);
        projects["projects"][0]["workspaceRoot"] = json!("/workspace/repo/packages/app");
        projects["projects"][0]["repositoryIdentity"] = json!({
            "canonicalKey":"localhost/team/repo",
            "locator":{"source":"git-remote","remoteName":"origin","remoteUrl":"https://localhost/team/repo.git"},
            "rootPath":"/workspace/repo",
        });
        source.set_shell(projects);
        target.set_shell(json!({"schemaVersion":1,"snapshotSequence":1,"threads":[],"archivedThreads":[],"projects":[]}));
        source.reply(
            "projects.listIgnoredFiles",
            Ok(json!({
                "files":files,
                "truncated":false
            })),
        );
        let client = ClientRuntime::new(
            source
                .platform()
                .with_environment(&target)
                .with_environment(&read_only),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let environment = pool
            .run_until(client.pair(source.pairing()))
            .expect("pair source");
        pool.run_until(client.pair(target.pairing()))
            .expect("pair target");
        pool.run_until(client.pair(read_only.pairing()))
            .expect("pair read-only machine");
        pool.run_until_stalled();
        let transfer = client
            .machine_clone(ProjectKey {
                environment,
                project: "project".into(),
            })
            .expect("transfer");
        if load_listing {
            let mut ignored = transfer.ignored.watch();
            pool.run_until(async {
                loop {
                    let view = ignored.next().await.expect("ignored files");
                    if !view.loading {
                        assert!(view.error.is_none());
                        break;
                    }
                }
            });
        }
        Fixture {
            pool,
            source,
            target,
            transfer,
        }
    }

    fn clone_frame(phase: &str, percent: u8) -> serde_json::Value {
        json!([{
            "projectId":"reused","remoteUrl":"https://localhost/team/repo.git",
            "destinationPath":"/projects/repo","repository":null,"phase":phase,
            "stage":"checkout","percent":percent,"detail":null,"error":null,
            "startedAt":"2026-01-01T00:00:00.000Z","endedAt":null,"sequence":u64::from(percent)
        }])
    }

    fn prepare_clone(source: &FakeEnvironment, target: &FakeEnvironment, truncated: bool) {
        source.reply(
            "projects.readFile",
            Ok(json!({"relativePath":".env","contents":"KEY=x","byteLength":5,"truncated":truncated})),
        );
        target.reply("projectClone.start", Ok(json!({
            "projectId":"reused","cwd":"/projects/repo","remoteUrl":"https://localhost/team/repo.git","repository":null
        })));
    }

    const REMOTE: &str = "https://localhost/team/repo.git";
    const DESTINATION: &str = "/projects/repo";

    #[test]
    fn colon_names_copy_between_posix_machines_and_stay_off_windows_machines() {
        for (source_os, target_os) in [
            ("linux", "linux"),
            ("windows", "linux"),
            ("linux", "windows"),
        ] {
            let Fixture {
                mut pool,
                source,
                target,
                transfer,
            } = fixture_with_copy_paths(
                true,
                source_os,
                target_os,
                json!([
                    {"path":"x:y/.env","byteLength":5},{"path":"a:b","byteLength":5},
                    {"path":"X:/outside/.env","byteLength":5}
                ]),
            );
            let listed = transfer.ignored.snapshot();
            let windows_source = source_os == "windows";
            assert_eq!(
                listed.selected_count,
                usize::from(!windows_source),
                "{source_os} to {target_os}"
            );
            assert_eq!(listed.files[0].invalid_path, windows_source);
            assert_eq!(listed.files[1].invalid_path, windows_source);
            assert!(listed.files[2].invalid_path);
            if !windows_source {
                transfer.ignored.toggle_file("a:b", true).unwrap();
            }
            for path in ["x:y/.env", "a:b"] {
                source.reply(
                    "projects.readFile",
                    Ok(json!({
                        "relativePath":path,"contents":"KEY=x","byteLength":5,"truncated":false
                    })),
                );
                target.reply(
                    "projects.writeFile",
                    Ok(json!({"relativePath":format!("packages/app/{path}")})),
                );
            }
            target.reply("projectClone.start", Ok(json!({
                "projectId":"reused","cwd":"/projects/repo","remoteUrl":"https://localhost/team/repo.git","repository":null
            })));
            let frames = target.stream_updates("subscribeProjectClones");
            let machine = transfer.targets().remove(0);
            let (remote, destination) = (REMOTE.into(), DESTINATION.into());
            let started = pool
                .run_until(transfer.start(machine, remote, destination))
                .unwrap();
            let copy = started.copy;
            if windows_source {
                assert!(
                    copy.is_none(),
                    "Windows source excludes drive-relative selections"
                );
                assert!(source.calls("projects.readFile").is_empty());
            } else {
                frames.unbounded_send(clone_frame("done", 100)).unwrap();
                let failures = pool.run_until(copy.unwrap().run);
                if target_os == "windows" {
                    assert_eq!(
                        failures,
                        [
                            "x:y/.env: Path must be relative to the project.",
                            "a:b: Path must be relative to the project."
                        ]
                    );
                    assert!(source.calls("projects.readFile").is_empty());
                    assert!(target.calls("projects.writeFile").is_empty());
                } else {
                    assert!(failures.is_empty(), "{failures:?}");
                    let reads = source.calls("projects.readFile");
                    assert_eq!(
                        reads
                            .iter()
                            .map(|call| call["relativePath"].as_str().unwrap())
                            .collect::<Vec<_>>(),
                        ["x:y/.env", "a:b"]
                    );
                    let writes = target.calls("projects.writeFile");
                    assert_eq!(
                        writes
                            .iter()
                            .map(|call| call["relativePath"].as_str().unwrap())
                            .collect::<Vec<_>>(),
                        ["packages/app/x:y/.env", "packages/app/a:b"]
                    );
                }
            }
        }
    }

    #[test]
    fn nested_windows_copy_checks_the_raw_path_before_writing() {
        let Fixture {
            mut pool,
            target,
            transfer,
            ..
        } = fixture_with_copy_paths(true, "linux", "windows", json!([]));
        let machine = transfer.targets().remove(0);
        let project = ProjectKey {
            environment: machine.environment.clone(),
            project: "reused".into(),
        };
        let done = serde_json::from_value(clone_frame("done", 100)).unwrap();
        let failures = pool.run_until(finish_copy(
            transfer.client.clone(),
            project,
            machine,
            DESTINATION.into(),
            "packages/app".into(),
            vec![("a:b".into(), Ok("fixture".into()))],
            futures::stream::iter([Rc::new(done)]).boxed_local(),
        ));
        assert_eq!(failures, ["a:b: Path must be relative to the project."]);
        assert!(target.calls("projects.writeFile").is_empty());
    }

    #[test]
    fn source_location_changes_in_the_same_session_prevent_clone_start() {
        for move_workspace in [true, false] {
            let Fixture {
                mut pool,
                source,
                target,
                transfer,
            } = fixture();
            let machine = transfer.targets().remove(0);
            let read = source.defer_reply("projects.readFile");
            let mut start = Box::pin(transfer.start(machine, REMOTE.into(), DESTINATION.into()));
            assert!(start.as_mut().now_or_never().is_none());
            pool.run_until_stalled();
            assert_eq!(source.calls("projects.readFile").len(), 1);
            let store = transfer.client.store();
            let environment = &transfer.source.key.environment;
            let generation = store.snapshot().environments[environment].session;
            store.update_shell(environment, generation, |shell| {
                let project = &mut Rc::make_mut(shell.snapshot.as_mut().unwrap()).projects[0];
                if move_workspace {
                    project.workspace_root = "/workspace/repo/moved".into();
                } else {
                    project
                        .repository_identity
                        .as_mut()
                        .unwrap()
                        .as_mut()
                        .unwrap()
                        .locator
                        .remote_url = "https://localhost/team/another.git".into();
                }
                true
            });
            read.send(Ok(json!({
                "relativePath":".env","contents":"KEY=x","byteLength":5,"truncated":false
            })))
            .unwrap();
            assert!(matches!(
                pool.run_until(start),
                Err(ClientError::SessionChanged)
            ));
            assert!(target.calls("projectClone.start").is_empty());
        }
    }

    #[test]
    fn disconnect_during_write_keeps_delivery_unknown_for_first_file_and_session_changed_for_next()
    {
        let Fixture {
            mut pool,
            target,
            transfer,
            ..
        } = fixture();
        let machine = transfer.targets().remove(0);
        let project = ProjectKey {
            environment: machine.environment.clone(),
            project: "reused".into(),
        };
        let done = serde_json::from_value(clone_frame("done", 100)).unwrap();
        let _reply = target.defer_reply("projects.writeFile");
        let mut copy = Box::pin(finish_copy(
            transfer.client.clone(),
            project,
            machine,
            DESTINATION.into(),
            String::new(),
            vec![
                (".env".into(), Ok("first".into())),
                ("private.txt".into(), Ok("second".into())),
            ],
            futures::stream::iter([Rc::new(done)]).boxed_local(),
        ));
        assert!(copy.as_mut().now_or_never().is_none());
        pool.run_until_stalled();
        assert_eq!(target.calls("projects.writeFile").len(), 1);
        target.disconnect_sockets();
        pool.run_until_stalled();
        assert_eq!(
            copy.as_mut().now_or_never().unwrap(),
            [
                ".env: Connection lost. The change may not have applied.",
                "private.txt: Connection or selection changed. Review and try again.",
            ]
        );
        assert_eq!(target.calls("projects.writeFile").len(), 1);
    }

    #[test]
    fn cannot_start_while_the_base_ignored_listing_is_loading() {
        let Fixture {
            mut pool,
            source,
            target,
            transfer,
        } = fixture_with_listing(false);
        assert!(transfer.ignored.base_loading());
        let machine = transfer.targets().remove(0);
        assert!(matches!(
            pool.run_until(transfer.start(machine, REMOTE.into(), DESTINATION.into())),
            Err(ClientError::Cancelled)
        ));
        assert!(source.calls("projects.readFile").is_empty());
        assert!(target.calls("projectClone.start").is_empty());
    }

    #[test]
    fn unconfined_read_paths_stay_off_the_wire() {
        let Fixture {
            mut pool,
            source,
            transfer,
            ..
        } = fixture();
        let endpoint = transfer.source_endpoint().unwrap();
        for (path, windows) in [
            ("/x", false),
            ("a/../x", false),
            ("C:folder", true),
            ("C:/folder", false),
            ("a\\b", false),
            ("x\0y", false),
            ("a//b", false),
            ("a/./b", false),
        ] {
            assert_eq!(
                pool.run_until(read_copy_file(
                    &endpoint,
                    "/workspace/repo".into(),
                    path,
                    windows
                )),
                Err(INVALID_COPY_PATH.into()),
                "{path:?}"
            );
        }
        assert!(source.calls("projects.readFile").is_empty());
    }

    #[test]
    fn copy_reports_the_server_message_for_each_rejected_read_or_write() {
        let Fixture {
            mut pool,
            source,
            target,
            transfer,
        } = fixture();
        let endpoint = transfer.source_endpoint().unwrap();
        source.reply(
            "projects.readFile",
            Err(json!({
                "_tag":"ProjectReadFileError","message":"Read refused."
            })),
        );
        let read = pool.run_until(read_copy_file(
            &endpoint,
            "/workspace/repo".into(),
            ".env",
            false,
        ));
        assert_eq!(read, Err("Read refused.".into()));

        target.reply(
            "projects.writeFile",
            Err(json!({
                "_tag":"ProjectWriteFileError","message":"Write refused."
            })),
        );
        let machine = transfer.targets().remove(0);
        let project = ProjectKey {
            environment: machine.environment.clone(),
            project: "reused".into(),
        };
        let done = serde_json::from_value(clone_frame("done", 100)).unwrap();
        let failures = pool.run_until(finish_copy(
            transfer.client.clone(),
            project,
            machine,
            DESTINATION.into(),
            String::new(),
            vec![
                (".env".into(), read),
                ("private.txt".into(), Ok("fixture".into())),
            ],
            futures::stream::iter([Rc::new(done)]).boxed_local(),
        ));
        assert_eq!(
            failures,
            [".env: Read refused.", "private.txt: Write refused."]
        );
        assert_eq!(target.calls("projects.writeFile").len(), 1);
    }

    #[test]
    fn unconfined_destination_subdirectory_cannot_be_written() {
        let Fixture {
            mut pool,
            target,
            transfer,
            ..
        } = fixture();
        let machine = transfer.targets().remove(0);
        let project = ProjectKey {
            environment: machine.environment.clone(),
            project: "reused".into(),
        };
        let done = serde_json::from_value(clone_frame("done", 100)).unwrap();
        let failures = pool.run_until(finish_copy(
            transfer.client.clone(),
            project,
            machine,
            DESTINATION.into(),
            "../outside".into(),
            vec![(".env".into(), Ok("fixture".into()))],
            futures::stream::iter([Rc::new(done)]).boxed_local(),
        ));
        assert_eq!(failures, [format!(".env: {INVALID_COPY_PATH}")]);
        assert!(target.calls("projects.writeFile").is_empty());
    }

    #[test]
    fn silence_covers_the_requested_project_before_send_and_the_reused_project_on_reply() {
        let Fixture {
            mut pool,
            source,
            target,
            transfer,
        } = fixture();
        prepare_clone(&source, &target, false);
        let machine = transfer.targets().remove(0);
        let silenced = RefCell::new(Vec::new());
        let started = pool
            .run_until(transfer.start_with_silencer(
                machine,
                REMOTE.into(),
                DESTINATION.into(),
                |key| {
                    silenced
                        .borrow_mut()
                        .push((target.calls("projectClone.start").len(), key.clone()));
                },
            ))
            .unwrap();
        let requested = target.calls("projectClone.start")[0]["projectId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            silenced.into_inner(),
            [
                (
                    0,
                    ProjectKey {
                        environment: started.project.environment.clone(),
                        project: requested.into()
                    }
                ),
                (1, started.project),
            ]
        );
    }

    #[test]
    fn sibling_workspace_is_not_a_repository_subdirectory() {
        assert_eq!(
            project_subdirectory(Some("/code/repo"), "/code/repo-old/app"),
            ""
        );
        assert_eq!(
            project_subdirectory(Some("/code/repo/"), "/code/repo/app"),
            "app"
        );
    }

    #[test]
    fn machine_targets_exclude_source_and_machines_without_write_scope_or_connection() {
        let Fixture {
            mut pool,
            target,
            transfer,
            ..
        } = fixture();
        let environments: Vec<_> = transfer
            .targets()
            .into_iter()
            .map(|target| target.environment.0)
            .collect();
        assert_eq!(environments, ["target"]);
        let mut ungrouped = transfer.source().clone();
        ungrouped.key.project = "project-with-no-sidebar-group".into();
        assert_eq!(
            targets(&transfer.client, &ungrouped)
                .into_iter()
                .map(|target| target.environment.0)
                .collect::<Vec<_>>(),
            ["target"]
        );
        target.disconnect_sockets();
        pool.run_until_stalled();
        assert!(transfer.targets().is_empty());
    }

    #[test]
    fn copying_waits_for_done_and_reports_truncated_reads() {
        let Fixture {
            mut pool,
            source,
            target,
            transfer,
        } = fixture();
        prepare_clone(&source, &target, true);
        let frames = target.stream_updates("subscribeProjectClones");
        let machine = transfer.targets().remove(0);
        let started = pool
            .run_until(transfer.start(machine, REMOTE.into(), DESTINATION.into()))
            .unwrap();
        let mut copy = started.copy.unwrap().run;
        frames.unbounded_send(clone_frame("running", 50)).unwrap();
        pool.run_until_stalled();
        assert!(
            copy.as_mut().now_or_never().is_none(),
            "copy waits even on a matching running frame"
        );
        frames.unbounded_send(clone_frame("done", 100)).unwrap();
        assert_eq!(pool.run_until(copy), [".env: Too large to copy."]);
        assert!(target.calls("projects.writeFile").is_empty());
    }

    #[test]
    fn disconnect_after_clone_start_reports_pending_files() {
        let Fixture {
            mut pool,
            source,
            target,
            transfer,
        } = fixture();
        prepare_clone(&source, &target, false);
        let machine = transfer.targets().remove(0);
        let started = pool
            .run_until(transfer.start(machine, REMOTE.into(), DESTINATION.into()))
            .unwrap();
        let mut copy = started.copy.unwrap().run;
        assert!(copy.as_mut().now_or_never().is_none());
        target.disconnect_sockets();
        pool.run_until_stalled();
        assert_eq!(
            copy.as_mut().now_or_never(),
            Some(vec![format!(".env: {}", ClientError::SessionChanged)])
        );
        assert!(target.calls("projects.writeFile").is_empty());
    }

    #[test]
    fn ended_clone_feed_reports_pending_files() {
        let Fixture {
            mut pool,
            target,
            transfer,
            ..
        } = fixture();
        let machine = transfer.targets().remove(0);
        let project = ProjectKey {
            environment: machine.environment.clone(),
            project: "reused".into(),
        };
        let failures = pool.run_until(finish_copy(
            transfer.client.clone(),
            project,
            machine,
            DESTINATION.into(),
            String::new(),
            vec![(".env".into(), Ok("KEY=x".into()))],
            futures::stream::empty().boxed_local(),
        ));
        assert_eq!(failures, [format!(".env: {}", ClientError::SessionChanged)]);
        assert!(target.calls("projects.writeFile").is_empty());
    }

    #[test]
    fn source_change_during_reads_prevents_clone_start() {
        let Fixture {
            mut pool,
            source,
            target,
            transfer,
        } = fixture();
        let reply = source.defer_reply("projects.readFile");
        let machine = transfer.targets().remove(0);
        let mut start = Box::pin(transfer.start(machine, REMOTE.into(), DESTINATION.into()));
        assert!(start.as_mut().now_or_never().is_none());
        pool.run_until_stalled();
        assert_eq!(source.calls("projects.readFile").len(), 1);
        source.disconnect_sockets();
        pool.run_until_stalled();
        drop(reply);
        assert!(matches!(
            start.as_mut().now_or_never(),
            Some(Err(ClientError::SessionChanged))
        ));
        assert!(target.calls("projectClone.start").is_empty());
    }

    #[test]
    fn machine_clone_relays_picked_files_only_after_done_even_when_reusing_a_project_id() {
        let Fixture {
            mut pool,
            source,
            target,
            transfer,
        } = fixture();
        source.reply(
            "projects.readFile",
            Ok(json!({
                "relativePath":".env","contents":"KEY=x","byteLength":5,"truncated":false
            })),
        );
        target.reply("projectClone.start", Ok(json!({
            "projectId":"reused","cwd":"/projects/repo","remoteUrl":"https://localhost/team/repo.git","repository":null
        })));
        target.reply(
            "projects.writeFile",
            Ok(json!({"relativePath":"packages/app/.env"})),
        );
        let frames = target.stream_updates("subscribeProjectClones");
        let machine = transfer.targets().remove(0);
        let started = pool
            .run_until(transfer.start(
                machine,
                "https://localhost/team/repo.git".into(),
                "/projects/repo".into(),
            ))
            .expect("clone accepted");
        assert_eq!(started.project.project.0, "reused");
        assert_eq!(
            source.calls("projects.readFile"),
            vec![json!({
                "cwd":"/workspace/repo/packages/app","relativePath":".env",
            })]
        );
        let mut copy = started.copy.expect("selected file").run;
        assert!(copy.as_mut().now_or_never().is_none());
        pool.run_until_stalled();
        assert!(target.calls("projects.writeFile").is_empty());
        frames.unbounded_send(json!([{
            "projectId":"reused","remoteUrl":"https://localhost/team/repo.git","destinationPath":"/projects/repo",
            "repository":null,"phase":"done","stage":"checkout","percent":100,"detail":null,"error":null,
            "startedAt":"2026-01-01T00:00:00.000Z","endedAt":"2026-01-01T00:00:01.000Z","sequence":3
        }])).expect("connected clone feed");
        assert!(pool.run_until(copy).is_empty());
        assert_eq!(
            target.calls("projects.writeFile"),
            vec![json!({
                "cwd":"/projects/repo","relativePath":"packages/app/.env","contents":"KEY=x",
            })]
        );
    }

    #[test]
    fn file_selection_and_search_query_publish_before_network_work() {
        let Fixture {
            mut pool,
            source,
            transfer,
            ..
        } = fixture();
        let mut views = transfer.ignored.watch();
        pool.run_until(views.next()).expect("initial file list");
        transfer.ignored.toggle_shown().expect("toggle shown files");
        let picks = views
            .next()
            .now_or_never()
            .flatten()
            .expect("selection updates immediately");
        assert_eq!(picks.selected_count, 2);
        let reply = source.defer_reply("projects.listIgnoredFiles");
        transfer
            .ignored
            .set_query("needle".into())
            .expect("edit search");
        let searching = views
            .next()
            .now_or_never()
            .flatten()
            .expect("input updates immediately");
        assert_eq!(searching.query, "needle");
        assert!(searching.loading);
        assert!(
            views.next().now_or_never().is_none(),
            "search waits for its debounce"
        );
        source.platform().fake.advance(120);
        assert!(
            views.next().now_or_never().is_none(),
            "search RPC is pending"
        );
        pool.run_until_stalled();
        assert_eq!(source.calls("projects.listIgnoredFiles").len(), 2);
        reply
            .send(Ok(
                json!({"files":[{"path":"needle","byteLength":5}],"truncated":false}),
            ))
            .expect("the same search request is still active");
        let files = pool.run_until(views.next()).expect("search response");
        assert_eq!(files.files[0].file.path.0, "needle");
        assert_eq!(source.calls("projects.listIgnoredFiles").len(), 2);
    }

    #[test]
    fn disconnect_during_source_read_refuses_clone_without_rebinding() {
        let Fixture {
            mut pool,
            source,
            target,
            transfer,
        } = fixture();
        let reply = source.defer_reply("projects.readFile");
        let machine = transfer.targets().remove(0);
        let mut start = Box::pin(transfer.start(
            machine,
            "https://localhost/team/repo.git".into(),
            "/projects/repo".into(),
        ));
        assert!(start.as_mut().now_or_never().is_none());
        pool.run_until_stalled();
        assert_eq!(source.calls("projects.readFile").len(), 1);
        target.disconnect_sockets();
        pool.run_until_stalled();
        reply
            .send(Ok(json!({
                "relativePath":".env","contents":"KEY=x","byteLength":5,"truncated":false
            })))
            .expect("complete read");
        assert!(matches!(
            pool.run_until(start),
            Err(ClientError::SessionChanged)
        ));
        assert!(target.calls("projectClone.start").is_empty());
    }
}
