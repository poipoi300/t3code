//! The clone list drives app-wide toasts across workspace and settings routes.
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::Duration,
};

use futures::{StreamExt, future::AbortHandle};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::{ClientRuntime, project_clones::CloneAction},
    navigation::project_clone_notices::{Change, CloneNotices, display_name, stage_label},
    platform::Platform,
    services::sessions::SessionBoundAction,
    types::EnvironmentId,
    workspace::ProjectKey,
};
use t3_contracts::project_clone::{ProjectCloneListEvent, ProjectClonePhase, ProjectCloneSnapshot};

use crate::{
    i18n::{Text, Value, t, tr},
    runtime::tasks::{TaskOwner, watch},
    state::nav::{Navigator, Route, navigator},
    ui::toast::{
        self, Action, ActionLayout, ThreadToastData, ToastId, ToastManager, ToastOptions, Variant,
    },
};

type DraftOptions = Rc<dyn Fn(&ProjectKey) -> Option<(ProjectClonePhase, ToastOptions)>>;

#[derive(Clone)]
pub(super) struct CloneToastSilencer(pub Rc<dyn Fn(&ProjectKey)>);

#[derive(Clone)]
pub(super) struct DraftCloneProgress {
    revision: Signal<u64>,
    options: DraftOptions,
}

#[derive(Clone)]
pub(super) enum FileCopy {
    Running,
    Failed {
        title: String,
        failures: Vec<String>,
    },
}

#[derive(Clone, Default)]
struct FileCopies(BTreeMap<ProjectKey, FileCopy>);

pub(super) fn set_file_copy(project: ProjectKey, copy: Option<FileCopy>) {
    global::<FileCopies>().update(|copies| {
        if let Some(copy) = copy {
            copies.0.insert(project, copy);
        } else {
            copies.0.remove(&project);
        }
    });
}

fn file_copy(project: &ProjectKey) -> Option<FileCopy> {
    global::<FileCopies>().with(|copies| copies.0.get(project).cloned())
}

impl DraftCloneProgress {
    fn options(&self, project: &ProjectKey) -> Option<(ProjectClonePhase, ToastOptions)> {
        self.revision.get();
        (self.options)(project)
    }

    pub(super) fn block_reason(&self, project: &ProjectKey) -> Option<Text> {
        match self.options(project).map(|(phase, _)| phase) {
            Some(ProjectClonePhase::Running) => Some("Cloning repository".into()),
            Some(ProjectClonePhase::Cancelled | ProjectClonePhase::Failed) => {
                Some("Repository not cloned".into())
            }
            _ if matches!(file_copy(project), Some(FileCopy::Running)) => {
                Some("Copying files".into())
            }
            _ => None,
        }
    }

    pub(super) fn banner(&self, project: ProjectKey) -> Option<AnyElement> {
        use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
        let row = view().app_class(crate::theme::tw(
            "flex flex-col gap-1 rounded-lg border px-3 py-2",
        ));
        if let Some(FileCopy::Failed { title, failures }) = file_copy(&project) {
            return Some(
                row.child(text(title))
                    .child(text(failures.join("\n")))
                    .child(button(
                        ButtonContent::Label(t("Dismiss")),
                        ButtonVariant::Ghost,
                        ButtonSize::Xs,
                        || false,
                        move || set_file_copy(project.clone(), None),
                    ))
                    .into_element(),
            );
        }
        let (phase, options) = self.options(&project)?;
        let description = if phase == ProjectClonePhase::Cancelled {
            Some(Text::client_key("Retry to bring in the repository."))
        } else {
            options.description
        };
        let actions = options
            .data
            .secondary_action
            .into_iter()
            .chain(options.action)
            .map(|action| {
                button(
                    ButtonContent::Label(action.label.resolve().to_string()),
                    ButtonVariant::Ghost,
                    ButtonSize::Xs,
                    move || action.disabled,
                    move || (action.on_press)(),
                )
            });
        Some(
            row.child(text(options.title.resolve()))
                .children(description.map(|description| text(description.resolve())))
                .child(
                    view()
                        .app_class(crate::theme::tw("flex items-center gap-2"))
                        .children(actions),
                )
                .into_element(),
        )
    }
}

type CloneBinding = Rc<RefCell<Option<SessionBoundAction<ProjectKey>>>>;

#[derive(Default)]
struct EnvironmentClones {
    latest: Option<Rc<ProjectCloneListEvent>>,
    bindings: BTreeMap<ProjectKey, CloneBinding>,
}

struct Coordinator<P: Platform + Clone + 'static> {
    client: ClientRuntime<P>,
    nav: Navigator,
    tasks: TaskOwner,
    manager: ToastManager,
    lifecycle: RefCell<CloneNotices>,
    revision: Signal<u64>,
    toasts: RefCell<BTreeMap<ProjectKey, ToastId>>,
    environments: RefCell<BTreeMap<EnvironmentId, EnvironmentClones>>,
}

pub(crate) fn mount<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) {
    let coordinator = Rc::new(Coordinator {
        client: client.clone(),
        nav: navigator(),
        tasks: TaskOwner::here(),
        manager: toast::toast_manager(),
        lifecycle: RefCell::default(),
        revision: signal(0),
        toasts: RefCell::default(),
        environments: RefCell::default(),
    });
    let current = Rc::downgrade(&coordinator);
    provide_context(DraftCloneProgress {
        revision: coordinator.revision,
        options: Rc::new(move |key| {
            let coordinator = current.upgrade()?;
            let clone = coordinator
                .environments
                .borrow()
                .get(&key.environment)?
                .latest
                .as_ref()?
                .iter()
                .find(|clone| {
                    clone.project_id == key.project && clone.phase != ProjectClonePhase::Done
                })
                .cloned()?;
            Some((clone.phase.clone(), coordinator.options(key, &clone)))
        }),
    });
    let current = Rc::downgrade(&coordinator);
    provide_context(CloneToastSilencer(Rc::new(move |key| {
        if let Some(coordinator) = current.upgrade() {
            coordinator.lifecycle.borrow_mut().silence(key.clone());
            coordinator.update_route(&coordinator.nav.top());
        }
    })));
    let refresh = coordinator.clone();
    effect(move || {
        let route = refresh.nav.top();
        refresh.update_route(&route);
    });
    let drafts = coordinator.clone();
    let mut draft_changes = client.composer_drafts().changes();
    watch(async move {
        while draft_changes.next().await.is_some() {
            drafts.update_route(&drafts.nav.top());
        }
    });
    let environments = coordinator.clone();
    let mut changes = client.changes();
    let streams = Rc::new(RefCell::new(BTreeMap::<EnvironmentId, AbortHandle>::new()));
    let cancel = streams.clone();
    cleanup(move || {
        for handle in cancel.borrow().values() {
            handle.abort();
        }
        for (_, id) in std::mem::take(&mut *coordinator.toasts.borrow_mut()) {
            coordinator.manager.close(id);
        }
    });
    watch(async move {
        while changes.next().await.is_some() {
            let registered = environments
                .client
                .environments()
                .into_iter()
                .map(|environment| environment.id)
                .collect::<BTreeSet<_>>();
            streams.borrow_mut().retain(|id, handle| {
                if registered.contains(id) {
                    return true;
                }
                handle.abort();
                environments.remove_environment(id);
                false
            });
            for id in registered {
                if streams.borrow().contains_key(&id) {
                    continue;
                }
                let host = environments.clone();
                let mut clones = host.client.watch_project_clones(&id);
                let target = id.clone();
                let (watch, abort) = futures::future::abortable(async move {
                    while let Some(list) = clones.next().await {
                        host.receive(&target, list);
                    }
                });
                streams.borrow_mut().insert(id, abort);
                environments.tasks.spawn(async move {
                    let _ = watch.await;
                });
            }
        }
    });
}

impl<P: Platform + Clone + 'static> Coordinator<P> {
    fn receive(self: &Rc<Self>, environment: &EnvironmentId, list: Rc<ProjectCloneListEvent>) {
        {
            let mut environments = self.environments.borrow_mut();
            let state = environments.entry(environment.clone()).or_default();
            let mut bindings = BTreeMap::new();
            for clone in list.iter() {
                let key = ProjectKey {
                    environment: environment.clone(),
                    project: clone.project_id.clone(),
                };
                let slot = state.bindings.remove(&key).unwrap_or_default();
                *slot.borrow_mut() = self.client.bind_action(environment, key.clone()).ok();
                bindings.insert(key, slot);
            }
            for slot in state.bindings.values() {
                slot.borrow_mut().take();
            }
            state.bindings = bindings;
            state.latest = Some(list.clone());
        }
        self.revision
            .update(|version| *version = version.wrapping_add(1));
        self.update(environment, &list, &self.nav.top());
    }

    fn update_route(self: &Rc<Self>, route: &Route) {
        let frames = self
            .environments
            .borrow()
            .iter()
            .filter_map(|(id, state)| Some((id.clone(), state.latest.clone()?)))
            .collect::<Vec<_>>();
        for (id, list) in frames {
            self.update(&id, &list, route);
        }
    }

    fn update(
        self: &Rc<Self>,
        environment: &EnvironmentId,
        list: &ProjectCloneListEvent,
        route: &Route,
    ) {
        let viewing = match route {
            Route::Draft(id) => self.client.draft_project_key(id),
            _ => None,
        };
        let changes = self
            .lifecycle
            .borrow_mut()
            .update(environment, list, viewing.as_ref());
        for change in changes {
            match change {
                Change::Upsert(key, clone) => {
                    let options = self.options(&key, &clone);
                    let mut toasts = self.toasts.borrow_mut();
                    if let Some(id) = toasts.get(&key).copied() {
                        self.manager.update(id, options);
                    } else {
                        toasts.insert(key, self.manager.add(options));
                    }
                }
                Change::Close(key) => self.close(&key),
                Change::KeepUntilExpiry(key) => {
                    self.toasts.borrow_mut().remove(&key);
                }
            }
        }
    }

    fn remove_environment(&self, environment: &EnvironmentId) {
        self.environments.borrow_mut().remove(environment);
        self.revision
            .update(|version| *version = version.wrapping_add(1));
        let keys = self.lifecycle.borrow_mut().remove_environment(environment);
        for key in keys {
            self.close(&key);
        }
    }

    fn close(&self, key: &ProjectKey) {
        if let Some(id) = self.toasts.borrow_mut().remove(key) {
            self.manager.close(id);
        }
    }

    fn options(self: &Rc<Self>, key: &ProjectKey, clone: &ProjectCloneSnapshot) -> ToastOptions {
        use ProjectClonePhase::*;
        let (variant, title, description, action, secondary) = match clone.phase {
            Running => {
                let mut parts = vec![t(stage_label(&clone.stage))];
                if let Some(percent) = clone.percent {
                    parts.push(format!("{percent}%"));
                }
                if clone.stalled == Some(true) {
                    parts.push(t("Stalled"));
                } else if let Some(detail) =
                    clone.detail.as_ref().filter(|detail| !detail.is_empty())
                {
                    parts.push(detail.clone());
                }
                (
                    Variant::Loading,
                    "Cloning {name}",
                    Text::content(parts.join(" · ")),
                    self.action(key, CloneAction::Cancel, "Cancel", "Failed to cancel clone"),
                    None,
                )
            }
            Done => {
                let host = Rc::downgrade(self);
                let project = key.clone();
                let action = Action {
                    label: "Open project".into(),
                    disabled: false,
                    on_press: Rc::new(move || {
                        let Some(host) = host.upgrade() else {
                            return;
                        };
                        host.close(&project);
                        let open = host.clone();
                        let key = project.clone();
                        host.tasks.spawn(async move {
                            match open
                                .client
                                .new_threads()
                                .open_project(key, None, None)
                                .await
                            {
                                Ok(id) => open.nav.open(Route::Draft(id)),
                                Err(error) => report("Failed to open project", error),
                            }
                        });
                    }),
                };
                (
                    Variant::Success,
                    "Cloned {name}",
                    Text::content(clone.destination_path.0.clone()),
                    action,
                    None,
                )
            }
            Failed | Cancelled => {
                let (variant, title, description) = if clone.phase == Cancelled {
                    (
                        Variant::Info,
                        "Cancelled cloning {name}",
                        Text::content(clone.destination_path.0.clone()),
                    )
                } else {
                    (
                        Variant::Error,
                        "Failed to clone {name}",
                        clone
                            .error
                            .clone()
                            .map_or_else(|| Text::client_key("The clone failed."), Text::content),
                    )
                };
                (
                    variant,
                    title,
                    description,
                    self.action(key, CloneAction::Retry, "Retry", "Failed to retry clone"),
                    Some(self.action(
                        key,
                        CloneAction::Remove,
                        "Remove project",
                        "Failed to remove project",
                    )),
                )
            }
        };
        ToastOptions {
            variant,
            title: Text::content(tr(
                title,
                &[("name", Value::Text(display_name(clone).into()))],
            )),
            description: Some(description),
            timeout: (clone.phase == Done).then_some(Duration::from_secs(8)),
            action: Some(action),
            data: ThreadToastData {
                hide_copy_button: clone.phase != Failed,
                action_layout: ActionLayout::StackedEnd,
                keep_open_on_action: clone.phase != Done,
                secondary_action: secondary,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn action(
        self: &Rc<Self>,
        key: &ProjectKey,
        action: CloneAction,
        label: &'static str,
        failure: &'static str,
    ) -> Action {
        let binding = self
            .environments
            .borrow()
            .get(&key.environment)
            .and_then(|state| state.bindings.get(key))
            .cloned()
            .unwrap_or_default();
        let host = Rc::downgrade(self);
        let key = key.clone();
        Action {
            label: label.into(),
            disabled: false,
            on_press: Rc::new(move || {
                let Some(host) = host.upgrade() else { return };
                let Some(binding) = binding.borrow().clone() else {
                    toast::show_session_refusal();
                    return;
                };
                let key = key.clone();
                let client = host.client.clone();
                host.tasks.spawn(async move {
                    if let Err(error) = client.project_clone_action(&binding, &key, action).await {
                        report(failure, error);
                    }
                });
            }),
        }
    }
}

fn report(title: &'static str, error: ClientError) {
    if !toast::report_interrupted_write(&error) {
        toast::toast_manager().add(ToastOptions {
            variant: Variant::Error,
            title: title.into(),
            description: Some(Text::client_key(error.to_string())),
            ..Default::default()
        });
    }
}
