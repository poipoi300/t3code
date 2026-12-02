//! Cross-machine project clone and the client-mediated relay of selected ignored files.
use std::rc::Rc;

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

fn host_and_suffix(value: &str) -> Option<(&str, &str)> {
    let end = if value.starts_with('[') {
        value.find(']')? + 1
    } else {
        value.find(':').unwrap_or(value.len())
    };
    let (host, suffix) = value.split_at(end);
    if host.is_empty()
        || host == "[]"
        || host.contains(['@', '/'])
        || host.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((host, suffix))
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
        if path.is_empty()
            || authority.chars().any(char::is_whitespace)
            || path.contains(['\r', '\n', '\u{2028}', '\u{2029}'])
        {
            return None;
        }
        let (host, port) = host_and_suffix(authority.rsplit('@').next()?)?;
        let custom_port = port.starts_with(':')
            && !port[1..].is_empty()
            && port[1..].bytes().all(|b| b.is_ascii_digit());
        if !port.is_empty() && !custom_port {
            return None;
        }
        return Some(CloneUrl {
            protocol,
            host,
            path,
            custom_port,
            scp: false,
        });
    }
    // An @ inside the path is literal; userinfo, if any, precedes the ':'.
    let authority_end = url.find(':')?;
    let authority_start = url[..authority_end].find('@').map_or(0, |index| index + 1);
    if authority_start == 1
        || url[..authority_start].contains('/')
        || url[..authority_start].chars().any(char::is_whitespace)
    {
        return None;
    }
    let (host, suffix) = host_and_suffix(&url[authority_start..])?;
    let path = suffix.strip_prefix(':')?;
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['\r', '\n', '\u{2028}', '\u{2029}'])
    {
        return None;
    }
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
        let files = join_all(self.ignored.selected().into_iter().map(|file| {
            let endpoint = source_endpoint.clone();
            let cwd = TrimmedNonEmptyString(self.source.path.clone());
            async move {
                let name = file.path.0;
                let result = endpoint
                    .call::<WsProjectsReadFileRpc>(ProjectReadFileInput {
                        cwd,
                        relative_path: name.clone(),
                        allow_missing: None,
                    })
                    .await
                    .and_then(|file| {
                        if file.truncated {
                            Err(ClientError::InvalidPayload("Too large to copy.".into()))
                        } else {
                            Ok(file.contents)
                        }
                    });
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
            ..requested
        };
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

type ReadFile = (String, Result<String, ClientError>);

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
                    return files.into_iter().map(|(path, _)| format!("{path}: {}", ClientError::SessionChanged)).collect();
                }
            }
            frame = clones.next().fuse() => {
                let Some(frame) = frame else { return Vec::new() };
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
                .endpoint(&client, Some(&target.environment))?;
            let relative_path = if subdirectory.is_empty() {
                path.clone()
            } else {
                format!("{subdirectory}/{path}")
            };
            endpoint
                .command::<WsProjectsWriteFileRpc>(ProjectWriteFileInput {
                    cwd: cwd.clone(),
                    relative_path,
                    contents,
                })
                .await
                .map_err(project_write_error)?;
            Ok::<_, ClientError>(())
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
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    struct Fixture {
        pool: LocalPool,
        source: FakeEnvironment,
        target: FakeEnvironment,
        transfer: MachineClone<EnvironmentPlatform>,
    }

    fn fixture() -> Fixture {
        let mut pool = LocalPool::new();
        let executor = pool.spawner();
        let spawn: Spawner =
            Rc::new(move |future| executor.spawn_local(future).expect("fixture task"));
        let source = FakeEnvironment::at_origin("source", "https://127.0.0.1", spawn.clone());
        let target = FakeEnvironment::at_origin("target", "https://localhost", spawn.clone());
        source.set_permissions(&["orchestration:read", "filesystem:read"]);
        target.set_permissions(&[
            "orchestration:read",
            "orchestration:operate",
            "source-control:write",
            "filesystem:write",
        ]);
        source.edit_config(|config| {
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
                "files":[{"path":".env","byteLength":5},{"path":"private.txt","byteLength":5}],
                "truncated":false
            })),
        );
        let client = ClientRuntime::new(
            source.platform().with_environment(&target),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let environment = pool
            .run_until(client.pair(source.pairing()))
            .expect("pair source");
        pool.run_until(client.pair(target.pairing()))
            .expect("pair target");
        pool.run_until_stalled();
        let transfer = client
            .machine_clone(ProjectKey {
                environment,
                project: "project".into(),
            })
            .expect("transfer");
        let mut ignored = transfer.ignored.watch();
        pool.run_until(async {
            loop {
                let view = ignored.next().await.expect("ignored files");
                if !view.loading {
                    assert_eq!(view.selected_count, 1);
                    break;
                }
            }
        });
        Fixture {
            pool,
            source,
            target,
            transfer,
        }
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
