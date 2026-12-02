//! AddProjectToMachineDialog's ignored-file query and cross-query selection session.
use crate::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    rpc::RpcEndpoint,
    services::resources::{Resource, ResourcePolicy},
    types::Generation,
    workspace::{
        ProjectKey,
        ignored_files::{self, COPIED_FILES_MAX_COUNT, COPYABLE_FILE_MAX_BYTES, FileSelection},
    },
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use t3_contracts::{
    project::{ProjectIgnoredFile, ProjectListIgnoredFilesResult},
    rpc::WsProjectsListIgnoredFilesRpc,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub file: ProjectIgnoredFile,
    pub selected: bool,
    pub disabled: bool,
    pub size: String,
    pub too_large: bool,
    pub invalid_path: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub query: String,
    pub can_search: bool,
    pub show_search: bool,
    pub loading: bool,
    pub searching: bool,
    pub truncated: bool,
    pub all_shown_selected: bool,
    pub selected_count: usize,
    pub total_count: usize,
    pub selected_bytes: u64,
    pub selected_size: String,
    pub error: Option<String>,
    pub files: Vec<Choice>,
}
struct State {
    read_allowed: bool,
    query: String,
    selected: Option<FileSelection>,
    results: BTreeMap<String, Rc<ProjectListIgnoredFilesResult>>,
    errors: BTreeMap<String, String>,
    generation: Option<Generation>,
}
impl State {
    fn selection(&self, windows: bool) -> FileSelection {
        let mut result = FileSelection::new(windows);
        if let Some(selected) = &self.selected {
            for file in selected.files() {
                result.select(file, true);
            }
        } else if let Some(all) = self.results.get("") {
            return FileSelection::defaults(&all.files, windows);
        }
        result
    }
}
#[derive(Clone)]
pub struct IgnoredFilesSession<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    platform: P,
    project: ProjectKey,
    state: Rc<RefCell<State>>,
    changed: Resource<()>,
    query_changed: Resource<()>,
}
impl<P: Platform + Clone + 'static> IgnoredFilesSession<P> {
    pub fn new(runtime: ClientRuntime<P>, platform: P, project: ProjectKey) -> Self {
        Self {
            runtime,
            platform,
            project,
            state: Rc::new(RefCell::new(State {
                read_allowed: false,
                query: String::new(),
                selected: None,
                results: BTreeMap::new(),
                errors: BTreeMap::new(),
                generation: None,
            })),
            changed: Resource::new(ResourcePolicy::default(), Generation::default()),
            query_changed: Resource::new(ResourcePolicy::default(), Generation::default()),
        }
    }
    pub fn set_query(&self, query: String) -> Result<(), ClientError> {
        let mut length = 0;
        let query = query
            .chars()
            .take_while(|c| {
                length += c.len_utf16();
                length <= 256
            })
            .collect();
        self.state.borrow_mut().query = query;
        self.query_changed.invalidate();
        Ok(())
    }
    fn target(
        &self,
    ) -> Result<
        (
            String,
            t3_contracts::environment::ExecutionEnvironmentCapabilities,
            Generation,
        ),
        ClientError,
    > {
        let snapshot = self.runtime.store().snapshot();
        let state = snapshot
            .environments
            .get(&self.project.environment)
            .ok_or(ClientError::Disconnected)?;
        let config = state.config.as_ref().ok_or(ClientError::Disconnected)?;
        let project = state
            .shell
            .snapshot
            .as_ref()
            .and_then(|s| s.projects.iter().find(|p| p.id == self.project.project))
            .ok_or(ClientError::Cancelled)?;
        Ok((
            project.workspace_root.0.clone(),
            config.environment.capabilities.clone(),
            state.session,
        ))
    }
    fn query_key(&self) -> String {
        self.target()
            .ok()
            .and_then(|(cwd, capabilities, _)| {
                ignored_files::request(&cwd, &self.state.borrow().query, &capabilities)
            })
            .and_then(|request| request.query.map(|query| query.0))
            .unwrap_or_default()
    }
    pub(super) fn uses_windows_paths(&self) -> bool {
        self.runtime
            .store()
            .snapshot()
            .environments
            .get(&self.project.environment)
            .and_then(|state| state.config.as_ref())
            .is_some_and(|config| {
                config.environment.platform.os
                    == t3_contracts::environment::ExecutionEnvironmentPlatformOs::Windows
            })
    }

    pub fn snapshot(&self) -> Rc<View> {
        let access = self
            .runtime
            .project_files()
            .read_access(&self.project.environment);
        let capabilities = self.target().ok().map(|(_, capabilities, _)| capabilities);
        let can_list = capabilities
            .as_ref()
            .is_some_and(|c| c.ignored_file_listing == Some(true))
            && (access.allowed || access.pending);
        let can_search = can_list
            && access.allowed
            && capabilities
                .as_ref()
                .is_some_and(|c| c.ignored_file_search == Some(true));
        let key = self.query_key();
        let state = self.state.borrow();
        let result = state.results.get(&key);
        let all = state.results.get("");
        let windows = self.uses_windows_paths();
        let selected = state.selection(windows);
        let limited = selected.files().len() >= COPIED_FILES_MAX_COUNT;
        let files = result.map_or(&[][..], |result| result.files.as_slice());
        let error = state
            .errors
            .get(&key)
            .cloned()
            .or_else(|| {
                (!access.pending && !access.allowed).then(|| {
                    access
                        .error
                        .clone()
                        .unwrap_or_else(|| "This connection cannot read host files.".into())
                })
            })
            .or_else(|| self.target().err().map(|e| e.to_string()));
        Rc::new(View {
            query: state.query.clone(),
            can_search,
            show_search: can_search
                && (all.is_some_and(|r| r.truncated) || !state.query.is_empty()),
            loading: can_list && result.is_none() && error.is_none(),
            searching: !key.is_empty(),
            truncated: result.is_some_and(|r| r.truncated),
            all_shown_selected: files
                .iter()
                .filter(|file| ignored_files::is_copyable(file, windows))
                .all(|file| selected.contains(&file.path.0)),
            selected_count: selected.files().len(),
            total_count: all.map_or(0, |r| r.files.len()),
            selected_bytes: selected.bytes(),
            selected_size: format_bytes(selected.bytes()),
            error,
            files: files
                .iter()
                .map(|file| Choice {
                    file: file.clone(),
                    selected: selected.contains(&file.path.0),
                    disabled: !ignored_files::is_copyable(file, windows)
                        || limited && !selected.contains(&file.path.0),
                    size: format_bytes(file.byte_length),
                    too_large: file.byte_length > COPYABLE_FILE_MAX_BYTES,
                    invalid_path: !ignored_files::is_project_relative_copy_path(
                        &file.path.0,
                        windows,
                    ),
                })
                .collect(),
        })
    }
    pub fn base_loading(&self) -> bool {
        let state = self.state.borrow();
        let access = self
            .runtime
            .project_files()
            .read_access(&self.project.environment);
        (access.allowed || access.pending)
            && !state.results.contains_key("")
            && !state.errors.contains_key("")
    }
    pub fn selected(&self) -> Vec<ProjectIgnoredFile> {
        self.state
            .borrow()
            .selection(self.uses_windows_paths())
            .files()
            .to_vec()
    }
    pub fn toggle_file(&self, path: &str, checked: bool) -> Result<(), ClientError> {
        let view = self.snapshot();
        let choice = view
            .files
            .iter()
            .find(|file| file.file.path.0 == path)
            .filter(|file| !file.disabled || !checked)
            .ok_or(ClientError::Cancelled)?;
        let mut state = self.state.borrow_mut();
        let mut selected = state.selection(self.uses_windows_paths());
        selected.select(&choice.file, checked);
        state.selected = Some(selected);
        drop(state);
        self.changed.invalidate();
        Ok(())
    }
    pub fn toggle_shown(&self) -> Result<(), ClientError> {
        let key = self.query_key();
        let mut state = self.state.borrow_mut();
        let files = state
            .results
            .get(&key)
            .ok_or(ClientError::Cancelled)?
            .files
            .clone();
        let mut selected = state.selection(self.uses_windows_paths());
        selected.toggle_shown(&files);
        state.selected = Some(selected);
        drop(state);
        self.changed.invalidate();
        Ok(())
    }
    async fn refresh(&self) -> Result<(), ClientError> {
        let (cwd, capabilities, generation) = self.target()?;
        let access = self
            .runtime
            .project_files()
            .read_access(&self.project.environment);
        if access.pending {
            return Err(ClientError::Cancelled);
        }
        if !access.allowed {
            self.state.borrow_mut().read_allowed = false;
            return Err(ClientError::PermissionDenied {
                method: "projects.listIgnoredFiles".into(),
            });
        }
        {
            let mut state = self.state.borrow_mut();
            if !state.read_allowed {
                state.errors.clear();
                state.read_allowed = true;
            }
            if state.generation != Some(generation) {
                state.results.clear();
                state.errors.clear();
                state.generation = Some(generation);
            }
        }
        if capabilities.ignored_file_listing != Some(true) {
            return Ok(());
        }
        let key = self.query_key();
        for query in [String::new(), key.clone()] {
            if self.state.borrow().results.contains_key(&query)
                || self.state.borrow().errors.contains_key(&query)
            {
                continue;
            }
            if !query.is_empty() {
                self.platform.sleep(120).await;
                if self.query_key() != key {
                    return Err(ClientError::Cancelled);
                }
            }
            let input = ignored_files::request(&cwd, &query, &capabilities)
                .ok_or(ClientError::Cancelled)?;
            let endpoint = self
                .runtime
                .client(&self.project.environment)
                .and_then(|c| c.session())
                .ok_or(ClientError::Disconnected)?;
            let result = if endpoint.available::<WsProjectsListIgnoredFilesRpc>(&input) {
                endpoint.call::<WsProjectsListIgnoredFilesRpc>(input).await
            } else {
                Err(ClientError::PermissionDenied {
                    method: "projects.listIgnoredFiles".into(),
                })
            };
            if self.target()?.2 != generation {
                return Err(ClientError::Cancelled);
            }
            match result {
                Ok(result) => {
                    self.state
                        .borrow_mut()
                        .results
                        .insert(query, Rc::new(result));
                }
                Err(error) => {
                    self.state
                        .borrow_mut()
                        .errors
                        .insert(query, error.to_string());
                }
            }
        }
        Ok(())
    }
    fn refresh_job(&self) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let this = self.clone();
        async move { this.refresh().await }.boxed_local()
    }

    pub fn watch(&self) -> LocalBoxStream<'static, Rc<View>> {
        use crate::store::Scope;

        let mut store = self
            .runtime
            .store()
            .subscribe_environment(&self.project.environment);
        let mut queries = self.query_changed.observe(self.platform.monotonic_ms());
        let mut selection = self.changed.observe(self.platform.monotonic_ms());
        let _ = store.next().now_or_never();
        let _ = queries.next().now_or_never();
        let _ = selection.next().now_or_never();
        let inputs = futures::stream::select(
            store.filter_map(|change| async move {
                change
                    .scopes
                    .iter()
                    .any(|scope| !matches!(scope, Scope::Thread(_)))
                    .then_some(true)
            }),
            queries.map(|_| true),
        );
        let choices = selection.map(|_| false);
        let changes = futures::stream::select(inputs, choices).boxed_local();
        let this = self.clone();
        let first = Some(this.snapshot());
        let pending = this.refresh_job();
        futures::stream::unfold(
            (this, changes, pending, first),
            |(this, mut changes, mut pending, first)| async move {
                if let Some(first) = first {
                    return Some((first, (this, changes, pending, None)));
                }
                match futures::future::select(changes.next(), &mut pending).await {
                    futures::future::Either::Left((Some(true), _)) => pending = this.refresh_job(),
                    futures::future::Either::Left((Some(false), _)) => {}
                    futures::future::Either::Left((None, _)) => return None,
                    futures::future::Either::Right((result, _)) => {
                        if let Err(error) = result
                            && !matches!(error, ClientError::Cancelled)
                        {
                            let key = this.query_key();
                            this.state
                                .borrow_mut()
                                .errors
                                .insert(key, error.to_string());
                        }
                        pending = futures::future::pending().boxed_local();
                    }
                }
                Some((this.snapshot(), (this, changes, pending, None)))
            },
        )
        .boxed_local()
    }
}
pub fn format_bytes(value: u64) -> String {
    if value < 1024 {
        return format!("{value} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut index = 0;
    loop {
        let divisor = 1024u128.pow(index as u32 + 1);
        let value = u128::from(value);
        let precision = if value >= 100 * divisor {
            0usize
        } else if value >= 10 * divisor {
            1
        } else {
            2
        };
        let scale = 10u128.pow(precision as u32);
        let rounded = (value * scale * 2 + divisor) / (divisor * 2);
        if rounded >= 1024 * scale && index < units.len() - 1 {
            index += 1;
            continue;
        }
        let number = if precision == 0 {
            rounded.to_string()
        } else {
            format!("{}.{:0precision$}", rounded / scale, rounded % scale)
        };
        return format!("{number} {}", units[index]);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn source_byte_format_rounds_half_up_and_changes_units_after_rounding() {
        for (value, expected) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.00 KB"),
            (1152, "1.13 KB"),
            (1048166, "1.00 MB"),
            (1048576, "1.00 MB"),
        ] {
            assert_eq!(super::format_bytes(value), expected);
        }
    }
}
